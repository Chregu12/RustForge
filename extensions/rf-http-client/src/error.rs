//! Errors that do not retain URLs, credentials, bodies, or untrusted error chains.

use reqwest::StatusCode;
use thiserror::Error;

/// Error returned by the client. Use `anyhow::Error::downcast_ref` to inspect it.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ClientError {
    #[error("invalid HTTP client configuration")]
    ClientConfiguration,
    #[error("HTTP request falls outside the configured TLS client identity origin")]
    ClientIdentityOrigin,
    #[error("remote plaintext HTTP requires explicit transport opt-in")]
    RemoteCleartext,
    #[error("invalid HTTP retry configuration")]
    RetryConfiguration,
    #[error("invalid HTTP header")]
    InvalidHeader,
    #[error("could not encode HTTP request body")]
    Encode,
    #[error("could not build HTTP request")]
    Build,
    #[error("HTTP request middleware failed")]
    RequestMiddleware,
    #[error("HTTP response middleware failed")]
    ResponseMiddleware,
    #[error("HTTP error observer failed")]
    ErrorMiddleware,
    #[error("HTTP request timed out after {attempts} attempt(s)")]
    Timeout { attempts: u64 },
    #[error("HTTP transport failed after {attempts} attempt(s)")]
    Transport { attempts: u64 },
    #[error("could not read HTTP response body")]
    ResponseBody,
    #[error("HTTP response body exceeds the configured limit of {limit} bytes")]
    ResponseTooLarge { limit: usize },
    #[error("could not decode HTTP response body")]
    Decode,
    #[error("HTTP response status {0}")]
    Status(StatusCode),
    #[error("HTTP fake has no matching request rule")]
    StrayRequest,
    #[error("HTTP fake response sequence is exhausted")]
    FakeSequenceExhausted,
    #[error("HTTP fake state unavailable")]
    FakeState,
    #[error("HTTP batch task did not complete")]
    BatchTask,
}
