//! CSRF protection

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use uuid::Uuid;

/// CSRF token
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CsrfToken {
    pub token: String,
    pub expires_at: Timestamp,
}

impl CsrfToken {
    pub fn new(ttl: SignedDuration) -> Self {
        Self {
            token: Uuid::new_v4().to_string(),
            // An unrepresentable expiry invalidates the token.
            expires_at: Timestamp::now().checked_add(ttl).unwrap_or(Timestamp::MIN),
        }
    }

    pub fn is_valid(&self) -> bool {
        self.is_valid_at(Timestamp::now())
    }

    fn is_valid_at(&self, now: Timestamp) -> bool {
        now < self.expires_at
    }
}

/// CSRF protection manager
pub struct CsrfProtection {
    tokens: Arc<RwLock<HashMap<String, CsrfToken>>>,
    ttl: SignedDuration,
}

impl CsrfProtection {
    pub fn new(ttl_seconds: i64) -> Self {
        Self {
            tokens: Arc::new(RwLock::new(HashMap::new())),
            ttl: SignedDuration::from_secs(ttl_seconds),
        }
    }

    pub fn generate(&self, session_id: &str) -> String {
        let token = CsrfToken::new(self.ttl);
        let token_value = token.token.clone();

        let mut tokens = self.tokens.write().unwrap();
        tokens.insert(session_id.to_string(), token);

        token_value
    }

    pub fn validate(&self, session_id: &str, token: &str) -> bool {
        let tokens = self.tokens.read().unwrap();

        if let Some(stored_token) = tokens.get(session_id) {
            if !stored_token.is_valid() {
                return false;
            }
            // Constant-time comparison to prevent timing attacks
            let stored_bytes = stored_token.token.as_bytes();
            let provided_bytes = token.as_bytes();
            if stored_bytes.len() != provided_bytes.len() {
                return false;
            }
            let mut result = 0u8;
            for (a, b) in stored_bytes.iter().zip(provided_bytes.iter()) {
                result |= a ^ b;
            }
            result == 0
        } else {
            false
        }
    }

    pub fn cleanup_expired(&self) {
        let mut tokens = self.tokens.write().unwrap();
        tokens.retain(|_, token| token.is_valid());
    }
}

impl Default for CsrfProtection {
    fn default() -> Self {
        Self::new(3600) // 1 hour default TTL
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_json_expiries_round_trip_and_expire_at_the_timestamp() {
        let token: CsrfToken = serde_json::from_value(serde_json::json!({
            "token": "example",
            "expires_at": "2024-02-29T12:34:56.123Z"
        }))
        .unwrap();
        let before = "2024-02-29T12:34:56.122999999Z".parse().unwrap();
        assert!(token.is_valid_at(before));
        assert!(!token.is_valid_at(token.expires_at));
        let serialized = serde_json::to_value(token).unwrap();
        assert_eq!(serialized["expires_at"], "2024-02-29T12:34:56.123Z");
    }

    #[test]
    fn invalid_or_expired_ttl_does_not_authorize_a_request() {
        for ttl in [0, -1, i64::MAX, i64::MIN] {
            let protection = CsrfProtection::new(ttl);
            let token = protection.generate("session");
            assert!(!protection.validate("session", &token));
            protection.cleanup_expired();
            assert!(protection.tokens.read().unwrap().is_empty());
        }
    }
}
