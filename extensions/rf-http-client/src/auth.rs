//! Authentication helpers

use crate::headers::parse_header;
use base64::Engine;
use reqwest::header::{HeaderMap, AUTHORIZATION};
use std::fmt;

#[derive(Clone)]
pub enum AuthType {
    Bearer(String),
    Basic { username: String, password: String },
    Custom { header: String, value: String },
}

impl fmt::Debug for AuthType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bearer(_) => "Bearer([redacted])",
            Self::Basic { .. } => "Basic([redacted])",
            Self::Custom { .. } => "Custom([redacted])",
        })
    }
}

/// Authentication configuration
#[derive(Debug, Clone)]
pub struct Auth {
    pub auth_type: AuthType,
}

impl Auth {
    pub fn new(auth_type: AuthType) -> Self {
        Self { auth_type }
    }

    pub fn bearer(token: impl Into<String>) -> Self {
        Self::new(AuthType::Bearer(token.into()))
    }

    pub fn basic(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self::new(AuthType::Basic {
            username: username.into(),
            password: password.into(),
        })
    }

    pub fn custom(header: impl Into<String>, value: impl Into<String>) -> Self {
        Self::new(AuthType::Custom {
            header: header.into(),
            value: value.into(),
        })
    }

    pub fn apply(
        &self,
        request: reqwest::RequestBuilder,
    ) -> anyhow::Result<reqwest::RequestBuilder> {
        let (name, value) = match &self.auth_type {
            AuthType::Bearer(token) => {
                parse_header(AUTHORIZATION.as_str(), &format!("Bearer {token}"))?
            }
            AuthType::Basic { username, password } => {
                let credentials = format!("{username}:{password}");
                let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
                parse_header(AUTHORIZATION.as_str(), &format!("Basic {encoded}"))?
            }
            AuthType::Custom { header, value } => parse_header(header, value)?,
        };
        let mut headers = HeaderMap::new();
        headers.insert(name, value);
        Ok(request.headers(headers))
    }
}
