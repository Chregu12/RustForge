//! OAuth2 and social login for RustForge
//!
//! This crate provides OAuth2 authentication and social login integration,
//! similar to Laravel Socialite.
//!
//! # Supported Providers
//!
//! - GitHub
//! - Google
//! - Facebook
//! - Twitter/X
//! - Generic OAuth2
//!
//! Use a shared [`SocialiteManager`] and a route-local view from
//! [`SocialiteManager::for_session`] for a browser OAuth flow. The route helpers
//! bind provider, purpose, state, and PKCE verifier to that session. Keep user
//! authentication and its session cookie in the application.
//!
//! ```no_run
//! use rf_socialite::{routes, ProviderConfig, SocialiteConfig, SocialiteManager};
//!
//! # fn start(server_session_id: &str) -> rf_socialite::Result<()> {
//! let shared = SocialiteManager::new(SocialiteConfig::new().with_github(
//!     ProviderConfig::new("client-id", "client-secret", "https://example.test/auth/github/callback"),
//! ));
//! let browser = shared.for_session(server_session_id)?;
//! let _authorization_url = routes::redirect_to_provider(&browser, "github", true)?;
//! # Ok(())
//! # }
//! ```

pub mod account_linking;
pub mod config;
mod driver;
pub mod manager;
pub mod pkce;
#[cfg(feature = "postgres")]
pub mod postgres;
pub mod providers;
pub mod routes;
pub mod state;
mod user;

pub use account_linking::{AccountLinker, LinkingStrategy, SocialAccount, SocialAccountStore};
pub use config::{ProviderConfig, SocialiteConfig};
pub use driver::{Driver, DriverBuilder, Socialite, SocialiteError, TokenResponse};
pub use manager::SocialiteManager;
pub use pkce::Pkce;
pub use providers::Provider;
pub use state::StateManager;
pub use user::{User, UserData};

pub type Result<T> = std::result::Result<T, SocialiteError>;

mod oidc;
pub use oidc::OpenIdValidation;

mod slack;
pub use slack::SlackBotInstallation;
