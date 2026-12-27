//! Shared control state for worker and scheduler processes.

/// Administrative state for one worker connection or scheduler namespace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlState {
    pub paused: bool,
    pub generation: u64,
}

/// Atomic change to a control state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlAction {
    Pause,
    Resume,
    Restart,
}

impl ControlState {
    /// Apply a control action independent of the underlying store.
    pub fn apply(&mut self, action: ControlAction) -> crate::QueueResult<()> {
        match action {
            ControlAction::Pause => self.paused = true,
            ControlAction::Resume => self.paused = false,
            ControlAction::Restart => {
                self.generation = self.generation.checked_add(1).ok_or_else(|| {
                    crate::QueueError::ConfigError("Control generation exhausted".into())
                })?;
            }
        }
        Ok(())
    }
}

/// Whether an operator allows a worker to take its next reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerDirective {
    Run,
    Pause,
    Stop,
}

/// Admission source checked before every reservation in a controlled worker.
#[async_trait::async_trait]
pub trait WorkerControl: Send + Sync {
    /// Decide whether the worker may reserve from this logical queue.
    async fn directive(&self, queue: &str) -> crate::QueueResult<WorkerDirective>;
}

/// Result of one controlled poll across a worker's configured queues.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueuePoll {
    /// One reservation was processed and acknowledged.
    Attempt(crate::WorkOutcome),
    /// All available queues had no ready jobs.
    Empty,
    /// At least one queue was paused, and no reservation was processed.
    Paused,
    /// The controller asked this worker to stop.
    Stopped,
}

/// Operator event raised when a monitored queue exceeds its expected depth.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct QueueBusy {
    pub connection: String,
    pub queue: String,
    pub size: usize,
    pub maximum: usize,
}

/// Shared Redis control state using the same verified transport as the Redis queue.
#[cfg(feature = "redis-backend")]
#[derive(Clone)]
pub struct RedisControl {
    redis: crate::RedisQueue,
    namespace: String,
}

#[cfg(feature = "redis-backend")]
impl RedisControl {
    /// Open a persistent control namespace. Redis TLS uses the framework's pure ML-KEM policy.
    pub async fn new(url: &str, namespace: &str) -> crate::QueueResult<Self> {
        check_control_name(namespace)?;
        let redis = crate::RedisQueue::new(url, "rf-control").await?;
        Ok(Self {
            redis,
            namespace: namespace.to_owned(),
        })
    }

    /// Read both fields from one server response.
    pub async fn read(&self, scope: &str) -> crate::QueueResult<ControlState> {
        let key = self.key(scope)?;
        let mut connection = self.redis.connection().await?;
        Self::read_from(
            redis::cmd("HMGET")
                .arg(key)
                .arg("paused")
                .arg("generation")
                .query_async::<(Option<u8>, Option<u64>)>(&mut connection)
                .await,
        )
    }

    /// Mutate the state and read the result in the same Redis transaction.
    pub async fn change(
        &self,
        scope: &str,
        action: ControlAction,
    ) -> crate::QueueResult<ControlState> {
        let key = self.key(scope)?;
        let mut connection = self.redis.connection().await?;
        let mut pipe = redis::pipe();
        pipe.atomic();
        match action {
            ControlAction::Pause | ControlAction::Resume => {
                pipe.cmd("HSET")
                    .arg(&key)
                    .arg("paused")
                    .arg(u8::from(action == ControlAction::Pause));
            }
            ControlAction::Restart => {
                pipe.cmd("HINCRBY").arg(&key).arg("generation").arg(1);
            }
        }
        pipe.cmd("HMGET").arg(&key).arg("paused").arg("generation");
        let (_, result): (i64, (Option<u8>, Option<u64>)) = pipe
            .query_async(&mut connection)
            .await
            .map_err(|_| crate::QueueError::BackendError("Redis control update failed".into()))?;
        Self::read_from(Ok(result))
    }

    fn key(&self, scope: &str) -> crate::QueueResult<String> {
        check_control_name(scope)?;
        Ok(format!("rf:control:{}:{scope}", self.namespace))
    }

    fn read_from(
        result: redis::RedisResult<(Option<u8>, Option<u64>)>,
    ) -> crate::QueueResult<ControlState> {
        let (paused, generation) = result
            .map_err(|_| crate::QueueError::BackendError("Redis control read failed".into()))?;
        if paused.is_some_and(|paused| paused > 1) {
            return Err(crate::QueueError::BackendError(
                "Invalid Redis pause state".into(),
            ));
        }
        Ok(ControlState {
            paused: paused == Some(1),
            generation: generation.unwrap_or(0),
        })
    }
}

#[cfg(feature = "redis-backend")]
fn check_control_name(value: &str) -> crate::QueueResult<()> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(crate::QueueError::ConfigError(
            "Invalid control namespace or scope".into(),
        ));
    }
    Ok(())
}
