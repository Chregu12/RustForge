//! Keep the driver's unique-key classification until an insert helper has
//! decided whether a scoped lookup is appropriate. Never parse error text.
#[derive(Debug)]
pub(in crate::facade) enum InsertError {
    Unique(String),
    Other(String),
}

impl InsertError {
    pub(in crate::facade) fn message(self) -> String {
        match self {
            Self::Unique(message) | Self::Other(message) => message,
        }
    }

    pub(in crate::facade) fn sqlx(
        error: sqlx::Error,
        describe: impl FnOnce(sqlx::Error) -> String,
    ) -> Self {
        if error
            .as_database_error()
            .is_some_and(|db| db.is_unique_violation())
        {
            Self::Unique(describe(error))
        } else {
            Self::Other(describe(error))
        }
    }
}

impl From<String> for InsertError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

#[cfg(feature = "sqlite")]
impl From<rusqlite::Error> for InsertError {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::ffi::{
            SQLITE_CONSTRAINT_PRIMARYKEY, SQLITE_CONSTRAINT_ROWID, SQLITE_CONSTRAINT_UNIQUE,
        };
        match &error {
            rusqlite::Error::SqliteFailure(code, _)
                if matches!(
                    code.extended_code,
                    SQLITE_CONSTRAINT_PRIMARYKEY
                        | SQLITE_CONSTRAINT_ROWID
                        | SQLITE_CONSTRAINT_UNIQUE
                ) =>
            {
                Self::Unique(error.to_string())
            }
            _ => Self::Other(error.to_string()),
        }
    }
}

impl From<sqlx::Error> for InsertError {
    fn from(error: sqlx::Error) -> Self {
        Self::sqlx(error, |e| e.to_string())
    }
}
