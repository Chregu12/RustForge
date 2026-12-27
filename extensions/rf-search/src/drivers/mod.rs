//! Search driver implementations

pub mod meilisearch;
mod memory;
pub use memory::InMemoryDriver;
pub mod postgresql;

#[cfg(feature = "algolia")]
pub mod algolia;

pub use meilisearch::MeilisearchDriver;
pub use postgresql::PostgresSearchDriver;

#[cfg(feature = "algolia")]
pub use algolia::{AlgoliaConfig, AlgoliaDriver};

#[cfg(feature = "typesense")]
pub mod typesense;
#[cfg(feature = "typesense")]
pub use typesense::TypesenseDriver;

#[cfg(feature = "turbopuffer")]
pub mod turbopuffer;
#[cfg(feature = "turbopuffer")]
pub use turbopuffer::TurbopufferDriver;
