//! Runtime adapters for jobs, typed events, structured logging, notifications,
//! source transactions, and actual template rendering.

use std::{
    future::Future,
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};

use rf_events::{Event, EventDispatcher, EventResult};
use rf_jobs::{BatchState, BatchStatus, JobBatch, QueueError, QueueManager};
use rf_notifications::{Channel, DeliveryReport, Notifiable, Notification, Notifier};
use rf_orm::{ModelEvent, DB};
use rf_view::{Context, ViewEngine, ViewResult};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tracing::{Level, Subscriber};
use tracing_subscriber::{layer::Context as LayerContext, Layer};
use uuid::Uuid;

use crate::{Entry, EntryType, Telescope};

/// Bounded nonblocking instrumentation for synchronous extension points.
#[derive(Clone)]
pub struct RuntimeSink {
    telescope: Telescope,
    tx: mpsc::Sender<Entry>,
    dropped: Arc<AtomicU64>,
}

/// Drives storage for a `RuntimeSink`. Run this in an application-owned task.
pub struct RuntimeWriter {
    telescope: Telescope,
    rx: mpsc::Receiver<Entry>,
}

impl RuntimeWriter {
    /// Stop accepting on shutdown and flush the already accepted records.
    pub async fn run_until(mut self, shutdown: impl Future<Output = ()>) {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => {
                    self.rx.close();
                    while let Some(entry) = self.rx.recv().await {
                        self.telescope.storage().store(entry).await;
                    }
                    return;
                }
                entry = self.rx.recv() => match entry {
                    Some(entry) => self.telescope.storage().store(entry).await,
                    None => return,
                }
            }
        }
    }
}

fn safe_label(label: &str) -> bool {
    (1..=128).contains(&label.len())
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
}

fn entry(kind: EntryType, label: &'static str, data: Value) -> Option<Entry> {
    safe_label(label).then(|| Entry::new(kind, data).with_tag(label))
}

impl RuntimeSink {
    fn submit(&self, entry: Option<Entry>) {
        if !self.telescope.is_enabled() {
            return;
        }
        if let Some(entry) = entry {
            if self.tx.try_send(entry).is_err() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Number of observations rejected because the buffer was full or closed.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Measure a real render while leaving its output and errors with the caller.
    /// The label is an application template identifier, kept separate from input data.
    pub fn render_view(
        &self,
        label: &'static str,
        template: &str,
        context: &Context,
    ) -> ViewResult<String> {
        let started = Instant::now();
        let result = ViewEngine::render(template, context);
        self.submit(entry(
            EntryType::View,
            label,
            json!({
                "template":label, "status":if result.is_ok() { "succeeded" } else { "failed" },
                "duration_ms":started.elapsed().as_secs_f64() * 1_000.0,
            }),
        ));
        result
    }

    /// Schedule metadata for a successful ORM facade commit. A rolled-back
    /// transaction or savepoint drops its callback.
    pub fn model_after_commit(
        &self,
        model: &'static str,
        operation: ModelEvent,
    ) -> Result<(), String> {
        let operation = match operation {
            ModelEvent::Created => "created",
            ModelEvent::Updated => "updated",
            ModelEvent::Deleted => "deleted",
            ModelEvent::Saved => "saved",
            ModelEvent::Creating
            | ModelEvent::Updating
            | ModelEvent::Deleting
            | ModelEvent::Saving => return Err("expected a completed model operation".into()),
        };
        if !self.telescope.is_enabled() || !safe_label(model) {
            return Ok(());
        }
        let sink = self.clone();
        DB::after_commit(move || {
            sink.submit(entry(
                EntryType::Model,
                model,
                json!({
                    "model":model, "operation":operation, "status":"committed",
                }),
            ));
        })
    }

    /// Record a development dump's JSON shape. Values, field names and raw
    /// strings remain in the caller's process.
    pub fn inspect_json(&self, label: &'static str, value: &Value) {
        let (kind, items) = match value {
            Value::Null => ("null", None),
            Value::Bool(_) => ("boolean", None),
            Value::Number(_) => ("number", None),
            Value::String(_) => ("string", None),
            Value::Array(items) => ("array", Some(items.len())),
            Value::Object(items) => ("object", Some(items.len())),
        };
        self.submit(entry(
            EntryType::Dump,
            label,
            json!({"label":label,"kind":kind,"items":items}),
        ));
    }

    /// Install an allowlisted tracing layer. It reads only static target and
    /// level metadata from enabled events.
    pub fn log_layer(&self, minimum: Level, targets: Vec<&'static str>) -> LogWatcher {
        LogWatcher {
            sink: self.clone(),
            minimum,
            targets,
        }
    }
}

pub struct LogWatcher {
    sink: RuntimeSink,
    minimum: Level,
    targets: Vec<&'static str>,
}

impl<S: Subscriber> Layer<S> for LogWatcher {
    fn on_event(&self, event: &tracing::Event<'_>, _: LayerContext<'_, S>) {
        let metadata = event.metadata();
        let target = metadata.target();
        if metadata.level() > &self.minimum || !self.targets.contains(&target) {
            return;
        }
        self.sink.submit(entry(
            EntryType::Log,
            target,
            json!({
                "target":target, "level":metadata.level().as_str(),
            }),
        ));
    }
}

impl Telescope {
    pub fn runtime_events(
        &self,
        capacity: NonZeroUsize,
    ) -> anyhow::Result<(RuntimeSink, RuntimeWriter)> {
        anyhow::ensure!(
            capacity.get() <= 10_000,
            "Telescope runtime buffer exceeds 10000"
        );
        let (tx, rx) = mpsc::channel(capacity.get());
        Ok((
            RuntimeSink {
                telescope: self.clone(),
                tx,
                dropped: Arc::new(AtomicU64::new(0)),
            },
            RuntimeWriter {
                telescope: self.clone(),
                rx,
            },
        ))
    }

    /// Dispatch a typed application event and record the dispatch's outcome.
    pub async fn dispatch_event<E: Event>(
        &self,
        dispatcher: &EventDispatcher,
        event: E,
    ) -> EventResult<()> {
        let name = event.name();
        let started = Instant::now();
        let result = dispatcher.dispatch(event).await;
        self.record_runtime(entry(
            EntryType::Event,
            name,
            json!({
                "event":name, "status":if result.is_ok() { "succeeded" } else { "failed" },
                "duration_ms":started.elapsed().as_secs_f64() * 1_000.0,
            }),
        ))
        .await;
        result
    }

    /// Dispatch through the real notification service and retain channel outcomes.
    pub async fn notify(
        &self,
        label: &'static str,
        notifier: &Notifier,
        notification: &dyn Notification,
        recipient: &dyn Notifiable,
    ) -> DeliveryReport {
        let started = Instant::now();
        let report = notifier.send_report(notification, recipient).await;
        let delivered = report.delivered.iter().map(channel).collect::<Vec<_>>();
        let failed = report
            .failed
            .iter()
            .map(|(kind, _)| channel(kind))
            .collect::<Vec<_>>();
        self.record_runtime(entry(EntryType::Notification, label, json!({
            "notification":label, "status":if report.is_success() { "succeeded" } else { "failed" },
            "delivered":delivered, "failed_channels":failed, "duration_ms":started.elapsed().as_secs_f64() * 1_000.0,
        }))).await;
        report
    }

    /// Submit a real job batch, then record its first observable Redis state.
    /// Reading telemetry cannot turn a successful dispatch into a failed dispatch.
    pub async fn dispatch_batch(
        &self,
        label: &'static str,
        batch: JobBatch,
        queue: &QueueManager,
    ) -> Result<Uuid, QueueError> {
        let id = batch.id();
        match batch.dispatch(queue).await {
            Ok(id) => {
                if self.is_enabled() && self.refresh_batch(label, queue, id).await.is_err() {
                    self.record_runtime(entry(EntryType::Batch, label, json!({
                        "label":label, "batch_id":id, "status":"dispatched", "snapshot_available":false,
                    }))).await;
                }
                Ok(id)
            }
            Err(error) => {
                self.record_runtime(entry(
                    EntryType::Batch,
                    label,
                    json!({
                        "label":label, "batch_id":id, "status":"dispatch_failed",
                    }),
                ))
                .await;
                Err(error)
            }
        }
    }

    /// Refresh a queued batch after a worker transition. Every sample preserves
    /// counters and terminal outcomes without job arguments or backend errors.
    pub async fn refresh_batch(
        &self,
        label: &'static str,
        queue: &QueueManager,
        id: Uuid,
    ) -> Result<BatchState, QueueError> {
        let state = queue.load_batch_state(id).await?;
        let status = match state.status {
            BatchStatus::Pending => "pending",
            BatchStatus::Processing => "processing",
            BatchStatus::Completed => "completed",
            BatchStatus::Failed => "failed",
            BatchStatus::Cancelled => "cancelled",
        };
        self.record_runtime(entry(
            EntryType::Batch,
            label,
            json!({
                "label":label, "batch_id":id, "status":status, "total":state.total,
                "connection":safe_label(queue.connection_name()).then(|| queue.connection_name()),
                "pending":state.pending, "completed":state.completed, "failed_jobs":state.failed,
            }),
        ))
        .await;
        Ok(state)
    }

    async fn record_runtime(&self, entry: Option<Entry>) {
        if self.is_enabled() {
            if let Some(entry) = entry {
                self.storage().store(entry).await;
            }
        }
    }
}

fn channel(channel: &Channel) -> &'static str {
    match channel {
        Channel::Mail => "mail",
        Channel::Database => "database",
        Channel::Sms => "sms",
        Channel::Slack => "slack",
        Channel::Custom(_) => "custom",
    }
}
