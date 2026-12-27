use std::time::Duration;

use redis::aio::{ConnectionManager, ConnectionManagerConfig};

use super::driver::{SessionError, SessionResult};
use super::http_store::{RequestSession, SaveOperation, StoredSession};

static SAVE: &str = r#"
local current, target = KEYS[1], KEYS[2]
local action, revision, payload, lifetime = ARGV[1], ARGV[2], ARGV[3], tonumber(ARGV[4])
if action == 'create' or action == 'replace' then
    if redis.call('EXISTS', target) == 1 then return 0 end
    if action == 'replace' then
        local stored = redis.call('HGET', current, 'revision')
        if not stored or (revision ~= '' and stored ~= revision) then return 0 end
    end
    redis.call('HSET', target, 'revision', 0, 'payload', payload)
    redis.call('PEXPIRE', target, lifetime)
    if action == 'replace' then redis.call('DEL', current) end
    return 1
end
local remaining = redis.call('PTTL', current)
if remaining < 0 then return 0 end
if action == 'update' then
    if redis.call('HGET', current, 'revision') ~= revision then return 0 end
    redis.call('HINCRBY', current, 'revision', 1)
    redis.call('HSET', current, 'payload', payload)
end
if lifetime > remaining then redis.call('PEXPIRE', current, lifetime) end
return 1
"#;

pub(crate) struct RedisSessions {
    connection: ConnectionManager,
    namespace: String,
}

impl RedisSessions {
    pub(crate) async fn new(client: redis::Client, namespace: String) -> SessionResult<Self> {
        let config = ConnectionManagerConfig::new()
            .set_number_of_retries(2)
            .set_connection_timeout(Duration::from_secs(5))
            .set_response_timeout(Duration::from_secs(5));
        let connection = ConnectionManager::new_with_config(client, config)
            .await
            .map_err(storage_error)?;
        Ok(Self {
            connection,
            namespace,
        })
    }

    fn key(&self, id: &str) -> String {
        format!("rf-web:{{{}}}:{}", self.namespace, id)
    }

    pub(crate) async fn load(&self, id: &str) -> SessionResult<Option<StoredSession>> {
        let (revision, payload): (Option<i64>, Option<Vec<u8>>) = redis::cmd("HMGET")
            .arg(self.key(id))
            .arg("revision")
            .arg("payload")
            .query_async(&mut self.connection.clone())
            .await
            .map_err(storage_error)?;
        match (revision, payload) {
            (Some(revision), Some(payload)) => Ok(Some(StoredSession {
                data: serde_json::from_slice(&payload)
                    .map_err(|error| SessionError::SerializationError(error.to_string()))?,
                revision,
                // Redis owns expiry, and only its TTL is consulted during writes.
                expires_at: i64::MAX,
            })),
            (None, None) => Ok(None),
            _ => Err(SessionError::StorageError(
                "Incomplete Redis session record".into(),
            )),
        }
    }

    pub(crate) async fn save(&self, session: RequestSession, lifetime: i64) -> SessionResult<bool> {
        let target = self.key(&session.id);
        let (action, old, revision) = match session.operation() {
            SaveOperation::Create => ("create", target.clone(), None),
            SaveOperation::Touch => ("touch", target.clone(), None),
            SaveOperation::Update { revision } => ("update", target.clone(), Some(revision)),
            SaveOperation::Replace { id, revision } => ("replace", self.key(id), revision),
        };
        let payload = if action == "touch" {
            Vec::new()
        } else {
            serde_json::to_vec(&session.data)
                .map_err(|error| SessionError::SerializationError(error.to_string()))?
        };
        redis::Script::new(SAVE)
            .key(old)
            .key(target)
            .arg(action)
            .arg(revision.map(|value| value.to_string()).unwrap_or_default())
            .arg(payload)
            .arg(lifetime)
            .invoke_async(&mut self.connection.clone())
            .await
            .map_err(storage_error)
    }
}

fn storage_error(error: redis::RedisError) -> SessionError {
    SessionError::StorageError(format!(
        "Redis session operation failed ({:?})",
        error.kind()
    ))
}
