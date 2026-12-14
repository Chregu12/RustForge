//! Signed URLs with expiration support.

use jiff::{SignedDuration, Timestamp};
use sha2::{Digest, Sha256};
use std::fmt;

/// A signed URL.
#[derive(Debug, Clone)]
pub struct SignedUrl {
    url: String,
    signature: String,
    expires_at: Option<Timestamp>,
}

impl SignedUrl {
    /// Create a new signed URL.
    pub fn new(url: impl Into<String>, secret: &str, expires_at: Option<Timestamp>) -> Self {
        let url = url.into();
        let signature = Self::generate_signature(&url, secret, expires_at.as_ref());

        Self {
            url,
            signature,
            expires_at,
        }
    }

    /// Generate a signature for the URL.
    fn generate_signature(url: &str, secret: &str, expires_at: Option<&Timestamp>) -> String {
        let mut hasher = Sha256::new();
        hasher.update(url.as_bytes());
        hasher.update(secret.as_bytes());

        if let Some(expires) = expires_at {
            hasher.update(expires.as_second().to_string().as_bytes());
        }

        let result = hasher.finalize();
        hex::encode(result)
    }

    /// Verify the signature.
    pub fn verify(&self, secret: &str) -> bool {
        let expected_sig = Self::generate_signature(&self.url, secret, self.expires_at.as_ref());

        // Use constant-time comparison to prevent timing attacks
        let sig_bytes = self.signature.as_bytes();
        let expected_bytes = expected_sig.as_bytes();
        if sig_bytes.len() != expected_bytes.len() {
            return false;
        }
        let mut result = 0u8;
        for (a, b) in sig_bytes.iter().zip(expected_bytes.iter()) {
            result |= a ^ b;
        }
        if result != 0 {
            return false;
        }

        // Check expiration
        if let Some(expires) = self.expires_at {
            if Timestamp::now() > expires {
                return false;
            }
        }

        true
    }

    /// Check if the URL has expired.
    pub fn is_expired(&self) -> bool {
        if let Some(expires) = self.expires_at {
            Timestamp::now() > expires
        } else {
            false
        }
    }

    /// Get the signature.
    pub fn signature(&self) -> &str {
        &self.signature
    }

    /// Get the expiration time.
    pub fn expires_at(&self) -> Option<Timestamp> {
        self.expires_at
    }
}

/// Display the full signed URL string (base URL + `?signature=…[&expires=…]`).
/// Calling `.to_string()` on a `SignedUrl` uses this impl via the blanket
/// `Display → ToString` derivation.
impl fmt::Display for SignedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let separator = if self.url.contains('?') { '&' } else { '?' };
        write!(f, "{}{}signature={}", self.url, separator, self.signature)?;
        if let Some(expires) = self.expires_at {
            write!(f, "&expires={}", expires.as_second())?;
        }
        Ok(())
    }
}

/// Builder for creating signed URLs.
pub struct SignedUrlBuilder {
    url: String,
    secret: String,
    expires_in_minutes: Option<i64>,
    expires_at: Option<Timestamp>,
}

impl SignedUrlBuilder {
    /// Create a new signed URL builder.
    pub fn new(url: impl Into<String>, secret: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            secret: secret.into(),
            expires_in_minutes: None,
            expires_at: None,
        }
    }

    /// Set expiration time in minutes.
    pub fn expires_in_minutes(mut self, minutes: i64) -> Self {
        self.expires_in_minutes = Some(minutes);
        self
    }

    /// Set expiration time in hours.
    pub fn expires_in_hours(mut self, hours: i64) -> Self {
        self.expires_in_minutes = Some(hours.saturating_mul(60));
        self
    }

    /// Set exact expiration time.
    pub fn expires_at(mut self, expires_at: Timestamp) -> Self {
        self.expires_at = Some(expires_at);
        self
    }

    /// Build the signed URL.
    pub fn build(self) -> SignedUrl {
        let expires_at = self.expires_at.or_else(|| {
            self.expires_in_minutes.map(|minutes| {
                minutes
                    .checked_mul(60)
                    .and_then(|seconds| {
                        Timestamp::now()
                            .checked_add(SignedDuration::from_secs(seconds))
                            .ok()
                    })
                    .unwrap_or(Timestamp::MIN)
            })
        });

        SignedUrl::new(self.url, &self.secret, expires_at)
    }
}

/// Parse a signed URL from a string.
pub fn parse_signed_url(url: &str, _secret: &str) -> Option<SignedUrl> {
    // Extract query parameters
    let parts: Vec<&str> = url.splitn(2, '?').collect();
    if parts.len() != 2 {
        return None;
    }

    let base_url = parts[0];
    let query = parts[1];

    // Use Vec to preserve original parameter order so the reconstructed URL matches
    // the URL that was signed (HashMap iteration order is non-deterministic).
    let mut params_ordered: Vec<(String, String)> = Vec::new();
    for param in query.split('&') {
        let kv: Vec<&str> = param.splitn(2, '=').collect();
        if kv.len() == 2 {
            params_ordered.push((kv[0].to_string(), kv[1].to_string()));
        }
    }

    let signature = params_ordered
        .iter()
        .find(|(k, _)| k == "signature")
        .map(|(_, v)| v.clone())?;
    let expires_at = match params_ordered.iter().find(|(k, _)| k == "expires") {
        Some((_, raw)) => Some(Timestamp::from_second(raw.parse().ok()?).ok()?),
        None => None,
    };

    // Reconstruct the original URL preserving the original parameter order.
    let original_params: Vec<String> = params_ordered
        .iter()
        .filter(|(k, _)| k.as_str() != "signature" && k.as_str() != "expires")
        .map(|(k, v)| format!("{}={}", k, v))
        .collect();

    let original_url = if original_params.is_empty() {
        base_url.to_string()
    } else {
        format!("{}?{}", base_url, original_params.join("&"))
    };

    Some(SignedUrl {
        url: original_url,
        signature,
        expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SECRET: &str = "test-secret-key";

    #[test]
    fn test_signed_url_creation() {
        let signed = SignedUrl::new("/users/123", TEST_SECRET, None);
        assert!(!signed.signature().is_empty());
    }

    #[test]
    fn test_signed_url_to_string() {
        let signed = SignedUrl::new("/users/123", TEST_SECRET, None);
        let url_string = signed.to_string();

        assert!(url_string.starts_with("/users/123?"));
        assert!(url_string.contains("signature="));
    }

    #[test]
    fn test_signed_url_verification() {
        let signed = SignedUrl::new("/users/123", TEST_SECRET, None);
        assert!(signed.verify(TEST_SECRET));
        assert!(!signed.verify("wrong-secret"));
    }

    #[test]
    fn test_signed_url_with_expiration() {
        let expires = Timestamp::now() + SignedDuration::from_hours(1);
        let signed = SignedUrl::new("/users/123", TEST_SECRET, Some(expires));

        assert!(!signed.is_expired());
        assert!(signed.verify(TEST_SECRET));
    }

    #[test]
    fn test_signed_url_expired() {
        let expires = Timestamp::now() - SignedDuration::from_hours(1);
        let signed = SignedUrl::new("/users/123", TEST_SECRET, Some(expires));

        assert!(signed.is_expired());
        assert!(!signed.verify(TEST_SECRET));
    }

    #[test]
    fn test_signed_url_builder() {
        let signed = SignedUrlBuilder::new("/users/123", TEST_SECRET)
            .expires_in_minutes(60)
            .build();

        assert!(signed.expires_at().is_some());
        assert!(!signed.is_expired());
    }

    #[test]
    fn test_signed_url_builder_hours() {
        let signed = SignedUrlBuilder::new("/users/123", TEST_SECRET)
            .expires_in_hours(2)
            .build();

        assert!(signed.expires_at().is_some());
        assert!(!signed.is_expired());
    }

    #[test]
    fn expiration_must_be_representable() {
        let signed = SignedUrlBuilder::new("/posts", "secret")
            .expires_in_hours(i64::MAX)
            .build();
        assert!(signed.is_expired());
        for raw in ["", "tomorrow", "9223372036854775807"] {
            let url = format!("/posts?signature=test&expires={raw}");
            assert!(parse_signed_url(&url, "secret").is_none());
        }
    }

    #[test]
    fn test_parse_signed_url() {
        let signed = SignedUrl::new("/users/123", TEST_SECRET, None);
        let url_string = signed.to_string();

        let parsed = parse_signed_url(&url_string, TEST_SECRET);
        assert!(parsed.is_some());

        let parsed = parsed.unwrap();
        assert_eq!(parsed.url, "/users/123");
        assert!(parsed.verify(TEST_SECRET));
    }
}
