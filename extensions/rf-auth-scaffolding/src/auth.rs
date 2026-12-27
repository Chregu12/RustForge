//! Authentication Service
//!
//! Core authentication logic for user registration, login, and verification

use crate::browser::{BrowserStore, NotificationSink};
use crate::models::{Session, User};
use crate::AuthConfig;
use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Algorithm, Argon2, Params, Version,
};
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::Semaphore;
use validator::ValidateEmail;

/// Authentication Error
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("Authentication backend unavailable")]
    StoreUnavailable,
    #[error("Invalid browser authentication configuration")]
    InvalidConfiguration,
    #[error("Invalid account data")]
    InvalidForm,
    #[error("Invalid or expired token")]
    InvalidToken,
    #[error("Request origin not allowed")]
    InvalidOrigin,
    #[error("Too many attempts")]
    RateLimited,
    #[error("Password service at capacity")]
    Busy,

    #[error("Invalid credentials")]
    InvalidCredentials,

    #[error("Email already exists")]
    EmailAlreadyExists,

    #[error("Email not verified")]
    EmailNotVerified,

    #[error("Two-factor authentication required")]
    TwoFactorRequired,

    #[error("Invalid two-factor code")]
    InvalidTwoFactorCode,

    #[error("Password hash error: {0}")]
    PasswordHashError(String),

    #[error("Session not found")]
    SessionNotFound,

    #[error("Session expired")]
    SessionExpired,

    #[error("Internal error: {0}")]
    InternalError(String),
}

pub type AuthResult<T> = Result<T, AuthError>;

/// Login Credentials
#[derive(Clone)]
pub struct Credentials {
    pub email: String,
    pub password: String,
    pub remember: bool,
}

/// Registration Data
#[derive(Clone)]
pub struct RegisterData {
    pub name: String,
    pub email: String,
    pub password: String,
    pub password_confirmation: String,
}

pub(crate) fn valid_name(input: &str) -> bool {
    let name = input.trim();
    !name.is_empty() && name.chars().count() <= 255 && !name.chars().any(char::is_control)
}

impl RegisterData {
    /// Validate the account name, email, password and confirmation.
    pub fn validate(&self) -> AuthResult<()> {
        normalize_email(&self.email)?;
        if !valid_name(&self.name)
            || self.password != self.password_confirmation
            || self.password.chars().count() < 8
        {
            return Err(AuthError::InvalidForm);
        }
        Ok(())
    }
}

impl std::fmt::Debug for RegisterData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisterData").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("remember", &self.remember)
            .finish_non_exhaustive()
    }
}

pub(crate) fn normalize_email(input: &str) -> AuthResult<String> {
    let email = input.trim().to_ascii_lowercase();
    if !email.validate_email() || email.chars().any(char::is_control) {
        return Err(AuthError::InvalidForm);
    }
    Ok(email)
}

/// Authentication service. Use AuthService::connect before mounting browser routes.
#[derive(Clone)]
pub struct AuthService {
    pub(crate) config: AuthConfig,
    pub(crate) store: Option<BrowserStore>,
    pub(crate) notifications: Option<Arc<dyn NotificationSink>>,
    pub(crate) hash_slots: Arc<Semaphore>,
    password_params: Params,
    pub(crate) confirmation_lifetime: i64,
    pub(crate) notice_slots: Option<Arc<Semaphore>>,
    #[cfg(feature = "two-factor")]
    pub(crate) factor_keys: Option<Arc<rf_encryption::KeyRing>>,
}

impl AuthService {
    pub fn new(config: AuthConfig) -> Self {
        Self {
            config,
            store: None,
            notifications: None,
            hash_slots: Arc::new(Semaphore::new(4)),
            password_params: Params::default(),
            confirmation_lifetime: 3 * 60 * 60,
            notice_slots: Some(Arc::new(Semaphore::new(4))),
            #[cfg(feature = "two-factor")]
            factor_keys: None,
        }
    }

    /// Set the Argon2id policy for new passwords and verified login upgrades.
    pub fn with_argon2id(
        mut self,
        memory_kib: u32,
        iterations: u32,
        lanes: u32,
    ) -> AuthResult<Self> {
        self.password_params = Params::new(memory_kib, iterations, lanes, None)
            .map_err(|_| AuthError::InvalidConfiguration)?;
        Ok(self)
    }

    /// Set how many seconds a password confirmation remains current.
    pub fn with_password_confirmation_lifetime(mut self, seconds: i64) -> AuthResult<Self> {
        crate::browser::deadline(seconds)?;
        self.confirmation_lifetime = seconds;
        Ok(self)
    }

    /// Hash a password using Argon2
    pub fn hash_password(&self, password: &str) -> AuthResult<String> {
        let salt = SaltString::generate(&mut OsRng);
        let argon2 = Argon2::new(
            Algorithm::Argon2id,
            Version::V0x13,
            self.password_params.clone(),
        );

        argon2
            .hash_password(password.as_bytes(), &salt)
            .map(|hash| hash.to_string())
            .map_err(|e| AuthError::PasswordHashError(e.to_string()))
    }

    /// Verify a password against a hash
    pub fn verify_password(&self, password: &str, hash: &str) -> AuthResult<bool> {
        let parsed_hash =
            PasswordHash::new(hash).map_err(|e| AuthError::PasswordHashError(e.to_string()))?;

        Ok(Argon2::default()
            .verify_password(password.as_bytes(), &parsed_hash)
            .is_ok())
    }

    pub(crate) fn needs_password_rehash(&self, hash: &str) -> AuthResult<bool> {
        let hash =
            PasswordHash::new(hash).map_err(|e| AuthError::PasswordHashError(e.to_string()))?;
        let params =
            Params::try_from(&hash).map_err(|e| AuthError::PasswordHashError(e.to_string()))?;
        Ok(hash.algorithm.as_str() != "argon2id"
            || hash.version != Some(Version::V0x13.into())
            || params.m_cost() != self.password_params.m_cost()
            || params.t_cost() != self.password_params.t_cost()
            || params.p_cost() != self.password_params.p_cost()
            || params.output_len().unwrap_or(Params::DEFAULT_OUTPUT_LEN)
                != Params::DEFAULT_OUTPUT_LEN)
    }

    /// Register a new user
    pub fn register(&self, data: RegisterData) -> AuthResult<User> {
        // Validate
        data.validate()?;

        // Hash password
        let password_hash = self.hash_password(&data.password)?;

        // Create user
        Ok(User::new(
            data.name.trim().into(),
            normalize_email(&data.email)?,
            password_hash,
        ))
    }

    /// Attempt to authenticate a user
    pub fn attempt(&self, user: &User, credentials: &Credentials) -> AuthResult<()> {
        if !credentials.email.trim().eq_ignore_ascii_case(&user.email) {
            return Err(AuthError::InvalidCredentials);
        }
        if !self.verify_password(&credentials.password, &user.password_hash)? {
            return Err(AuthError::InvalidCredentials);
        }

        // Check email verification if required
        if self.config.require_email_verification && !user.has_verified_email() {
            return Err(AuthError::EmailNotVerified);
        }

        // Check if two-factor is enabled
        if user.has_two_factor() {
            return Err(AuthError::TwoFactorRequired);
        }

        Ok(())
    }

    /// Create a session for a user
    pub fn create_session(&self, user: &User, remember: bool) -> Session {
        let lifetime = if remember {
            self.config.remember_lifetime
        } else {
            self.config.session_lifetime
        };

        let token = self.generate_session_token();
        Session::new(user.id, token, lifetime)
    }

    /// Generate a secure random session token
    pub(crate) fn generate_session_token(&self) -> String {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        use rand::Rng;

        let random_bytes: Vec<u8> = rand::thread_rng()
            .sample_iter(rand::distributions::Standard)
            .take(64)
            .collect();

        URL_SAFE_NO_PAD.encode(&random_bytes)
    }

    /// Generate a secure random token (for password reset, email verification, etc.)
    pub fn generate_token(&self) -> String {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        use rand::Rng;

        let random_bytes: Vec<u8> = rand::thread_rng()
            .sample_iter(rand::distributions::Standard)
            .take(32)
            .collect();

        URL_SAFE_NO_PAD.encode(&random_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_password_hashing() {
        let service = AuthService::new(AuthConfig::default());

        let password = "my_secure_password_123";
        let hash = service.hash_password(password).unwrap();

        assert!(service.verify_password(password, &hash).unwrap());
        assert!(!service.verify_password("wrong_password", &hash).unwrap());
    }

    #[test]
    fn test_register_user() {
        let service = AuthService::new(AuthConfig::default());

        let data = RegisterData {
            name: "John Doe".to_string(),
            email: "john@example.com".to_string(),
            password: "password123".to_string(),
            password_confirmation: "password123".to_string(),
        };

        let user = service.register(data).unwrap();
        assert_eq!(user.name, "John Doe");
        assert_eq!(user.email, "john@example.com");
    }

    #[test]
    fn test_register_validation() {
        let service = AuthService::new(AuthConfig::default());

        for name in ["".to_owned(), " ".into(), "A\0B".into(), "ö".repeat(256)] {
            assert!(RegisterData {
                name,
                email: "john@example.com".into(),
                password: "password123".into(),
                password_confirmation: "password123".into(),
            }
            .validate()
            .is_err());
        }
        assert!(valid_name(&"ö".repeat(255)));

        // Mismatched passwords
        let data = RegisterData {
            name: "John Doe".to_string(),
            email: "john@example.com".to_string(),
            password: "password123".to_string(),
            password_confirmation: "different".to_string(),
        };

        assert!(service.register(data).is_err());

        // Short password
        let data = RegisterData {
            name: "John Doe".to_string(),
            email: "john@example.com".to_string(),
            password: "short".to_string(),
            password_confirmation: "short".to_string(),
        };

        assert!(service.register(data).is_err());
    }

    #[test]
    fn test_authentication() {
        let service = AuthService::new(AuthConfig::default());

        let password_hash = service.hash_password("password123").unwrap();
        let mut user = User::new(
            "John".to_string(),
            "john@example.com".to_string(),
            password_hash,
        );
        user.mark_email_as_verified();

        let credentials = Credentials {
            email: "john@example.com".to_string(),
            password: "password123".to_string(),
            remember: false,
        };

        assert!(service.attempt(&user, &credentials).is_ok());

        let bad_credentials = Credentials {
            email: "john@example.com".to_string(),
            password: "wrong_password".to_string(),
            remember: false,
        };

        assert!(service.attempt(&user, &bad_credentials).is_err());
    }

    #[test]
    fn test_session_creation() {
        let service = AuthService::new(AuthConfig::default());

        let user = User::new(
            "John".to_string(),
            "john@example.com".to_string(),
            "hash".to_string(),
        );

        let session = service.create_session(&user, false);
        assert_eq!(session.user_id, user.id);
        assert!(!session.is_expired());
    }

    #[test]
    fn test_token_generation() {
        let service = AuthService::new(AuthConfig::default());

        let token1 = service.generate_token();
        let token2 = service.generate_token();

        assert_ne!(token1, token2);
        assert!(!token1.is_empty());
    }
}
