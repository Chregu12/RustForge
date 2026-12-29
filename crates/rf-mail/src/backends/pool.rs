//! Ordered failover and round-robin mail transport selection.

use crate::{Mail, MailError, MailResult, Mailer};
use async_trait::async_trait;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::time::Instant;

/// Uses existing mailers with an ordered failover or round-robin policy.
///
/// After a transport failure that member is skipped for the retry interval.
/// Cloned handles share the health state and round-robin counter.
/// Application-level message rejection and recipient suppression stop delivery.
#[derive(Clone)]
pub struct TransportPool {
    state: Arc<Pool>,
}

struct Pool {
    members: Vec<Arc<dyn Mailer>>,
    failed_at: Mutex<Vec<Option<Instant>>>,
    retry_after: Duration,
    next: Option<AtomicUsize>,
}

impl TransportPool {
    /// Always prefer the first healthy backend.
    pub fn failover(members: Vec<Arc<dyn Mailer>>, retry_after: Duration) -> MailResult<Self> {
        Self::new(members, retry_after, None)
    }

    /// Rotate the first choice across backends, then try other healthy members.
    pub fn round_robin(members: Vec<Arc<dyn Mailer>>, retry_after: Duration) -> MailResult<Self> {
        Self::new(members, retry_after, Some(AtomicUsize::new(0)))
    }

    fn new(
        members: Vec<Arc<dyn Mailer>>,
        retry_after: Duration,
        next: Option<AtomicUsize>,
    ) -> MailResult<Self> {
        if members.is_empty() {
            return Err(MailError::ConfigError(
                "A mail transport pool requires a member".into(),
            ));
        }
        let failed_at = Mutex::new(vec![None; members.len()]);
        Ok(Self {
            state: Arc::new(Pool {
                members,
                failed_at,
                retry_after,
                next,
            }),
        })
    }
}

#[async_trait]
impl Mailer for TransportPool {
    async fn send(&self, mail: Mail) -> MailResult<()> {
        let state = &self.state;
        let count = state.members.len();
        let start = state
            .next
            .as_ref()
            .map_or(0, |next| next.fetch_add(1, Ordering::Relaxed) % count);
        let mut attempted = None;
        for offset in 0..count {
            let member = (start + offset) % count;
            let failed = state.failed_at.lock().unwrap()[member];
            if failed.is_some_and(|last_failure| last_failure.elapsed() < state.retry_after) {
                continue;
            }
            match state.members[member].send(mail.clone()).await {
                Ok(()) => {
                    let mut failed_at = state.failed_at.lock().unwrap();
                    if failed_at[member] == failed {
                        failed_at[member] = None;
                    }
                    return Ok(());
                }
                Err(
                    error @ (MailError::SendFailed(_)
                    | MailError::SmtpTransportError(_)
                    | MailError::IoError(_)),
                ) => {
                    state.failed_at.lock().unwrap()[member] = Some(Instant::now());
                    attempted = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(attempted.unwrap_or_else(|| {
            MailError::SendFailed("Every configured mail transport is cooling down".into())
        }))
    }
}
