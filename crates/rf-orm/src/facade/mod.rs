//! DB facade module providing Laravel-style static database API

pub mod db;
pub mod db_manager;
pub mod model;
#[cfg(feature = "mysql")]
mod mysql;
mod named;
mod postgres_sql;
pub mod query_builder;
#[cfg(feature = "sqlserver")]
mod sqlserver;
#[cfg(feature = "sqlserver")]
mod sqlserver_sql;
mod temporal;

pub use db::{TransactionFailure, TransactionPhase, DB};
pub use db_manager::{DBManager, GLOBAL_DB};
pub use model::Model;
pub use named::ReplicaFallback;
pub use query_builder::{escape_like, Creation, LazyCollection, PaginatedResult, QueryBuilder};

use serde::Serialize;
use serde_json::Value;

/// Error from an Eloquent-style lookup that requires a row.
#[derive(Debug, thiserror::Error)]
pub enum LookupError {
    /// The query succeeded and returned no rows.
    #[error("No record found in {table}")]
    NotFound { table: String },
    /// The query or row decoding failed.
    #[error("{0}")]
    Query(String),
}

impl From<LookupError> for rf_core::AppError {
    fn from(error: LookupError) -> Self {
        match error {
            LookupError::NotFound { table } => Self::NotFound { resource: table },
            LookupError::Query(error) => Self::from(error),
        }
    }
}

impl From<LookupError> for String {
    fn from(error: LookupError) -> Self {
        error.to_string()
    }
}

/// Trait for converting data to JSON Value.
///
/// This enables struct-based updates without requiring `json!()` macro:
///
/// ```rust,ignore
/// // Before (with json! macro):
/// User::update_by_id(1, json!({"name": "John"})).await?;
///
/// // After (with struct):
/// #[derive(Serialize)]
/// struct UserUpdate { name: String }
/// User::update_by_id(1, UserUpdate { name: "John".into() }).await?;
///
/// // Both still work!
/// ```
pub trait ToValue {
    /// Convert self to a serde_json::Value
    fn to_value(self) -> Value;
}

// Blanket implementation for anything that implements Serialize
impl<T: Serialize> ToValue for T {
    fn to_value(self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}
