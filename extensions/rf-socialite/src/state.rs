//! One-time OAuth state, shared only by clones of the same manager.

use crate::{Pkce, Result, SocialiteError};
use base64::Engine;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_STATES: usize = 4096;

/// A route state always has a provider. Only the legacy helpers omit the
/// session. Store a digest so the raw session identifier stays out of the map.
#[derive(PartialEq, Eq)]
pub(crate) struct LoginBinding {
    provider: String,
    session: Option<[u8; 32]>,
}

impl LoginBinding {
    pub(crate) fn new(provider: &str, session: Option<&str>) -> Result<Self> {
        if session.is_some_and(|id| id.trim().is_empty()) {
            return Err(SocialiteError::InvalidConfig(
                "A nonempty login session identifier is required".into(),
            ));
        }
        Ok(Self {
            provider: provider.to_ascii_lowercase(),
            session: session.map(|id| Sha256::digest(id.as_bytes()).into()),
        })
    }
}

struct StateEntry {
    issued: Instant,
    ttl: Duration,
    binding: Option<LoginBinding>,
    pkce: Option<Pkce>,
}

impl StateEntry {
    fn is_live(&self) -> bool {
        self.issued.elapsed() < self.ttl
    }
}

/// In-memory state with a default lifetime of ten minutes and 4096 slots.
/// Route helpers refuse new attempts when all slots are in use. Standalone
/// generation retains its infallible API and replaces the oldest entry at capacity.
#[derive(Clone)]
pub struct StateManager {
    states: Arc<Mutex<HashMap<String, StateEntry>>>,
    default_ttl: Duration,
}

impl StateManager {
    /// Create a new empty state store.
    pub fn new() -> Self {
        Self::with_ttl(Duration::from_secs(600))
    }

    /// Create a standalone store with a custom TTL.
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            states: Arc::new(Mutex::new(HashMap::new())),
            default_ttl: ttl,
        }
    }

    /// Generate standalone state for a caller-managed flow.
    pub fn generate(&self) -> String {
        self.generate_with_ttl(self.default_ttl)
    }

    /// Generate standalone state with a custom TTL.
    pub fn generate_with_ttl(&self, ttl: Duration) -> String {
        let state = Self::generate_token();
        let mut states = self.states.lock().unwrap();
        if states.len() >= MAX_STATES {
            states.retain(|_, entry| entry.is_live());
            if states.len() >= MAX_STATES {
                let oldest = states
                    .iter()
                    .min_by_key(|(_, entry)| entry.issued)
                    .map(|(key, _)| key.clone());
                if let Some(oldest) = oldest {
                    states.remove(&oldest);
                }
            }
        }
        states.insert(
            state.clone(),
            StateEntry {
                issued: Instant::now(),
                ttl,
                binding: None,
                pkce: None,
            },
        );
        state
    }

    /// Consume standalone state. Login transactions require their original binding.
    pub fn verify(&self, state: &str) -> bool {
        self.consume(state, None).is_some()
    }

    pub(crate) fn store_login(
        &self,
        state: String,
        binding: LoginBinding,
        pkce: Option<Pkce>,
    ) -> Result<()> {
        let mut states = self.states.lock().unwrap();
        states.retain(|_, entry| entry.is_live());
        if states.len() >= MAX_STATES || states.contains_key(&state) {
            return Err(SocialiteError::OAuthError(
                "Cannot reserve OAuth login state".into(),
            ));
        }
        states.insert(
            state,
            StateEntry {
                issued: Instant::now(),
                ttl: self.default_ttl,
                binding: Some(binding),
                pkce,
            },
        );
        Ok(())
    }

    pub(crate) fn take_login(&self, state: &str, binding: &LoginBinding) -> Result<Option<Pkce>> {
        self.consume(state, Some(binding))
            .map(|entry| entry.pkce)
            .ok_or_else(|| SocialiteError::OAuthError("Invalid or expired OAuth state".into()))
    }

    // Check and consume under one lock. A different browser or provider cannot
    // consume the original transaction. No lock survives into the HTTP client.
    fn consume(&self, state: &str, binding: Option<&LoginBinding>) -> Option<StateEntry> {
        let mut states = self.states.lock().unwrap();
        let entry = states.get(state)?;
        if !entry.is_live() {
            states.remove(state);
            return None;
        }
        if entry.binding.as_ref() != binding {
            return None;
        }
        states.remove(state)
    }

    pub(crate) fn generate_token() -> String {
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    /// Drop expired entries, including their PKCE material, during idle periods.
    pub fn cleanup_expired(&self) {
        self.states
            .lock()
            .unwrap()
            .retain(|_, entry| entry.is_live());
    }
}

impl Default for StateManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_login_cannot_release_a_verifier() {
        let store = StateManager::with_ttl(Duration::ZERO);
        let binding = || LoginBinding::new("github", Some("session")).unwrap();
        store
            .store_login("expired".into(), binding(), Some(Pkce::generate()))
            .unwrap();
        assert!(store.take_login("expired", &binding()).is_err());
        assert!(store.states.lock().unwrap().is_empty());
    }

    #[test]
    fn full_store_refuses_new_logins_and_reclaims_expired_slots() {
        let store = StateManager::new();
        let binding = || LoginBinding::new("github", Some("session")).unwrap();
        store
            .store_login("original".into(), binding(), Some(Pkce::generate()))
            .unwrap();
        for _ in 1..MAX_STATES {
            store.generate();
        }
        assert!(store.store_login("extra".into(), binding(), None).is_err());
        assert!(store.take_login("original", &binding()).unwrap().is_some());
        store.generate_with_ttl(Duration::ZERO);
        store
            .store_login("replacement".into(), binding(), None)
            .unwrap();
        assert_eq!(store.states.lock().unwrap().len(), MAX_STATES);
    }

    #[test]
    fn test_generate_state() {
        let manager = StateManager::new();
        let state = manager.generate();
        assert!(!state.is_empty());
    }

    #[test]
    fn test_verify_valid_state() {
        let manager = StateManager::new();
        let state = manager.generate();
        assert!(manager.verify(&state));
    }

    #[test]
    fn test_verify_invalid_state() {
        let manager = StateManager::new();
        assert!(!manager.verify("invalid-state"));
    }

    #[test]
    fn test_state_one_time_use() {
        let manager = StateManager::new();
        let state = manager.generate();
        assert!(manager.verify(&state));
        // Second verification should fail (already consumed)
        assert!(!manager.verify(&state));
    }

    #[test]
    fn test_state_expiration() {
        let manager = StateManager::with_ttl(Duration::ZERO);
        let state = manager.generate();

        assert!(!manager.verify(&state));
    }

    #[test]
    fn test_different_states() {
        let manager = StateManager::new();
        let state1 = manager.generate();
        let state2 = manager.generate();
        assert_ne!(state1, state2);
    }

    #[test]
    fn test_cleanup_expired() {
        let manager = StateManager::with_ttl(Duration::ZERO);
        let _state = manager.generate();

        manager.cleanup_expired();

        let states = manager.states.lock().unwrap();
        assert_eq!(states.len(), 0);
    }
}
