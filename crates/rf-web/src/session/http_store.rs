use std::collections::{hash_map::Entry, HashMap, HashSet};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(any(feature = "session-sqlite", feature = "session-postgres"))]
use super::driver::SessionError;
use super::driver::SessionResult;
#[cfg(feature = "session-postgres")]
use super::postgres::PostgresSessions;
#[cfg(feature = "session-redis")]
use super::redis::RedisSessions;
#[cfg(feature = "session-sqlite")]
use super::sqlite::SqliteSessions;
use super::SessionStore;
use crate::csrf::CsrfToken;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SessionData {
    pub(crate) values: HashMap<String, Value>,
    pub(crate) flash_new: HashSet<String>,
    pub(crate) flash_old: HashSet<String>,
    pub(crate) csrf_token: Option<CsrfToken>,
}

impl SessionData {
    fn age_flash(&mut self) -> bool {
        let has_flash = !self.flash_old.is_empty() || !self.flash_new.is_empty();
        for key in self.flash_old.drain() {
            if !self.flash_new.contains(&key) {
                self.values.remove(&key);
            }
        }
        self.flash_old = std::mem::take(&mut self.flash_new);
        has_flash
    }
}

pub(crate) struct StoredSession {
    pub(crate) data: SessionData,
    pub(crate) revision: i64,
    pub(crate) expires_at: i64,
}

pub(crate) struct RequestSession {
    pub(crate) id: String,
    pub(crate) data: SessionData,
    pub(crate) dirty: bool,
    origin: Option<(String, i64)>,
    invalidate: bool,
}

impl RequestSession {
    pub(crate) fn new(id: String) -> Self {
        Self {
            id,
            data: SessionData::default(),
            dirty: false,
            origin: None,
            invalidate: false,
        }
    }

    pub(crate) fn loaded(id: String, row: StoredSession) -> Self {
        let revision = row.revision;
        Self {
            id: id.clone(),
            data: row.data,
            dirty: false,
            origin: Some((id, revision)),
            invalidate: false,
        }
    }

    pub(crate) fn age_flash(&mut self) {
        self.dirty |= self.data.age_flash();
    }

    pub(crate) fn rotate(&mut self, invalidate: bool) {
        self.id = SessionStore::generate_id();
        if invalidate {
            self.data = SessionData::default();
            self.invalidate = true;
        } else {
            self.data.csrf_token = None;
        }
    }

    pub(crate) fn operation(&self) -> SaveOperation<'_> {
        match &self.origin {
            None => SaveOperation::Create,
            Some((id, _)) if self.invalidate => SaveOperation::Replace { id, revision: None },
            Some((id, revision)) if *id != self.id => SaveOperation::Replace {
                id,
                revision: Some(*revision),
            },
            Some((_, revision)) if self.dirty => SaveOperation::Update {
                revision: *revision,
            },
            Some(_) => SaveOperation::Touch,
        }
    }
}

pub(crate) enum SaveOperation<'a> {
    Create,
    Touch,
    Update { revision: i64 },
    Replace { id: &'a str, revision: Option<i64> },
}

#[derive(Default)]
pub(crate) struct MemorySessions {
    pub(crate) records: RwLock<HashMap<String, StoredSession>>,
}

impl MemorySessions {
    pub(crate) fn load(&self, id: &str, now: i64) -> Option<StoredSession> {
        let records = self.records.read().unwrap();
        let row = records.get(id).filter(|row| row.expires_at > now)?;
        Some(StoredSession {
            data: row.data.clone(),
            revision: row.revision,
            expires_at: row.expires_at,
        })
    }

    pub(crate) fn save(&self, session: RequestSession, now: i64, expires_at: i64) -> bool {
        let mut records = self.records.write().unwrap();
        match session.operation() {
            SaveOperation::Create => {
                let Entry::Vacant(entry) = records.entry(session.id) else {
                    return false;
                };
                entry.insert(StoredSession {
                    data: session.data,
                    revision: 0,
                    expires_at,
                });
            }
            SaveOperation::Touch => {
                let Some(row) = records
                    .get_mut(&session.id)
                    .filter(|row| row.expires_at > now)
                else {
                    return false;
                };
                row.expires_at = row.expires_at.max(expires_at);
            }
            SaveOperation::Update { revision } => {
                let Some(row) = records
                    .get_mut(&session.id)
                    .filter(|row| row.expires_at > now && row.revision == revision)
                else {
                    return false;
                };
                row.data = session.data;
                row.expires_at = row.expires_at.max(expires_at);
                row.revision += 1;
            }
            SaveOperation::Replace { id, revision } => {
                let can_replace = records.get(id).is_some_and(|row| {
                    row.expires_at > now && revision.is_none_or(|revision| row.revision == revision)
                });
                if !can_replace || records.contains_key(&session.id) {
                    return false;
                }
                records.remove(id);
                records.insert(
                    session.id,
                    StoredSession {
                        data: session.data,
                        revision: 0,
                        expires_at,
                    },
                );
            }
        }
        true
    }

    pub(crate) fn prune(&self, now: i64) -> u64 {
        let mut records = self.records.write().unwrap();
        let count = records.len();
        records.retain(|_, row| row.expires_at > now);
        (count - records.len()) as u64
    }
}

#[derive(Clone)]
pub(crate) enum HttpSessionStore {
    Memory(Arc<MemorySessions>),
    #[cfg(feature = "session-sqlite")]
    Sqlite(SqliteSessions),
    #[cfg(feature = "session-postgres")]
    Postgres(PostgresSessions),
    #[cfg(feature = "session-redis")]
    Redis(Arc<RedisSessions>),
}

impl HttpSessionStore {
    pub(crate) async fn load(&self, id: &str) -> SessionResult<Option<StoredSession>> {
        match self {
            Self::Memory(store) => Ok(store.load(id, unix_milliseconds())),
            #[cfg(feature = "session-sqlite")]
            Self::Sqlite(store) => store.load(id).await,
            #[cfg(feature = "session-postgres")]
            Self::Postgres(store) => store.load(id).await,
            #[cfg(feature = "session-redis")]
            Self::Redis(store) => store.load(id).await,
        }
    }

    pub(crate) async fn save(
        &self,
        session: RequestSession,
        idle_millis: i64,
    ) -> SessionResult<bool> {
        match self {
            Self::Memory(store) => {
                let now = unix_milliseconds();
                Ok(store.save(session, now, now.saturating_add(idle_millis)))
            }
            #[cfg(feature = "session-sqlite")]
            Self::Sqlite(store) => store.save(session, idle_millis).await,
            #[cfg(feature = "session-postgres")]
            Self::Postgres(store) => store.save(session, idle_millis).await,
            #[cfg(feature = "session-redis")]
            Self::Redis(store) => store.save(session, idle_millis).await,
        }
    }

    pub(crate) async fn prune(&self) -> SessionResult<u64> {
        match self {
            Self::Memory(store) => Ok(store.prune(unix_milliseconds())),
            #[cfg(feature = "session-sqlite")]
            Self::Sqlite(store) => store.prune().await,
            #[cfg(feature = "session-postgres")]
            Self::Postgres(store) => store.prune().await,
            #[cfg(feature = "session-redis")]
            Self::Redis(_) => Ok(0),
        }
    }
}

pub(crate) fn unix_milliseconds() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

#[cfg(any(feature = "session-sqlite", feature = "session-postgres"))]
pub(crate) fn storage_error(error: sqlx::Error) -> SessionError {
    SessionError::StorageError(error.to_string())
}

#[cfg(any(feature = "session-sqlite", feature = "session-postgres"))]
pub(crate) fn serialization_error(error: serde_json::Error) -> SessionError {
    SessionError::SerializationError(error.to_string())
}
