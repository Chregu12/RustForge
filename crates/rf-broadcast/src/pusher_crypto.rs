//! Pusher Channels encrypted private payloads using the NaCl SecretBox format.

use crate::{BroadcastError, BroadcastResult};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use crypto_secretbox::{
    aead::{Aead, AeadCore, KeyInit, OsRng},
    Nonce, XSalsa20Poly1305,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// Application server key. Keep this key on the trusted publisher and
/// authorization servers. Clients receive only the key for their channel.
pub struct EncryptedChannelsKey(Zeroizing<[u8; 32]>);

/// Secret delivered to an authorized client for a single channel.
#[derive(Clone)]
pub struct ChannelKey(Zeroizing<[u8; 32]>);

impl EncryptedChannelsKey {
    pub fn from_base64(key: &str) -> BroadcastResult<Self> {
        decode_key(key).map(Self)
    }

    /// Derive the channel key expected by Pusher Channels SDKs.
    pub fn channel_key(&self, channel: &str) -> BroadcastResult<ChannelKey> {
        if !channel.starts_with("private-encrypted-") {
            return Err(BroadcastError::InvalidChannel(
                "Not an encrypted channel".into(),
            ));
        }
        let mut digest = Sha256::new();
        digest.update(channel.as_bytes());
        digest.update(&self.0[..]);
        Ok(ChannelKey(Zeroizing::new(digest.finalize().into())))
    }
}

impl ChannelKey {
    pub fn from_base64(key: &str) -> BroadcastResult<Self> {
        decode_key(key).map(Self)
    }

    /// Decode and clear an owned authorization key string.
    pub fn from_base64_owned(key: String) -> BroadcastResult<Self> {
        Self::from_base64(&Zeroizing::new(key))
    }

    /// Encode the key for the authorized subscription's `shared_secret` field.
    pub fn to_base64(&self) -> String {
        STANDARD.encode(&self.0[..])
    }

    pub fn encrypt(&self, plaintext: &str) -> BroadcastResult<String> {
        let cipher = XSalsa20Poly1305::new((&*self.0).into());
        let nonce = XSalsa20Poly1305::generate_nonce(&mut OsRng);
        let ciphertext = cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|_| crypto_error())?;
        let envelope = Envelope {
            nonce: STANDARD.encode(nonce),
            ciphertext: STANDARD.encode(ciphertext),
        };
        serde_json::to_string(&envelope).map_err(|_| crypto_error())
    }

    /// Authenticate and decode a Pusher encrypted event.
    pub fn decrypt(&self, envelope: &serde_json::Value) -> BroadcastResult<serde_json::Value> {
        let envelope: Envelope =
            serde_json::from_value(envelope.clone()).map_err(|_| crypto_error())?;
        let (nonce, ciphertext) = envelope.decode()?;
        let cipher = XSalsa20Poly1305::new((&*self.0).into());
        let plaintext = cipher
            .decrypt(&nonce, ciphertext.as_ref())
            .map_err(|_| crypto_error())?;
        serde_json::from_slice(&Zeroizing::new(plaintext)).map_err(|_| crypto_error())
    }
}

#[derive(Deserialize, Serialize)]
struct Envelope {
    nonce: String,
    ciphertext: String,
}

impl Envelope {
    fn decode(&self) -> BroadcastResult<(Nonce, Vec<u8>)> {
        let mut nonce = [0; 24];
        let filled = STANDARD
            .decode_slice(self.nonce.as_bytes(), &mut nonce)
            .map_err(|_| crypto_error())?;
        let ciphertext = STANDARD
            .decode(&self.ciphertext)
            .map_err(|_| crypto_error())?;
        if filled != nonce.len() || ciphertext.len() < 16 {
            return Err(crypto_error());
        }
        Ok((nonce.into(), ciphertext))
    }
}

pub(crate) fn is_envelope(encoded: &str) -> bool {
    serde_json::from_str::<Envelope>(encoded)
        .ok()
        .and_then(|envelope| envelope.decode().ok())
        .is_some()
}

fn decode_key(key: &str) -> BroadcastResult<Zeroizing<[u8; 32]>> {
    let bytes = Zeroizing::new(STANDARD.decode(key).map_err(|_| crypto_error())?);
    let mut decoded = Zeroizing::new([0; 32]);
    if bytes.len() != decoded.len() {
        return Err(crypto_error());
    }
    decoded.copy_from_slice(&bytes);
    Ok(decoded)
}

fn crypto_error() -> BroadcastError {
    BroadcastError::BackendError("Invalid encrypted Pusher key or payload".into())
}
