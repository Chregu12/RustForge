//! Durable database and mail notification jobs for the `rf_queue` worker.

mod receipts;

use crate::channels::{database::DatabaseDelivery, mail::prepare_mail};
use crate::{Channel, Notifiable, Notification, NotificationError, NotificationResult};
use async_trait::async_trait;
use receipts::ReceiptKey;
use rf_mail::{Mail, Mailer};
use rf_queue::{Job, Queue, QueueError, Worker};
use sea_orm::DatabaseConnection;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc, time::Duration};
use uuid::Uuid;

pub use receipts::NOTIFICATION_DELIVERIES_MIGRATION_SQL;

/// Queue name consumed by [`NotificationQueue::worker`].
pub const NOTIFICATION_QUEUE_NAME: &str = "notifications";

/// A recipient and the application's durable identity for this delivery.
///
/// Use a distinct UUID for each logical notification recipient. Reuse that
/// UUID and the same channel payload when retrying an enqueue.
pub struct QueueRecipient<'a> {
    pub delivery_id: Uuid,
    pub notifiable: &'a dyn Notifiable,
}

/// Enqueue outcome for one recipient and channel. A successful ID confirms
/// that the backend accepted the job.
#[derive(Debug)]
pub struct QueuedDelivery {
    pub delivery_id: Uuid,
    pub channel: Channel,
    pub job_id: NotificationResult<String>,
}

/// Explicit background delivery for database and mail notifications.
pub struct NotificationQueue {
    queue: Arc<dyn Queue>,
    default_from: String,
}

impl NotificationQueue {
    /// Use an application-configured queue backend and default sender address.
    pub fn new(queue: Arc<dyn Queue>, default_from: impl Into<String>) -> Self {
        Self {
            queue,
            default_from: default_from.into(),
        }
    }

    /// Prepare and enqueue one job for each recipient and distinct channel.
    ///
    /// Routing and content are resolved before enqueue, so the worker does not
    /// need the original notification or recipient objects. Delivery can be
    /// partially enqueued. Check each returned job ID before reporting success.
    /// Unsupported channels produce a per-channel error.
    pub async fn enqueue(
        &self,
        notification: &dyn Notification,
        recipients: &[QueueRecipient<'_>],
    ) -> Vec<QueuedDelivery> {
        let mut seen = HashSet::new();
        let channels: Vec<_> = notification
            .via()
            .into_iter()
            .filter(|channel| seen.insert(channel.clone()))
            .collect();
        let mut report = Vec::new();
        for recipient in recipients {
            for channel in &channels {
                report.push(QueuedDelivery {
                    delivery_id: recipient.delivery_id,
                    channel: channel.clone(),
                    job_id: self.enqueue_channel(notification, recipient, channel).await,
                });
            }
        }
        report
    }

    async fn enqueue_channel(
        &self,
        notification: &dyn Notification,
        recipient: &QueueRecipient<'_>,
        channel: &Channel,
    ) -> NotificationResult<String> {
        if recipient.delivery_id.is_nil() {
            return Err(NotificationError::RoutingError(
                "Queued deliveries require a non-nil delivery ID".into(),
            ));
        }
        let payload = match channel {
            Channel::Database => JobPayload::Database(
                DatabaseDelivery::prepare(notification, recipient.notifiable).await?,
            ),
            Channel::Mail => {
                let mut mail =
                    prepare_mail(notification, recipient.notifiable, &self.default_from).await?;
                mail.id = recipient.delivery_id.to_string();
                JobPayload::Mail(Box::new(mail))
            }
            _ => {
                return Err(NotificationError::ChannelError(
                    "Queued delivery supports the Database and Mail channels".into(),
                ));
            }
        };
        NotificationJob {
            delivery_id: recipient.delivery_id,
            payload,
        }
        .dispatch(&self.queue)
        .await
        .map_err(|_| {
            NotificationError::ChannelError("Could not confirm notification was queued".into())
        })
    }

    /// Build an `rf_queue` worker with explicit storage and mail transport.
    ///
    /// Apply [`NOTIFICATION_DELIVERIES_MIGRATION_SQL`] to the worker's database,
    /// along with the notification inbox migration. Configure a lease-enabled
    /// durable queue backend to reclaim jobs interrupted by a stopped worker.
    pub fn worker(&self, db: DatabaseConnection, mailer: Arc<dyn Mailer>) -> Worker {
        Worker::new(self.queue.clone())
            .queues(vec![NOTIFICATION_QUEUE_NAME.to_owned()])
            .handle::<NotificationJob>(move |job| {
                let db = db.clone();
                let mailer = mailer.clone();
                Box::pin(async move { job.deliver(&db, mailer.as_ref()).await })
            })
    }
}

#[derive(Serialize, Deserialize)]
enum JobPayload {
    Database(DatabaseDelivery),
    Mail(Box<Mail>),
}

#[derive(Serialize, Deserialize)]
struct NotificationJob {
    delivery_id: Uuid,
    payload: JobPayload,
}

impl NotificationJob {
    async fn deliver(self, db: &DatabaseConnection, mailer: &dyn Mailer) -> Result<(), QueueError> {
        let channel = match &self.payload {
            JobPayload::Database(_) => "database",
            JobPayload::Mail(_) => "mail",
        };
        let key = ReceiptKey::new(self.delivery_id, channel, &self.payload)?;
        match self.payload {
            JobPayload::Database(payload) => key.deliver_database(db, payload).await,
            JobPayload::Mail(mail) => key.deliver_mail(db, mailer, *mail).await,
        }
    }
}

#[async_trait]
impl Job for NotificationJob {
    async fn handle(&self) -> Result<(), QueueError> {
        Err(QueueError::ConfigError(
            "Register notification jobs with NotificationQueue::worker".into(),
        ))
    }

    fn job_type(&self) -> &'static str {
        "rf_notifications.delivery.v1"
    }

    fn queue(&self) -> &str {
        NOTIFICATION_QUEUE_NAME
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }
}
