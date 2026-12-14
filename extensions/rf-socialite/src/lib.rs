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
//! # Browser sign-in
//!
//! Keep a [`SocialiteManager`] in application state. Start sign-in with
//! [`routes::redirect_to_provider_for_session`]. On the callback route,
//! supply the current browser's server-validated session identifier to
//! [`routes::handle_callback_for_session`]. These helpers use S256 PKCE
//! and one-time state. Manager clones share pending logins within a process.
//!
//! [`Socialite::driver`] is a lower-level API. Callers managing drivers
//! directly are responsible for state, session binding and verifier retention.

pub mod account_linking;
pub mod config;
mod driver;
pub mod manager;
pub mod pkce;
pub mod providers;
pub mod routes;
pub mod state;
mod user;

pub use account_linking::{AccountLinker, LinkingStrategy, SocialAccount};
pub use config::{ProviderConfig, SocialiteConfig};
pub use driver::{Driver, DriverBuilder, Socialite, SocialiteError, TokenResponse};
pub use manager::SocialiteManager;
pub use pkce::Pkce;
pub use providers::Provider;
pub use state::StateManager;
pub use user::{User, UserData};

pub type Result<T> = std::result::Result<T, SocialiteError>;
