//! AWS SQS queue backend driver
//!
//! Each driver is bound to one standard SQS queue URL. SQS is at-least-once,
//! so handlers should be idempotent. Retry changes the existing message's
//! visibility. A terminal failure is logged and acknowledged like completion.
//! Configure SQS redrive separately for messages that cannot be deserialized.

use crate::{JobMetadata, Queue, QueueError, QueueResult};
use async_trait::async_trait;
use aws_config::BehaviorVersion;
use aws_sdk_sqs::{types::MessageSystemAttributeName, Client};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{sync::Mutex, time::Instant};

const INITIAL_VISIBILITY: i32 = 90;
const RETRY_DELAY: i32 = 60;

struct Delivery {
    expires: Instant,
    // Serialize competing acknowledgements for this delivery only. A failed
    // or cancelled SDK call leaves its handle available for another attempt.
    receipt: Mutex<Option<String>>,
}

fn visibility(timeout_secs: u64) -> QueueResult<i32> {
    // SQS counts the 12-hour limit from the original ReceiveMessage call.
    // Leave room for network transit and acknowledgement.
    if timeout_secs > 43_140 {
        return Err(QueueError::ConfigError(
            "SQS job timeout exceeds 43140 seconds".into(),
        ));
    }
    Ok(INITIAL_VISIBILITY.max(timeout_secs as i32 + 30))
}

fn delay_seconds(delay: time::Duration) -> QueueResult<Option<i32>> {
    if delay <= time::Duration::ZERO {
        return Ok(None);
    }
    if delay > time::Duration::seconds(900) {
        return Err(QueueError::ConfigError(
            "SQS delay exceeds 900 seconds".into(),
        ));
    }
    let whole = delay.whole_seconds();
    Ok(Some(
        whole as i32 + i32::from(delay > time::Duration::seconds(whole)),
    ))
}

/// SQS queue driver
pub struct SqsQueue {
    client: Client,
    queue_url: String,
    deliveries: Mutex<HashMap<String, Arc<Delivery>>>,
}

#[rf_macros::script_facade]
impl SqsQueue {
    /// Create a new SQS queue driver
    ///
    /// # Arguments
    ///
    /// * `queue_url` - Full URL of the SQS queue
    ///
    /// # Example
    ///
    /// ```no_run
    /// use rf_queue::drivers::sqs::SqsQueue;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let queue = SqsQueue::new(
    ///     "https://sqs.us-east-1.amazonaws.com/123456789012/my-queue".to_string()
    /// ).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn new(queue_url: String) -> Result<Self, QueueError> {
        let config = aws_config::load_defaults(BehaviorVersion::latest()).await;
        Ok(Self::from_client(queue_url, Client::new(&config)))
    }

    /// Create a new SQS queue driver with custom region
    pub async fn with_region(queue_url: String, region: String) -> Result<Self, QueueError> {
        let region_provider = aws_config::Region::new(region);
        let config = aws_config::defaults(BehaviorVersion::latest())
            .region(region_provider)
            .load()
            .await;
        Ok(Self::from_client(queue_url, Client::new(&config)))
    }

    /// Use an already configured AWS client, for instance with a custom endpoint.
    pub fn from_client(queue_url: String, client: Client) -> Self {
        Self {
            client,
            queue_url,
            deliveries: Mutex::new(HashMap::new()),
        }
    }

    async fn change_visibility(&self, receipt: &str, seconds: i32) -> QueueResult<()> {
        self.client
            .change_message_visibility()
            .queue_url(&self.queue_url)
            .receipt_handle(receipt)
            .visibility_timeout(seconds)
            .send()
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to change SQS visibility: {e}")))?;
        Ok(())
    }

    async fn finish(&self, id: &str, retry: bool) -> QueueResult<()> {
        let missing = || QueueError::JobNotFound(id.to_owned());
        let delivery = self
            .deliveries
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(missing)?;
        let mut receipt = delivery.receipt.lock().await;
        let handle = receipt.as_deref().ok_or_else(missing)?;
        if delivery.expires <= Instant::now() {
            self.deliveries.lock().await.remove(id);
            return Err(missing());
        }
        if retry {
            self.change_visibility(handle, RETRY_DELAY).await?;
        } else {
            self.client
                .delete_message()
                .queue_url(&self.queue_url)
                .receipt_handle(handle)
                .send()
                .await
                .map_err(|e| QueueError::Backend(format!("Failed to delete SQS message: {e}")))?;
        }
        *receipt = None;
        self.deliveries.lock().await.remove(id);
        Ok(())
    }

    /// Purge all messages from the queue
    pub async fn purge(&self) -> Result<(), QueueError> {
        self.client
            .purge_queue()
            .queue_url(&self.queue_url)
            .send()
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to purge SQS queue: {}", e)))?;

        Ok(())
    }

    /// Get queue attributes
    pub async fn get_attributes(&self) -> Result<HashMap<String, String>, QueueError> {
        let result = self
            .client
            .get_queue_attributes()
            .queue_url(&self.queue_url)
            .attribute_names(aws_sdk_sqs::types::QueueAttributeName::All)
            .send()
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to get queue attributes: {}", e)))?;

        Ok(result
            .attributes()
            .map(|attrs| {
                attrs
                    .iter()
                    .map(|(k, v)| (k.as_str().to_string(), v.clone()))
                    .collect()
            })
            .unwrap_or_default())
    }
}

#[async_trait]
impl Queue for SqsQueue {
    async fn push(&self, metadata: JobMetadata) -> QueueResult<String> {
        visibility(metadata.timeout_secs)?;
        let payload = serde_json::to_string(&metadata)
            .map_err(|e| QueueError::SerializationError(e.to_string()))?;

        let mut request = self
            .client
            .send_message()
            .queue_url(&self.queue_url)
            .message_body(payload);

        if let Some(execute_at) = metadata.execute_at {
            if let Some(seconds) = delay_seconds(execute_at - time::OffsetDateTime::now_utc())? {
                request = request.delay_seconds(seconds);
            }
        }

        let response = request
            .send()
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to send SQS message: {}", e)))?;

        response
            .message_id()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| QueueError::Backend("SQS did not return a message ID".into()))
    }

    async fn reserve(&self, _queue: &str) -> QueueResult<Option<JobMetadata>> {
        let now = Instant::now();
        self.deliveries
            .lock()
            .await
            .retain(|_, delivery| delivery.expires > now);
        let count = MessageSystemAttributeName::ApproximateReceiveCount;
        let response = self
            .client
            .receive_message()
            .queue_url(&self.queue_url)
            .max_number_of_messages(1)
            .message_system_attribute_names(count.clone())
            .wait_time_seconds(5)
            .visibility_timeout(INITIAL_VISIBILITY)
            .send()
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to receive SQS message: {e}")))?;

        let Some(message) = response.messages().first() else {
            return Ok(None);
        };
        let mut metadata: JobMetadata = serde_json::from_str(message.body().unwrap_or_default())
            .map_err(|e| QueueError::DeserializationError(e.to_string()))?;
        let handle = message
            .receipt_handle()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| QueueError::Backend("Missing SQS receipt handle".into()))?;
        let received = message
            .attributes()
            .and_then(|attrs| attrs.get(&count))
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&n| n > 0)
            .ok_or_else(|| QueueError::Backend("Invalid SQS receive count".into()))?;
        let seconds = visibility(metadata.timeout_secs)?;
        if seconds > INITIAL_VISIBILITY {
            self.change_visibility(handle, seconds).await?;
        }
        metadata.attempts = metadata.attempts.saturating_add(received);
        // A previous worker must not be able to acknowledge a redelivery.
        metadata.id = uuid::Uuid::new_v4().to_string();
        let delivery = Delivery {
            expires: Instant::now() + Duration::from_secs(seconds as u64),
            receipt: Mutex::new(Some(handle.to_string())),
        };
        self.deliveries
            .lock()
            .await
            .insert(metadata.id.clone(), Arc::new(delivery));
        Ok(Some(metadata))
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        self.finish(job_id, false).await
    }

    async fn fail(&self, job_id: &str, error: &str) -> QueueResult<()> {
        tracing::error!("Job {} failed: {}", job_id, error);
        self.complete(job_id).await
    }

    async fn retry(&self, metadata: JobMetadata) -> QueueResult<()> {
        self.finish(&metadata.id, true).await
    }

    async fn size(&self, _queue: &str) -> QueueResult<usize> {
        let attributes = self.get_attributes().await?;

        let size = attributes
            .get("ApproximateNumberOfMessages")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);

        Ok(size)
    }

    async fn clear(&self, _queue: &str) -> QueueResult<()> {
        self.purge().await
    }
}

#[cfg(test)]
mod tests;
