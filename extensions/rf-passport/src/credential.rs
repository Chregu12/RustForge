use crate::{PassportError, PassportResult};
use chrono::{DateTime, TimeDelta, Utc};
use sha2::{Digest, Sha256};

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

pub(crate) fn expires_at(seconds: i64) -> PassportResult<DateTime<Utc>> {
    TimeDelta::try_seconds(seconds)
        .filter(|duration| *duration > TimeDelta::zero())
        .and_then(|duration| Utc::now().checked_add_signed(duration))
        .ok_or_else(|| PassportError::ConfigurationError("Invalid OAuth lifetime".into()))
}
