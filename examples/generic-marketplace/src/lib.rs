use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;
use async_trait::async_trait;
pub mod domains;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

/// Implement this in a domain crate; the core never matches on domain names.
pub trait ListingType: Serialize + DeserializeOwned + Send + Sync {
    const KIND: &'static str;
    const SCHEMA_VERSION: u32 = 1;
    fn validate(&self) -> Result<()>;
    fn search_mapping() -> serde_json::Value;
}
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Listing<T> {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub seller_id: Uuid,
    pub title: String,
    pub price_minor: Option<u64>,
    pub currency: String,
    pub revision: u64,
    pub attributes: T,
}
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Projection {
    pub kind: String,
    pub schema_version: u32,
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub revision: u64,
    pub document: serde_json::Value,
}
impl<T: ListingType> Listing<T> {
    pub fn project(&self) -> Result<Projection> {
        self.attributes.validate()?;
        if self.title.trim().is_empty() || self.revision == 0 ||
            self.currency.len() != 3 || !self.currency.bytes().all(|b| b.is_ascii_uppercase()) {
            return Err("invalid listing metadata".into());
        }
        Ok(Projection { kind: T::KIND.into(), schema_version: T::SCHEMA_VERSION,
            id: self.id, tenant_id: self.tenant_id, revision: self.revision,
            document: serde_json::to_value(self)? })
    }
}
/// Atomic write + outbox insert; implementations must enforce tenant and revision.
#[async_trait]
pub trait ListingStore: Send + Sync {
    async fn save_with_outbox(&self, projection: &Projection, expected_revision: u64) -> Result<()>;
}
/// Publish persisted outbox events; at-least-once delivery.
#[async_trait]
pub trait EventPublisher: Send + Sync {
    async fn publish(&self, event_id: Uuid, event: &Projection) -> Result<()>;
}
/// Upsert only if the incoming revision is newer.
#[async_trait]
pub trait SearchProjection: Send + Sync {
    async fn upsert(&self, event: &Projection) -> Result<()>;
}
/// Invalidate only the tenant/domain/listing namespace.
#[async_trait]
pub trait ListingCache: Send + Sync {
    async fn invalidate(&self, tenant: Uuid, kind: &str, id: Uuid, revision: u64) -> Result<()>;
}
pub struct Marketplace<S> { pub store: S }
impl<S: ListingStore> Marketplace<S> {
    pub async fn save<T: ListingType>(&self, listing: &Listing<T>, expected_revision: u64) -> Result<()> {
        if expected_revision.checked_add(1) != Some(listing.revision) {
            return Err("invalid revision transition".into());
        }
        self.store.save_with_outbox(&listing.project()?, expected_revision).await
    }
}
