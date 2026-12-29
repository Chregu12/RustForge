//! Laravel Sanctum-style bearer and browser-session authentication.
//!
//! Implement [`Tokenable`] for an account that can issue tokens and
//! [`LoadFromToken`] to load its authenticated identity. Install a SeaORM
//! connection in route extensions. [`SanctumAuth`] requires a bearer token,
//! and [`SanctumGuard`] also accepts a session from the `spa-session` feature.
//! See [the SPA module](spa) for browser setup.
//!
//! Issue a token with only the abilities the client needs:
//!
//! ```no_run
//! use rf_sanctum::{DatabaseConnection, SanctumError, Tokenable};
//!
//! async fn issue(
//!     user: &impl Tokenable,
//!     db: &DatabaseConnection,
//! ) -> Result<String, SanctumError> {
//!     let token = user.create_token("mobile", vec!["read:posts"], None, db).await?;
//!     Ok(token.bearer_token())
//! }
//! ```
//!
//! Schedule [`TokenRepository::prune_expired_tokens`] for expired rows,
//! and configure retention for unused tokens. The authentication extractor
//! validates expiry even when cleanup has not run.
//!
//! Transient credentials are available for isolated tests:
//!
//! ```
//! use rf_sanctum::{TransientTokenBuilder, TransientTokenStore};
//!
//! let store = TransientTokenStore::new();
//! let (plain, token) = TransientTokenBuilder::new("User", 1, "fixture")
//!     .with_abilities(vec!["read:posts".to_owned()])
//!     .build();
//! let lookup = token.token.clone();
//! store.store(token)?;
//! assert!(store.find(&lookup)?.unwrap().can("read:posts"));
//! assert!(!plain.is_empty());
//! # Ok::<(), rf_sanctum::SanctumError>(())
//! ```

pub mod abilities;
pub mod auth;
pub mod config;
pub mod errors;
pub mod facade;
pub mod guard;
pub mod middleware;
pub mod models;
pub mod repository;
pub mod spa;
pub mod token;
pub mod tokenable;
pub mod transient;

pub use abilities::{Ability, AbilityChecker};
pub use auth::{LoadFromToken, SanctumAuth};
pub use config::{HashAlgorithm, SanctumConfig};
pub use errors::SanctumError;
pub use guard::{AuthMethod, SanctumGuard};
pub use models::Model as PersonalAccessTokenModel;
pub use repository::{TokenRepository, TokenStats};
pub use token::{NewToken, PersonalAccessToken};
pub use tokenable::Tokenable;
pub use transient::{TransientTokenBuilder, TransientTokenStore};

// Facade re-exports (Laravel-style static API)
pub use facade::{
    manager::{SanctumManager, GLOBAL_SANCTUM},
    sanctum::Sanctum,
};

// Dependency re-exports so callers do not need direct sea-orm / axum dev deps.
// Callers implementing LoadFromToken or custom extractors can use:
//   rf_sanctum::DatabaseConnection  (sea_orm::DatabaseConnection)
//   rf_sanctum::FromRequestParts    (axum::extract::FromRequestParts)
pub use axum::extract::FromRequestParts;
pub use sea_orm::DatabaseConnection;

/// Prelude module for convenient imports
pub mod prelude {
    pub use crate::{
        Ability, AbilityChecker, AuthMethod, DatabaseConnection, FromRequestParts, HashAlgorithm,
        LoadFromToken, NewToken, PersonalAccessToken, PersonalAccessTokenModel, SanctumAuth,
        SanctumConfig, SanctumError, SanctumGuard, TokenRepository, TokenStats, Tokenable,
        TransientTokenBuilder, TransientTokenStore,
    };
}

// Sanctum token behaviour is exercised via integration tests that provide a
// real database connection.
