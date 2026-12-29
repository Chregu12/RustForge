use crate::{Result, SearchError};

// PostgreSQL parameter placeholders stand for values. SQL structure must be defined
// separately. Restrict and quote identifiers to preserve case and reserved words.
pub(crate) fn quote_identifier(name: &str) -> Result<String> {
    if name.is_empty()
        || name.len() > 63
        || name.as_bytes()[0].is_ascii_digit()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(SearchError::ConfigError(format!(
            "invalid SQL identifier: {name}"
        )));
    }
    Ok(format!(r#""{name}""#))
}
