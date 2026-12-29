use super::{
    invalid,
    models::{customer, receipt, subscription, transaction},
    validate_id,
    webhook::{Change, Event, SubscriptionChange, TransactionChange},
    PaddleBilling, PaddleStatus, PaddleSubscription, PaddleTransaction,
};
use crate::{CashierError, CashierResult};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, Condition, ConnectionTrait, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, Schema, TransactionTrait, TryInsertResult,
};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

impl PaddleBilling {
    /// Create the Paddle tables during application migration. Stripe tables are separate.
    pub async fn create_tables(&self) -> CashierResult<()> {
        let schema = Schema::new(self.database.get_database_backend());
        for mut table in [
            schema.create_table_from_entity(customer::Entity),
            schema.create_table_from_entity(subscription::Entity),
            schema.create_table_from_entity(transaction::Entity),
            schema.create_table_from_entity(receipt::Entity),
        ] {
            self.database.execute(table.if_not_exists()).await?;
        }
        Ok(())
    }

    /// Bind a confirmed Paddle customer to a stable Cashier billable identity.
    /// This trusted application operation never transfers an existing binding.
    pub async fn link_customer(
        &self,
        customer_id: &str,
        billable_type: &str,
        billable_id: i64,
    ) -> CashierResult<()> {
        validate_id(customer_id, "ctm_")?;
        if billable_type.trim().is_empty() || billable_type.len() > 255 {
            return Err(CashierError::ConfigError(
                "Invalid Cashier billable type".into(),
            ));
        }

        customer::Entity::insert(customer::ActiveModel {
            merchant: Set(self.merchant.clone()),
            customer_id: Set(customer_id.into()),
            billable_type: Set(billable_type.into()),
            billable_id: Set(billable_id),
        })
        .on_conflict_do_nothing_on([customer::Column::Merchant, customer::Column::CustomerId])
        .exec(&self.database)
        .await?;
        let linked = self.require_customer(&self.database, customer_id).await?;
        if linked.billable_type != billable_type || linked.billable_id != billable_id {
            return Err(invalid(
                "Paddle customer already belongs to another billable",
            ));
        }
        Ok(())
    }

    /// Reserve an existing provider subscription for a previously linked customer.
    /// This leaves its status uninitialized until a signed subscription snapshot arrives.
    pub async fn link_subscription(
        &self,
        subscription_id: &str,
        customer_id: &str,
    ) -> CashierResult<()> {
        validate_id(subscription_id, "sub_")?;
        validate_id(customer_id, "ctm_")?;
        self.require_customer(&self.database, customer_id).await?;
        self.bind_subscription(&self.database, subscription_id, customer_id)
            .await
    }

    /// Read a projected subscription only for its associated billable.
    pub async fn subscription_for(
        &self,
        billable_type: &str,
        billable_id: i64,
        subscription_id: &str,
    ) -> CashierResult<Option<PaddleSubscription>> {
        let Some(row) =
            subscription::Entity::find_by_id((self.merchant.clone(), subscription_id.to_owned()))
                .one(&self.database)
                .await?
        else {
            return Ok(None);
        };
        if !self
            .belongs(&row.customer_id, billable_type, billable_id)
            .await?
        {
            return Ok(None);
        }
        paddle_subscription(row).map(Some)
    }

    /// Read a completed transaction only for its associated billable.
    pub async fn transaction_for(
        &self,
        billable_type: &str,
        billable_id: i64,
        transaction_id: &str,
    ) -> CashierResult<Option<PaddleTransaction>> {
        let Some(row) =
            transaction::Entity::find_by_id((self.merchant.clone(), transaction_id.to_owned()))
                .one(&self.database)
                .await?
        else {
            return Ok(None);
        };
        if !self
            .belongs(&row.customer_id, billable_type, billable_id)
            .await?
        {
            return Ok(None);
        }
        paddle_transaction(row).map(Some)
    }

    /// List recent subscriptions and completed transactions for an owned customer.
    pub async fn customer_history(
        &self,
        billable: &impl crate::Billable,
        customer_id: &str,
    ) -> CashierResult<(Vec<PaddleSubscription>, Vec<PaddleTransaction>)> {
        validate_id(customer_id, "ctm_")?;
        if !self
            .belongs(
                customer_id,
                billable.billable_type(),
                billable.billable_id(),
            )
            .await?
        {
            return Err(CashierError::CustomerNotFound(customer_id.to_owned()));
        }
        let subscriptions = subscription::Entity::find()
            .filter(subscription::Column::Merchant.eq(&self.merchant))
            .filter(subscription::Column::CustomerId.eq(customer_id))
            .order_by_desc(subscription::Column::OccurredAtNs)
            .order_by_asc(subscription::Column::SubscriptionId)
            .limit(50)
            .all(&self.database)
            .await?
            .into_iter()
            .map(paddle_subscription)
            .collect::<CashierResult<Vec<_>>>()?;
        let transactions = transaction::Entity::find()
            .filter(transaction::Column::Merchant.eq(&self.merchant))
            .filter(transaction::Column::CustomerId.eq(customer_id))
            .order_by_desc(transaction::Column::OccurredAtNs)
            .order_by_asc(transaction::Column::TransactionId)
            .limit(50)
            .all(&self.database)
            .await?
            .into_iter()
            .map(paddle_transaction)
            .collect::<CashierResult<Vec<_>>>()?;
        Ok((subscriptions, transactions))
    }

    pub(super) async fn apply(&self, event: Event) -> CashierResult<()> {
        let normalized = serde_json::to_vec(&event.change)
            .map_err(|_| invalid("Invalid normalized Paddle event"))?;
        let change_digest = hex::encode(Sha256::digest(normalized));
        let tx = self.database.begin().await?;
        let object_id = event.change.object_id();
        // Claim before reading other tables. The receipt is committed together
        // with the projection, and a rollback leaves the event retryable.
        let receipt = receipt::Entity::insert(receipt::ActiveModel {
            merchant: Set(self.merchant.clone()),
            event_id: Set(event.id.clone()),
            event_type: Set(event.event_type.clone()),
            object_id: Set(object_id.into()),
            occurred_at_ns: Set(event.occurred_at_ns),
            change_digest: Set(change_digest.clone()),
        })
        .on_conflict_do_nothing_on([receipt::Column::Merchant, receipt::Column::EventId])
        .exec(&tx)
        .await?;
        if !matches!(receipt, TryInsertResult::Inserted(_)) {
            let seen = receipt::Entity::find_by_id((self.merchant.clone(), event.id))
                .one(&tx)
                .await?
                .ok_or_else(|| {
                    CashierError::DatabaseError("Paddle event receipt disappeared".into())
                })?;
            if seen.object_id != object_id
                || seen.event_type != event.event_type
                || seen.occurred_at_ns != event.occurred_at_ns
                || seen.change_digest != change_digest
            {
                return Err(invalid("Conflicting Paddle event ID"));
            }
            tx.commit().await?;
            return Ok(());
        }

        self.require_customer(&tx, event.change.customer_id())
            .await?;
        match event.change {
            Change::Subscription(change) => {
                self.apply_subscription(&tx, change, event.occurred_at_ns)
                    .await?
            }
            Change::Transaction(change) => {
                self.apply_transaction(&tx, change, event.occurred_at_ns)
                    .await?
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn apply_subscription(
        &self,
        conn: &impl ConnectionTrait,
        change: SubscriptionChange,
        occurred_at_ns: i64,
    ) -> CashierResult<()> {
        self.bind_subscription(conn, &change.id, &change.customer_id)
            .await?;
        let mut newer = Condition::any()
            .add(subscription::Column::OccurredAtNs.is_null())
            .add(subscription::Column::OccurredAtNs.lt(occurred_at_ns));
        if change.status == PaddleStatus::Canceled {
            // No provider order is available for identical timestamps. Cancellation
            // wins that tie so an equally timed active snapshot cannot restore access.
            newer = newer.add(
                Condition::all()
                    .add(subscription::Column::OccurredAtNs.eq(occurred_at_ns))
                    .add(subscription::Column::Status.ne(PaddleStatus::Canceled.as_str())),
            );
        }
        let mut update = subscription::Entity::update_many()
            .set(subscription::ActiveModel {
                status: Set(Some(change.status.as_str().into())),
                current_period_ends_at: Set(change.current_period_ends_at),
                scheduled_cancellation_at: Set(change.scheduled_cancellation_at),
                occurred_at_ns: Set(Some(occurred_at_ns)),
                ..Default::default()
            })
            .filter(subscription::Column::Merchant.eq(&self.merchant))
            .filter(subscription::Column::SubscriptionId.eq(&change.id))
            .filter(subscription::Column::CustomerId.eq(&change.customer_id))
            .filter(newer);
        if change.status != PaddleStatus::Canceled {
            update = update.filter(
                Condition::any()
                    .add(subscription::Column::Status.is_null())
                    .add(subscription::Column::Status.ne(PaddleStatus::Canceled.as_str())),
            );
        }
        update.exec(conn).await?;
        Ok(())
    }

    async fn apply_transaction(
        &self,
        conn: &impl ConnectionTrait,
        change: TransactionChange,
        occurred_at_ns: i64,
    ) -> CashierResult<()> {
        if let Some(subscription_id) = &change.subscription_id {
            self.bind_subscription(conn, subscription_id, &change.customer_id)
                .await?;
        }
        let inserted = transaction::Entity::insert(transaction::ActiveModel {
            merchant: Set(self.merchant.clone()),
            transaction_id: Set(change.id.clone()),
            customer_id: Set(change.customer_id.clone()),
            subscription_id: Set(change.subscription_id.clone()),
            currency: Set(change.currency.clone()),
            grand_total_minor: Set(change.grand_total_minor),
            occurred_at_ns: Set(occurred_at_ns),
        })
        .on_conflict_do_nothing_on([
            transaction::Column::Merchant,
            transaction::Column::TransactionId,
        ])
        .exec(conn)
        .await?;
        if !matches!(inserted, TryInsertResult::Inserted(_)) {
            let recorded = transaction::Entity::find_by_id((self.merchant.clone(), change.id))
                .one(conn)
                .await?
                .ok_or_else(|| {
                    CashierError::DatabaseError("Paddle transaction disappeared".into())
                })?;
            if recorded.customer_id != change.customer_id
                || recorded.subscription_id != change.subscription_id
                || recorded.currency != change.currency
                || recorded.grand_total_minor != change.grand_total_minor
            {
                return Err(invalid("Conflicting completed Paddle transaction"));
            }
        }
        Ok(())
    }

    async fn bind_subscription(
        &self,
        conn: &impl ConnectionTrait,
        subscription_id: &str,
        customer_id: &str,
    ) -> CashierResult<()> {
        subscription::Entity::insert(subscription::ActiveModel {
            merchant: Set(self.merchant.clone()),
            subscription_id: Set(subscription_id.into()),
            customer_id: Set(customer_id.into()),
            status: Set(None),
            current_period_ends_at: Set(None),
            scheduled_cancellation_at: Set(None),
            occurred_at_ns: Set(None),
        })
        .on_conflict_do_nothing_on([
            subscription::Column::Merchant,
            subscription::Column::SubscriptionId,
        ])
        .exec(conn)
        .await?;

        let linked =
            subscription::Entity::find_by_id((self.merchant.clone(), subscription_id.to_owned()))
                .one(conn)
                .await?
                .ok_or_else(|| {
                    CashierError::DatabaseError(
                        "Paddle subscription association disappeared".into(),
                    )
                })?;
        if linked.customer_id != customer_id {
            return Err(invalid(
                "Paddle subscription belongs to a different customer",
            ));
        }
        Ok(())
    }

    pub(super) async fn belongs(
        &self,
        customer_id: &str,
        billable_type: &str,
        billable_id: i64,
    ) -> CashierResult<bool> {
        self.require_customer(&self.database, customer_id)
            .await
            .map(|row| row.billable_type == billable_type && row.billable_id == billable_id)
    }

    async fn require_customer(
        &self,
        conn: &impl ConnectionTrait,
        customer_id: &str,
    ) -> CashierResult<customer::Model> {
        customer::Entity::find_by_id((self.merchant.clone(), customer_id.to_owned()))
            .one(conn)
            .await?
            .ok_or_else(|| CashierError::CustomerNotFound(customer_id.to_owned()))
    }
}

fn paddle_subscription(row: subscription::Model) -> CashierResult<PaddleSubscription> {
    Ok(PaddleSubscription {
        id: row.subscription_id,
        customer_id: row.customer_id,
        status: row.status.as_deref().map(PaddleStatus::parse).transpose()?,
        current_period_ends_at: row.current_period_ends_at,
        scheduled_cancellation_at: row.scheduled_cancellation_at,
        occurred_at: row.occurred_at_ns.map(paddle_time).transpose()?,
    })
}

fn paddle_transaction(row: transaction::Model) -> CashierResult<PaddleTransaction> {
    Ok(PaddleTransaction {
        id: row.transaction_id,
        customer_id: row.customer_id,
        subscription_id: row.subscription_id,
        currency: row.currency,
        grand_total_minor: row.grand_total_minor,
        occurred_at: paddle_time(row.occurred_at_ns)?,
    })
}

fn paddle_time(nanos: i64) -> CashierResult<OffsetDateTime> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanos))
        .map_err(|_| CashierError::DatabaseError("Invalid stored Paddle time".into()))
}
