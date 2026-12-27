//! In-memory queue backend for development

use crate::error::{QueueError, QueueResult};
use crate::job::JobMetadata;
use crate::queue::{JobReservation, Queue};
use crate::EnqueuePolicy;
use async_trait::async_trait;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::Mutex;

/// In-memory queue backend
#[derive(Clone)]
pub struct MemoryQueue {
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    queues: HashMap<String, VecDeque<JobMetadata>>,
    in_flight: HashMap<String, JobMetadata>,
    failed: HashMap<String, JobMetadata>,
    owners: HashMap<(String, String), Owner>,
}

struct Owner {
    id: String,
    expires_at: Option<time::OffsetDateTime>,
}

impl State {
    fn enqueue(&mut self, metadata: JobMetadata) {
        self.queues
            .entry(metadata.queue.clone())
            .or_default()
            .push_back(metadata);
    }

    fn owner_key(job: &JobMetadata, policy: &EnqueuePolicy) -> (String, String) {
        (job.queue.clone(), policy.field(job))
    }

    fn push(&mut self, job: JobMetadata) -> String {
        let id = job.id.clone();
        if let Some(policy) = &job.enqueue_policy {
            let field = Self::owner_key(&job, policy);
            let now = time::OffsetDateTime::now_utc();
            self.owners
                .retain(|_, owner| owner.expires_at.is_none_or(|at| at > now));
            let expires_at = match policy {
                EnqueuePolicy::Unique { seconds, .. } => {
                    if let Some(owner) = self.owners.get(&field) {
                        return owner.id.clone();
                    }
                    Some(now + time::Duration::seconds(*seconds as i64))
                }
                EnqueuePolicy::Debounce { .. } => {
                    if let (Some(owner), Some(pending)) =
                        (self.owners.get(&field), self.queues.get_mut(&job.queue))
                    {
                        pending.retain(|candidate| candidate.id != owner.id);
                    }
                    None
                }
            };
            self.owners.insert(
                field,
                Owner {
                    id: id.clone(),
                    expires_at,
                },
            );
        }
        self.enqueue(job);
        id
    }

    fn remove_owner(&mut self, job: &JobMetadata) {
        if let Some(policy) = &job.enqueue_policy {
            let field = Self::owner_key(job, policy);
            if self
                .owners
                .get(&field)
                .is_some_and(|owner| owner.id == job.id)
            {
                self.owners.remove(&field);
            }
        }
    }

    fn may_retry(&self, job: &JobMetadata) -> bool {
        match &job.enqueue_policy {
            Some(policy @ EnqueuePolicy::Debounce { .. }) => self
                .owners
                .get(&Self::owner_key(job, policy))
                .is_some_and(|owner| owner.id == job.id),
            _ => true,
        }
    }
}

impl MemoryQueue {
    /// Create new memory queue
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
        }
    }
}

impl Default for MemoryQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Queue for MemoryQueue {
    async fn push(&self, mut metadata: JobMetadata) -> QueueResult<String> {
        metadata.validate_backoff()?;
        metadata.prepare_enqueue_policy()?;
        let job_id = self.state.lock().await.push(metadata);
        tracing::debug!(job_id = %job_id, "Job pushed to memory queue");
        Ok(job_id)
    }

    async fn reserve(&self, queue: &str) -> QueueResult<Option<JobMetadata>> {
        let mut state = self.state.lock().await;
        let Some(queue_jobs) = state.queues.get_mut(queue) else {
            return Ok(None);
        };
        // Choose the first job at the highest ready priority.
        let Some((position, _)) = queue_jobs
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, job)| job.should_execute())
            .max_by_key(|(_, job)| job.priority)
        else {
            return Ok(None);
        };
        let mut job = queue_jobs
            .remove(position)
            .expect("selected queue position exists");
        job.mark_attempt();
        if matches!(
            job.enqueue_policy,
            Some(EnqueuePolicy::Unique {
                until_processing: true,
                ..
            })
        ) {
            state.remove_owner(&job);
        }
        state.in_flight.insert(job.id.clone(), job.clone());
        Ok(Some(job))
    }

    async fn reserve_job(&self, queue: &str) -> QueueResult<Option<JobReservation>> {
        // The in-process driver increments the attempt during reserve.
        Ok(self.reserve(queue).await?.map(|metadata| JobReservation {
            attempt_number: metadata.attempts,
            ..metadata.into()
        }))
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        let mut state = self.state.lock().await;
        if let Some(job) = state.in_flight.remove(job_id) {
            state.remove_owner(&job);
        }
        tracing::debug!(job_id = %job_id, "Job completed");
        Ok(())
    }

    async fn fail(&self, job_id: &str, error: &str) -> QueueResult<()> {
        // Move the job out of the in-flight set into the dead-letter map, keeping
        // its full metadata so it is observable via `failed()`. If we never saw
        // the job reserved (e.g. a direct `fail` call), persist a minimal record
        // rather than silently dropping it.
        let mut state = self.state.lock().await;
        let mut metadata = state
            .in_flight
            .remove(job_id)
            .unwrap_or_else(|| JobMetadata {
                id: job_id.to_string(),
                dispatch_id: None,
                job_type: String::new(),
                handler_key: String::new(),
                trace_id: None,
                context: Default::default(),
                data: Vec::new(),
                queue: String::new(),
                attempts: 0,
                max_retries: 0,
                max_attempts: None,
                max_exceptions: None,
                count_crashes_as_exceptions: false,
                backoff_secs: Vec::new(),
                enqueue_policy: None,
                message_group: None,
                deduplication_id: None,
                priority: 0,
                timeout_secs: 0,
                fail_on_timeout: false,
                delete_when_missing_models: false,
                retry_until: None,
                release_after: None,
                created_at: time::OffsetDateTime::now_utc(),
                execute_at: None,
                last_error: None,
            });
        metadata.mark_error(error.to_string());

        state.remove_owner(&metadata);
        state.failed.insert(job_id.to_string(), metadata);

        tracing::warn!(job_id = %job_id, "Job failed permanently");
        Ok(())
    }

    async fn retry(&self, mut metadata: JobMetadata) -> QueueResult<()> {
        if !metadata.can_retry() {
            return Err(QueueError::JobFailed("Max retries exceeded".to_string()));
        }

        metadata.apply_backoff(metadata.attempts)?;

        let mut state = self.state.lock().await;
        state.in_flight.remove(&metadata.id);
        if state.may_retry(&metadata) {
            state.enqueue(metadata);
        }
        Ok(())
    }

    async fn failed(&self) -> QueueResult<Vec<JobMetadata>> {
        Ok(self.state.lock().await.failed.values().cloned().collect())
    }

    async fn size(&self, queue: &str) -> QueueResult<usize> {
        let state = self.state.lock().await;
        Ok(state.queues.get(queue).map(|q| q.len()).unwrap_or(0))
    }

    async fn pending_size(&self, queue: &str) -> QueueResult<usize> {
        let state = self.state.lock().await;
        let now = time::OffsetDateTime::now_utc();
        Ok(state
            .queues
            .get(queue)
            .into_iter()
            .flatten()
            .filter(|job| job.execute_at.is_none_or(|due| due <= now))
            .count())
    }

    async fn delayed_size(&self, queue: &str) -> QueueResult<usize> {
        let state = self.state.lock().await;
        let now = time::OffsetDateTime::now_utc();
        Ok(state
            .queues
            .get(queue)
            .into_iter()
            .flatten()
            .filter(|job| job.execute_at.is_some_and(|due| due > now))
            .count())
    }

    async fn reserved_size(&self, queue: &str) -> QueueResult<usize> {
        Ok(self
            .state
            .lock()
            .await
            .in_flight
            .values()
            .filter(|job| job.queue == queue)
            .count())
    }

    async fn creation_time_of_oldest_pending_job(
        &self,
        queue: &str,
    ) -> QueueResult<Option<time::OffsetDateTime>> {
        let state = self.state.lock().await;
        let now = time::OffsetDateTime::now_utc();
        Ok(state
            .queues
            .get(queue)
            .into_iter()
            .flatten()
            .filter(|job| job.execute_at.is_none_or(|due| due <= now))
            .map(|job| job.created_at)
            .min())
    }

    async fn clear(&self, queue: &str) -> QueueResult<()> {
        let mut state = self.state.lock().await;
        if let Some(removed) = state.queues.remove(queue) {
            for job in removed {
                state.remove_owner(&job);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::Job;
    use async_trait::async_trait;
    use serde::{Deserialize, Serialize};

    #[derive(Serialize, Deserialize)]
    struct TestJob {
        message: String,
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

    #[tokio::test]
    async fn test_push_and_reserve() {
        let queue = MemoryQueue::new();
        let job = TestJob {
            message: "test".to_string(),
        };

        let metadata = JobMetadata::new(&job).unwrap();
        queue.push(metadata).await.unwrap();

        let reserved = queue.reserve("default").await.unwrap();
        assert!(reserved.is_some());
        assert_eq!(reserved.unwrap().job_type, "test_job");
    }

    #[tokio::test]
    async fn test_queue_size() {
        let queue = MemoryQueue::new();
        let job = TestJob {
            message: "test".to_string(),
        };

        assert_eq!(queue.size("default").await.unwrap(), 0);

        let metadata = JobMetadata::new(&job).unwrap();
        queue.push(metadata).await.unwrap();

        assert_eq!(queue.size("default").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn test_clear_queue() {
        let queue = MemoryQueue::new();
        let job = TestJob {
            message: "test".to_string(),
        };

        let metadata = JobMetadata::new(&job).unwrap();
        queue.push(metadata).await.unwrap();

        queue.clear("default").await.unwrap();
        assert_eq!(queue.size("default").await.unwrap(), 0);
    }
}
