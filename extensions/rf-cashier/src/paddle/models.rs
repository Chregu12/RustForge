pub(super) mod customer {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "cashier_paddle_customers")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub merchant: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub customer_id: String,
        pub billable_type: String,
        pub billable_id: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

pub(super) mod subscription {
    use chrono::{DateTime, Utc};
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "cashier_paddle_subscriptions")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub merchant: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub subscription_id: String,
        pub customer_id: String,
        pub status: Option<String>,
        pub current_period_ends_at: Option<DateTime<Utc>>,
        pub scheduled_cancellation_at: Option<DateTime<Utc>>,
        pub occurred_at_ns: Option<i64>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

pub(super) mod transaction {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "cashier_paddle_transactions")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub merchant: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub transaction_id: String,
        pub customer_id: String,
        pub subscription_id: Option<String>,
        pub currency: String,
        pub grand_total_minor: i64,
        pub occurred_at_ns: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

pub(super) mod receipt {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "cashier_paddle_webhooks")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub merchant: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub event_id: String,
        pub event_type: String,
        pub object_id: String,
        pub occurred_at_ns: i64,
        pub change_digest: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}
