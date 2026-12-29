use crate::ClientError;
use reqwest::header::{HeaderName, HeaderValue};

pub(crate) fn parse_header(
    name: &str,
    value: &str,
) -> Result<(HeaderName, HeaderValue), ClientError> {
    let name = HeaderName::try_from(name).map_err(|_| ClientError::InvalidHeader)?;
    let mut value = HeaderValue::from_str(value).map_err(|_| ClientError::InvalidHeader)?;
    value.set_sensitive(true);
    Ok((name, value))
}
