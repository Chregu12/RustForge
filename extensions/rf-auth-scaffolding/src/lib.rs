#![doc = include_str!("../README.md")]

pub mod auth;
mod browser;
pub use browser::{AuthenticatedUser, Notice, NotificationSink};
pub mod email_verification;
pub mod handlers;
pub mod middleware;
pub mod models;
pub mod password;
pub mod repositories;
pub mod session;
pub mod templates;

#[cfg(feature = "two-factor")]
pub mod two_factor;
#[cfg(feature = "two-factor")]
pub use rf_encryption::KeyRing;

#[cfg(feature = "email")]
pub mod email;

pub use auth::{AuthService, Credentials, RegisterData};
pub use handlers::{auth_api_routes, auth_routes, auth_routes_with_options, AuthRouteOptions};
pub use middleware::{OptionalAuth, RequireAuth, RequireConfirmedPassword};
pub use models::{Session, User};
pub use session::SessionManager;

/// Auth Scaffolding Configuration
#[derive(Debug, Clone)]
pub struct AuthConfig {
    /// Session lifetime in seconds (default: 7200 = 2 hours)
    pub session_lifetime: i64,

    /// Remember me lifetime in seconds (default: 2592000 = 30 days)
    pub remember_lifetime: i64,

    /// Password reset token lifetime in seconds (default: 3600 = 1 hour)
    pub password_reset_lifetime: i64,

    /// Email verification token lifetime in seconds (default: 86400 = 24 hours)
    pub email_verification_lifetime: i64,

    /// Require email verification
    pub require_email_verification: bool,

    /// Allow authenticator enrollment with AuthService::connect_with_two_factor.
    /// Previously enrolled accounts always require their second factor.
    pub enable_two_factor: bool,

    /// Application name (for emails and 2FA)
    pub app_name: String,

    /// Application URL (for emails)
    pub app_url: String,

    /// From email address
    pub from_email: String,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            session_lifetime: 7200,
            remember_lifetime: 2592000,
            password_reset_lifetime: 3600,
            email_verification_lifetime: 86400,
            require_email_verification: false,
            enable_two_factor: false,
            app_name: "Foundry Application".to_string(),
            app_url: "http://localhost:3000".to_string(),
            from_email: "noreply@example.com".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = AuthConfig::default();
        assert_eq!(config.session_lifetime, 7200);
        assert_eq!(config.remember_lifetime, 2592000);
        assert!(!config.require_email_verification);
    }
}

#[cfg(test)]
mod browser_tests;
