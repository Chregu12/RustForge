//! Session Management
//!
//! Provides session management with multiple backend drivers:
//! - Cookie identifiers with server-side storage
//! - Process-local or persistent database-backed HTTP sessions
//! - Session expiration and invalidation
//! - Flash data support
//! - Session regeneration for security

pub mod driver;
pub(crate) mod http_store;
pub mod middleware;
#[cfg(feature = "session-postgres")]
mod postgres;
#[cfg(feature = "session-redis")]
mod redis;
#[cfg(feature = "session-sqlite")]
mod sqlite;
pub mod store;

pub use driver::{DatabaseSessionDriver, MemorySessionDriver, RedisSessionDriver, SessionDriver};
pub use middleware::{SameSite, SessionConfig, SessionMiddleware};
pub use store::{Session, SessionStore};
