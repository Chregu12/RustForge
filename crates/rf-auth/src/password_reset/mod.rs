//! Password reset system
//!
//! Provides [persistent, single-use password reset routes](persistent_password_reset_routes)
//! and low-level JWT helpers for application-managed recovery.
//!
//! Enable `password-reset-sqlite` or `password-reset-postgres` for the bundled
//! database stores. Implement the corresponding account callbacks for your
//! user table and open the store with the same pool as your accounts.
//! Advance the credential revision on every email or password change so existing
//! links cannot restore stale credentials. When choosing durable recovery for an
//! existing app, reissue older pending JWT links through the new router.
//!
//! # Low-level JWT helpers
//!
//! - JWT-based tokens with signature verification
//! - Configurable expiration (default: 1 hour)
//! - Token includes user_id and email for verification
//! - Supports rate limiting integration
//!
//! # Example
//!
//! ```no_run
//! use rf_auth::password_reset::{PasswordReset, Resettable};
//! use std::time::Duration;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! // Create password reset manager
//! let reset = PasswordReset::new(
//!     "your-secret-key-min-32-characters".to_string(),
//!     Duration::from_secs(60 * 60), // 1 hour
//! );
//!
//! // Generate reset URL
//! let url = reset.generate_url(
//!     "https://example.com",
//!     123,
//!     "user@example.com"
//! )?;
//!
//! // Generate a token (normally emailed to the user), then verify it later
//! let token = reset.generate_token(123, "user@example.com")?;
//! let claims = reset.verify_token(&token)?;
//! # Ok(())
//! # }
//! ```

pub mod handlers;
mod persistent;
#[cfg(feature = "password-reset-postgres")]
mod postgres;
pub mod routes;
#[cfg(feature = "password-reset-sqlite")]
mod sqlite;
mod token;

pub use persistent::{
    persistent_password_reset_routes, persistent_password_reset_routes_with_policy,
    InvalidResetPolicy, InvalidResetUrl, PasswordResetStore, ResetAccount, ResetPolicy,
    ResetTokenDigest,
};
#[cfg(feature = "password-reset-postgres")]
pub use postgres::{PostgresPasswordResetAccounts, PostgresPasswordResetStore};
pub use routes::password_reset_routes;
#[cfg(feature = "password-reset-sqlite")]
pub use sqlite::{SqlitePasswordResetAccounts, SqlitePasswordResetStore};
pub use token::{PasswordReset, ResetClaims, Resettable};
