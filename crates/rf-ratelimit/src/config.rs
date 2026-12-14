//! Rate limit configuration

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Rate limit configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitConfig {
    /// Maximum number of requests
    pub max_requests: u64,

    /// Time window serialized as a duration string such as "1m 30s".
    #[serde(with = "awhile::serde")]
    pub window: Duration,

    /// Key prefix for storage
    pub key_prefix: String,
}

impl RateLimitConfig {
    /// Create config for requests per minute
    pub fn per_minute(max_requests: u64) -> Self {
        Self {
            max_requests,
            window: Duration::from_secs(60),
            key_prefix: "ratelimit".into(),
        }
    }

    /// Create config for requests per hour
    pub fn per_hour(max_requests: u64) -> Self {
        Self {
            max_requests,
            window: Duration::from_secs(3600),
            key_prefix: "ratelimit".into(),
        }
    }

    /// Create config for requests per second
    pub fn per_second(max_requests: u64) -> Self {
        Self {
            max_requests,
            window: Duration::from_secs(1),
            key_prefix: "ratelimit".into(),
        }
    }

    /// Custom time window
    pub fn custom(max_requests: u64, window: Duration) -> Self {
        Self {
            max_requests,
            window,
            key_prefix: "ratelimit".into(),
        }
    }

    /// Set key prefix
    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.key_prefix = prefix.into();
        self
    }
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self::per_minute(60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_per_minute() {
        let config = RateLimitConfig::per_minute(100);
        assert_eq!(config.max_requests, 100);
        assert_eq!(config.window.as_secs(), 60);
    }

    #[test]
    fn test_per_hour() {
        let config = RateLimitConfig::per_hour(1000);
        assert_eq!(config.max_requests, 1000);
        assert_eq!(config.window.as_secs(), 3600);
    }

    #[test]
    fn window_preserves_duration_strings() {
        for (input, duration, canonical) in [
            ("0s", Duration::ZERO, "0s"),
            ("1h30min", Duration::from_secs(5400), "1h 30m"),
            (
                "1.5s 2µs 3ns",
                Duration::new(1, 500_002_003),
                "1s 500ms 2us 3ns",
            ),
            ("1M 1m", Duration::from_secs(2_630_076), "1month 1m"),
        ] {
            let config: RateLimitConfig = serde_json::from_value(serde_json::json!({
                "max_requests": 10, "window": input, "key_prefix": "api"
            }))
            .unwrap();
            assert_eq!(config.window, duration);
            assert_eq!(serde_json::to_value(config).unwrap()["window"], canonical);
        }
    }

    #[test]
    fn invalid_or_overflowing_windows_are_rejected() {
        for input in [
            "",
            "-1s",
            "10",
            "1unknown",
            "18446744073709551615s 1000000000ns",
        ] {
            let config = serde_json::json!({
                "max_requests": 10, "window": input, "key_prefix": "api"
            });
            assert!(serde_json::from_value::<RateLimitConfig>(config).is_err());
        }
    }

    #[test]
    fn test_custom() {
        let config = RateLimitConfig::custom(50, Duration::from_secs(30));
        assert_eq!(config.max_requests, 50);
        assert_eq!(config.window.as_secs(), 30);
    }
}
