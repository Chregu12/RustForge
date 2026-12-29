//! Signed URLs with expiration support.

use hmac::{Hmac, Mac};
use jiff::{SignedDuration, Timestamp};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;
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
        let mut url = url.into();
        if let Some(expires_at) = expires_at {
            let separator = query_separator(&url);
            url.push(separator);
            url.push_str(&format!("expires={}", expires_at.as_second()));
        }
        let signature = hex::encode(mac(secret, &url).finalize().into_bytes());
        Self {
            url,
            signature,
            expires_at,
        }
    }

    /// Verify the HMAC and expiration. The URL's exact path and query bytes
    /// are signed, with the signature parameter itself omitted.
    pub fn verify(&self, secret: &str) -> bool {
        let mut signature = [0; 32];
        !self.is_expired()
            && hex::decode_to_slice(&self.signature, &mut signature).is_ok()
            && mac(secret, &self.url).verify_slice(&signature).is_ok()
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

fn mac(secret: &str, url: &str) -> HmacSha256 {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(url.as_bytes());
    mac
}

fn query_separator(url: &str) -> char {
    if url.contains('?') {
        '&'
    } else {
        '?'
    }
}

/// Display the full signed URL with its signature as the final query parameter.
/// Calling `.to_string()` on a `SignedUrl` uses this impl via the blanket
/// `Display → ToString` derivation.
impl fmt::Display for SignedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}{}signature={}",
            self.url,
            query_separator(&self.url),
            self.signature
        )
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

/// Parse a signed URL and its expiration metadata.
///
/// Call [`SignedUrl::verify`] to check the signature and expiration.
pub fn parse_signed_url(url: &str, _secret: &str) -> Option<SignedUrl> {
    parse_signature(url, &[])
}

pub(crate) fn parse_signature(url: &str, ignore: &[&str]) -> Option<SignedUrl> {
    if url.contains('#') {
        return None;
    }
    let (base_url, query) = url.split_once('?')?;
    let mut signature = None;
    let mut expires_at = None;
    let mut original_params = Vec::new();

    for param in query.split('&') {
        let (key, value) = param
            .split_once('=')
            .map_or((param, None), |(key, value)| (key, Some(value)));
        match query_key(key)?.as_str() {
            "signature" if signature.is_none() && key == "signature" => {
                signature = Some(value?.to_owned());
            }
            "expires" if expires_at.is_none() && key == "expires" => {
                expires_at = Some(Timestamp::from_second(value?.parse().ok()?).ok()?);
                original_params.push(param);
            }
            "signature" | "expires" => return None,
            // Ignore only canonical occurrences of explicitly allowed, exact
            // names. Other encodings remain in the signed payload.
            _ if ignore.contains(&key) => {}
            _ => original_params.push(param),
        }
    }

    // Preserve query order and encoding, including bare flags and empty
    // segments that formed part of the signed URL.
    let url = if original_params.is_empty() {
        base_url.to_owned()
    } else {
        format!("{base_url}?{}", original_params.join("&"))
    };

    Some(SignedUrl {
        url,
        signature: signature?,
        expires_at,
    })
}

pub(crate) fn query_key(key: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(key.len());
    let mut bytes = key.bytes();
    while let Some(byte) = bytes.next() {
        let byte = match byte {
            b'%' => {
                let high = char::from(bytes.next()?).to_digit(16)?;
                let low = char::from(bytes.next()?).to_digit(16)?;
                (high * 16 + low) as u8
            }
            b'+' => b' ',
            byte => byte,
        };
        decoded.push(byte);
    }
    String::from_utf8(decoded).ok()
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
