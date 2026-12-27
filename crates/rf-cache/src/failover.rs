//! Ordered failover for independent cache stores.

use crate::{Cache, CacheError, CacheResult};
use async_trait::async_trait;
use serde::{de::DeserializeOwned, Serialize};
use std::{future::Future, sync::Arc, time::Duration};
use tokio::sync::broadcast;

/// Emitted when the primary store reports a backend failure or exceeds its deadline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheFailedOver {
    pub primary: Arc<str>,
    pub fallback: Arc<str>,
    pub operation: &'static str,
    pub timed_out: bool,
}

/// Try the primary store first for each operation. Fall back only on a
/// backend error or elapsed deadline. A successful miss is authoritative.
///
/// Both caches remain independent. A successful fallback write can become
/// invisible once the primary recovers. Use this for rebuildable cache data.
/// Do not use independent cache stores as a distributed lock or rate limiter.
#[derive(Clone)]
pub struct FailoverCache<P, S> {
    primary: P,
    fallback: S,
    primary_name: Arc<str>,
    fallback_name: Arc<str>,
    timeout: Duration,
    events: broadcast::Sender<CacheFailedOver>,
}

impl<P: Cache, S: Cache> FailoverCache<P, S> {
    /// Apply a deadline to each backend attempt. If a backend is itself a
    /// failover cache, this deadline covers its entire operation.
    pub fn new(
        primary: (impl Into<Arc<str>>, P),
        fallback: (impl Into<Arc<str>>, S),
        timeout: Duration,
    ) -> CacheResult<Self> {
        if timeout.is_zero() {
            return Err(CacheError::Backend(
                "Cache backend timeout must be positive".into(),
            ));
        }
        let (events, _) = broadcast::channel(128);
        Ok(Self {
            primary: primary.1,
            fallback: fallback.1,
            primary_name: primary.0.into(),
            fallback_name: fallback.0.into(),
            timeout,
            events,
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CacheFailedOver> {
        self.events.subscribe()
    }

    async fn attempt<T>(
        &self,
        operation: &'static str,
        primary: impl Future<Output = CacheResult<T>>,
        fallback: impl Future<Output = CacheResult<T>>,
    ) -> CacheResult<T> {
        let timed_out = match tokio::time::timeout(self.timeout, primary).await {
            Ok(Err(CacheError::Backend(_))) => false,
            Err(_) => true,
            Ok(result) => return result,
        };
        let _ = self.events.send(CacheFailedOver {
            primary: self.primary_name.clone(),
            fallback: self.fallback_name.clone(),
            operation,
            timed_out,
        });
        tokio::time::timeout(self.timeout, fallback)
            .await
            .map_err(|_| CacheError::Backend("Fallback cache operation timed out".into()))?
    }
}

#[async_trait]
impl<P: Cache, S: Cache> Cache for FailoverCache<P, S> {
    async fn get<T: DeserializeOwned + Send>(&self, key: &str) -> CacheResult<Option<T>> {
        self.attempt("get", self.primary.get(key), self.fallback.get(key))
            .await
    }

    async fn set<T: Serialize + Sync>(
        &self,
        key: &str,
        value: &T,
        ttl: Duration,
    ) -> CacheResult<()> {
        self.attempt(
            "set",
            self.primary.set(key, value, ttl),
            self.fallback.set(key, value, ttl),
        )
        .await
    }

    async fn delete(&self, key: &str) -> CacheResult<()> {
        self.attempt(
            "delete",
            self.primary.delete(key),
            self.fallback.delete(key),
        )
        .await
    }

    async fn exists(&self, key: &str) -> CacheResult<bool> {
        self.attempt(
            "exists",
            self.primary.exists(key),
            self.fallback.exists(key),
        )
        .await
    }

    async fn flush(&self) -> CacheResult<()> {
        self.attempt("flush", self.primary.flush(), self.fallback.flush())
            .await
    }

    async fn increment(&self, key: &str, amount: i64) -> CacheResult<i64> {
        self.attempt(
            "increment",
            self.primary.increment(key, amount),
            self.fallback.increment(key, amount),
        )
        .await
    }

    async fn touch(&self, key: &str, ttl: Duration) -> CacheResult<bool> {
        self.attempt(
            "touch",
            self.primary.touch(key, ttl),
            self.fallback.touch(key, ttl),
        )
        .await
    }
}
