//! Request context for tracking requests across the application.
//!
//! Provides `RequestContext` with trace IDs, path information, and environment detection.

use uuid::Uuid;

tokio::task_local! {
    static TRACE_ID: Option<Uuid>;
}

/// The current request or job's correlation ID, for diagnostics only.
/// It is never proof of identity or authorization.
pub fn current_trace_id() -> Option<Uuid> {
    TRACE_ID.try_with(|id| *id).ok().flatten()
}

/// Poll a future with a correlation ID. A nested scope restores the prior
/// value on completion or cancellation. Passing `None` masks any outer ID.
/// A separately spawned task needs its own explicit scope.
pub async fn scope_trace_id<F: std::future::Future>(id: Option<Uuid>, future: F) -> F::Output {
    TRACE_ID.scope(id, future).await
}

/// Application environment
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Environment {
    /// Development environment (verbose errors, debug info)
    Development,
    /// Staging environment
    Staging,
    /// Production environment (minimal error details)
    Production,
}

impl Environment {
    /// Detect environment from APP_ENV environment variable
    pub fn detect() -> Self {
        Self::from_app_env(std::env::var("APP_ENV").ok().as_deref())
    }

    fn from_app_env(value: Option<&str>) -> Self {
        match value {
            Some("production" | "prod") => Self::Production,
            Some("staging" | "stage") => Self::Staging,
            _ => Self::Development,
        }
    }
}

/// Request context for tracking individual requests
///
/// Contains trace ID for log correlation, request path, HTTP method,
/// and environment information.
///
/// # Example
///
/// ```rust
/// use rf_core::RequestContext;
///
/// let ctx = RequestContext::new("/api/users/123", "GET");
/// println!("Trace ID: {}", ctx.trace_id());
/// assert_eq!(ctx.path(), "/api/users/123");
/// ```
#[derive(Clone, Debug)]
pub struct RequestContext {
    trace_id: String,
    path: String,
    method: String,
    environment: Environment,
}

impl RequestContext {
    /// Create a new request context
    ///
    /// Generates a unique trace ID (UUID v4) and detects the environment.
    ///
    /// # Arguments
    ///
    /// * `path` - Request path (e.g., "/api/users/123")
    /// * `method` - HTTP method (e.g., "GET", "POST")
    ///
    /// # Example
    ///
    /// ```rust
    /// use rf_core::RequestContext;
    ///
    /// let ctx = RequestContext::new("/api/users", "POST");
    /// assert_eq!(ctx.path(), "/api/users");
    /// assert_eq!(ctx.method(), "POST");
    /// ```
    pub fn new(path: impl Into<String>, method: impl Into<String>) -> Self {
        Self {
            trace_id: Uuid::new_v4().to_string(),
            path: path.into(),
            method: method.into(),
            environment: Environment::detect(),
        }
    }

    /// Create a context with a specific trace ID (for testing or propagation)
    pub fn with_trace_id(
        path: impl Into<String>,
        method: impl Into<String>,
        trace_id: impl Into<String>,
    ) -> Self {
        Self {
            trace_id: trace_id.into(),
            path: path.into(),
            method: method.into(),
            environment: Environment::detect(),
        }
    }

    /// Get the trace ID
    ///
    /// The trace ID is unique per request and used for log correlation.
    pub fn trace_id(&self) -> &str {
        &self.trace_id
    }

    /// Get the request path
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Get the HTTP method
    pub fn method(&self) -> &str {
        &self.method
    }

    /// Get the environment
    pub fn environment(&self) -> Environment {
        self.environment
    }

    /// Check if running in development mode
    pub fn is_development(&self) -> bool {
        self.environment == Environment::Development
    }

    /// Check if running in staging mode
    pub fn is_staging(&self) -> bool {
        self.environment == Environment::Staging
    }

    /// Check if running in production mode
    pub fn is_production(&self) -> bool {
        self.environment == Environment::Production
    }

    #[cfg(feature = "axum")]
    pub(crate) fn suppress_debug(mut self) -> Self {
        if self.is_development() {
            self.environment = Environment::Production;
        }
        self
    }

    /// Create a context with a specific environment (useful for testing)
    pub fn with_environment(
        path: impl Into<String>,
        method: impl Into<String>,
        environment: Environment,
    ) -> Self {
        Self {
            trace_id: Uuid::new_v4().to_string(),
            path: path.into(),
            method: method.into(),
            environment,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_request_context_new() {
        let ctx = RequestContext::new("/api/users/123", "GET");

        assert_eq!(ctx.path(), "/api/users/123");
        assert_eq!(ctx.method(), "GET");
        assert!(!ctx.trace_id().is_empty());
    }

    #[test]
    fn test_request_context_with_trace_id() {
        let trace_id = "test-trace-123";
        let ctx = RequestContext::with_trace_id("/api/users", "POST", trace_id);

        assert_eq!(ctx.trace_id(), trace_id);
        assert_eq!(ctx.path(), "/api/users");
        assert_eq!(ctx.method(), "POST");
    }

    #[test]
    fn test_trace_id_is_unique() {
        let ctx1 = RequestContext::new("/api/users", "GET");
        let ctx2 = RequestContext::new("/api/users", "GET");

        assert_ne!(ctx1.trace_id(), ctx2.trace_id());
    }

    #[test]
    fn test_environment_detection_all() {
        for (name, expected) in [
            (Some("production"), Environment::Production),
            (Some("prod"), Environment::Production),
            (Some("staging"), Environment::Staging),
            (Some("stage"), Environment::Staging),
            (Some("development"), Environment::Development),
            (None, Environment::Development),
        ] {
            let environment = Environment::from_app_env(name);
            assert_eq!(environment, expected);
            let ctx = RequestContext {
                environment,
                ..RequestContext::new("/test", "GET")
            };
            assert_eq!(ctx.is_development(), expected == Environment::Development);
            assert_eq!(ctx.is_staging(), expected == Environment::Staging);
            assert_eq!(ctx.is_production(), expected == Environment::Production);
        }
    }
}
