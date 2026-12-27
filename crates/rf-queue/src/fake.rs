use crate::{Job, JobMetadata, Jobs, QueueError};
use std::{
    any::type_name,
    fmt,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

tokio::task_local! {
    static ACTIVE: JobsFake;
}

/// A dispatch recorded by a scoped [`JobsFake`].
#[derive(Clone)]
pub struct RecordedJob {
    connection: String,
    metadata: JobMetadata,
    delay: Option<Duration>,
}

impl RecordedJob {
    /// The resolved driver name, including `default` for the default driver.
    pub fn connection(&self) -> &str {
        &self.connection
    }

    /// The routed queue and the job metadata, including its serialized payload.
    pub fn metadata(&self) -> &JobMetadata {
        &self.metadata
    }

    /// The requested delay. Immediate jobs have no delay.
    pub fn delay(&self) -> Option<Duration> {
        self.delay
    }

    /// Decode the payload when the concrete Rust job type matches.
    ///
    /// Errors contain no payload content.
    pub fn job<J: Job>(&self) -> Result<J, QueueError> {
        if !self.is::<J>() {
            return Err(QueueError::DeserializationError(
                "Recorded job has a different type".into(),
            ));
        }
        self.metadata
            .deserialize()
            .map_err(|_| QueueError::DeserializationError("Could not decode recorded job".into()))
    }

    fn is<J: Job>(&self) -> bool {
        self.metadata.handler_key == type_name::<J>()
    }
}

impl fmt::Debug for RecordedJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordedJob")
            .field("handler_key", &self.metadata.handler_key)
            .field("delayed", &self.delay.is_some())
            .finish_non_exhaustive()
    }
}

/// An isolated recorder for the handle-free [`Jobs`] dispatch methods.
#[derive(Clone, Default)]
pub struct JobsFake {
    records: Arc<Mutex<Vec<RecordedJob>>>,
}

impl Jobs {
    /// Create a recorder. Dispatch interception is active only in its scopes.
    pub fn fake() -> JobsFake {
        JobsFake::default()
    }
}

impl JobsFake {
    /// Intercept dispatches while polling this future.
    ///
    /// Nested scopes restore their parent. A separately spawned Tokio task
    /// must opt in explicitly, for example with a clone of this recorder.
    pub async fn scope<F: Future>(&self, future: F) -> F::Output {
        ACTIVE.scope(self.clone(), future).await
    }

    /// Intercept dispatches while executing this synchronous closure.
    ///
    /// When returning a future from this closure, use [`Self::scope`] when
    /// polling that future. Scopes are restored even during unwinding.
    pub fn scope_sync<T>(&self, run: impl FnOnce() -> T) -> T {
        ACTIVE.sync_scope(self.clone(), run)
    }

    /// Snapshot all recordings so far, in recording order.
    pub fn recorded(&self) -> Vec<RecordedJob> {
        self.records.lock().unwrap().clone()
    }

    /// Snapshot recordings of the concrete job type.
    pub fn pushed<J: Job>(&self) -> Vec<RecordedJob> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|job| job.is::<J>())
            .cloned()
            .collect()
    }

    /// Assert that at least one matching job of this type was pushed.
    #[track_caller]
    pub fn assert_pushed<J: Job>(&self) {
        self.assert_pushed_where::<J>(|_| true);
    }

    /// Assert that this type was pushed to the resolved connection and queue.
    #[track_caller]
    pub fn assert_pushed_on<J: Job>(&self, connection: &str, queue: &str) {
        self.assert_pushed_where::<J>(|record| {
            record.connection() == connection && record.metadata().queue == queue
        });
    }

    /// Assert that at least one recording of this type satisfies the predicate.
    #[track_caller]
    pub fn assert_pushed_where<J: Job>(&self, matches: impl FnMut(&RecordedJob) -> bool) {
        assert!(
            self.pushed::<J>().iter().any(matches),
            "no recorded job of type {} matched",
            type_name::<J>(),
        );
    }

    /// Assert the number of recorded pushes of this type.
    #[track_caller]
    pub fn assert_pushed_count<J: Job>(&self, expected: usize) {
        let count = self
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|job| job.is::<J>())
            .count();
        assert_eq!(
            count,
            expected,
            "recorded jobs of type {}",
            type_name::<J>()
        );
    }

    /// Assert that this type was never pushed.
    #[track_caller]
    pub fn assert_not_pushed<J: Job>(&self) {
        self.assert_pushed_count::<J>(0);
    }

    /// Assert that no job was pushed to this recorder.
    #[track_caller]
    pub fn assert_nothing_pushed(&self) {
        let count = self.records.lock().unwrap().len();
        assert_eq!(count, 0, "recorded jobs");
    }

    pub(crate) fn current() -> Option<Self> {
        ACTIVE.try_with(Clone::clone).ok()
    }

    pub(crate) fn record(
        &self,
        connection: String,
        metadata: JobMetadata,
        delay: Option<Duration>,
    ) -> String {
        let id = metadata.id.clone();
        self.records.lock().unwrap().push(RecordedJob {
            connection,
            metadata,
            delay,
        });
        id
    }
}
