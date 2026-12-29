//! Authentication Data Models

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

fn expiration(now: OffsetDateTime, lifetime: i64) -> OffsetDateTime {
    now.checked_add(time::Duration::seconds(lifetime))
        .unwrap_or(now)
}

macro_rules! private_debug {
    ($model:ident) => {
        impl std::fmt::Debug for $model {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($model))
                    .field("id", &self.id)
                    .finish_non_exhaustive()
            }
        }
    };
}

private_debug!(User);
private_debug!(Session);
private_debug!(PasswordReset);
private_debug!(EmailVerification);

/// User Model
#[derive(Clone, Serialize, Deserialize)]
pub struct User {
    pub id: Uuid,
    pub name: String,
    pub email: String,
    #[serde(skip_serializing)]
    pub password_hash: String,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub email_verified_at: Option<OffsetDateTime>,
    #[serde(skip_serializing)]
    pub two_factor_secret: Option<String>,
    #[serde(skip_serializing)]
    pub two_factor_recovery_codes: Option<Vec<String>>,
    #[serde(skip_serializing)]
    pub remember_token: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl User {
    pub fn new(name: String, email: String, password_hash: String) -> Self {
        let now = OffsetDateTime::now_utc();
        Self {
            id: Uuid::new_v4(),
            name,
            email,
            password_hash,
            email_verified_at: None,
            two_factor_secret: None,
            two_factor_recovery_codes: None,
            remember_token: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Check if email is verified
    pub fn has_verified_email(&self) -> bool {
        self.email_verified_at.is_some()
    }

    /// Check if two-factor is enabled
    pub fn has_two_factor(&self) -> bool {
        self.two_factor_secret.is_some()
    }

    /// Mark email as verified
    pub fn mark_email_as_verified(&mut self) {
        let now = OffsetDateTime::now_utc();
        self.email_verified_at = Some(now);
        self.updated_at = now;
    }

    /// Enable two-factor authentication
    pub fn enable_two_factor(&mut self, secret: String, recovery_codes: Vec<String>) {
        self.two_factor_secret = Some(secret);
        self.two_factor_recovery_codes = Some(recovery_codes);
        self.updated_at = OffsetDateTime::now_utc();
    }

    /// Disable two-factor authentication
    pub fn disable_two_factor(&mut self) {
        self.two_factor_secret = None;
        self.two_factor_recovery_codes = None;
        self.updated_at = OffsetDateTime::now_utc();
    }
}

/// Session Model
#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: Uuid,
    pub user_id: Uuid,
    #[serde(skip_serializing)]
    pub token: String,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub last_activity: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

impl Session {
    pub fn new(user_id: Uuid, token: String, lifetime: i64) -> Self {
        let now = OffsetDateTime::now_utc();
        Self {
            id: Uuid::new_v4(),
            user_id,
            token,
            ip_address: None,
            user_agent: None,
            last_activity: now,
            expires_at: expiration(now, lifetime),
            created_at: now,
        }
    }

    /// Check if session is expired
    pub fn is_expired(&self) -> bool {
        OffsetDateTime::now_utc() >= self.expires_at
    }

    /// Update last activity
    pub fn touch(&mut self) {
        self.last_activity = OffsetDateTime::now_utc();
    }
}

/// Password Reset Token
#[derive(Clone, Serialize, Deserialize)]
pub struct PasswordReset {
    pub id: Uuid,
    pub email: String,
    #[serde(skip_serializing)]
    pub token: String,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

impl PasswordReset {
    pub fn new(email: String, token: String, lifetime: i64) -> Self {
        let now = OffsetDateTime::now_utc();
        Self {
            id: Uuid::new_v4(),
            email,
            token,
            expires_at: expiration(now, lifetime),
            created_at: now,
        }
    }

    pub fn is_expired(&self) -> bool {
        OffsetDateTime::now_utc() >= self.expires_at
    }
}

/// Email Verification Token
#[derive(Clone, Serialize, Deserialize)]
pub struct EmailVerification {
    pub id: Uuid,
    pub user_id: Uuid,
    #[serde(skip_serializing)]
    pub token: String,
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

impl EmailVerification {
    pub fn new(user_id: Uuid, token: String, lifetime: i64) -> Self {
        let now = OffsetDateTime::now_utc();
        Self {
            id: Uuid::new_v4(),
            user_id,
            token,
            expires_at: expiration(now, lifetime),
            created_at: now,
        }
    }

    pub fn is_expired(&self) -> bool {
        OffsetDateTime::now_utc() >= self.expires_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_user_creation() {
        let user = User::new(
            "John Doe".to_string(),
            "john@example.com".to_string(),
            "hashed_password".to_string(),
        );

        assert!(!user.has_verified_email());
        assert!(!user.has_two_factor());
    }

    #[test]
    fn test_email_verification() {
        let mut user = User::new(
            "John Doe".to_string(),
            "john@example.com".to_string(),
            "hashed_password".to_string(),
        );

        user.mark_email_as_verified();
        assert!(user.has_verified_email());
        assert_eq!(user.email_verified_at, Some(user.updated_at));
        let mut json = serde_json::to_value(&user).unwrap();
        assert_eq!(json["email_verified_at"], json["updated_at"]);
        assert!(json["created_at"].as_str().unwrap().ends_with('Z'));
        assert!(json["updated_at"].as_str().unwrap().ends_with('Z'));
        assert!(json.get("password_hash").is_none());
        json["password_hash"] = serde_json::json!("persistence-fixture");
        let loaded: User = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(loaded.email_verified_at, user.email_verified_at);
        json.as_object_mut().unwrap().remove("email_verified_at");
        assert!(!serde_json::from_value::<User>(json)
            .unwrap()
            .has_verified_email());
    }

    #[test]
    fn token_and_session_times_round_trip_as_rfc3339() {
        let id = Uuid::new_v4();
        let session = Session::new(id, "session".into(), 3600);
        let reset = PasswordReset::new("user@example.com".into(), "reset".into(), 3600);
        let verification = EmailVerification::new(id, "verify".into(), 3600);
        let mut session_json = serde_json::to_value(&session).unwrap();
        let mut reset_json = serde_json::to_value(&reset).unwrap();
        let mut verification_json = serde_json::to_value(&verification).unwrap();
        for json in [&session_json, &reset_json, &verification_json] {
            assert!(json["created_at"].as_str().unwrap().ends_with('Z'));
            assert!(json["expires_at"].as_str().unwrap().ends_with('Z'));
        }
        assert_eq!(session_json["last_activity"], session_json["created_at"]);
        for (json, token) in [
            (&mut session_json, "session"),
            (&mut reset_json, "reset"),
            (&mut verification_json, "verify"),
        ] {
            assert!(json.get("token").is_none());
            json["token"] = serde_json::json!(token);
        }
        let loaded: Session = serde_json::from_value(session_json).unwrap();
        assert_eq!(loaded.expires_at, session.expires_at);
        assert_eq!(
            loaded.expires_at - loaded.created_at,
            time::Duration::hours(1)
        );
        let loaded: PasswordReset = serde_json::from_value(reset_json).unwrap();
        assert_eq!(loaded.expires_at, reset.expires_at);
        let loaded: EmailVerification = serde_json::from_value(verification_json).unwrap();
        assert_eq!(loaded.expires_at, verification.expires_at);
    }

    #[test]
    fn invalid_lifetimes_expire_immediately() {
        let id = Uuid::new_v4();
        assert!(Session::new(id, "session".into(), i64::MAX).is_expired());
        assert!(EmailVerification::new(id, "verify".into(), 0).is_expired());
        assert!(
            PasswordReset::new("user@example.com".into(), "reset".into(), i64::MIN).is_expired()
        );
    }

    #[test]
    fn test_session_expiry() {
        let session = Session::new(Uuid::new_v4(), "token123".to_string(), -60);
        assert!(session.is_expired());

        let session = Session::new(Uuid::new_v4(), "token123".to_string(), 3600);
        assert!(!session.is_expired());
    }

    #[test]
    fn test_password_reset_expiry() {
        let reset = PasswordReset::new("user@example.com".to_string(), "token".to_string(), -60);
        assert!(reset.is_expired());
    }
}
