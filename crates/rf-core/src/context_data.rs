//! Request- and job-local application context. Only explicitly selected public
//! scalar fields can be copied into a queue. Never use them for authorization.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{cell::RefCell, collections::BTreeMap, fmt, future::Future};

type Fields = BTreeMap<String, Value>;

#[derive(Default)]
struct State {
    visible: Fields,
    hidden: Fields,
    share: ContextSnapshot,
}

tokio::task_local! {
    static LOCAL: RefCell<State>;
}

#[derive(Debug, thiserror::Error)]
pub enum ContextError {
    #[error("no active request, job or explicit context")]
    NoScope,
    #[error("context keys must be nonempty ASCII identifiers of at most 64 bytes")]
    Key,
    #[error("context value could not be serialized")]
    Serialize(#[from] serde_json::Error),
    #[error("only an existing, non-sensitive public scalar of at most 256 bytes can be shared")]
    Private,
    #[error("at most 16 fields may be shared with a queued job")]
    Limit,
}

fn valid_key(key: &str) -> bool {
    (1..=64).contains(&key.len())
        && key
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

fn sensitive(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace(['-', '.', '_'], "");
    [
        "authorization",
        "password",
        "passwd",
        "passphrase",
        "cookie",
        "secret",
        "token",
        "apikey",
        "privatekey",
        "credential",
        "headers",
        "databaseurl",
        "sessionid",
    ]
    .iter()
    .any(|part| normalized.contains(part))
}

/// Remove credential fields from structured logs, including nested objects.
pub fn redact_fields(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(redact_fields),
        Value::Object(object) => {
            for (key, value) in object {
                if sensitive(key) {
                    *value = Value::String("[redacted]".into());
                } else {
                    redact_fields(value);
                }
            }
        }
        _ => {}
    }
}

fn validate_assignment(key: &str, value: &Value) -> Result<(), ContextError> {
    if !valid_key(key) {
        return Err(ContextError::Key);
    }
    if sensitive(key)
        || value.is_object()
        || value.is_array()
        || value
            .as_str()
            .is_some_and(|s| s.len() > 256 || s.chars().any(char::is_control))
    {
        return Err(ContextError::Private);
    }
    Ok(())
}

/// Validated, bounded subset of visible diagnostic fields. Decoding applies
/// the same limits as dispatch. The trace ID is propagated separately.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(try_from = "Fields")]
pub struct ContextSnapshot(Fields);

impl fmt::Debug for ContextSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_set().entries(self.0.keys()).finish()
    }
}

impl TryFrom<Fields> for ContextSnapshot {
    type Error = ContextError;

    fn try_from(fields: Fields) -> Result<Self, ContextError> {
        if fields.len() > 16 {
            return Err(ContextError::Limit);
        }
        for (key, value) in &fields {
            validate_assignment(key, value)?;
        }
        Ok(Self(fields))
    }
}

impl ContextSnapshot {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Scoped diagnostic data shared by the request facade and the job worker.
pub struct Context;

impl Context {
    /// Start from an empty context. Dropping the future restores the caller.
    pub async fn scope<F: Future>(future: F) -> F::Output {
        Self::resume(ContextSnapshot::default(), future).await
    }

    /// Rehydrate an explicitly captured snapshot into a fresh scope.
    pub async fn resume<F: Future>(snapshot: ContextSnapshot, future: F) -> F::Output {
        let state = State {
            visible: snapshot.0.clone(),
            hidden: Fields::new(),
            share: snapshot,
        };
        LOCAL.scope(RefCell::new(state), future).await
    }

    /// Inherit visible and hidden data in a nested scope. Changes stay local.
    pub async fn isolate<F: Future>(future: F) -> F::Output {
        let state = LOCAL
            .try_with(|current| {
                let current = current.borrow();
                State {
                    visible: current.visible.clone(),
                    hidden: current.hidden.clone(),
                    share: current.share.clone(),
                }
            })
            .unwrap_or_default();
        LOCAL.scope(RefCell::new(state), future).await
    }

    fn change<T>(f: impl FnOnce(&mut State) -> T) -> Result<T, ContextError> {
        LOCAL
            .try_with(|current| f(&mut current.borrow_mut()))
            .map_err(|_| ContextError::NoScope)
    }

    /// Add visible structured data. Credential-like keys are kept hidden.
    pub fn add(key: &str, value: impl Serialize) -> Result<(), ContextError> {
        if sensitive(key) {
            return Self::add_hidden(key, value);
        }
        if !valid_key(key) {
            return Err(ContextError::Key);
        }
        let mut value = serde_json::to_value(value)?;
        redact_fields(&mut value);
        Self::change(|state| {
            state.hidden.remove(key);
            state.share.0.remove(key);
            state.visible.insert(key.into(), value);
        })
    }

    /// Store data for local application code, excluded from logs and jobs.
    pub fn add_hidden(key: &str, value: impl Serialize) -> Result<(), ContextError> {
        if !valid_key(key) {
            return Err(ContextError::Key);
        }
        let value = serde_json::to_value(value)?;
        Self::change(|state| {
            state.visible.remove(key);
            state.share.0.remove(key);
            state.hidden.insert(key.into(), value);
        })
    }

    /// Copy the current value into subsequently dispatched jobs. Replacing
    /// the value removes the opt-in until this method is called again.
    pub fn share(key: &str) -> Result<(), ContextError> {
        Self::change(|state| {
            let value = state.visible.get(key).ok_or(ContextError::Private)?;
            validate_assignment(key, value)?;
            if state.share.0.len() >= 16 && !state.share.0.contains_key(key) {
                return Err(ContextError::Limit);
            }
            state.share.0.insert(key.into(), value.clone());
            Ok(())
        })?
    }

    pub fn get(key: &str) -> Option<Value> {
        LOCAL
            .try_with(|state| state.borrow().visible.get(key).cloned())
            .ok()
            .flatten()
    }

    pub fn get_hidden(key: &str) -> Option<Value> {
        LOCAL
            .try_with(|state| state.borrow().hidden.get(key).cloned())
            .ok()
            .flatten()
    }

    pub fn all() -> BTreeMap<String, Value> {
        LOCAL
            .try_with(|state| state.borrow().visible.clone())
            .unwrap_or_default()
    }

    pub fn snapshot() -> ContextSnapshot {
        LOCAL
            .try_with(|state| state.borrow().share.clone())
            .unwrap_or_default()
    }

    pub fn forget(key: &str) -> Result<(), ContextError> {
        Self::change(|state| {
            state.visible.remove(key);
            state.hidden.remove(key);
            state.share.0.remove(key);
        })
    }

    pub fn flush() -> Result<(), ContextError> {
        Self::change(|state| *state = State::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn sharing_is_bounded_requires_explicit_opt_in_and_clears_on_change() {
        assert!(matches!(
            Context::add("outside", 1),
            Err(ContextError::NoScope)
        ));
        Context::scope(async {
            Context::add("trace", "one").unwrap();
            Context::add("Access-Token", "private").unwrap();
            Context::add("account", json!({"password": "private", "visible": 9})).unwrap();
            assert_eq!(Context::get_hidden("Access-Token"), Some(json!("private")));
            assert!(!serde_json::to_string(&Context::all())
                .unwrap()
                .contains("private"));
            assert!(Context::share("Access-Token").is_err());
            assert!(Context::share("account").is_err());
            Context::share("trace").unwrap();
            let snapshot = Context::snapshot();
            assert_eq!(
                serde_json::to_value(&snapshot).unwrap(),
                json!({"trace":"one"})
            );
            Context::add("trace", "two").unwrap();
            assert!(Context::snapshot().is_empty());
            Context::resume(snapshot, async {
                assert_eq!(Context::get("trace"), Some(json!("one")));
                assert!(Context::get_hidden("Access-Token").is_none());
            })
            .await;
            for i in 0..16 {
                let name = format!("value{i}");
                Context::add(&name, i).unwrap();
                Context::share(&name).unwrap();
            }
            assert!(matches!(Context::share("trace"), Err(ContextError::Limit)));
            Context::forget("value1").unwrap();
            Context::share("trace").unwrap();
            Context::flush().unwrap();
            assert!(Context::snapshot().is_empty());
        })
        .await;
    }

    #[test]
    fn decoding_rejects_credential_fields_nested_values_and_oversized_scalars() {
        for bad in [
            json!({"password":"private"}),
            json!({"user": {"id": 5}}),
            json!({"user": ["id"]}),
            json!({"user": "x".repeat(257)}),
            json!({"bad key":true}),
        ] {
            assert!(serde_json::from_value::<ContextSnapshot>(bad).is_err());
        }
    }
}
