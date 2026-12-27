//! Email verification system
//!
//! Provides email verification with JWT tokens and configurable expiration.
//!
//! Use [`persistent_email_verification_routes`] to verify the address of an
//! authenticated account and persist the verified status in the account table.
//! Enable `email-verification-sqlite` or `email-verification-postgres` to wire
//! a SQLx account pool to those routes. Adapters implementing the optional
//! `SqlEmailVerificationRevocation` trait can also clear a stored verification
//! and invalidate earlier links through the same store.
//!
//! # Example
//!
//! ```no_run
//! use rf_auth::verification::{EmailVerification, Verifiable};
//! use std::time::Duration;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! // Create verification manager
//! let verification = EmailVerification::new(
//!     "your-secret-key-min-32-characters".to_string(),
//!     Duration::from_secs(24 * 60 * 60), // 24 hours
//! );
//!
//! // Generate verification URL
//! let url = verification.generate_url(
//!     "https://example.com",
//!     123,
//!     "user@example.com"
//! )?;
//!
//! // Generate a token (normally emailed to the user), then verify it later
//! let token = verification.generate_token(123, "user@example.com")?;
//! let claims = verification.verify_token(&token)?;
//! # Ok(())
//! # }
//! ```

pub mod handlers;
mod middleware;
mod persistent;
pub mod routes;
#[cfg(any(
    feature = "email-verification-sqlite",
    feature = "email-verification-postgres"
))]
mod sql;
mod token;

pub use middleware::RequireVerified;
pub use persistent::{
    persistent_email_confirmation_routes, persistent_email_verification_routes,
    EmailVerificationAccount, EmailVerificationAttempt, EmailVerificationIdentity,
    EmailVerificationStore, InvalidVerificationUrl,
};
pub use routes::verification_routes;
#[cfg(any(
    feature = "email-verification-sqlite",
    feature = "email-verification-postgres"
))]
pub use sql::{
    SqlEmailVerificationAccounts, SqlEmailVerificationRevocation, SqlEmailVerificationStore,
};
pub use token::{EmailVerification, Verifiable, VerificationClaims};

const VERIFY_PATH: &str = "/email/verify";
