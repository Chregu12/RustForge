//! Attach routed pushes to the outermost DB facade commit. Dispatch failure
//! and database failure are distinct: retrying the write could duplicate it.
use crate::facade::prepare_dispatch;
use crate::{Job, JobMetadata, Jobs, QueueError};
use rf_orm::DB;
use tokio::sync::oneshot::{self, error::TryRecvError};

/// A single routed job scheduled with [Jobs::dispatch_after_commit].
#[must_use = "check the dispatch receipt after the transaction finishes"]
#[derive(Debug)]
pub struct CommitDispatch {
    id: String,
    result: oneshot::Receiver<Result<String, QueueError>>,
}

/// An unsuccessful or unfinished post-commit dispatch.
#[derive(Debug, thiserror::Error)]
pub enum CommitDispatchError {
    #[error("check this receipt after the outer transaction completes")]
    Pending,
    #[error("the transaction or savepoint did not commit")]
    Discarded,
    #[error("the queue rejected the job after commit")]
    Failed(#[source] QueueError),
}

impl CommitDispatch {
    /// The application job ID, assigned before the queue sees the job.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Consume the receipt to get the queue driver's returned ID. This never
    /// waits for the transaction, even if mistakenly called from inside it.
    pub fn into_result(mut self) -> Result<String, CommitDispatchError> {
        match self.result.try_recv() {
            Ok(result) => result.map_err(CommitDispatchError::Failed),
            Err(TryRecvError::Empty) => Err(CommitDispatchError::Pending),
            Err(TryRecvError::Closed) => Err(CommitDispatchError::Discarded),
        }
    }
}

impl Jobs {
    /// Serialize and resolve the destination now, then push once the outer
    /// DB facade transaction commits. Outside a transaction, push immediately.
    /// The receipt separates driver errors from the committed business write.
    /// For durable recovery across crashes use a transactional outbox.
    pub fn dispatch_after_commit<J: Job>(job: J) -> Result<CommitDispatch, QueueError> {
        schedule(&job)
    }
}

pub(super) fn schedule<J: Job>(job: &J) -> Result<CommitDispatch, QueueError> {
    let mut metadata = JobMetadata::new(job)?;
    let target = prepare_dispatch(&mut metadata, job.routing_groups(), job.connection(), None)?;
    let id = metadata.id.clone();
    let (send, result) = oneshot::channel();
    DB::after_commit(move || {
        let job_id = metadata.id.clone();
        let pushed = target.push_sync(metadata, None);
        if let Err(error) = &pushed {
            tracing::error!(%job_id, category = error.category(), "queue push failed after commit");
        }
        let _ = send.send(pushed);
    })
    .map_err(QueueError::ConfigError)?;
    Ok(CommitDispatch { id, result })
}
