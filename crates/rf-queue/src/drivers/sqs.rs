//! AWS SQS queue backend driver
//!
//! Provides an AWS SQS-backed queue solution. Each delivery is acknowledged
//! with its own receipt and receives visibility for the handler timeout plus
//! acknowledgement time. SQS bounds visibility to twelve hours per receive.
//! Standard retries send a replacement before deleting the original. FIFO
//! retries change the original message visibility and retain its group order.
//! Handlers must tolerate duplicate delivery.

use crate::{JobMetadata, JobOutcome, JobReservation, Queue, QueueError, QueueResult};
use async_trait::async_trait;
use aws_config::BehaviorVersion;
use aws_sdk_sqs::{
    types::{MessageAttributeValue, MessageSystemAttributeName},
    Client,
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::Mutex,
    time::{timeout_at, Instant},
};
use uuid::Uuid;

mod payload;

const RECEIVE_WAIT: i32 = 5;
const INITIAL_VISIBILITY: i32 = 30;
const MAX_VISIBILITY: u64 = 43_200;
const ACK_MARGIN: u64 = 5;
const RETRY_DELAY: u64 = 60;
const MAX_MESSAGE_DELAY: u64 = 900;
const MAX_EXHAUSTED_PER_POLL: usize = 8;

struct Delivery {
    message_id: String,
    handle: String,
    valid_until: Instant,
    receive_started: Instant,
    metadata: JobMetadata,
    transition: Mutex<Option<(Finish, bool)>>,
}

enum Finish {
    Complete,
    Failed(String),
    Retry(Option<String>, Option<Duration>),
}

/// SQS queue driver
pub struct SqsQueue {
    client: Client,
    queue_url: String,
    dead_letter_queue_url: Option<String>,
    payload_overflow: Option<payload::Overflow>,
    /// Each token identifies a delivery and its original SQS receipt handle.
    deliveries: Mutex<HashMap<Uuid, Arc<Delivery>>>,
}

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
        Self::build(queue_url, None, rf_tls::webpki_roots()).await
    }

    /// Create a new SQS queue driver with custom region.
    pub async fn with_region(queue_url: String, region: String) -> Result<Self, QueueError> {
        Self::build(queue_url, Some(region), rf_tls::webpki_roots()).await
    }

    /// Use a private CA for an SQS-compatible pure ML-KEM TLS endpoint.
    pub async fn with_private_roots(queue_url: String, pem: &[u8]) -> QueueResult<Self> {
        let roots = rf_tls::roots_from_pem(pem)
            .map_err(|_| QueueError::ConfigError("Invalid SQS private trust roots".into()))?;
        Self::build(queue_url, None, roots).await
    }

    async fn build(
        queue_url: String,
        region: Option<String>,
        roots: rf_tls::rustls::RootCertStore,
    ) -> QueueResult<Self> {
        let transport =
            rf_tls::aws::http_client_for_endpoint(Some(&queue_url), roots).map_err(|_| {
                QueueError::ConfigError("Could not configure pure ML-KEM for SQS".into())
            })?;
        let mut loader = aws_config::defaults(BehaviorVersion::latest()).http_client(transport);
        if let Some(region) = region {
            loader = loader.region(aws_config::Region::new(region));
        }
        let config = loader.load().await;
        Ok(Self {
            client: Client::new(&config),
            queue_url,
            dead_letter_queue_url: None,
            payload_overflow: None,
            deliveries: Mutex::new(HashMap::new()),
        })
    }

    /// Keep large job bodies in a shared cache and send their references through
    /// SQS. Producers, workers and application-managed dead-letter consumers
    /// must use the same cache and namespace. The inline limit is the configured
    /// SQS queue maximum in bytes. Cache retention must outlive the queue's
    /// retention, including delivery delays and any desired dead-letter replay.
    pub fn with_payload_cache<C: rf_cache::Cache + 'static>(
        mut self,
        cache: Arc<C>,
        namespace: &str,
        inline_limit: usize,
        retention: Duration,
    ) -> QueueResult<Self> {
        self.payload_overflow = Some(payload::Overflow::new(
            cache,
            namespace,
            inline_limit,
            retention,
        )?);
        Ok(self)
    }

    /// Forward failed and retry-exhausted jobs to a separate SQS queue.
    ///
    /// The destination receives the job metadata with its terminal error,
    /// plus type, source message ID, and delivery number attributes. The SDK
    /// client needs permission to send to the destination.
    ///
    /// The original receipt is acknowledged only after a successful send.
    /// A failure leaves the original subject to SQS visibility and redelivery.
    /// Repeating a local receipt must use its original outcome.
    /// Without a configured destination terminal jobs are logged and acknowledged.
    /// Forwarding and acknowledgement are separate operations and can be repeated
    /// after a crash. Consumers can deduplicate forwarded jobs using the logical ID.
    pub fn with_dead_letter_queue(mut self, queue_url: impl Into<String>) -> QueueResult<Self> {
        let queue_url = queue_url.into();
        let valid = queue_url
            .split_once("://")
            .is_some_and(|(scheme, address)| {
                matches!(scheme, "http" | "https")
                    && address.split_once('/').is_some_and(|(host, path)| {
                        !host.is_empty() && !path.trim_end_matches('/').is_empty()
                    })
                    && !queue_url.chars().any(char::is_whitespace)
            });
        if !valid || queue_url.trim_end_matches('/') == self.queue_url.trim_end_matches('/') {
            return Err(QueueError::ConfigError(
                "SQS dead-letter queue requires a distinct full queue URL".into(),
            ));
        }
        self.dead_letter_queue_url = Some(queue_url);
        Ok(self)
    }

    /// Receive one message, size its visibility window, and retain its delivery token.
    async fn receive(&self) -> QueueResult<Option<(Uuid, JobMetadata)>> {
        for _ in 0..MAX_EXHAUSTED_PER_POLL {
            let receive_started = Instant::now();
            let response = self
                .client
                .receive_message()
                .queue_url(&self.queue_url)
                .max_number_of_messages(1)
                .wait_time_seconds(RECEIVE_WAIT)
                .visibility_timeout(INITIAL_VISIBILITY)
                .message_system_attribute_names(MessageSystemAttributeName::ApproximateReceiveCount)
                .send()
                .await
                .map_err(|e| QueueError::Backend(format!("Failed to receive SQS message: {e}")))?;
            let Some(message) = response.messages().first() else {
                return Ok(None);
            };
            let handle = message
                .receipt_handle()
                .filter(|handle| !handle.is_empty())
                .ok_or_else(|| QueueError::Backend("Missing SQS receipt handle".into()))?;
            let message_id = message
                .message_id()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| QueueError::Backend("Missing SQS message ID".into()))?;
            let initial_deadline =
                receive_started + Duration::from_secs(INITIAL_VISIBILITY as u64 - 1);
            let mut metadata = timeout_at(
                initial_deadline,
                payload::decode(
                    self.payload_overflow.as_ref(),
                    message.body().unwrap_or_default(),
                ),
            )
            .await
            .map_err(|_| QueueError::Backend("Timed out reading the SQS payload cache".into()))??;
            let receive_count = message
                .attributes()
                .and_then(|attributes| {
                    attributes.get(&MessageSystemAttributeName::ApproximateReceiveCount)
                })
                .and_then(|count| count.parse::<u32>().ok())
                .filter(|count| *count > 0)
                .ok_or_else(|| QueueError::Backend("Invalid SQS receive count".into()))?;
            self.validate_job_limits(&metadata)?;
            let visibility = visibility_for(metadata.timeout_secs, receive_started.elapsed())?;
            let attempts = u64::from(metadata.attempts) + u64::from(receive_count - 1);

            // The SDK may redeliver the same SQS message before a local handle
            // is used. Retire older local tokens, including exhausted deliveries.
            let now = Instant::now();
            self.deliveries.lock().await.retain(|_, delivery| {
                delivery.valid_until > now && delivery.message_id != message_id
            });

            if attempts > u64::from(metadata.max_retries)
                || metadata
                    .max_attempts
                    .is_some_and(|limit| attempts >= u64::from(limit))
            {
                tracing::error!(job_id = %metadata.id, attempts, "SQS job exhausted its retry budget after redelivery");
                metadata.attempts = u32::try_from(attempts).unwrap_or(u32::MAX);
                metadata.last_error = Some("Max retries exhausted after SQS redelivery".into());
                self.publish_dead_letter(
                    &metadata,
                    "exhausted",
                    message_id,
                    attempts + 1,
                    initial_deadline,
                )
                .await?;
                self.acknowledge(handle, initial_deadline).await?;
                continue;
            }

            metadata.attempts = attempts as u32;
            let visibility_started = Instant::now();
            timeout_at(
                initial_deadline,
                self.client
                    .change_message_visibility()
                    .queue_url(&self.queue_url)
                    .receipt_handle(handle)
                    .visibility_timeout(visibility)
                    .send(),
            )
            .await
            .map_err(|_| QueueError::Backend("Timed out setting SQS visibility".into()))?
            .map_err(|e| QueueError::Backend(format!("Failed to set SQS visibility: {e}")))?;

            // Count conservatively from before the successful SDK request.
            let valid_until = visibility_started + Duration::from_secs(visibility as u64 - 1);
            let token = Uuid::new_v4();
            self.deliveries.lock().await.insert(
                token,
                Arc::new(Delivery {
                    message_id: message_id.to_owned(),
                    handle: handle.to_owned(),
                    valid_until,
                    receive_started,
                    metadata: metadata.clone(),
                    transition: Mutex::new(None),
                }),
            );
            return Ok(Some((token, metadata)));
        }
        // Yield to the caller between batches of discarded deliveries so a
        // stopped worker can finish even while the queue receives new work.
        Ok(None)
    }

    async fn publish_dead_letter(
        &self,
        metadata: &JobMetadata,
        kind: &str,
        message_id: &str,
        delivery_number: u64,
        valid_until: Instant,
    ) -> QueueResult<bool> {
        let Some(queue_url) = &self.dead_letter_queue_url else {
            return Ok(false);
        };
        if Instant::now() >= valid_until {
            return Err(QueueError::Backend(
                "SQS visibility expired before dead-letter send".into(),
            ));
        }
        let body = timeout_at(
            valid_until,
            payload::encode(self.payload_overflow.as_ref(), metadata, 512),
        )
        .await
        .map_err(|_| QueueError::Backend("Timed out preparing the SQS dead letter".into()))??;
        let attribute = |data_type, value: &str| {
            MessageAttributeValue::builder()
                .data_type(data_type)
                .string_value(value)
                .build()
                .map_err(|_| {
                    QueueError::Backend("Could not build SQS dead-letter attributes".into())
                })
        };
        timeout_at(
            valid_until,
            self.client
                .send_message()
                .queue_url(queue_url)
                .message_body(body)
                .set_message_group_id(
                    metadata
                        .message_group
                        .as_deref()
                        .or(fifo_name(queue_url))
                        .map(str::to_owned),
                )
                .set_message_deduplication_id(fifo_name(queue_url).map(|_| message_id.to_owned()))
                .message_attributes("RustForgeFailureKind", attribute("String", kind)?)
                .message_attributes("RustForgeSourceMessageId", attribute("String", message_id)?)
                .message_attributes(
                    "RustForgeDeliveryNumber",
                    attribute("Number", &delivery_number.to_string())?,
                )
                .send(),
        )
        .await
        .map_err(|_| QueueError::Backend("Timed out sending SQS dead letter".into()))?
        .map_err(|_| QueueError::Backend("Failed to send SQS dead letter".into()))?;
        Ok(true)
    }

    async fn acknowledge(&self, handle: &str, valid_until: Instant) -> QueueResult<()> {
        if Instant::now() >= valid_until {
            return Err(QueueError::Backend(
                "SQS visibility expired before acknowledgement".into(),
            ));
        }
        timeout_at(
            valid_until,
            self.client
                .delete_message()
                .queue_url(&self.queue_url)
                .receipt_handle(handle)
                .send(),
        )
        .await
        .map_err(|_| QueueError::Backend("Timed out deleting SQS message".into()))?
        .map_err(|e| QueueError::Backend(format!("Failed to delete SQS message: {e}")))?;
        Ok(())
    }

    async fn finish_delivery(&self, token: Uuid, outcome: Finish) -> QueueResult<()> {
        let missing = || QueueError::JobNotFound("SQS delivery is no longer active".into());
        let delivery = self
            .deliveries
            .lock()
            .await
            .get(&token)
            .cloned()
            .ok_or_else(missing)?;
        // A cloned receipt cannot publish a second message in this process
        // after an acknowledgement failure. Keep the map lock outside I/O.
        let mut transition = delivery.transition.lock().await;
        let current = || async {
            if Instant::now() >= delivery.valid_until
                || !self.deliveries.lock().await.contains_key(&token)
            {
                return Err(missing());
            }
            Ok(())
        };
        current().await?;
        if matches!(outcome, Finish::Retry(..)) && !delivery.metadata.can_retry() {
            return Err(QueueError::JobFailed("Max retries exceeded".into()));
        }
        if let Finish::Retry(_, Some(delay)) = &outcome {
            let seconds = whole_delay_seconds(*delay);
            if self.is_fifo() {
                if seconds >= MAX_VISIBILITY {
                    return Err(QueueError::ConfigError(
                        "SQS FIFO release must fit a 12 hour visibility window".into(),
                    ));
                }
            } else {
                message_delay(seconds)?;
            }
        }
        let proposed = std::mem::discriminant(&outcome);
        let (outcome, destination_sent) = transition.get_or_insert((outcome, false));
        if std::mem::discriminant(outcome) != proposed {
            return Err(QueueError::ConfigError(
                "SQS delivery already has a different outcome".into(),
            ));
        }

        match outcome {
            Finish::Complete => {}
            Finish::Failed(error) if !*destination_sent => {
                tracing::error!(job_id = %delivery.metadata.id, "SQS job failed");
                if self.dead_letter_queue_url.is_some() {
                    let mut metadata = delivery.metadata.clone();
                    metadata.last_error = Some(error.clone());
                    *destination_sent = self
                        .publish_dead_letter(
                            &metadata,
                            "failed",
                            &delivery.message_id,
                            u64::from(metadata.attempts) + 1,
                            delivery.valid_until,
                        )
                        .await?;
                }
            }
            Finish::Failed(_) => {}
            Finish::Retry(_, release_after) if self.is_fifo() => {
                let attempt = delivery.metadata.attempts.saturating_add(1);
                let seconds = release_after
                    .or_else(|| delivery.metadata.retry_backoff(attempt))
                    .map_or(RETRY_DELAY, whole_delay_seconds);
                let remaining = MAX_VISIBILITY.saturating_sub(
                    delivery
                        .receive_started
                        .elapsed()
                        .as_secs()
                        .saturating_add(1),
                );
                let delay = seconds.min(remaining) as i32;
                timeout_at(
                    delivery.valid_until,
                    self.client
                        .change_message_visibility()
                        .queue_url(&self.queue_url)
                        .receipt_handle(&delivery.handle)
                        .visibility_timeout(delay)
                        .send(),
                )
                .await
                .map_err(|_| QueueError::Backend("Timed out releasing SQS FIFO message".into()))?
                .map_err(|error| {
                    QueueError::Backend(format!("Failed to release SQS FIFO message: {error}"))
                })?;
                self.deliveries.lock().await.remove(&token);
                return Ok(());
            }
            Finish::Retry(error, release_after) if !*destination_sent => {
                let mut metadata = delivery.metadata.clone();
                metadata.mark_attempt();
                if release_after.is_none() {
                    metadata.last_error = error.clone();
                }
                metadata.release_after = *release_after;
                let delay_seconds = schedule_retry(&mut metadata)?;
                timeout_at(
                    delivery.valid_until,
                    self.send_message(&metadata, Some(delay_seconds)),
                )
                .await
                .map_err(|_| QueueError::Backend("Timed out sending SQS retry".into()))??;
                *destination_sent = true;
            }
            Finish::Retry(..) => {}
        }
        current().await?;
        self.acknowledge(&delivery.handle, delivery.valid_until)
            .await?;
        self.deliveries.lock().await.remove(&token);
        Ok(())
    }

    fn validate_job_limits(&self, metadata: &JobMetadata) -> QueueResult<()> {
        metadata.require_unrestricted_enqueue()?;
        visibility_for(
            metadata.timeout_secs,
            Duration::from_secs(RECEIVE_WAIT as u64),
        )?;
        if let Some(seconds) = metadata.backoff_secs.iter().copied().max() {
            if self.is_fifo() {
                if seconds > MAX_VISIBILITY - 1 {
                    return Err(QueueError::ConfigError(
                        "SQS FIFO retry backoff must fit a 12 hour visibility window".into(),
                    ));
                }
            } else {
                message_delay(seconds)?;
            }
        }
        if let Some(group) = metadata.message_group.as_deref() {
            validate_delivery_id(group)?;
        }
        if self.is_fifo() {
            validate_delivery_id(metadata.deduplication_id.as_deref().unwrap_or(&metadata.id))?;
        }
        Ok(())
    }

    fn is_fifo(&self) -> bool {
        fifo_name(&self.queue_url).is_some()
    }

    async fn send_message(
        &self,
        metadata: &JobMetadata,
        delay: Option<i32>,
    ) -> QueueResult<String> {
        let fifo = fifo_name(&self.queue_url);
        if fifo.is_some() && delay.is_some() {
            return Err(QueueError::ConfigError(
                "SQS FIFO uses a queue-wide dispatch delay".into(),
            ));
        }
        let payload = payload::encode(self.payload_overflow.as_ref(), metadata, 0).await?;
        let response = self
            .client
            .send_message()
            .queue_url(&self.queue_url)
            .message_body(payload)
            .set_message_group_id(
                metadata
                    .message_group
                    .as_deref()
                    .or(fifo)
                    .map(str::to_owned),
            )
            .set_message_deduplication_id(fifo.map(|_| {
                metadata
                    .deduplication_id
                    .as_deref()
                    .unwrap_or(&metadata.id)
                    .to_owned()
            }))
            .set_delay_seconds(delay)
            .send()
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to send SQS message: {e}")))?;
        Ok(response.message_id().unwrap_or_default().to_string())
    }

    /// Purge all messages from the queue
    pub async fn purge(&self) -> Result<(), QueueError> {
        self.client
            .purge_queue()
            .queue_url(&self.queue_url)
            .send()
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to purge SQS queue: {}", e)))?;

        self.deliveries.lock().await.clear();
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

fn fifo_name(url: &str) -> Option<&str> {
    url.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|name| name.ends_with(".fifo"))
}

fn validate_delivery_id(id: &str) -> QueueResult<()> {
    if id.is_empty() || id.len() > 128 || !id.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(QueueError::ConfigError(
            "SQS delivery ID must contain 1 to 128 ASCII letters, digits or punctuation".into(),
        ));
    }
    Ok(())
}

fn visibility_for(handler_secs: u64, receive_elapsed: Duration) -> QueueResult<i32> {
    let required = handler_secs.max(1).saturating_add(ACK_MARGIN);
    let available = MAX_VISIBILITY.saturating_sub(receive_elapsed.as_secs().saturating_add(1));
    if required > available {
        return Err(QueueError::ConfigError(
            "SQS visibility cannot fit the handler timeout and acknowledgement within 12 hours"
                .into(),
        ));
    }
    Ok(required as i32)
}

fn message_delay(seconds: u64) -> QueueResult<i32> {
    if seconds > MAX_MESSAGE_DELAY {
        return Err(QueueError::ConfigError(
            "SQS supports a per-message delay of at most 900 seconds".into(),
        ));
    }
    Ok(seconds as i32)
}

fn whole_delay_seconds(delay: Duration) -> u64 {
    delay
        .as_secs()
        .saturating_add(u64::from(delay.subsec_nanos() > 0))
}

fn schedule_retry(metadata: &mut JobMetadata) -> QueueResult<i32> {
    let seconds = metadata
        .retry_backoff(metadata.attempts)
        .map_or(RETRY_DELAY, whole_delay_seconds);
    let delay = message_delay(seconds)?;
    metadata.execute_at = Some(
        time::OffsetDateTime::now_utc()
            .checked_add(time::Duration::seconds(i64::from(delay)))
            .ok_or_else(|| {
                QueueError::ConfigError(
                    "SQS retry deadline is outside the supported date range".into(),
                )
            })?,
    );
    // Set the exact delay on the replacement. Deriving it from execute_at
    // could round a 900-second backoff over the SQS per-message limit.
    Ok(delay)
}

#[async_trait]
impl Queue for SqsQueue {
    async fn push(&self, metadata: JobMetadata) -> QueueResult<String> {
        self.validate_job_limits(&metadata)?;
        // Round up to keep delayed dispatch from becoming visible early.
        let delay = metadata
            .execute_at
            .map(|at| at - time::OffsetDateTime::now_utc())
            .filter(|delay| *delay > time::Duration::ZERO)
            .map(|delay| {
                let seconds =
                    delay.whole_seconds() as u64 + u64::from(delay.subsec_nanoseconds() > 0);
                message_delay(seconds)
            })
            .transpose()?;
        self.send_message(&metadata, delay).await
    }

    async fn reserve(&self, _queue: &str) -> QueueResult<Option<JobMetadata>> {
        Ok(self.receive().await?.map(|(token, mut metadata)| {
            // Keep the legacy API's per-delivery ID. Receipt-aware workers
            // instead expose the persisted logical job ID.
            metadata.id = token.to_string();
            metadata
        }))
    }

    async fn reserve_job(&self, _queue: &str) -> QueueResult<Option<JobReservation>> {
        Ok(self.receive().await?.map(|(token, metadata)| {
            let mut reservation = JobReservation::from(metadata);
            reservation.receipt = Some(token.as_bytes().to_vec());
            reservation
        }))
    }

    async fn finish_job(
        &self,
        mut reservation: JobReservation,
        outcome: JobOutcome,
    ) -> QueueResult<()> {
        if let Some(backend) = reservation.backend.take() {
            return backend.finish_job(reservation, outcome).await;
        }
        let token = reservation
            .receipt
            .as_deref()
            .and_then(|receipt| Uuid::from_slice(receipt).ok())
            .ok_or_else(|| QueueError::JobNotFound("Missing SQS delivery receipt".into()))?;
        let outcome = match outcome {
            JobOutcome::Completed => Finish::Complete,
            JobOutcome::Failed(error) => Finish::Failed(error),
            JobOutcome::Retry(error) => {
                Finish::Retry(Some(error), reservation.metadata.release_after)
            }
        };
        self.finish_delivery(token, outcome).await
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        let token = Uuid::parse_str(job_id).map_err(|_| QueueError::JobNotFound(job_id.into()))?;
        self.finish_delivery(token, Finish::Complete).await
    }

    async fn fail(&self, job_id: &str, error: &str) -> QueueResult<()> {
        let token = Uuid::parse_str(job_id).map_err(|_| QueueError::JobNotFound(job_id.into()))?;
        self.finish_delivery(token, Finish::Failed(error.into()))
            .await
    }

    async fn retry(&self, metadata: JobMetadata) -> QueueResult<()> {
        let token =
            Uuid::parse_str(&metadata.id).map_err(|_| QueueError::JobNotFound(metadata.id))?;
        self.finish_delivery(
            token,
            Finish::Retry(metadata.last_error, metadata.release_after),
        )
        .await
    }

    async fn size(&self, queue: &str) -> QueueResult<usize> {
        self.pending_size(queue).await
    }

    async fn pending_size(&self, _queue: &str) -> QueueResult<usize> {
        self.get_attributes()
            .await?
            .get("ApproximateNumberOfMessages")
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| {
                QueueError::Backend("Missing or invalid SQS ApproximateNumberOfMessages".into())
            })
    }

    async fn delayed_size(&self, _queue: &str) -> QueueResult<usize> {
        self.get_attributes()
            .await?
            .get("ApproximateNumberOfMessagesDelayed")
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| {
                QueueError::Backend(
                    "Missing or invalid SQS ApproximateNumberOfMessagesDelayed".into(),
                )
            })
    }

    async fn reserved_size(&self, _queue: &str) -> QueueResult<usize> {
        self.get_attributes()
            .await?
            .get("ApproximateNumberOfMessagesNotVisible")
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| {
                QueueError::Backend(
                    "Missing or invalid SQS ApproximateNumberOfMessagesNotVisible".into(),
                )
            })
    }

    async fn clear(&self, _queue: &str) -> QueueResult<()> {
        self.purge().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{Job, Worker};
    use serde::{Deserialize, Serialize};
    use tokio::{
        sync::Notify,
        time::{sleep, timeout},
    };

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct TestJob {
        data: String,
    }

    #[async_trait]
    impl Job for TestJob {
        async fn handle(&self) -> Result<(), QueueError> {
            Ok(())
        }

        fn job_type(&self) -> &'static str {
            "test_job"
        }
    }

    async fn test_queue() -> SqsQueue {
        test_queue_kind(false).await
    }

    async fn connect_fixture(queue_url: String) -> SqsQueue {
        if let Some(path) = std::env::var_os("RF_SQS_TEST_CA_PEM") {
            let roots = std::fs::read(path).unwrap();
            SqsQueue::with_private_roots(queue_url, &roots)
                .await
                .unwrap()
        } else {
            SqsQueue::new(queue_url).await.unwrap()
        }
    }

    async fn test_queue_kind(fifo: bool) -> SqsQueue {
        let queue_url = std::env::var("TEST_SQS_QUEUE_URL")
            .expect("set TEST_SQS_QUEUE_URL to the disposable ElasticMQ service");
        let endpoint = std::env::var("AWS_ENDPOINT_URL_SQS")
            .expect("set AWS_ENDPOINT_URL_SQS to the disposable ElasticMQ service");
        let private_ca = std::env::var_os("RF_SQS_TEST_CA_PEM");
        let scheme = if private_ca.is_some() {
            "https"
        } else {
            "http"
        };
        let local = format!("{scheme}://127.0.0.1:");
        assert!(endpoint
            .strip_prefix(&local)
            .is_some_and(|port| port.parse::<u16>().is_ok()));
        assert!(queue_url.starts_with(&format!("{endpoint}/")));
        let mut queue = connect_fixture(queue_url).await;
        let name = format!("sqs-test-{}", Uuid::new_v4());
        let mut create = queue.client.create_queue();
        if fifo {
            create = create
                .queue_name(format!("{name}.fifo"))
                .attributes(aws_sdk_sqs::types::QueueAttributeName::FifoQueue, "true");
        } else {
            create = create.queue_name(name);
        }
        let result = create.send().await.unwrap();
        queue.queue_url = result.queue_url().unwrap().into();
        assert!(queue.queue_url.starts_with(&format!("{endpoint}/")));
        queue
    }

    async fn delete_queue(queue: &SqsQueue) {
        queue
            .client
            .delete_queue()
            .queue_url(&queue.queue_url)
            .send()
            .await
            .unwrap();
    }

    async fn redeliver(queue: &SqsQueue, reservation: &JobReservation) {
        let token = Uuid::from_slice(reservation.receipt.as_ref().unwrap()).unwrap();
        let handle = queue
            .deliveries
            .lock()
            .await
            .get(&token)
            .unwrap()
            .handle
            .clone();
        queue
            .client
            .change_message_visibility()
            .queue_url(&queue.queue_url)
            .receipt_handle(handle)
            .visibility_timeout(0)
            .send()
            .await
            .unwrap();
    }

    #[test]
    fn sqs_visibility_accounts_for_handler_acknowledgement_and_service_limit() {
        assert_eq!(visibility_for(60, Duration::from_secs(2)).unwrap(), 65);
        assert_eq!(visibility_for(0, Duration::ZERO).unwrap(), 6);
        assert_eq!(visibility_for(43_194, Duration::ZERO).unwrap(), 43_199);
        assert!(visibility_for(43_194, Duration::from_secs(1)).is_err());
        assert!(visibility_for(u64::MAX, Duration::ZERO).is_err());
    }

    #[tokio::test]
    #[ignore = "requires TEST_SQS_QUEUE_URL and a loopback ElasticMQ endpoint"]
    async fn sqs_oversized_payload_survives_retry_and_dead_letter_between_clients() {
        let cache = Arc::new(rf_cache::MemoryCache::new());
        let namespace = Uuid::new_v4().to_string();
        let ttl = Duration::from_secs(120);
        let inline_limit = 256 * 1024;
        let dead = test_queue()
            .await
            .with_payload_cache(cache.clone(), &namespace, inline_limit, ttl)
            .unwrap();
        let primary = test_queue()
            .await
            .with_payload_cache(cache.clone(), &namespace, inline_limit, ttl)
            .unwrap()
            .with_dead_letter_queue(&dead.queue_url)
            .unwrap();
        let worker = connect_fixture(primary.queue_url.clone())
            .await
            .with_payload_cache(cache, &namespace, inline_limit, ttl)
            .unwrap()
            .with_dead_letter_queue(&dead.queue_url)
            .unwrap();
        let job = TestJob {
            data: "x".repeat(300 * 1024),
        };
        let mut metadata = JobMetadata::new(&job).unwrap();
        metadata.max_retries = 8;
        metadata.backoff_secs = vec![0];
        primary.push(metadata.clone()).await.unwrap();
        let wire = primary
            .client
            .receive_message()
            .queue_url(&primary.queue_url)
            .visibility_timeout(0)
            .max_number_of_messages(1)
            .send()
            .await
            .unwrap();
        let pointer = wire.messages()[0].body().unwrap().to_owned();
        assert!(pointer.starts_with("rf-sqs-overflow-v1:"));
        assert!(pointer.len() < 128);
        assert!(matches!(
            payload::decode(None, &pointer).await,
            Err(QueueError::ConfigError(_))
        ));

        let first = worker.reserve_job("default").await.unwrap().unwrap();
        assert_eq!(first.metadata().id, metadata.id);
        assert_eq!(first.metadata().data, metadata.data);
        worker
            .finish_job(first, JobOutcome::Retry("retry me".into()))
            .await
            .unwrap();

        let retry = worker.reserve_job("default").await.unwrap().unwrap();
        assert_eq!(retry.metadata().data, metadata.data);
        assert_eq!(retry.metadata().attempts, 2);
        worker
            .finish_job(retry, JobOutcome::Failed("fixture failure".into()))
            .await
            .unwrap();
        let failed = dead.reserve_job("default").await.unwrap().unwrap();
        assert_eq!(failed.metadata().id, metadata.id);
        assert_eq!(failed.metadata().data, metadata.data);
        assert_eq!(
            failed.metadata().last_error.as_deref(),
            Some("fixture failure")
        );
        dead.finish_job(failed, JobOutcome::Completed)
            .await
            .unwrap();

        // A late duplicate delivery still has access to its body after acknowledgement.
        assert_eq!(
            payload::decode(primary.payload_overflow.as_ref(), &pointer)
                .await
                .unwrap()
                .id,
            metadata.id
        );
        delete_queue(&primary).await;
        delete_queue(&dead).await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_SQS_QUEUE_URL and a loopback ElasticMQ endpoint"]
    async fn sqs_fifo_groups_deduplicate_and_retry_without_reordering() {
        let queue = test_queue_kind(true).await;
        let job = TestJob {
            data: "order".into(),
        };
        let first = JobMetadata::new(&job)
            .unwrap()
            .on_group("customer-a")
            .with_deduplicator(|| "customer-a-order-1".into());
        let mut first = first;
        first.backoff_secs = vec![1];
        let duplicate = JobMetadata::new(&job)
            .unwrap()
            .on_group("customer-a")
            .with_deduplicator(|| "customer-a-order-1".into());
        let next = JobMetadata::new(&job).unwrap().on_group("customer-a");
        let parallel = JobMetadata::new(&job).unwrap().on_group("customer-b");
        let delayed = JobMetadata::new_delayed(&job, Duration::from_secs(2)).unwrap();
        assert!(matches!(
            queue.push(delayed).await,
            Err(QueueError::ConfigError(_))
        ));
        assert!(matches!(
            queue
                .push(JobMetadata::new(&job).unwrap().on_group("invalid group"))
                .await,
            Err(QueueError::ConfigError(_))
        ));
        queue.push(first.clone()).await.unwrap();
        queue.push(duplicate).await.unwrap();
        queue.push(next.clone()).await.unwrap();
        let reservation = queue.reserve_job("default").await.unwrap().unwrap();
        assert_eq!(reservation.metadata().id, first.id);
        queue.push(parallel.clone()).await.unwrap();
        let other = queue.reserve_job("default").await.unwrap().unwrap();
        assert_eq!(other.metadata().id, parallel.id);
        queue
            .finish_job(other, JobOutcome::Completed)
            .await
            .unwrap();
        let before_release = Instant::now();
        let stale = reservation.clone();
        queue
            .finish_job(reservation, JobOutcome::Retry("recoverable".into()))
            .await
            .unwrap();
        assert!(queue
            .finish_job(stale, JobOutcome::Completed)
            .await
            .is_err());

        let retried = queue.reserve_job("default").await.unwrap().unwrap();
        assert!(before_release.elapsed() >= Duration::from_millis(850));
        assert_eq!(retried.metadata().id, first.id);
        assert_eq!(retried.attempt_number(), 2);
        queue
            .finish_job(retried, JobOutcome::Completed)
            .await
            .unwrap();
        let follower = queue.reserve_job("default").await.unwrap().unwrap();
        assert_eq!(follower.metadata().id, next.id);
        queue
            .finish_job(follower, JobOutcome::Completed)
            .await
            .unwrap();
        assert_eq!(queue.size("default").await.unwrap(), 0);
        delete_queue(&queue).await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_SQS_QUEUE_URL and a loopback ElasticMQ endpoint"]
    async fn sqs_fifo_worker_releases_and_enforces_exception_budget() {
        use crate::{MemoryExceptionStore, WorkOutcome};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dead = test_queue_kind(true).await;
        let queue = Arc::new(
            test_queue_kind(true)
                .await
                .with_dead_letter_queue(&dead.queue_url)
                .unwrap(),
        );
        let job = TestJob {
            data: "fixture order".into(),
        };
        let mut metadata = JobMetadata::new(&job).unwrap().on_group("customer");
        metadata.max_retries = 10;
        metadata.backoff_secs = vec![0];
        metadata.max_exceptions = Some(2);
        queue.push(metadata.clone()).await.unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let store = Arc::new(MemoryExceptionStore::default());
        for outcome in [
            WorkOutcome::Retried,
            WorkOutcome::Retried,
            WorkOutcome::Failed,
        ] {
            let worker = Worker::new(queue.clone())
                .with_exception_store(store.clone())
                .handle::<TestJob>({
                    let calls = calls.clone();
                    move |_| {
                        let attempt = calls.fetch_add(1, Ordering::Relaxed);
                        Box::pin(async move {
                            if attempt == 1 {
                                Err(QueueError::Released(Duration::ZERO))
                            } else {
                                Err(QueueError::JobFailed(format!("exception {attempt}")))
                            }
                        })
                    }
                });
            assert_eq!(worker.work_once_outcome().await.unwrap(), Some(outcome));
        }
        assert_eq!(queue.size("default").await.unwrap(), 0);
        let failed = dead.reserve_job("default").await.unwrap().unwrap();
        assert_eq!(failed.metadata().id, metadata.id);
        assert_eq!(failed.metadata().message_group.as_deref(), Some("customer"));
        assert_eq!(
            failed.metadata().last_error.as_deref(),
            Some("Job execution failed: exception 2")
        );
        dead.finish_job(failed, JobOutcome::Completed)
            .await
            .unwrap();
        delete_queue(&queue).await;
        delete_queue(&dead).await;
    }

    #[tokio::test]
    #[ignore]
    async fn test_sqs_queue_operations() {
        let queue = test_queue().await;

        let job = TestJob {
            data: "test".to_string(),
        };
        let delayed =
            JobMetadata::new_delayed(&job, std::time::Duration::from_secs(1_000)).unwrap();
        assert!(matches!(
            queue.push(delayed).await,
            Err(QueueError::ConfigError(_))
        ));

        let metadata = JobMetadata::new(&job).unwrap();
        assert!(!queue.push(metadata).await.unwrap().is_empty());
        let reserved = queue.reserve("default").await.unwrap().unwrap();
        assert_eq!(reserved.job_type, "test_job");
        queue.complete(&reserved.id).await.unwrap();

        let metadata = JobMetadata::new(&job).unwrap();
        assert!(!queue.push(metadata).await.unwrap().is_empty());
        let mut reserved = queue.reserve("default").await.unwrap().unwrap();
        let reserved_id = reserved.id.clone();
        reserved.mark_error("try again".into());
        queue.retry(reserved).await.unwrap();
        assert!(matches!(
            queue.complete(&reserved_id).await,
            Err(QueueError::JobNotFound(_))
        ));
        delete_queue(&queue).await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_SQS_QUEUE_URL and a loopback ElasticMQ endpoint"]
    async fn sqs_retry_replacement_keeps_metadata_and_stops_at_limit() {
        let queue = test_queue().await;
        let job = TestJob {
            data: "retry data".into(),
        };
        let mut metadata = JobMetadata::new(&job).unwrap();
        metadata.trace_id = Some(Uuid::new_v4());
        metadata.max_retries = 1;
        metadata.priority = 41;
        metadata.queue = "billing".into();
        queue.push(metadata.clone()).await.unwrap();
        assert_eq!(queue.pending_size("billing").await.unwrap(), 1);
        assert_eq!(queue.reserved_size("billing").await.unwrap(), 0);
        assert_eq!(queue.delayed_size("billing").await.unwrap(), 0);
        assert!(matches!(
            queue.creation_time_of_oldest_pending_job("billing").await,
            Err(QueueError::ConfigError(_))
        ));
        let original = queue.reserve_job("billing").await.unwrap().unwrap();
        assert_eq!(queue.pending_size("billing").await.unwrap(), 0);
        assert_eq!(queue.reserved_size("billing").await.unwrap(), 1);
        assert_eq!(original.metadata().id, metadata.id);
        assert_eq!(original.attempt_number(), 1);

        let (first, second) = tokio::join!(
            queue.finish_job(original.clone(), JobOutcome::Retry("temporary".into())),
            queue.finish_job(original, JobOutcome::Retry("temporary".into())),
        );
        assert!(matches!(
            (&first, &second),
            (Ok(()), Err(QueueError::JobNotFound(_))) | (Err(QueueError::JobNotFound(_)), Ok(()))
        ));
        let queued = queue.get_attributes().await.unwrap();
        assert_eq!(
            queued.get("ApproximateNumberOfMessagesDelayed").unwrap(),
            "1"
        );
        assert_eq!(queue.delayed_size("billing").await.unwrap(), 1);
        assert_eq!(
            queued.get("ApproximateNumberOfMessagesNotVisible").unwrap(),
            "0"
        );

        let replacement = timeout(Duration::from_secs(80), async {
            loop {
                if let Some(reservation) = queue.reserve_job("billing").await.unwrap() {
                    break reservation;
                }
            }
        })
        .await
        .unwrap();
        let retried = replacement.metadata();
        assert_eq!(retried.id, metadata.id);
        assert_eq!(retried.trace_id, metadata.trace_id);
        assert_eq!(retried.handler_key, metadata.handler_key);
        assert_eq!(retried.job_type, metadata.job_type);
        assert_eq!(retried.queue, metadata.queue);
        assert_eq!(retried.priority, metadata.priority);
        assert_eq!(retried.created_at, metadata.created_at);
        assert_eq!(retried.timeout_secs, metadata.timeout_secs);
        assert_eq!(retried.max_retries, metadata.max_retries);
        assert_eq!(retried.last_error.as_deref(), Some("temporary"));
        assert!(retried.execute_at.is_some());
        assert_eq!(retried.deserialize::<TestJob>().unwrap(), job);
        assert_eq!(retried.attempts, 1);
        assert_eq!(replacement.attempt_number(), 2);
        assert!(matches!(
            queue
                .finish_job(replacement.clone(), JobOutcome::Retry("over budget".into()))
                .await,
            Err(QueueError::JobFailed(_)),
        ));
        queue
            .finish_job(replacement, JobOutcome::Failed("terminal".into()))
            .await
            .unwrap();
        assert_eq!(queue.size("billing").await.unwrap(), 0);
        delete_queue(&queue).await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_SQS_QUEUE_URL and a loopback ElasticMQ endpoint"]
    async fn sqs_redelivery_uses_fresh_receipt_and_consumes_attempt_budget() {
        let queue = test_queue().await;
        let mut metadata = JobMetadata::new(&TestJob {
            data: "redelivery".into(),
        })
        .unwrap();
        metadata.max_retries = 1;
        queue.push(metadata.clone()).await.unwrap();
        let old = queue.reserve_job("default").await.unwrap().unwrap();
        redeliver(&queue, &old).await;
        let current = queue.reserve_job("default").await.unwrap().unwrap();
        assert_eq!(current.metadata().id, metadata.id);
        assert_eq!(current.metadata().attempts, 1);
        assert_ne!(current.receipt, old.receipt);
        for outcome in [
            JobOutcome::Completed,
            JobOutcome::Failed("stale".into()),
            JobOutcome::Retry("stale".into()),
        ] {
            assert!(matches!(
                queue.finish_job(old.clone(), outcome).await,
                Err(QueueError::JobNotFound(_)),
            ));
        }
        assert_eq!(
            queue.get_attributes().await.unwrap()["ApproximateNumberOfMessagesNotVisible"],
            "1"
        );
        assert_eq!(
            queue.get_attributes().await.unwrap()["ApproximateNumberOfMessagesDelayed"],
            "0"
        );
        redeliver(&queue, &current).await;
        assert!(queue.reserve_job("default").await.unwrap().is_none());
        assert!(matches!(
            queue.finish_job(current, JobOutcome::Completed).await,
            Err(QueueError::JobNotFound(_))
        ));
        delete_queue(&queue).await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_SQS_QUEUE_URL and a loopback ElasticMQ endpoint"]
    async fn sqs_expired_receipt_cannot_acknowledge_delivery_by_another_worker() {
        let original = test_queue().await;
        let other = connect_fixture(original.queue_url.clone()).await;
        let mut metadata = JobMetadata::new(&TestJob {
            data: "independent workers".into(),
        })
        .unwrap();
        metadata.timeout_secs = 1;
        original.push(metadata.clone()).await.unwrap();
        let old = original.reserve_job("default").await.unwrap().unwrap();

        let current = timeout(Duration::from_secs(17), async {
            loop {
                if let Some(reservation) = other.reserve_job("default").await.unwrap() {
                    break reservation;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(current.metadata().id, metadata.id);
        assert_eq!(current.attempt_number(), 2);
        assert!(matches!(
            original.finish_job(old, JobOutcome::Completed).await,
            Err(QueueError::JobNotFound(_)),
        ));
        assert_eq!(
            other.get_attributes().await.unwrap()["ApproximateNumberOfMessagesNotVisible"],
            "1"
        );
        other
            .finish_job(current, JobOutcome::Completed)
            .await
            .unwrap();
        assert_eq!(
            other.get_attributes().await.unwrap()["ApproximateNumberOfMessagesNotVisible"],
            "0"
        );
        delete_queue(&other).await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_SQS_QUEUE_URL and a loopback ElasticMQ endpoint"]
    async fn sqs_worker_visibility_exceeds_thirty_seconds_for_long_handler() {
        let queue = Arc::new(test_queue().await);
        let mut metadata = JobMetadata::new(&TestJob {
            data: "long".into(),
        })
        .unwrap();
        metadata.timeout_secs = 45;
        queue.push(metadata).await.unwrap();

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let worker = Worker::new(queue.clone()).handle::<TestJob>({
            let started = started.clone();
            let release = release.clone();
            move |_| {
                let started = started.clone();
                let release = release.clone();
                Box::pin(async move {
                    started.notify_one();
                    release.notified().await;
                    Ok(())
                })
            }
        });
        let worker = tokio::spawn(async move { worker.work_once().await });
        timeout(Duration::from_secs(8), started.notified())
            .await
            .unwrap();
        sleep(Duration::from_secs(31)).await;
        assert!(!worker.is_finished());
        let competing = queue
            .client
            .receive_message()
            .queue_url(&queue.queue_url)
            .max_number_of_messages(1)
            .wait_time_seconds(0)
            .send()
            .await
            .unwrap();
        assert!(competing.messages().is_empty());
        release.notify_one();
        assert!(timeout(Duration::from_secs(8), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap());
        assert_eq!(
            queue.get_attributes().await.unwrap()["ApproximateNumberOfMessagesNotVisible"],
            "0"
        );
        delete_queue(&queue).await;
    }

    async fn receive_dead_letter(queue: &SqsQueue) -> aws_sdk_sqs::types::Message {
        queue
            .client
            .receive_message()
            .queue_url(&queue.queue_url)
            .max_number_of_messages(1)
            .message_attribute_names("All")
            .send()
            .await
            .unwrap()
            .messages()
            .first()
            .expect("expected a dead letter in the separate SQS queue")
            .clone()
    }

    fn assert_dead_letter(
        message: &aws_sdk_sqs::types::Message,
        original: &JobMetadata,
        source_message_id: &str,
        kind: &str,
        delivery: &str,
        error: &str,
    ) -> JobMetadata {
        let forwarded = JobMetadata::from_bytes(message.body().unwrap().as_bytes()).unwrap();
        assert_eq!(forwarded.id, original.id);
        assert_eq!(forwarded.trace_id, original.trace_id);
        assert_eq!(forwarded.handler_key, original.handler_key);
        assert_eq!(forwarded.data, original.data);
        assert_eq!(forwarded.max_retries, original.max_retries);
        assert_eq!(forwarded.last_error.as_deref(), Some(error));
        let attributes = message.message_attributes().unwrap();
        assert_eq!(
            attributes["RustForgeFailureKind"].string_value(),
            Some(kind)
        );
        assert_eq!(
            attributes["RustForgeSourceMessageId"].string_value(),
            Some(source_message_id)
        );
        assert_eq!(
            attributes["RustForgeDeliveryNumber"].string_value(),
            Some(delivery)
        );
        forwarded
    }

    #[tokio::test]
    #[ignore = "requires TEST_SQS_QUEUE_URL and a loopback ElasticMQ endpoint"]
    async fn sqs_dead_letter_preserves_terminal_and_exhausted_delivery_metadata() {
        let destination = test_queue().await;
        let source = Arc::new(
            test_queue()
                .await
                .with_dead_letter_queue(destination.queue_url.clone())
                .unwrap(),
        );
        let job = TestJob {
            data: "terminal fixture".into(),
        };
        let mut metadata = JobMetadata::new(&job).unwrap();
        metadata.trace_id = Some(Uuid::new_v4());
        metadata.max_retries = 0;
        let terminal_id = source.push(metadata.clone()).await.unwrap();
        let worker = Worker::new(source.clone()).handle::<TestJob>(|_| {
            Box::pin(async { Err(QueueError::JobFailed("terminal fixture".into())) })
        });
        assert!(worker.work_once().await.unwrap());
        let terminal = receive_dead_letter(&destination).await;
        let forwarded = assert_dead_letter(
            &terminal,
            &metadata,
            &terminal_id,
            "failed",
            "1",
            &QueueError::JobFailed("terminal fixture".into()).to_string(),
        );
        assert_eq!(forwarded.attempts, 0);

        let mut second = JobMetadata::new(&job).unwrap();
        second.trace_id = metadata.trace_id;
        second.max_retries = 0;
        let exhausted_id = source.push(second.clone()).await.unwrap();
        let before_expiry = source.reserve_job("default").await.unwrap().unwrap();
        redeliver(&source, &before_expiry).await;
        assert!(source.reserve_job("default").await.unwrap().is_none());
        let exhausted = receive_dead_letter(&destination).await;
        let forwarded = assert_dead_letter(
            &exhausted,
            &second,
            &exhausted_id,
            "exhausted",
            "2",
            "Max retries exhausted after SQS redelivery",
        );
        assert_eq!(forwarded.attempts, 1);
        let source_counts = source.get_attributes().await.unwrap();
        assert_eq!(source_counts["ApproximateNumberOfMessages"], "0");
        assert_eq!(source_counts["ApproximateNumberOfMessagesNotVisible"], "0");
        delete_queue(&source).await;
        delete_queue(&destination).await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_SQS_QUEUE_URL and a loopback ElasticMQ endpoint"]
    async fn sqs_dead_letter_send_failure_keeps_the_original_receipt() {
        let destination = test_queue().await;
        let source = test_queue()
            .await
            .with_dead_letter_queue(destination.queue_url.clone())
            .unwrap();
        delete_queue(&destination).await;
        let mut metadata = JobMetadata::new(&TestJob {
            data: "DLQ outage fixture".into(),
        })
        .unwrap();
        metadata.trace_id = Some(Uuid::new_v4());
        let message_id = source.push(metadata.clone()).await.unwrap();
        let reservation = source.reserve_job("default").await.unwrap().unwrap();

        assert!(matches!(
            source.finish_job(reservation.clone(), JobOutcome::Failed("temporary outage".into())).await,
            Err(QueueError::Backend(message)) if message == "Failed to send SQS dead letter"
        ));
        assert_eq!(
            source.get_attributes().await.unwrap()["ApproximateNumberOfMessagesNotVisible"],
            "1"
        );

        for conflicting in [JobOutcome::Completed, JobOutcome::Retry("conflict".into())] {
            assert!(matches!(
                source.finish_job(reservation.clone(), conflicting).await,
                Err(QueueError::ConfigError(_)),
            ));
        }
        assert_eq!(
            source.get_attributes().await.unwrap()["ApproximateNumberOfMessagesNotVisible"],
            "1"
        );

        let name = destination.queue_url.rsplit('/').next().unwrap();
        let restored = destination
            .client
            .create_queue()
            .queue_name(name)
            .send()
            .await
            .unwrap();
        assert_eq!(restored.queue_url(), Some(destination.queue_url.as_str()));
        source
            .finish_job(reservation, JobOutcome::Failed("temporary outage".into()))
            .await
            .unwrap();
        assert_eq!(
            source.get_attributes().await.unwrap()["ApproximateNumberOfMessagesNotVisible"],
            "0"
        );
        let forwarded = receive_dead_letter(&destination).await;
        assert_dead_letter(
            &forwarded,
            &metadata,
            &message_id,
            "failed",
            "1",
            "temporary outage",
        );

        // Exhaustion happens during reserve, so this path has no worker receipt
        // to retry. Failed forwarding still leaves its underlying SQS message.
        delete_queue(&destination).await;
        metadata.max_retries = 0;
        source.push(metadata).await.unwrap();
        let reservation = source.reserve_job("default").await.unwrap().unwrap();
        redeliver(&source, &reservation).await;
        assert!(matches!(
            source.reserve_job("default").await,
            Err(QueueError::Backend(message)) if message == "Failed to send SQS dead letter"
        ));
        assert_eq!(
            source.get_attributes().await.unwrap()["ApproximateNumberOfMessagesNotVisible"],
            "1"
        );
        delete_queue(&source).await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_SQS_QUEUE_URL and a loopback ElasticMQ endpoint"]
    async fn sqs_receive_yields_after_a_bounded_exhausted_batch() {
        let queue = test_queue().await;
        let mut metadata = JobMetadata::new(&TestJob {
            data: "exhausted backlog".into(),
        })
        .unwrap();
        metadata.max_retries = 0;
        metadata.attempts = 1;
        for _ in 0..MAX_EXHAUSTED_PER_POLL + 2 {
            queue.push(metadata.clone()).await.unwrap();
        }

        assert!(
            timeout(Duration::from_secs(5), queue.reserve_job("default"))
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        assert_eq!(queue.size("default").await.unwrap(), 2);
        delete_queue(&queue).await;
    }

    #[test]
    fn sqs_configured_retry_uses_exact_provider_delay_limit() {
        let mut metadata = JobMetadata::new(&TestJob {
            data: "maximum".into(),
        })
        .unwrap();
        metadata.backoff_secs = vec![900, 0];
        metadata.mark_attempt();
        assert_eq!(schedule_retry(&mut metadata).unwrap(), 900);
        metadata.mark_attempt();
        assert_eq!(schedule_retry(&mut metadata).unwrap(), 0);
        metadata.backoff_secs = vec![901];
        assert!(matches!(
            schedule_retry(&mut metadata),
            Err(QueueError::ConfigError(_))
        ));
    }

    #[tokio::test]
    #[ignore = "requires TEST_SQS_QUEUE_URL and a loopback ElasticMQ endpoint"]
    async fn sqs_configured_backoff_replaces_the_receipt_only_after_publish() {
        let queue = test_queue().await;
        let mut metadata = JobMetadata::new(&TestJob {
            data: "retry fixture".into(),
        })
        .unwrap();
        metadata.backoff_secs = vec![1, 3];
        queue.push(metadata.clone()).await.unwrap();
        let first = queue.reserve_job("default").await.unwrap().unwrap();
        let started = Instant::now();
        queue
            .finish_job(first.clone(), JobOutcome::Retry("transient".into()))
            .await
            .unwrap();
        let attributes = queue.get_attributes().await.unwrap();
        assert_eq!(attributes["ApproximateNumberOfMessagesNotVisible"], "0");
        assert!(matches!(
            queue.finish_job(first, JobOutcome::Completed).await,
            Err(QueueError::JobNotFound(_)),
        ));
        let next = queue.reserve_job("default").await.unwrap().unwrap();
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!(next.metadata().id, metadata.id);
        assert_eq!(next.metadata().backoff_secs, metadata.backoff_secs);
        assert_eq!(next.metadata().attempts, 1);
        assert_eq!(next.metadata().last_error.as_deref(), Some("transient"));
        queue.finish_job(next, JobOutcome::Completed).await.unwrap();
        delete_queue(&queue).await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_SQS_QUEUE_URL and a loopback ElasticMQ endpoint"]
    async fn sqs_rejects_unsupported_backoff_and_runtime_before_publish_or_ack() {
        let queue = Arc::new(test_queue().await);
        let fallback = Arc::new(crate::MemoryQueue::new());
        let failover = crate::FailoverQueue::with_default_timeout(queue.clone(), fallback.clone());
        let mut metadata = JobMetadata::new(&TestJob {
            data: "invalid fixture".into(),
        })
        .unwrap();
        metadata.backoff_secs = vec![1, 901];
        assert!(matches!(
            failover.push(metadata.clone()).await,
            Err(QueueError::ConfigError(_)),
        ));
        assert_eq!(fallback.size("default").await.unwrap(), 0);
        assert_eq!(queue.size("default").await.unwrap(), 0);

        let mut invalid_runtime = metadata.clone();
        invalid_runtime.backoff_secs.clear();
        invalid_runtime.timeout_secs = u64::MAX;
        assert!(matches!(
            queue.push(invalid_runtime.clone()).await,
            Err(QueueError::ConfigError(_)),
        ));

        // Bypass the RustForge producer to mimic a payload from another SQS
        // writer. The receiver must reject both envelopes without ACKing them.
        for forged in [metadata, invalid_runtime] {
            queue
                .client
                .send_message()
                .queue_url(&queue.queue_url)
                .message_body(serde_json::to_string(&forged).unwrap())
                .send()
                .await
                .unwrap();
            assert!(matches!(
                queue.reserve_job("default").await,
                Err(QueueError::ConfigError(_))
            ));
        }
        assert_eq!(
            queue.get_attributes().await.unwrap()["ApproximateNumberOfMessagesNotVisible"],
            "2"
        );
        delete_queue(&queue).await;
    }
}

#[cfg(test)]
#[path = "sqs/tests.rs"]
mod protocol_tests;
