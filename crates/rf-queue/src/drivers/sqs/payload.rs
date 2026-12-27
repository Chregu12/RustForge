//! Wire representation for SQS payloads larger than the configured inline limit.

use super::{JobMetadata, QueueError, QueueResult};
use async_trait::async_trait;
use rf_cache::Cache;
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

pub(super) const SQS_MAX_BODY: usize = 1024 * 1024;
const MAX_OFFLOADED_PAYLOAD: usize = 32 * 1024 * 1024;
const POINTER_PREFIX: &str = "rf-sqs-overflow-v1:";

#[async_trait]
trait StringCache: Send + Sync {
    async fn save(&self, key: &str, value: &str, ttl: Duration) -> QueueResult<()>;
    async fn load(&self, key: &str) -> QueueResult<Option<String>>;
}

#[async_trait]
impl<C: Cache> StringCache for C {
    async fn save(&self, key: &str, value: &str, ttl: Duration) -> QueueResult<()> {
        self.set(key, &value, ttl)
            .await
            .map_err(|_| QueueError::Backend("Could not write the SQS payload cache".into()))
    }

    async fn load(&self, key: &str) -> QueueResult<Option<String>> {
        self.get(key)
            .await
            .map_err(|_| QueueError::Backend("Could not read the SQS payload cache".into()))
    }
}

pub(super) struct Overflow {
    cache: Arc<dyn StringCache>,
    namespace: String,
    inline_limit: usize,
    ttl: Duration,
}

impl Overflow {
    pub(super) fn new<C: Cache + 'static>(
        cache: Arc<C>,
        namespace: &str,
        inline_limit: usize,
        ttl: Duration,
    ) -> QueueResult<Self> {
        if !(1024..=SQS_MAX_BODY).contains(&inline_limit)
            || ttl.is_zero()
            || namespace.is_empty()
            || namespace.len() > 128
            || !namespace
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(QueueError::ConfigError(
                "Invalid SQS payload cache namespace, inline limit, or retention".into(),
            ));
        }
        Ok(Self {
            cache,
            namespace: namespace.to_owned(),
            inline_limit,
            ttl,
        })
    }

    fn key(&self, id: Uuid) -> String {
        format!("rf:sqs:overflow:v1:{}:{id}", self.namespace)
    }
}

pub(super) async fn encode(
    config: Option<&Overflow>,
    metadata: &JobMetadata,
    attributes_bytes: usize,
) -> QueueResult<String> {
    let payload = serde_json::to_string(metadata)
        .map_err(|_| QueueError::SerializationError("Could not encode SQS job".into()))?;
    let limit = config.map_or(SQS_MAX_BODY, |config| config.inline_limit);
    if payload.len() <= limit.saturating_sub(attributes_bytes) {
        return Ok(payload);
    }
    let config = config.ok_or_else(|| {
        QueueError::ConfigError("SQS message exceeds the body limit without a payload cache".into())
    })?;
    if payload.len() > MAX_OFFLOADED_PAYLOAD {
        return Err(QueueError::ConfigError(
            "SQS offloaded payload exceeds the RustForge 32 MiB limit".into(),
        ));
    }
    let id = Uuid::new_v4();
    config
        .cache
        .save(&config.key(id), &payload, config.ttl)
        .await?;
    Ok(format!("{POINTER_PREFIX}{id}"))
}

pub(super) async fn decode(config: Option<&Overflow>, body: &str) -> QueueResult<JobMetadata> {
    let Some(reference) = body.strip_prefix(POINTER_PREFIX) else {
        return JobMetadata::from_bytes(body.as_bytes());
    };
    let id = Uuid::parse_str(reference)
        .map_err(|_| QueueError::SerializationError("Invalid SQS payload pointer".into()))?;
    let config = config.ok_or_else(|| {
        QueueError::ConfigError("SQS delivery requires a configured payload cache".into())
    })?;
    let payload = config.cache.load(&config.key(id)).await?.ok_or_else(|| {
        QueueError::Backend("SQS payload cache entry is missing or expired".into())
    })?;
    if payload.len() > MAX_OFFLOADED_PAYLOAD {
        return Err(QueueError::Backend(
            "SQS payload cache entry exceeds the size limit".into(),
        ));
    }
    JobMetadata::from_bytes(payload.as_bytes())
}
