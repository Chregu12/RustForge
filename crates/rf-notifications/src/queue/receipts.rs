use crate::channels::database::DatabaseDelivery;
use crate::entities::notification;
use rf_mail::{Mail, Mailer};
use rf_queue::QueueError;
use sea_orm::{
    entity::prelude::*, ActiveValue::Set, Condition, ConnectionTrait, DatabaseConnection, DbErr,
    QueryFilter, TransactionTrait, TryInsertResult,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{fmt::Write, time::Duration};
use uuid::Uuid;

/// SQLite and PostgreSQL migration for persistent notification delivery receipts.
pub const NOTIFICATION_DELIVERIES_MIGRATION_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS notification_deliveries (
    delivery_id UUID NOT NULL,
    channel VARCHAR(16) NOT NULL,
    fingerprint VARCHAR(64) NOT NULL,
    completed BOOLEAN NOT NULL,
    claim_token UUID NULL,
    lease_until_ms BIGINT NULL,
    PRIMARY KEY (delivery_id, channel),
    CHECK ((claim_token IS NULL) = (lease_until_ms IS NULL)),
    CHECK (NOT completed OR claim_token IS NULL)
);
"#;

// The send timeout is shorter than the claim lease. A full wait for a
// competing lease plus a send fits inside the queue job's handler timeout.
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
const LEASE_MILLIS: i64 = 25_000;
const WAIT_TIMEOUT: Duration = Duration::from_secs(28);
const CHECK_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "notification_deliveries")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub delivery_id: Uuid,
    #[sea_orm(primary_key, auto_increment = false)]
    pub channel: String,
    pub fingerprint: String,
    pub completed: bool,
    pub claim_token: Option<Uuid>,
    pub lease_until_ms: Option<i64>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}
impl ActiveModelBehavior for ActiveModel {}

pub(super) struct ReceiptKey {
    id: Uuid,
    channel: &'static str,
    fingerprint: String,
}

impl ReceiptKey {
    pub(super) fn new(
        id: Uuid,
        channel: &'static str,
        payload: &impl Serialize,
    ) -> Result<Self, QueueError> {
        let bytes = serde_json::to_vec(payload).map_err(|_| {
            QueueError::SerializationError("Could not fingerprint notification payload".into())
        })?;
        let mut fingerprint = String::with_capacity(64);
        for byte in Sha256::digest(bytes) {
            write!(fingerprint, "{byte:02x}").expect("writing to a String is infallible");
        }
        Ok(Self {
            id,
            channel,
            fingerprint,
        })
    }

    /// The receipt and inbox row are committed together. The receipt is
    /// independent of the inbox row's retention and remains after deletion.
    pub(super) async fn deliver_database(
        &self,
        db: &DatabaseConnection,
        payload: DatabaseDelivery,
    ) -> Result<(), QueueError> {
        let txn = db.begin().await.map_err(store_error)?;
        if self.insert_receipt(&txn, true).await? {
            notification::Entity::insert(payload.into_model(self.id))
                .exec_without_returning(&txn)
                .await
                .map_err(store_error)?;
        } else {
            self.verified_receipt(&txn).await?;
        }
        txn.commit().await.map_err(store_error)
    }

    pub(super) async fn deliver_mail(
        &self,
        db: &DatabaseConnection,
        mailer: &dyn Mailer,
        mail: Mail,
    ) -> Result<(), QueueError> {
        self.insert_receipt(db, false).await?;
        let token = Uuid::new_v4();
        let acquired = tokio::time::timeout(WAIT_TIMEOUT, self.claim_mail(db, token))
            .await
            .map_err(|_| QueueError::JobFailed("Notification mail claim is still busy".into()))??;
        if !acquired {
            return Ok(());
        }

        match tokio::time::timeout(SEND_TIMEOUT, mailer.send(mail)).await {
            Ok(Ok(())) => self.finish_claim(db, token, true).await,
            Ok(Err(error)) => {
                self.finish_claim(db, token, false).await?;
                if matches!(error, rf_mail::MailError::RecipientsSuppressed) {
                    return Err(QueueError::PermanentFailure(
                        "Notification mail suppressed".into(),
                    ));
                }
                Err(QueueError::JobFailed(
                    "Notification mail transport failed".into(),
                ))
            }
            Err(_) => Err(QueueError::Timeout(SEND_TIMEOUT.as_secs())),
        }
    }

    async fn insert_receipt(
        &self,
        db: &impl ConnectionTrait,
        completed: bool,
    ) -> Result<bool, QueueError> {
        let inserted = Entity::insert(ActiveModel {
            delivery_id: Set(self.id),
            channel: Set(self.channel.to_owned()),
            fingerprint: Set(self.fingerprint.clone()),
            completed: Set(completed),
            claim_token: Set(None),
            lease_until_ms: Set(None),
        })
        .on_conflict_do_nothing()
        .exec_without_returning(db)
        .await
        .map_err(store_error)?;
        Ok(matches!(inserted, TryInsertResult::Inserted(1)))
    }

    async fn verified_receipt(&self, db: &impl ConnectionTrait) -> Result<Model, QueueError> {
        let receipt = Entity::find_by_id((self.id, self.channel.to_owned()))
            .one(db)
            .await
            .map_err(store_error)?
            .ok_or_else(|| {
                QueueError::Backend("Notification delivery receipt disappeared".into())
            })?;
        if receipt.fingerprint != self.fingerprint {
            return Err(QueueError::JobFailed(
                "Notification delivery ID was reused with a different payload".into(),
            ));
        }
        Ok(receipt)
    }

    async fn claim_mail(&self, db: &DatabaseConnection, token: Uuid) -> Result<bool, QueueError> {
        loop {
            let now = (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
            let claimed = Entity::update_many()
                .set(ActiveModel {
                    claim_token: Set(Some(token)),
                    lease_until_ms: Set(Some(now + LEASE_MILLIS)),
                    ..Default::default()
                })
                .filter(self.scope())
                .filter(Column::Completed.eq(false))
                .filter(
                    Condition::any()
                        .add(Column::LeaseUntilMs.is_null())
                        .add(Column::LeaseUntilMs.lte(now)),
                )
                .exec(db)
                .await
                .map_err(store_error)?;
            if claimed.rows_affected == 1 {
                return Ok(true);
            }

            if self.verified_receipt(db).await?.completed {
                return Ok(false);
            }

            tokio::time::sleep(CHECK_INTERVAL).await;
        }
    }

    async fn finish_claim(
        &self,
        db: &DatabaseConnection,
        token: Uuid,
        completed: bool,
    ) -> Result<(), QueueError> {
        let result = Entity::update_many()
            .set(ActiveModel {
                completed: Set(completed),
                claim_token: Set(None),
                lease_until_ms: Set(None),
                ..Default::default()
            })
            .filter(self.scope())
            .filter(Column::ClaimToken.eq(token))
            .exec(db)
            .await
            .map_err(store_error)?;
        if result.rows_affected != 1 {
            return Err(QueueError::Backend(
                "Notification mail claim was lost".into(),
            ));
        }
        Ok(())
    }

    fn scope(&self) -> Condition {
        Condition::all()
            .add(Column::DeliveryId.eq(self.id))
            .add(Column::Channel.eq(self.channel))
            .add(Column::Fingerprint.eq(&self.fingerprint))
    }
}

// Queue failures may persist or be shown to operators. Keep database and
// mail transport details, which can contain notification data, out of them.
fn store_error(_: DbErr) -> QueueError {
    QueueError::Backend("Notification delivery store operation failed".into())
}
