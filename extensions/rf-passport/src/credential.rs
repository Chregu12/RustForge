use crate::{PassportError, PassportResult};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};

pub(crate) fn digest(credential: &str) -> String {
    hex::encode(Sha256::digest(credential.as_bytes()))
}

pub(crate) fn credential_id(credential: &str) -> Option<String> {
    (credential.len() == 80 && credential.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .then(|| digest(credential))
}

// Management APIs accept a returned credential or a stored, non-credential ID.
pub(crate) fn management_id(value: &str) -> String {
    credential_id(value).unwrap_or_else(|| value.to_owned())
}

pub(crate) fn expires_at(seconds: i64) -> PassportResult<OffsetDateTime> {
    (seconds > 0)
        .then(|| OffsetDateTime::now_utc().checked_add(Duration::seconds(seconds)))
        .flatten()
        .ok_or_else(|| PassportError::ConfigurationError("Invalid OAuth lifetime".into()))
}
