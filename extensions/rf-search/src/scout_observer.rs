//! Attach Scout synchronization to a RustForge database transaction.

use std::{
    future::Future,
    marker::PhantomData,
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use rf_orm::DB;
use tokio::sync::{mpsc, oneshot};

use crate::{
    orm_integration::{OrmSearchHelper, SearchableOrmModel},
    Result, SearchDriver, SearchError,
};

/// An indexing observer for one model and named source connection.
#[derive(Clone)]
pub struct ScoutIndexer {
    source: Arc<str>,
    pending: mpsc::Sender<Change>,
}

struct Change {
    id: String,
    result: oneshot::Sender<Result<()>>,
}

/// Failure before a change could be registered with the transaction.
#[derive(Debug, thiserror::Error)]
pub enum ScheduleError {
    #[error("Scout observer is configured for source connection {expected}, not {actual}")]
    SourceMismatch { expected: String, actual: String },
    #[error("Scout requires a registered non-default source connection")]
    InvalidSource,
    #[error("Scout index capacity exceeds the worker queue limit")]
    Capacity,
    #[error("Scout index backlog is full")]
    Backpressure,
    #[error("Scout index worker is closed")]
    WorkerClosed,
    #[error("Scout index key is empty")]
    EmptyKey,
    #[error("could not register Scout after-commit observer: {0}")]
    Transaction(String),
}

/// A database mutation did not complete.
#[derive(Debug, thiserror::Error)]
pub enum MutationError {
    #[error(transparent)]
    Schedule(#[from] ScheduleError),
    #[error("Scout source transaction failed: {0}")]
    Database(String),
}

/// Result of observing the effect of a scheduled change.
#[derive(Debug, thiserror::Error)]
pub enum IndexCommitError {
    #[error("wait for Scout indexing after the outer transaction finishes")]
    ActiveTransaction,
    #[error("the source transaction or savepoint discarded the change")]
    Discarded,
    #[error("the Scout index worker stopped after commit")]
    WorkerStopped,
    #[error("Scout synchronization failed after commit")]
    Index(#[source] SearchError),
}

/// An application can check the indexing outcome independently of database commit.
#[must_use = "wait for the receipt after the transaction or handle errors through the worker"]
pub struct IndexCommit {
    published: Arc<AtomicBool>,
    result: oneshot::Receiver<Result<()>>,
}

impl IndexCommit {
    /// Wait for the index operation after the database transaction has finished.
    pub async fn wait(self) -> std::result::Result<(), IndexCommitError> {
        if DB::transaction_level() != 0 {
            return Err(IndexCommitError::ActiveTransaction);
        }
        match self.result.await {
            Ok(result) => result.map_err(IndexCommitError::Index),
            Err(_) if self.published.load(Ordering::Acquire) => {
                Err(IndexCommitError::WorkerStopped)
            }
            Err(_) => Err(IndexCommitError::Discarded),
        }
    }
}

/// Sequentially reload and synchronize committed records for a single index.
pub struct ScoutWorker<D, M, L> {
    source: Arc<str>,
    driver: Arc<D>,
    load: L,
    pending: mpsc::Receiver<Change>,
    model: PhantomData<fn() -> M>,
}

impl ScoutIndexer {
    /// Create an observer and its single consumer.
    ///
    /// The loader runs on the chosen source connection after commit. Load an
    /// optional current model by its stable key from the write connection.
    pub fn new<D, M, L, F>(
        driver: Arc<D>,
        source: impl Into<Arc<str>>,
        capacity: NonZeroUsize,
        load: L,
    ) -> std::result::Result<(Self, ScoutWorker<D, M, L>), ScheduleError>
    where
        D: SearchDriver,
        M: SearchableOrmModel,
        L: Fn(String) -> F,
        F: Future<Output = Result<Option<M>>>,
    {
        if capacity.get() > tokio::sync::Semaphore::MAX_PERMITS {
            return Err(ScheduleError::Capacity);
        }
        let source = source.into();
        if source.is_empty() || source.eq_ignore_ascii_case("default") {
            return Err(ScheduleError::InvalidSource);
        }
        let (pending, receiver) = mpsc::channel(capacity.get());
        Ok((
            Self {
                source: source.clone(),
                pending,
            },
            ScoutWorker {
                source,
                driver,
                load,
                pending: receiver,
                model: PhantomData,
            },
        ))
    }

    fn reserve(&self) -> std::result::Result<mpsc::OwnedPermit<Change>, ScheduleError> {
        let actual = DB::connection_name();
        if actual != *self.source {
            return Err(ScheduleError::SourceMismatch {
                expected: self.source.to_string(),
                actual,
            });
        }
        self.pending
            .clone()
            .try_reserve_owned()
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => ScheduleError::Backpressure,
                mpsc::error::TrySendError::Closed(_) => ScheduleError::WorkerClosed,
            })
    }

    /// Schedule an already identified write or deletion from the current source transaction.
    /// Register this from the transaction that persisted the model.
    pub fn sync_after_commit(
        &self,
        id: impl Into<String>,
    ) -> std::result::Result<IndexCommit, ScheduleError> {
        Self::register(self.reserve()?, id.into())
    }

    fn register(
        permit: mpsc::OwnedPermit<Change>,
        id: String,
    ) -> std::result::Result<IndexCommit, ScheduleError> {
        if id.is_empty() {
            return Err(ScheduleError::EmptyKey);
        }
        let (sender, result) = oneshot::channel();
        let published = Arc::new(AtomicBool::new(false));
        let signal = published.clone();
        DB::after_commit(move || {
            signal.store(true, Ordering::Release);
            permit.send(Change { id, result: sender });
        })
        .map_err(ScheduleError::Transaction)?;
        Ok(IndexCommit { published, result })
    }

    /// Run one save or delete and automatically schedule its stable key.
    ///
    /// The mutation returns its normal result and the affected model key.
    /// In an existing async facade transaction this uses a savepoint. A successful
    /// nested write stays subject to the outer transaction's outcome.
    pub async fn mutate<T, F, W>(
        &self,
        write: W,
    ) -> std::result::Result<(T, IndexCommit), MutationError>
    where
        W: FnOnce() -> F,
        F: Future<Output = std::result::Result<(T, String), String>>,
    {
        let permit = self.reserve()?;
        let operation = || async move {
            let (value, id) = write().await?;
            let receipt = Self::register(permit, id).map_err(|error| error.to_string())?;
            Ok((value, receipt))
        };
        let operation_result = if DB::transaction_level() == 0 {
            DB::transaction(operation).await
        } else {
            DB::savepoint(operation).await
        };
        operation_result.map_err(MutationError::Database)
    }
}

impl<D, M, L, F> ScoutWorker<D, M, L>
where
    D: SearchDriver,
    M: SearchableOrmModel,
    L: Fn(String) -> F,
    F: Future<Output = Result<Option<M>>>,
{
    /// Run until all observer handles are dropped and committed work is drained.
    ///
    /// The error callback receives failed operations even when the producer
    /// no longer holds its receipt. A failed update does not halt other jobs.
    pub async fn run(mut self, mut on_error: impl FnMut(&str, &SearchError)) {
        while let Some(change) = self.pending.recv().await {
            let result = self.reconcile(&change.id).await;
            if let Err(error) = &result {
                on_error(&change.id, error);
            }
            let _ = change.result.send(result);
        }
    }

    async fn reconcile(&self, id: &str) -> Result<()> {
        let model = DB::using(&self.source, || async {
            Ok((self.load)(id.to_owned()).await)
        })
        .await
        .map_err(SearchError::ConnectionError)??;
        match model {
            Some(model) if model.search_id() == id => {
                OrmSearchHelper::sync_model(self.driver.as_ref(), &model).await
            }
            Some(_) => Err(SearchError::IndexError(
                "Scout loader returned a different model key".into(),
            )),
            None => OrmSearchHelper::remove_from_index::<D, M>(self.driver.as_ref(), id).await,
        }
    }
}
