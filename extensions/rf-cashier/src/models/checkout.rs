use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "stripe_checkouts")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    pub reference: String,
    pub request_fingerprint: String,
    #[sea_orm(column_type = "Text")]
    pub url: String,
    pub billable_id: i64,
    pub billable_type: String,
    pub customer_id: String,
    pub subscription_name: String,
    pub mode: String,
    pub state: String,
    pub subscription_id: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}
impl ActiveModelBehavior for ActiveModel {}
