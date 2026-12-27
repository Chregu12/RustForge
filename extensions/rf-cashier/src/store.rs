use std::sync::OnceLock;

use sea_orm::sea_query::{Alias, Expr, ForeignKey, Index, OnConflict, Table};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityName, EntityTrait,
    ExprTrait, QueryFilter, QueryOrder, QueryTrait, Schema, Select, TransactionTrait,
    TryInsertResult,
};
use stripe_billing::Subscription as StripeSubscription;
use time::OffsetDateTime;

use crate::checkout::{CheckoutState, RecordedCheckout};
use crate::errors::{validate_stripe_id, CashierError, CashierResult};
use crate::models::{
    checkout, subscription as sub, subscription_item as item, webhook_receipt as receipt,
};
use crate::{CashierConfig, Subscription, SubscriptionStatus};

static DATABASE: OnceLock<DatabaseConnection> = OnceLock::new();

pub(crate) fn configure_database(database: DatabaseConnection) -> CashierResult<()> {
    DATABASE
        .set(database)
        .map_err(|_| CashierError::ConfigError("Cashier database is already configured".into()))
}

pub(crate) fn subscription_store() -> CashierResult<SubscriptionStore<'static>> {
    let database = DATABASE.get().ok_or_else(|| {
        CashierError::ConfigError(
            "Configure Cashier with a database before managing subscriptions".into(),
        )
    })?;
    Ok(SubscriptionStore::new(
        database,
        crate::config::get_config(),
    ))
}

pub(crate) struct SubscriptionStore<'a> {
    database: &'a DatabaseConnection,
    config: &'a CashierConfig,
}

impl<'a> SubscriptionStore<'a> {
    pub(crate) fn new(database: &'a DatabaseConnection, config: &'a CashierConfig) -> Self {
        Self { database, config }
    }

    pub(crate) async fn create_tables(&self) -> CashierResult<()> {
        let backend = self.database.get_database_backend();
        let schema = Schema::new(backend);
        let mut subscriptions = schema.create_table_from_entity(sub::Entity);
        subscriptions
            .table(self.sub_table())
            .if_not_exists()
            .index(Index::create().unique().col(sub::Column::StripeId));
        self.database.execute(&subscriptions).await?;

        let mut items = Table::create();
        items.table(self.item_table()).if_not_exists();
        for column in schema.create_table_from_entity(item::Entity).get_columns() {
            items.col(column.clone());
        }
        items
            .index(Index::create().unique().col(item::Column::StripeId))
            .foreign_key(
                ForeignKey::create()
                    .from(self.item_table(), item::Column::SubscriptionId)
                    .to(self.sub_table(), sub::Column::Id)
                    .on_delete(sea_orm::sea_query::ForeignKeyAction::Cascade),
            );
        self.database.execute(&items).await?;
        let mut receipts = schema.create_table_from_entity(receipt::Entity);
        receipts.table(self.receipt_table()).if_not_exists();
        self.database.execute(&receipts).await?;
        let mut checkouts = schema.create_table_from_entity(checkout::Entity);
        checkouts
            .table(self.checkout_table())
            .if_not_exists()
            .index(Index::create().unique().col(checkout::Column::Reference));
        self.database.execute(&checkouts).await?;
        Ok(())
    }

    pub(crate) async fn list_for(
        &self,
        billable_id: i64,
        billable_type: Option<&str>,
        name: Option<&str>,
    ) -> CashierResult<Vec<Subscription>> {
        let mut query = self
            .subscriptions()
            .filter(sub::Column::BillableId.eq(billable_id));
        if let Some(billable_type) = billable_type {
            query = query.filter(sub::Column::BillableType.eq(billable_type));
        }
        if let Some(name) = name {
            query = query.filter(sub::Column::Name.eq(name));
        }
        let rows = query
            .order_by_desc(sub::Column::CreatedAt)
            .order_by_desc(sub::Column::Id)
            .all(self.database)
            .await?;
        if let Some(first) = rows.first() {
            if rows
                .iter()
                .any(|row| row.billable_type != first.billable_type)
            {
                return Err(CashierError::DatabaseError(
                    "Billable ID is ambiguous without its model type".into(),
                ));
            }
        }
        Ok(rows.into_iter().map(Into::into).collect())
    }

    pub(crate) async fn subscription_for_id(
        &self,
        billable_type: &str,
        billable_id: i64,
        stripe_id: &str,
    ) -> CashierResult<Subscription> {
        self.subscriptions()
            .filter(sub::Column::StripeId.eq(stripe_id))
            .filter(sub::Column::BillableType.eq(billable_type))
            .filter(sub::Column::BillableId.eq(billable_id))
            .one(self.database)
            .await?
            .map(Into::into)
            .ok_or_else(|| CashierError::SubscriptionNotFound(stripe_id.to_owned()))
    }

    pub(crate) async fn ensure_exists(&self, subscription: &Subscription) -> CashierResult<()> {
        self.subscriptions()
            .filter(sub::Column::Id.eq(subscription.id))
            .filter(sub::Column::StripeId.eq(&subscription.stripe_id))
            .one(self.database)
            .await?
            .ok_or_else(|| CashierError::SubscriptionNotFound(subscription.stripe_id.clone()))?;
        Ok(())
    }

    pub(crate) async fn insert(
        &self,
        billable_id: i64,
        billable_type: &str,
        name: &str,
        stripe: StripeSubscription,
    ) -> CashierResult<Subscription> {
        let transaction = self.database.begin().await?;
        let result = self
            .insert_subscription(&transaction, billable_id, billable_type, name, stripe)
            .await?;
        transaction.commit().await?;
        Ok(result)
    }

    async fn insert_subscription(
        &self,
        transaction: &impl ConnectionTrait,
        billable_id: i64,
        billable_type: &str,
        name: &str,
        stripe: StripeSubscription,
    ) -> CashierResult<Subscription> {
        let now = OffsetDateTime::now_utc();
        let created = OffsetDateTime::from_unix_timestamp(stripe.created).map_err(|_| {
            CashierError::StripeError("Stripe subscription creation timestamp is invalid".into())
        })?;
        let snapshot = Snapshot::new(&stripe)?;
        let mut insert = sub::Entity::insert(sub::ActiveModel {
            billable_id: Set(billable_id),
            billable_type: Set(billable_type.into()),
            name: Set(name.into()),
            stripe_id: Set(stripe.id.to_string()),
            stripe_status: Set(stripe.status.as_str().into()),
            stripe_price: Set(snapshot.price),
            quantity: Set(snapshot.quantity),
            trial_ends_at: Set(snapshot.trial_ends_at),
            ends_at: Set(snapshot.ends_at),
            created_at: Set(created),
            updated_at: Set(now),
            ..Default::default()
        })
        .on_conflict_do_nothing_on([sub::Column::StripeId]);
        insert.query().into_table(self.sub_table());
        let result = insert.exec(transaction).await?;

        let row = self
            .subscriptions()
            .filter(sub::Column::StripeId.eq(stripe.id.as_str()))
            .one(transaction)
            .await?
            .ok_or_else(|| CashierError::SubscriptionNotFound(stripe.id.to_string()))?;
        if row.billable_id != billable_id || row.billable_type != billable_type || row.name != name
        {
            return Err(CashierError::DatabaseError(
                "Stripe subscription is already associated with a different billable".into(),
            ));
        }
        if matches!(result, TryInsertResult::Inserted(_)) {
            self.save_items(transaction, row.id, &stripe, now).await?;
        }
        Ok(row.into())
    }

    pub(crate) async fn record_checkout(&self, record: checkout::Model) -> CashierResult<()> {
        validate_stripe_id(&record.id, &["cs_"])?;
        let checkout_id = record.id.clone();
        let mut insert = checkout::Entity::insert(checkout::ActiveModel::from(record.clone()))
            .on_conflict_do_nothing_on([checkout::Column::Id]);
        insert.query().into_table(self.checkout_table());
        insert.exec(self.database).await?;
        let stored = self.get_checkout(&checkout_id, self.database).await?;
        if stored.reference != record.reference
            || stored.request_fingerprint != record.request_fingerprint
            || stored.url != record.url
            || stored.billable_id != record.billable_id
            || stored.billable_type != record.billable_type
            || stored.customer_id != record.customer_id
            || stored.subscription_name != record.subscription_name
            || stored.mode != record.mode
        {
            return Err(CashierError::DatabaseError(
                "Conflicting Checkout identity".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn checkout_by_reference(
        &self,
        reference: &str,
    ) -> CashierResult<Option<checkout::Model>> {
        Ok(self
            .checkouts()
            .filter(checkout::Column::Reference.eq(reference))
            .one(self.database)
            .await?)
    }

    pub(crate) async fn checkout_for(
        &self,
        billable_type: &str,
        billable_id: i64,
        checkout_id: &str,
    ) -> CashierResult<Option<RecordedCheckout>> {
        let Some(record) = self
            .checkouts()
            .filter(checkout::Column::Id.eq(checkout_id))
            .filter(checkout::Column::BillableType.eq(billable_type))
            .filter(checkout::Column::BillableId.eq(billable_id))
            .one(self.database)
            .await?
        else {
            return Ok(None);
        };
        let state = match record.state.as_str() {
            "pending" => CheckoutState::Pending,
            "failed" => CheckoutState::Failed,
            "complete" => CheckoutState::Complete,
            _ => {
                return Err(CashierError::DatabaseError(
                    "Invalid stored Checkout state".into(),
                ))
            }
        };
        Ok(Some(RecordedCheckout {
            id: record.id,
            state,
            subscription_id: record.subscription_id,
        }))
    }

    pub(crate) async fn apply_checkout(
        &self,
        event: crate::webhook::CheckoutEvent<'_>,
        client: &stripe::Client,
    ) -> CashierResult<()> {
        let record = self.get_checkout(event.id, self.database).await?;
        if event.reference != record.reference
            || event.mode != record.mode
            || event.customer != record.customer_id
        {
            return Err(CashierError::InvalidWebhookPayload(
                "Checkout ownership mismatch".into(),
            ));
        }
        if self
            .receipt_seen(event.event_id, event.id, self.database)
            .await?
        {
            return Ok(());
        }
        let stripe = if let Some(subscription_id) = event.subscription {
            let stripe = stripe_billing::subscription::RetrieveSubscription::new(subscription_id)
                .send(client)
                .await?;
            if stripe.id.as_str() != subscription_id
                || stripe.customer.id().as_str() != record.customer_id
            {
                return Err(CashierError::InvalidWebhookPayload(
                    "Checkout subscription mismatch".into(),
                ));
            }
            Some(stripe)
        } else {
            None
        };

        let transaction = self.database.begin().await?;
        let mut insert = receipt::Entity::insert(receipt::ActiveModel {
            event_id: Set(event.event_id.into()),
            stripe_id: Set(event.id.into()),
            processed_at: Set(OffsetDateTime::now_utc()),
        })
        .on_conflict_do_nothing_on([receipt::Column::EventId]);
        insert.query().into_table(self.receipt_table());
        if !matches!(
            insert.exec(&transaction).await?,
            TryInsertResult::Inserted(_)
        ) {
            self.receipt_seen(event.event_id, event.id, &transaction)
                .await?;
            transaction.commit().await?;
            return Ok(());
        }

        if event.state != CheckoutState::Pending {
            let mut update = checkout::Entity::update_many()
                .col_expr(checkout::Column::State, Expr::value(event.state.as_str()))
                .col_expr(
                    checkout::Column::SubscriptionId,
                    Expr::value(event.subscription),
                );
            QueryTrait::query(&mut update)
                .table(self.checkout_table())
                .and_where(Expr::col(checkout::Column::Id).eq(event.id))
                .and_where(Expr::col(checkout::Column::State).ne(CheckoutState::Complete.as_str()));
            if update.exec(&transaction).await?.rows_affected == 1 {
                if let Some(stripe) = stripe {
                    self.insert_subscription(
                        &transaction,
                        record.billable_id,
                        &record.billable_type,
                        &record.subscription_name,
                        stripe,
                    )
                    .await?;
                }
            } else {
                let stored = self.get_checkout(event.id, &transaction).await?;
                if event.state == CheckoutState::Complete
                    && stored.subscription_id.as_deref() != event.subscription
                {
                    return Err(CashierError::InvalidWebhookPayload(
                        "Conflicting Checkout subscription".into(),
                    ));
                }
            }
        }
        transaction.commit().await?;
        Ok(())
    }

    async fn get_checkout(
        &self,
        id: &str,
        connection: &impl ConnectionTrait,
    ) -> CashierResult<checkout::Model> {
        self.checkouts()
            .filter(checkout::Column::Id.eq(id))
            .one(connection)
            .await?
            .ok_or_else(|| CashierError::Other("Checkout record has not been stored".into()))
    }

    fn checkouts(&self) -> Select<checkout::Entity> {
        let mut query = checkout::Entity::find();
        QueryTrait::query(&mut query).from_clear().from_as(
            self.checkout_table(),
            Alias::new(checkout::Entity.table_name()),
        );
        query
    }

    fn checkout_table(&self) -> Alias {
        Alias::new(format!("{}_checkouts", self.config.subscription_table))
    }

    pub(crate) async fn update(
        &self,
        subscription: &Subscription,
        stripe: StripeSubscription,
    ) -> CashierResult<Subscription> {
        self.apply_snapshot(subscription, stripe, None).await
    }

    pub(crate) async fn refresh_event(
        &self,
        event_id: &str,
        stripe_id: &str,
        client: &stripe::Client,
    ) -> CashierResult<()> {
        if self
            .receipt_seen(event_id, stripe_id, self.database)
            .await?
        {
            return Ok(());
        }

        // The local association is authoritative. Never take a billable ID or
        // a model type from metadata or grant access from a stale event body.
        let row = self
            .subscriptions()
            .filter(sub::Column::StripeId.eq(stripe_id))
            .one(self.database)
            .await?
            .ok_or_else(|| CashierError::SubscriptionNotFound(stripe_id.to_owned()))?;
        let version = row.updated_at;
        let stripe = stripe_billing::subscription::RetrieveSubscription::new(stripe_id)
            .send(client)
            .await?;
        self.apply_snapshot(&row.into(), stripe, Some((event_id, version)))
            .await?;
        Ok(())
    }

    async fn receipt_seen(
        &self,
        event_id: &str,
        stripe_id: &str,
        connection: &impl ConnectionTrait,
    ) -> CashierResult<bool> {
        let mut seen = receipt::Entity::find();
        QueryTrait::query(&mut seen).from_clear().from_as(
            self.receipt_table(),
            Alias::new(receipt::Entity.table_name()),
        );
        if let Some(row) = seen
            .filter(receipt::Column::EventId.eq(event_id))
            .one(connection)
            .await?
        {
            if row.stripe_id != stripe_id {
                return Err(CashierError::InvalidWebhookPayload(
                    "Conflicting event ID".into(),
                ));
            }
            return Ok(true);
        }
        Ok(false)
    }

    async fn apply_snapshot(
        &self,
        subscription: &Subscription,
        stripe: StripeSubscription,
        delivery: Option<(&str, OffsetDateTime)>,
    ) -> CashierResult<Subscription> {
        if stripe.id.as_str() != subscription.stripe_id {
            return Err(CashierError::StripeError(
                "Subscription identity mismatch".into(),
            ));
        }
        let now = OffsetDateTime::now_utc();
        let snapshot = Snapshot::new(&stripe)?;
        let transaction = self.database.begin().await?;
        if let Some((event_id, _)) = delivery {
            let mut insert = receipt::Entity::insert(receipt::ActiveModel {
                event_id: Set(event_id.into()),
                stripe_id: Set(subscription.stripe_id.clone()),
                processed_at: Set(now),
            })
            .on_conflict_do_nothing_on([receipt::Column::EventId]);
            insert.query().into_table(self.receipt_table());
            if !matches!(
                insert.exec(&transaction).await?,
                TryInsertResult::Inserted(_)
            ) {
                // Another request committed this receipt and the subscription
                // changes in a single transaction while the HTTP GET ran.
                self.receipt_seen(event_id, &subscription.stripe_id, &transaction)
                    .await?;
                transaction.rollback().await?;
                return Ok(subscription.clone());
            }
        }
        let mut update = sub::Entity::update_many()
            .col_expr(
                sub::Column::StripeStatus,
                Expr::value(stripe.status.as_str()),
            )
            .col_expr(sub::Column::StripePrice, Expr::value(snapshot.price))
            .col_expr(sub::Column::Quantity, Expr::value(snapshot.quantity))
            .col_expr(
                sub::Column::TrialEndsAt,
                Expr::value(snapshot.trial_ends_at),
            )
            .col_expr(sub::Column::EndsAt, Expr::value(snapshot.ends_at))
            .col_expr(sub::Column::UpdatedAt, Expr::value(now));
        QueryTrait::query(&mut update)
            .table(self.sub_table())
            .and_where(Expr::col(sub::Column::Id).eq(subscription.id))
            .and_where(Expr::col(sub::Column::StripeId).eq(stripe.id.as_str()));
        if let Some((_, version)) = delivery {
            QueryTrait::query(&mut update).and_where(Expr::col(sub::Column::UpdatedAt).eq(version));
        }
        if update.exec(&transaction).await?.rows_affected != 1 {
            transaction.rollback().await?;
            return Err(CashierError::DatabaseError(
                "Subscription changed during refresh".into(),
            ));
        }
        let row = self
            .subscriptions()
            .filter(sub::Column::Id.eq(subscription.id))
            .filter(sub::Column::StripeId.eq(stripe.id.as_str()))
            .one(&transaction)
            .await?
            .ok_or_else(|| CashierError::SubscriptionNotFound(subscription.stripe_id.clone()))?;
        self.save_items(&transaction, subscription.id, &stripe, now)
            .await?;
        transaction.commit().await?;
        Ok(row.into())
    }

    async fn save_items(
        &self,
        transaction: &impl ConnectionTrait,
        subscription_id: i64,
        stripe: &StripeSubscription,
        now: OffsetDateTime,
    ) -> CashierResult<()> {
        let mut ids = Vec::with_capacity(stripe.items.data.len());
        let mut models = Vec::with_capacity(stripe.items.data.len());
        for stripe_item in &stripe.items.data {
            ids.push(stripe_item.id.to_string());
            models.push(item::ActiveModel {
                subscription_id: Set(subscription_id),
                stripe_id: Set(stripe_item.id.to_string()),
                stripe_product: Set(Some(stripe_item.price.product.id().to_string())),
                stripe_price: Set(stripe_item.price.id.to_string()),
                quantity: Set(quantity(stripe_item.quantity)?),
                created_at: Set(
                    OffsetDateTime::from_unix_timestamp(stripe_item.created).unwrap_or(now)
                ),
                updated_at: Set(now),
                ..Default::default()
            });
        }
        if !models.is_empty() {
            let mut insert = item::Entity::insert_many(models).on_conflict(
                OnConflict::column(item::Column::StripeId)
                    .update_columns([
                        item::Column::StripeProduct,
                        item::Column::StripePrice,
                        item::Column::Quantity,
                        item::Column::UpdatedAt,
                    ])
                    .to_owned(),
            );
            insert.query().into_table(self.item_table());
            insert.exec(transaction).await?;
        }
        if !stripe.items.has_more {
            let mut delete = item::Entity::delete_many();
            QueryTrait::query(&mut delete)
                .from_table(self.item_table())
                .and_where(Expr::col(item::Column::SubscriptionId).eq(subscription_id));
            if !ids.is_empty() {
                QueryTrait::query(&mut delete)
                    .and_where(Expr::col(item::Column::StripeId).is_not_in(ids));
            }
            delete.exec(transaction).await?;
        }
        Ok(())
    }

    fn subscriptions(&self) -> Select<sub::Entity> {
        let mut query = sub::Entity::find();
        QueryTrait::query(&mut query)
            .from_clear()
            .from_as(self.sub_table(), Alias::new(sub::Entity.table_name()));
        query
    }

    fn sub_table(&self) -> Alias {
        Alias::new(&self.config.subscription_table)
    }

    fn receipt_table(&self) -> Alias {
        Alias::new(format!("{}_webhooks", self.config.subscription_table))
    }

    fn item_table(&self) -> Alias {
        Alias::new(&self.config.subscription_item_table)
    }
}

struct Snapshot {
    price: Option<String>,
    quantity: i32,
    trial_ends_at: Option<OffsetDateTime>,
    ends_at: Option<OffsetDateTime>,
}

impl Snapshot {
    fn new(stripe: &StripeSubscription) -> CashierResult<Self> {
        let first = stripe.items.data.first();
        let ends_at = stripe.ended_at.or(stripe.cancel_at).or_else(|| {
            stripe
                .cancel_at_period_end
                .then(|| {
                    stripe
                        .items
                        .data
                        .iter()
                        .map(|item| item.current_period_end)
                        .min()
                })
                .flatten()
        });
        Ok(Self {
            price: first.map(|item| item.price.id.to_string()),
            quantity: quantity(first.and_then(|item| item.quantity))?,
            trial_ends_at: stripe
                .trial_end
                .and_then(|ts| OffsetDateTime::from_unix_timestamp(ts).ok()),
            ends_at: ends_at.and_then(|ts| OffsetDateTime::from_unix_timestamp(ts).ok()),
        })
    }
}

fn quantity(quantity: Option<u64>) -> CashierResult<i32> {
    i32::try_from(quantity.unwrap_or(1)).map_err(|_| {
        CashierError::StripeError(
            "Stripe subscription item quantity exceeds Cashier's storage range".into(),
        )
    })
}

impl From<sub::Model> for Subscription {
    fn from(row: sub::Model) -> Self {
        let status = row
            .stripe_status
            .parse::<stripe_billing::SubscriptionStatus>()
            .unwrap_or_else(|never| match never {});
        Self {
            id: row.id,
            billable_id: row.billable_id,
            name: row.name,
            stripe_id: row.stripe_id,
            stripe_status: SubscriptionStatus::from(status),
            stripe_price: row.stripe_price,
            quantity: row.quantity,
            trial_ends_at: row.trial_ends_at,
            ends_at: row.ends_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}
