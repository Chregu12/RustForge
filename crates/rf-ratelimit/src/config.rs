//! Rate limit configuration

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Rate limit configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitConfig {
    /// Maximum number of requests
    pub max_requests: u64,

    /// Time window
    #[serde(with = "window_duration")]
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

// The serialized form stays a human-readable duration for TOML and JSON.
mod window_duration {
    use jiff::{SignedDuration, Span, SpanRelativeTo};
    use serde::{de::Error, Deserialize, Deserializer, Serializer};
    use std::time::Duration;

    pub fn serialize<S: Serializer>(window: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
        let duration = SignedDuration::try_from(*window).map_err(serde::ser::Error::custom)?;
        serializer.collect_str(&format_args!("{duration:#}"))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
        let text = String::deserialize(deserializer)?;
        // Keep the previous fixed-duration meaning for years, months and 'M'.
        let normalized = if text.contains('M') && !text.starts_with('P') {
            text.replace('M', "mo")
        } else {
            text
        };
        let span: Span = normalized.parse().map_err(D::Error::custom)?;
        if span.is_negative() {
            return Err(D::Error::custom("rate limit window must be positive"));
        }
        let calendar = u64::from(span.get_years().unsigned_abs()) * 31_557_600
            + u64::from(span.get_months().unsigned_abs()) * 2_630_016;
        let time = span
            .years(0)
            .months(0)
            .to_duration(SpanRelativeTo::days_are_24_hours())
            .map_err(D::Error::custom)?;
        Duration::try_from(time)
            .map_err(D::Error::custom)?
            .checked_add(Duration::from_secs(calendar))
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| D::Error::custom("invalid rate limit window"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_config_round_trips_and_accepts_existing_durations() {
        for (text, expected) in [
            ("1m", Duration::from_secs(60)),
            ("2days 3h 5m", Duration::from_secs(183_900)),
            ("1y 1M", Duration::from_secs(31_557_600 + 2_630_016)),
            ("2s 1ms 3us 4ns", Duration::new(2, 1_003_004)),
        ] {
            let json = serde_json::json!({"max_requests": 5, "key_prefix": "api", "window": text});
            let config: RateLimitConfig = serde_json::from_value(json).unwrap();
            assert_eq!(config.window, expected);
            let serialized = serde_json::to_string(&config).unwrap();
            let decoded: RateLimitConfig = serde_json::from_str(&serialized).unwrap();
            assert_eq!(decoded.window, expected);
        }
        for invalid in ["0s", "-1s", "invalid"] {
            let json =
                serde_json::json!({"max_requests": 5, "key_prefix": "api", "window": invalid});
            assert!(serde_json::from_value::<RateLimitConfig>(json).is_err());
        }
    }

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
        for (input, duration) in [
            ("1h30min", Duration::from_secs(5400)),
            ("1s 500ms 2us 3ns", Duration::new(1, 500_002_003)),
            ("1M 1m", Duration::from_secs(2_630_076)),
        ] {
            let config: RateLimitConfig = serde_json::from_value(serde_json::json!({
                "max_requests": 10, "window": input, "key_prefix": "api"
            }))
            .unwrap();
            assert_eq!(config.window, duration);
            let encoded = serde_json::to_value(config).unwrap();
            assert!(encoded["window"].is_string());
            let decoded: RateLimitConfig = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded.window, duration);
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
