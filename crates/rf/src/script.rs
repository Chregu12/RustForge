//! Script equivalents of the regular prelude. Facade methods return the success
//! value directly and panic on error. Script methods block until complete.
//! Use the regular prelude for nonblocking calls and recoverable errors.
//! Explicit exports override the corresponding names in the glob import.
//! Helpers, macros, traits and application models retain their normal contracts.
pub use crate::prelude::*;

pub use crate::date::ScriptDate as Date;
pub use crate::head::ScriptHead as Head;
pub use crate::jobs::ScriptJobs as Jobs;
#[cfg(feature = "artifacts")]
pub use rf_artifact::script::{Artifact, Crypt};
pub use rf_auth::facade::ScriptAuth as Auth;
pub use rf_broadcast::facade::ScriptBroadcast as Broadcast;
pub use rf_cache::facade::ScriptCache as Cache;
#[cfg(feature = "redis-cache")]
pub use rf_cache::redis::ScriptRedisCache as RedisCache;
pub use rf_events::facade::ScriptEventFacade as Event;
pub use rf_mail::facade::ScriptMail as Mail;
pub use rf_orm::facade::db::ScriptDB as DB;
pub use rf_orm::facade::query_builder::ScriptQueryBuilder as QueryBuilder;
pub use rf_orm::migrations::ScriptMigrator as Migrator;
pub use rf_queue::ScriptWorker as Worker;
pub use rf_sanctum::facade::sanctum::ScriptSanctum as Sanctum;
pub use rf_storage::facade::ScriptStorageFacade as Storage;
pub use rf_storage::storage_manager::ScriptStorageDisk as StorageDisk;
pub use rf_validation::validator::ScriptValidator as Validator;

// The associated operations use script semantics. The queue driver value itself
// must still implement Queue for Jobs::set_queue(Arc::new(TransactionalQueue)).
pub type TransactionalQueue = crate::transactional_queue::ScriptTransactionalQueue;
#[allow(non_upper_case_globals)]
pub const TransactionalQueue: crate::TransactionalQueue = crate::TransactionalQueue;
