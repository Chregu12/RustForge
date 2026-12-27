//! Retry logic configuration

use crate::ClientError;
use reqwest::{header::RETRY_AFTER, StatusCode};
use std::time::Duration;

const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Retry configuration
#[derive(Debug, Clone)]
pub struct RetryConfig {
    pub max_retries: u32,
    pub delay: Duration,
    pub backoff_multiplier: f32,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            delay: Duration::from_secs(1),
            backoff_multiplier: 2.0,
        }
    }
}

impl RetryConfig {
    pub fn new(max_retries: u32) -> Self {
        Self {
            max_retries,
            ..Default::default()
        }
    }

    pub(crate) fn validate(&self) -> Result<(), ClientError> {
        if !self.backoff_multiplier.is_finite() || self.backoff_multiplier < 0.0 {
            return Err(ClientError::RetryConfiguration);
        }
        Ok(())
    }

    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    pub fn with_backoff(mut self, multiplier: f32) -> Self {
        self.backoff_multiplier = multiplier;
        self
    }

    pub fn no_retry() -> Self {
        Self {
            max_retries: 0,
            delay: Duration::from_secs(0),
            backoff_multiplier: 1.0,
        }
    }
}

/// Retry policy trait
pub trait RetryPolicy: Send + Sync {
    fn should_retry(&self, attempt: u32, error: &reqwest::Error) -> bool;
    fn delay(&self, attempt: u32) -> Duration;
}

/// Default retry policy
pub struct DefaultRetryPolicy {
    config: RetryConfig,
}

impl DefaultRetryPolicy {
    pub fn new(config: RetryConfig) -> Self {
        Self { config }
    }

    pub(crate) fn response_delay(
        &self,
        attempt: u32,
        response: &reqwest::Response,
    ) -> Option<Duration> {
        if attempt >= self.config.max_retries || !is_retryable_status(response.status()) {
            return None;
        }

        let mut retry_after = response.headers().get_all(RETRY_AFTER).iter();
        let delay = self.delay(attempt);
        match retry_after.next() {
            None => Some(delay),
            Some(value) if retry_after.next().is_none() => {
                let seconds = value.to_str().ok()?.parse::<u64>().ok()?;
                let server_delay = Duration::from_secs(seconds);
                (server_delay <= MAX_RETRY_DELAY).then_some(delay.max(server_delay))
            }
            Some(_) => None,
        }
    }
}

impl RetryPolicy for DefaultRetryPolicy {
    fn should_retry(&self, attempt: u32, error: &reqwest::Error) -> bool {
        attempt < self.config.max_retries
            && (error.is_timeout()
                || error.is_connect()
                || error.status().is_some_and(is_retryable_status))
    }

    fn delay(&self, attempt: u32) -> Duration {
        if self.config.delay.is_zero() {
            return Duration::ZERO;
        }
        let multiplier = f64::from(self.config.backoff_multiplier).powf(f64::from(attempt));
        let seconds = self.config.delay.as_secs_f64() * multiplier;
        Duration::try_from_secs_f64(seconds)
            .unwrap_or(MAX_RETRY_DELAY)
            .min(MAX_RETRY_DELAY)
    }
}

fn is_retryable_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::REQUEST_TIMEOUT
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}
