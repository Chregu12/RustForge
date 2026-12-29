use thiserror::Error;

#[derive(Error, Debug)]
pub enum AuthorizationError {
    #[error("Unauthorized: {0}")]
    Unauthorized(String),

    #[error("Action not allowed: {0}")]
    Forbidden(String),

    #[error("Resource not found")]
    NotFound,

    #[error("Policy not found: {0}")]
    PolicyNotFound(String),

    #[error("Gate not found: {0}")]
    GateNotFound(String),

    #[error("Invalid ability: {0}")]
    InvalidAbility(String),
}

pub type AuthorizationResult<T> = Result<T, AuthorizationError>;

/// An explicit authorization outcome. Hooks use `None` to defer to another check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
    DenyAsNotFound,
}

impl From<bool> for Decision {
    fn from(allowed: bool) -> Self {
        if allowed {
            Self::Allow
        } else {
            Self::Deny
        }
    }
}

impl Decision {
    pub fn is_allowed(self) -> bool {
        self == Self::Allow
    }

    pub fn authorize(self, ability: &str) -> AuthorizationResult<()> {
        match self {
            Self::Allow => Ok(()),
            Self::Deny => Err(AuthorizationError::Forbidden(format!(
                "Action '{ability}' is not authorized"
            ))),
            Self::DenyAsNotFound => Err(AuthorizationError::NotFound),
        }
    }
}
