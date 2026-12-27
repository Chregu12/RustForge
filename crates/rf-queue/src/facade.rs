//! Process-global queue facade for ergonomic background dispatch.
//!
//! This is the handle-free counterpart to
//! [`Job::dispatch`](crate::Job::dispatch). It mirrors the other RustForge
//! facades (`Mail`, `Cache`, `Storage`): a single process-global default
//! [`Queue`] is configured once (usually at boot) and jobs are then dispatched
//! from anywhere with no queue argument threaded through call sites:
//!
//! ```no_run
//! use rf_queue::{Jobs, MemoryQueue, Queue, QueueError, Job};
//! use async_trait::async_trait;
//! use serde::{Serialize, Deserialize};
//! use std::sync::Arc;
//!
//! #[derive(Serialize, Deserialize)]
//! struct SendInvoice { order_id: u64 }
//!
//! #[async_trait]
//! impl Job for SendInvoice {
//!     async fn handle(&self) -> Result<(), QueueError> { Ok(()) }
//!     fn job_type(&self) -> &'static str { "send_invoice" }
//! }
//!
//! // Configure the global default queue once at boot.
//! Jobs::set_queue(Arc::new(MemoryQueue::new()) as Arc<dyn Queue>);
//!
//! // Dispatch from anywhere — no queue handle, no raw block_on.
//! SendInvoice { order_id: 42 }.dispatch_now().unwrap();
//! // or, equivalently:
//! Jobs::dispatch(SendInvoice { order_id: 43 }).unwrap();
//! ```
//!
//! In async code, call [`Jobs::dispatch_async`] or [`Jobs::dispatch_later_async`].
//!
//! Synchronous dispatch runs the enqueue on a dedicated runtime thread via
//! [`AsyncBridge`]. The caller waits for that enqueue to finish. An awaited
//! dispatch keeps the caller's runtime free to run tasks such as database pool
//! maintenance.

use crate::error::QueueError;
use crate::fake::JobsFake;
use crate::job::{Job, JobMetadata};
use crate::memory::MemoryQueue;
use crate::queue::Queue;
use once_cell::sync::Lazy;
use rf_async_bridge::AsyncBridge;
use std::any::type_name;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

const DEFAULT_CONNECTION: &str = "default";
const DEFAULT_QUEUE: &str = "default";

struct Destination {
    queue: Option<String>,
    connection: Option<String>,
}

struct QueueRegistry {
    default: Arc<dyn Queue>,
    connections: HashMap<String, Arc<dyn Queue>>,
    routes: HashMap<&'static str, Destination>,
    groups: HashMap<String, Destination>,
    forwards: HashMap<String, Destination>,
}

impl QueueRegistry {
    fn connection(&self, name: &str) -> Result<Arc<dyn Queue>, QueueError> {
        if name == DEFAULT_CONNECTION {
            return Ok(self.default.clone());
        }
        self.connections
            .get(name)
            .cloned()
            .ok_or_else(|| QueueError::ConfigError(format!("Unknown queue connection: {name}")))
    }

    fn destination(
        &self,
        queue: Option<&str>,
        connection: Option<&str>,
    ) -> Result<Destination, QueueError> {
        if queue.is_none() && connection.is_none() {
            return Err(QueueError::ConfigError(
                "Specify a destination queue or connection".into(),
            ));
        }
        if let Some(queue) = queue {
            validate_queue_name(queue)?;
        }
        if let Some(connection) = connection {
            self.connection(connection)?;
        }
        Ok(Destination {
            queue: queue.map(str::to_owned),
            connection: connection.map(str::to_owned),
        })
    }
}

static REGISTRY: Lazy<RwLock<QueueRegistry>> = Lazy::new(|| {
    RwLock::new(QueueRegistry {
        default: Arc::new(MemoryQueue::new()),
        connections: HashMap::new(),
        routes: HashMap::new(),
        groups: HashMap::new(),
        forwards: HashMap::new(),
    })
});

/// One shared, deadlock-safe bridge for synchronous dispatch and queue operations.
static BRIDGE: Lazy<AsyncBridge> = Lazy::new(AsyncBridge::new);

pub(crate) fn shared_bridge() -> &'static AsyncBridge {
    &BRIDGE
}

/// Install the process-global default queue used by the handle-free dispatch API.
/// Call this once at application boot. Subsequent calls replace the default.
pub fn set_default_queue(queue: Arc<dyn Queue>) {
    let previous = std::mem::replace(
        &mut REGISTRY
            .write()
            .expect("rf-queue registry lock poisoned")
            .default,
        queue,
    );
    drop(previous);
}

/// Get the process-global default driver, an in-memory queue until configured.
pub fn default_queue() -> Arc<dyn Queue> {
    REGISTRY
        .read()
        .expect("rf-queue registry lock poisoned")
        .default
        .clone()
}

/// Push onto the configured route, falling back to the default connection.
pub(crate) fn push_to_default(
    metadata: JobMetadata,
    groups: &[&str],
    connection: Option<&str>,
) -> Result<String, QueueError> {
    push_routed(metadata, groups, connection, None, None)
}

fn push_routed(
    mut metadata: JobMetadata,
    groups: &[&str],
    connection: Option<&str>,
    queue: Option<&str>,
    delay: Option<Duration>,
) -> Result<String, QueueError> {
    prepare_dispatch(&mut metadata, groups, connection, queue)?.push_sync(metadata, delay)
}

pub(crate) enum DispatchTarget {
    Queue(Arc<dyn Queue>),
    Fake {
        recorder: JobsFake,
        connection: String,
    },
}

impl DispatchTarget {
    pub(crate) async fn push(
        self,
        metadata: JobMetadata,
        delay: Option<Duration>,
    ) -> Result<String, QueueError> {
        match self {
            Self::Queue(queue) => queue.push(metadata).await,
            Self::Fake {
                recorder,
                connection,
            } => Ok(recorder.record(connection, metadata, delay)),
        }
    }

    pub(crate) fn push_sync(
        self,
        metadata: JobMetadata,
        delay: Option<Duration>,
    ) -> Result<String, QueueError> {
        match self {
            Self::Fake {
                recorder,
                connection,
            } => Ok(recorder.record(connection, metadata, delay)),
            Self::Queue(_) => shared_bridge().block_on(self.push(metadata, delay)),
        }
    }
}

pub(crate) fn prepare_dispatch(
    metadata: &mut JobMetadata,
    groups: &[&str],
    explicit_connection: Option<&str>,
    queue_override: Option<&str>,
) -> Result<DispatchTarget, QueueError> {
    let registry = REGISTRY.read().expect("rf-queue registry lock poisoned");
    let route = registry
        .routes
        .get(metadata.handler_key.as_str())
        .or_else(|| groups.iter().find_map(|group| registry.groups.get(*group)));
    if let Some(name) = queue_override {
        validate_queue_name(name)?;
        metadata.queue = name.to_owned();
    } else if metadata.queue == DEFAULT_QUEUE {
        if let Some(queue) = route.and_then(|route| route.queue.as_ref()) {
            metadata.queue.clone_from(queue);
        }
    }
    let forwarding = registry.forwards.get(&metadata.queue);
    if let Some(queue) = forwarding.and_then(|destination| destination.queue.as_ref()) {
        metadata.queue.clone_from(queue);
    }
    let name = explicit_connection
        .or_else(|| forwarding.and_then(|destination| destination.connection.as_deref()))
        .or_else(|| route.and_then(|route| route.connection.as_deref()))
        .unwrap_or(DEFAULT_CONNECTION);
    let queue = registry.connection(name)?;
    Ok(match JobsFake::current() {
        Some(recorder) => DispatchTarget::Fake {
            recorder,
            connection: name.to_owned(),
        },
        None => DispatchTarget::Queue(queue),
    })
}

pub(crate) fn validate_queue_name(name: &str) -> Result<(), QueueError> {
    if name.trim().is_empty() {
        return Err(QueueError::ConfigError(
            "Queue name must not be empty".into(),
        ));
    }
    Ok(())
}

/// Laravel-style global facade for background dispatch and routing by job type.
pub struct Jobs;

impl Jobs {
    /// Jobs currently in the ready queue, excluding delayed and reserved jobs.
    /// Uses the default connection. Use [`Self::connection`] for other stores.
    pub async fn pending_size(queue: &str) -> Result<usize, QueueError> {
        Self::queue().pending_size(queue).await
    }

    /// Jobs held for delayed delivery.
    /// Uses the default connection. Use [`Self::connection`] for other stores.
    pub async fn delayed_size(queue: &str) -> Result<usize, QueueError> {
        Self::queue().delayed_size(queue).await
    }

    /// Jobs currently held by workers, including unrecovered leases.
    /// Uses the default connection. Use [`Self::connection`] for other stores.
    pub async fn reserved_size(queue: &str) -> Result<usize, QueueError> {
        Self::queue().reserved_size(queue).await
    }

    /// Creation time of the oldest ready job. Empty queues return None.
    /// Uses the default connection. Use [`Self::connection`] for other stores.
    pub async fn creation_time_of_oldest_pending_job(
        queue: &str,
    ) -> Result<Option<time::OffsetDateTime>, QueueError> {
        Self::queue()
            .creation_time_of_oldest_pending_job(queue)
            .await
    }

    /// Install the process-global default queue.
    pub fn set_queue(queue: Arc<dyn Queue>) {
        set_default_queue(queue);
    }

    /// Get the process-global default queue to configure a worker.
    pub fn queue() -> Arc<dyn Queue> {
        default_queue()
    }

    /// Register a named driver at application startup.
    pub fn register_connection(
        name: impl Into<String>,
        queue: Arc<dyn Queue>,
    ) -> Result<(), QueueError> {
        let name = name.into();
        if name.trim().is_empty() || name == DEFAULT_CONNECTION {
            return Err(QueueError::ConfigError(
                "Use a non-empty connection name other than default".into(),
            ));
        }
        let previous = REGISTRY
            .write()
            .expect("rf-queue registry lock poisoned")
            .connections
            .insert(name, queue);
        drop(previous);
        Ok(())
    }

    /// Get a named driver to configure a worker. Use `default` for the default driver.
    pub fn connection(name: &str) -> Result<Arc<dyn Queue>, QueueError> {
        REGISTRY
            .read()
            .expect("rf-queue registry lock poisoned")
            .connection(name)
    }

    /// Route global dispatches of this job type to a queue on the default connection.
    pub fn route<J: Job>(queue: impl Into<String>) -> Result<(), QueueError> {
        Self::set_type_route::<J>(Some(queue.into()), None)
    }

    /// Route global dispatches of this job type to a queue on a named connection.
    pub fn route_to<J: Job>(
        queue: impl Into<String>,
        connection: impl Into<String>,
    ) -> Result<(), QueueError> {
        Self::set_type_route::<J>(Some(queue.into()), Some(connection.into()))
    }

    /// Route this job type to a connection while keeping the job's queue name.
    pub fn route_connection<J: Job>(connection: impl Into<String>) -> Result<(), QueueError> {
        Self::set_type_route::<J>(None, Some(connection.into()))
    }

    fn set_type_route<J: Job>(
        queue: Option<String>,
        connection: Option<String>,
    ) -> Result<(), QueueError> {
        let mut registry = REGISTRY.write().expect("rf-queue registry lock poisoned");
        let route = registry.destination(queue.as_deref(), connection.as_deref())?;
        registry.routes.insert(type_name::<J>(), route);
        Ok(())
    }

    /// Route jobs that declare this group via [`Job::routing_groups`].
    ///
    /// A concrete type route takes precedence, followed by the first registered
    /// group in the job's declared order.
    pub fn route_group(
        group: &str,
        queue: Option<&str>,
        connection: Option<&str>,
    ) -> Result<(), QueueError> {
        if group.trim().is_empty() {
            return Err(QueueError::ConfigError(
                "Job group must not be empty".into(),
            ));
        }
        let mut registry = REGISTRY.write().expect("rf-queue registry lock poisoned");
        let route = registry.destination(queue, connection)?;
        registry.groups.insert(group.to_owned(), route);
        Ok(())
    }

    /// Forward new dispatches targeting a queue to another queue or connection.
    ///
    /// Forwarding is resolved once. Explicit dispatch connections take precedence
    /// over forwarded connections. Pending jobs remain on their original queue.
    pub fn forward(
        from_queue: &str,
        to_queue: Option<&str>,
        connection: Option<&str>,
    ) -> Result<(), QueueError> {
        validate_queue_name(from_queue)?;
        let mut registry = REGISTRY.write().expect("rf-queue registry lock poisoned");
        let destination = registry.destination(to_queue, connection)?;
        registry.forwards.insert(from_queue.to_owned(), destination);
        Ok(())
    }

    /// Dispatch using the job's route or the global default connection.
    /// Synchronous and safe to call from inside or outside a Tokio runtime.
    pub fn dispatch<J: Job>(job: J) -> Result<String, QueueError> {
        push_to_default(
            JobMetadata::new(&job)?,
            job.routing_groups(),
            job.connection(),
        )
    }

    /// Enqueue directly on the caller's runtime. An explicit queue overrides
    /// the job's queue and still follows connection routing and forwarding.
    pub async fn enqueue<J: Job>(
        job: J,
        queue: Option<&str>,
        delay: Duration,
    ) -> Result<String, QueueError> {
        let mut metadata = if delay.is_zero() {
            JobMetadata::new(&job)?
        } else {
            JobMetadata::new_delayed(&job, delay)?
        };
        let target =
            prepare_dispatch(&mut metadata, job.routing_groups(), job.connection(), queue)?;
        target
            .push(metadata, (!delay.is_zero()).then_some(delay))
            .await
    }

    /// Dispatch a delayed job using the job's route or the default connection.
    pub fn dispatch_later<J: Job>(job: J, delay: Duration) -> Result<String, QueueError> {
        push_routed(
            JobMetadata::new_delayed(&job, delay)?,
            job.routing_groups(),
            job.connection(),
            None,
            Some(delay),
        )
    }

    /// Dispatch to an explicit connection and queue, overriding the job's route.
    pub fn dispatch_on<J: Job>(
        job: J,
        connection: &str,
        queue: &str,
    ) -> Result<String, QueueError> {
        push_routed(
            JobMetadata::new(&job)?,
            &[],
            Some(connection),
            Some(queue),
            None,
        )
    }

    /// Dispatch a delayed job to an explicit connection and queue.
    pub fn dispatch_later_on<J: Job>(
        job: J,
        delay: Duration,
        connection: &str,
        queue: &str,
    ) -> Result<String, QueueError> {
        push_routed(
            JobMetadata::new_delayed(&job, delay)?,
            &[],
            Some(connection),
            Some(queue),
            Some(delay),
        )
    }

    /// Dispatch asynchronously to an explicit connection and queue. With no
    /// delay override the job's configured dispatch delay applies.
    pub async fn enqueue_on<J: Job>(
        job: J,
        connection: &str,
        queue: &str,
        delay: Option<Duration>,
    ) -> Result<String, QueueError> {
        let mut metadata = match delay {
            Some(delay) => JobMetadata::new_delayed(&job, delay)?,
            None => JobMetadata::new(&job)?,
        };
        let target = prepare_dispatch(&mut metadata, &[], Some(connection), Some(queue))?;
        target.push(metadata, delay).await
    }

    /// Enqueue a job without blocking the caller's async runtime.
    pub async fn dispatch_async<J: Job>(job: J) -> Result<String, QueueError> {
        Self::enqueue(job, None, Duration::ZERO).await
    }

    /// Schedule a job without blocking the caller's async runtime.
    pub async fn dispatch_later_async<J: Job>(
        job: J,
        delay: Duration,
    ) -> Result<String, QueueError> {
        let mut metadata = JobMetadata::new_delayed(&job, delay)?;
        let target = prepare_dispatch(&mut metadata, job.routing_groups(), job.connection(), None)?;
        target.push(metadata, Some(delay)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde::{Deserialize, Serialize};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    static RUNS: AtomicUsize = AtomicUsize::new(0);
    static LAST: Mutex<String> = Mutex::new(String::new());

    #[derive(Serialize, Deserialize, Clone)]
    struct FacadeJob {
        msg: String,
    }

    #[async_trait]
    impl Job for FacadeJob {
        async fn handle(&self) -> Result<(), QueueError> {
            RUNS.fetch_add(1, Ordering::SeqCst);
            *LAST.lock().unwrap() = self.msg.clone();
            Ok(())
        }
        fn job_type(&self) -> &'static str {
            "facade_job"
        }
    }

    #[test]
    fn dispatch_now_uses_global_queue_no_handle() {
        RUNS.store(0, Ordering::SeqCst);
        let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
        Jobs::set_queue(Arc::clone(&queue));

        // No queue handle threaded here — the facade uses the global default.
        FacadeJob {
            msg: "hello".into(),
        }
        .dispatch_now()
        .unwrap();
        Jobs::dispatch(FacadeJob {
            msg: "world".into(),
        })
        .unwrap();

        // Both landed on the SAME global queue.
        let bridge = AsyncBridge::new();
        let size = bridge.block_on({
            let q = Arc::clone(&queue);
            async move { q.size("default").await.unwrap() }
        });
        assert_eq!(size, 2, "both jobs enqueued on the global default queue");

        // Drain via a worker and prove handle() actually ran.
        let worker = crate::Worker::new(Arc::clone(&queue)).register::<FacadeJob>();
        bridge.block_on(async move {
            assert!(worker.work_once().await.unwrap());
            assert!(worker.work_once().await.unwrap());
            assert!(!worker.work_once().await.unwrap());
        });
        assert_eq!(RUNS.load(Ordering::SeqCst), 2, "both job bodies executed");
        assert_eq!(
            &*LAST.lock().unwrap(),
            "world",
            "last payload round-tripped"
        );
    }
}
