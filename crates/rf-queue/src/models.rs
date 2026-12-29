//! Restore Eloquent model identities within a job handler.

pub use rf_eloquent::{ModelReferences, RestoreModelsError};

impl From<RestoreModelsError> for crate::QueueError {
    fn from(error: RestoreModelsError) -> Self {
        use rf_eloquent::EagerLoadError;
        match error {
            RestoreModelsError::MissingModel(_) => Self::MissingModel,
            RestoreModelsError::Database(_)
            | RestoreModelsError::Relationship(EagerLoadError::DatabaseError(_)) => {
                Self::BackendError("Could not restore queued model references".into())
            }
            _ => Self::PermanentFailure(
                "Invalid queued model references or restoration policy".into(),
            ),
        }
    }
}
