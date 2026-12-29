//! Encryption implementation

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use aes_gcm::{
    aead::{consts::U12, Aead, AeadCore, KeyInit, OsRng},
    Aes128Gcm, Aes256Gcm, Nonce,
};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EncryptionError {
    #[error("Invalid key: {0}")]
    InvalidKey(String),

    #[error("Encryption failed: {0}")]
    EncryptionFailed(String),

    #[error("Decryption failed: {0}")]
    DecryptionFailed(String),

    #[error("Base64 decode error: {0}")]
    Base64Error(#[from] base64::DecodeError),

    #[error("Invalid payload format")]
    InvalidPayload,
}

pub type Result<T> = std::result::Result<T, EncryptionError>;

/// Encryption cipher
#[derive(Debug, Clone, Copy)]
pub enum Cipher {
    /// AES-256-GCM
    Aes256Gcm,
    /// Laravel encryptString envelope using AES-256-GCM.
    LaravelAes256Gcm,
    /// Laravel encryptString envelope using AES-128-GCM.
    LaravelAes128Gcm,
    /// Laravel encryptString envelope using AES-128-CBC.
    LaravelAes128Cbc,
    /// Laravel encryptString envelope using AES-256-CBC.
    LaravelAes256Cbc,
}

impl Cipher {
    fn key_len(self) -> usize {
        match self {
            Self::LaravelAes128Cbc | Self::LaravelAes128Gcm => 16,
            _ => 32,
        }
    }
}

/// Encryptor for encrypting and decrypting data
pub struct Encryptor {
    key: Vec<u8>,
    cipher: Cipher,
}

impl Encryptor {
    /// Create a new encryptor builder
    #[allow(clippy::new_ret_no_self)] // Builder pattern: Encryptor::new() intentionally returns EncryptorBuilder
    pub fn new() -> EncryptorBuilder {
        EncryptorBuilder::default()
    }

    /// Generate a new random encryption key
    pub fn generate_key() -> String {
        Self::generate_key_for(Cipher::Aes256Gcm)
    }

    pub fn generate_key_for(cipher: Cipher) -> String {
        let mut key = vec![0u8; cipher.key_len()];
        OsRng.fill_bytes(&mut key);
        format!("base64:{}", base64::encode(&key))
    }

    /// Encrypt a string
    pub fn encrypt(&self, data: &str) -> Result<String> {
        self.encrypt_bytes(data.as_bytes())
    }

    /// Encrypt bytes
    pub fn encrypt_bytes(&self, data: &[u8]) -> Result<String> {
        match self.cipher {
            Cipher::LaravelAes128Cbc => self.encrypt_cbc::<cbc::Encryptor<aes::Aes128>>(data),
            Cipher::LaravelAes256Cbc => self.encrypt_cbc::<cbc::Encryptor<aes::Aes256>>(data),
            Cipher::LaravelAes128Gcm => self.encrypt_gcm::<Aes128Gcm>(data),
            _ => self.encrypt_gcm::<Aes256Gcm>(data),
        }
    }

    /// Decrypt a string
    pub fn decrypt(&self, encrypted: &str) -> Result<String> {
        let bytes = self.decrypt_bytes(encrypted)?;
        String::from_utf8(bytes)
            .map_err(|e| EncryptionError::DecryptionFailed(format!("Invalid UTF-8: {}", e)))
    }

    /// Decrypt bytes
    pub fn decrypt_bytes(&self, encrypted: &str) -> Result<Vec<u8>> {
        match self.cipher {
            Cipher::LaravelAes128Cbc => self.decrypt_cbc::<cbc::Decryptor<aes::Aes128>>(encrypted),
            Cipher::LaravelAes256Cbc => self.decrypt_cbc::<cbc::Decryptor<aes::Aes256>>(encrypted),
            Cipher::LaravelAes128Gcm => self.decrypt_gcm::<Aes128Gcm>(encrypted),
            _ => self.decrypt_gcm::<Aes256Gcm>(encrypted),
        }
    }

    fn cbc_mac(&self, iv: &str, value: &str) -> Hmac<Sha256> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.key)
            .expect("HMAC accepts keys of any length");
        mac.update(iv.as_bytes());
        mac.update(value.as_bytes());
        mac
    }

    fn encrypt_cbc<C: BlockEncryptMut + KeyIvInit>(&self, data: &[u8]) -> Result<String> {
        let mut iv = [0; 16];
        OsRng.fill_bytes(&mut iv);
        let cipher =
            C::new_from_slices(&self.key, &iv).map_err(|_| EncryptionError::InvalidPayload)?;
        let iv = base64::encode(&iv);
        let value = base64::encode(&cipher.encrypt_padded_vec_mut::<Pkcs7>(data));
        let mac = self.cbc_mac(&iv, &value).finalize().into_bytes();
        let mac = mac.iter().map(|byte| format!("{byte:02x}")).collect();
        let envelope = LaravelEnvelope {
            iv,
            value,
            mac,
            tag: String::new(),
        };
        let json = serde_json::to_vec(&envelope)
            .map_err(|_| EncryptionError::EncryptionFailed("Invalid envelope".into()))?;
        Ok(base64::encode(&json))
    }

    fn decrypt_cbc<C: BlockDecryptMut + KeyIvInit>(&self, encrypted: &str) -> Result<Vec<u8>> {
        let envelope: LaravelEnvelope = serde_json::from_slice(&base64::decode(encrypted)?)
            .map_err(|_| EncryptionError::InvalidPayload)?;
        if !envelope.tag.is_empty()
            || envelope.mac.len() != 64
            || !envelope
                .mac
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(EncryptionError::InvalidPayload);
        }
        let mut mac = [0u8; 32];
        for (byte, pair) in mac.iter_mut().zip(envelope.mac.as_bytes().chunks_exact(2)) {
            let pair = std::str::from_utf8(pair).map_err(|_| EncryptionError::InvalidPayload)?;
            *byte = u8::from_str_radix(pair, 16).map_err(|_| EncryptionError::InvalidPayload)?;
        }
        let invalid = || EncryptionError::DecryptionFailed("Invalid ciphertext".into());
        self.cbc_mac(&envelope.iv, &envelope.value)
            .verify_slice(&mac)
            .map_err(|_| invalid())?;
        let iv = base64::decode(&envelope.iv)?;
        let data = base64::decode(&envelope.value)?;
        C::new_from_slices(&self.key, &iv)
            .map_err(|_| EncryptionError::InvalidPayload)?
            .decrypt_padded_vec_mut::<Pkcs7>(&data)
            .map_err(|_| invalid())
    }

    fn encrypt_gcm<C: Aead + AeadCore<NonceSize = U12> + KeyInit>(
        &self,
        data: &[u8],
    ) -> Result<String> {
        let cipher = C::new_from_slice(&self.key)
            .map_err(|e| EncryptionError::EncryptionFailed(e.to_string()))?;

        // Generate random nonce
        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from(nonce_bytes);

        // Encrypt
        let ciphertext = cipher
            .encrypt(&nonce, data)
            .map_err(|e| EncryptionError::EncryptionFailed(e.to_string()))?;

        match self.cipher {
            Cipher::Aes256Gcm => {
                let mut payload = nonce_bytes.to_vec();
                payload.extend_from_slice(&ciphertext);
                Ok(base64::encode(&payload))
            }
            Cipher::LaravelAes256Gcm | Cipher::LaravelAes128Gcm => {
                let (data, tag) = ciphertext.split_at(ciphertext.len() - 16);
                let envelope = LaravelEnvelope {
                    iv: base64::encode(&nonce_bytes),
                    value: base64::encode(data),
                    mac: String::new(),
                    tag: base64::encode(tag),
                };
                let json = serde_json::to_vec(&envelope)
                    .map_err(|_| EncryptionError::EncryptionFailed("Invalid envelope".into()))?;
                Ok(base64::encode(&json))
            }
            _ => unreachable!("CBC uses a separate implementation"),
        }
    }

    fn decrypt_gcm<C: Aead + AeadCore<NonceSize = U12> + KeyInit>(
        &self,
        encrypted: &str,
    ) -> Result<Vec<u8>> {
        let cipher = C::new_from_slice(&self.key)
            .map_err(|e| EncryptionError::DecryptionFailed(e.to_string()))?;

        let payload = base64::decode(encrypted)?;
        let (nonce, ciphertext) = match self.cipher {
            Cipher::Aes256Gcm => {
                if payload.len() < 12 + 16 {
                    return Err(EncryptionError::InvalidPayload);
                }
                let (nonce, data) = payload.split_at(12);
                (read_nonce(nonce)?, data.to_vec())
            }
            Cipher::LaravelAes256Gcm | Cipher::LaravelAes128Gcm => {
                let envelope: LaravelEnvelope = serde_json::from_slice(&payload)
                    .map_err(|_| EncryptionError::InvalidPayload)?;
                let nonce = read_nonce(&base64::decode(&envelope.iv)?)?;
                let tag = base64::decode(&envelope.tag)?;
                if !envelope.mac.is_empty() || tag.len() != 16 {
                    return Err(EncryptionError::InvalidPayload);
                }
                let mut ciphertext = base64::decode(&envelope.value)?;
                ciphertext.extend_from_slice(&tag);
                (nonce, ciphertext)
            }
            _ => unreachable!("CBC uses a separate implementation"),
        };

        cipher
            .decrypt(&nonce, ciphertext.as_slice())
            .map_err(|e| EncryptionError::DecryptionFailed(e.to_string()))
    }
}

#[derive(Deserialize, Serialize)]
struct LaravelEnvelope {
    iv: String,
    value: String,
    mac: String,
    #[serde(default)]
    tag: String,
}

fn read_nonce(bytes: &[u8]) -> Result<Nonce<aes_gcm::aead::consts::U12>> {
    let nonce: [u8; 12] = bytes
        .try_into()
        .map_err(|_| EncryptionError::InvalidPayload)?;
    Ok(Nonce::from(nonce))
}

impl Default for Encryptor {
    fn default() -> Self {
        Self {
            // Missing configuration must never select a shared encryption key.
            key: Vec::new(),
            cipher: Cipher::Aes256Gcm,
        }
    }
}

/// A primary encryption key and optional previous keys for gradual rotation.
/// New ciphertext always uses the primary key. Keep previous keys only until
/// all records have been re-encrypted or expired.
pub struct KeyRing {
    primary: Encryptor,
    previous: Vec<Encryptor>,
}

impl KeyRing {
    /// All keys use the base64 format produced by [`Encryptor::generate_key`].
    pub fn new(primary: &str, previous: &[&str]) -> Result<Self> {
        Self::with_cipher(primary, previous, Cipher::Aes256Gcm)
    }

    /// Configure the same payload format for the primary and previous keys.
    pub fn with_cipher(primary: &str, previous: &[&str], cipher: Cipher) -> Result<Self> {
        let build = |key: &str| Encryptor::new().key(key).cipher(cipher).build();
        let primary = build(primary)?;
        let previous = previous
            .iter()
            .map(|key| build(key))
            .collect::<Result<_>>()?;
        Ok(Self { primary, previous })
    }

    /// Encrypt with the active key.
    pub fn encrypt(&self, plaintext: &str) -> Result<String> {
        self.primary.encrypt(plaintext)
    }

    /// Encrypt bytes with the active key.
    pub fn encrypt_bytes(&self, plaintext: &[u8]) -> Result<String> {
        self.primary.encrypt_bytes(plaintext)
    }

    /// Try the active key first. Only authentication failures prompt a retry.
    pub fn decrypt(&self, ciphertext: &str) -> Result<String> {
        String::from_utf8(self.decrypt_bytes(ciphertext)?)
            .map_err(|error| EncryptionError::DecryptionFailed(format!("Invalid UTF-8: {error}")))
    }

    /// Recover bytes with the active or a configured previous key.
    pub fn decrypt_bytes(&self, ciphertext: &str) -> Result<Vec<u8>> {
        for key in std::iter::once(&self.primary).chain(&self.previous) {
            match key.decrypt_bytes(ciphertext) {
                Err(EncryptionError::DecryptionFailed(_)) => continue,
                result => return result,
            }
        }
        Err(EncryptionError::DecryptionFailed(
            "Invalid ciphertext".into(),
        ))
    }
}

/// Builder for encryptor
pub struct EncryptorBuilder {
    key: Option<Vec<u8>>,
    cipher: Cipher,
}

impl EncryptorBuilder {
    pub fn key(mut self, key: impl AsRef<str>) -> Self {
        let key_str = key.as_ref();

        // Accept "base64:<data>" prefix or plain base64 string; never treat raw input as key bytes
        let decoded = if let Some(stripped) = key_str.strip_prefix("base64:") {
            base64::decode(stripped).ok()
        } else {
            base64::decode(key_str).ok()
        };

        self.key = decoded;
        self
    }

    pub fn cipher(mut self, cipher: Cipher) -> Self {
        self.cipher = cipher;
        self
    }

    pub fn build(self) -> Result<Encryptor> {
        let key = self.key.ok_or_else(|| {
            EncryptionError::InvalidKey(
                "No encryption key provided — call .key() before .build()".to_string(),
            )
        })?;
        if key.len() != self.cipher.key_len() || key.iter().all(|&byte| byte == 0) {
            return Err(EncryptionError::InvalidKey(format!(
                "Provide a generated {}-byte encryption key",
                self.cipher.key_len()
            )));
        }
        Ok(Encryptor {
            key,
            cipher: self.cipher,
        })
    }
}

impl Default for EncryptorBuilder {
    fn default() -> Self {
        Self {
            key: None,
            cipher: Cipher::Aes256Gcm,
        }
    }
}

// Convenience methods that return the builder as the encryptor
impl EncryptorBuilder {
    pub fn encrypt(&self, data: &str) -> Result<String> {
        self.clone().build()?.encrypt(data)
    }

    pub fn decrypt(&self, encrypted: &str) -> Result<String> {
        self.clone().build()?.decrypt(encrypted)
    }
}

impl Clone for EncryptorBuilder {
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            cipher: self.cipher,
        }
    }
}

mod base64 {
    pub use base64::engine::general_purpose::STANDARD;
    pub use base64::DecodeError;
    pub use base64::Engine;

    pub fn encode(data: &[u8]) -> String {
        STANDARD.encode(data)
    }

    pub fn decode(data: &str) -> Result<Vec<u8>, DecodeError> {
        STANDARD.decode(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_invalid_keys_do_not_select_a_fixed_key() {
        assert!(Encryptor::default().encrypt("sensitive").is_err());
        assert!(Encryptor::default().decrypt("invalid").is_err());
        assert!(Encryptor::new().build().is_err());
        for bad in [
            String::new(),
            base64::encode(&[0; 32]),
            base64::encode(&[1; 31]),
            base64::encode(&[2; 33]),
        ] {
            assert!(Encryptor::new().key(&bad).build().is_err());
            assert!(KeyRing::new(&Encryptor::generate_key(), &[&bad]).is_err());
        }
    }

    #[test]
    fn rotation_reads_old_payloads_and_writes_only_to_the_active_key() {
        let old = Encryptor::generate_key();
        let current = Encryptor::generate_key();
        let old_reader = KeyRing::new(&old, &[]).unwrap();
        let current_reader = KeyRing::new(&current, &[]).unwrap();
        let rotating = KeyRing::new(&current, &[&old]).unwrap();
        let payload = old_reader.encrypt("first").unwrap();
        assert_eq!(rotating.decrypt(&payload).unwrap(), "first");
        assert!(current_reader.decrypt(&payload).is_err());
        let fresh = rotating.encrypt("second").unwrap();
        assert_eq!(current_reader.decrypt(&fresh).unwrap(), "second");
        assert!(old_reader.decrypt(&fresh).is_err());
        assert!(rotating.decrypt(&base64::encode(&[1; 27])).is_err());
    }

    #[test]
    fn laravel_aes256gcm_reads_php_ciphertext_with_a_previous_key() {
        // Ciphertext generated by PHP openssl_encrypt in aes-256-gcm mode and
        // serialized using Laravel's encryptString envelope. The key and nonce
        // here are public fixture values.
        let php_fixture = "eyJpdiI6ImRuWjJkbloyZG5aMmRuWjIiLCJ2YWx1ZSI6IlBNVDA2STg1T05UbTMxd3pKU01sNVJHLy9YMkdTZz09IiwibWFjIjoiIiwidGFnIjoiQ0V1ZGoyWTBQOEtLakU1dFdYV1VQQT09In0=";
        let old_key = base64::encode(&[b'f'; 32]);
        let new_key = Encryptor::generate_key();
        let rotated =
            KeyRing::with_cipher(&new_key, &[&old_key], Cipher::LaravelAes256Gcm).unwrap();
        assert_eq!(
            rotated.decrypt(php_fixture).unwrap(),
            "Laravel ciphertext ✓"
        );

        let fresh = rotated.encrypt_bytes(b"binary\x00\xff").unwrap();
        assert_eq!(rotated.decrypt_bytes(&fresh).unwrap(), b"binary\x00\xff");
        assert!(rotated.decrypt(&fresh).is_err());
        let old = KeyRing::with_cipher(&old_key, &[], Cipher::LaravelAes256Gcm).unwrap();
        assert!(old.decrypt_bytes(&fresh).is_err());
    }

    #[test]
    #[ignore = "requires local PHP CLI with OpenSSL"]
    fn php_openssl_decrypts_rust_laravel_envelope() {
        for (cipher, name) in [
            (Cipher::LaravelAes128Gcm, "aes-128-gcm"),
            (Cipher::LaravelAes256Gcm, "aes-256-gcm"),
        ] {
            let key = base64::encode(&vec![b'f'; cipher.key_len()]);
            let encryptor = Encryptor::new().key(&key).cipher(cipher).build().unwrap();
            let fixture = encryptor.encrypt("Rust ciphertext ✓").unwrap();
            let output = std::process::Command::new("php")
                .args([
                    "-r",
                    r#"
                $wire = json_decode(base64_decode($argv[1]), true, 512, JSON_THROW_ON_ERROR);
                $value = openssl_decrypt($wire['value'], $argv[3], base64_decode($argv[2]),
                    0, base64_decode($wire['iv']), base64_decode($wire['tag']));
                if ($value === false || $wire['mac'] !== '') exit(1);
                echo $value;
            "#,
                    &fixture,
                    &key,
                    name,
                ])
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, "Rust ciphertext ✓".as_bytes());
        }
    }

    #[test]
    fn cbc_accepts_php_fixtures_through_previous_keys() {
        let fixtures = [
            (Cipher::LaravelAes128Cbc, "eyJpdiI6ImRuWjJkbloyZG5aMmRuWjJkbloyZGc9PSIsInZhbHVlIjoieWRJcEl6Qkt6KzF5TEh6UjFldnZRZz09IiwibWFjIjoiMTAyYWExZTFlNDhlMGUxNWI2ODQyMGM2MTExNTBhYWViNzc0ZTVkM2Y2MGFlNDcxZTUyYTY0NzlmOWMzNTY2OCIsInRhZyI6IiJ9"),
            (Cipher::LaravelAes256Cbc, "eyJpdiI6ImRuWjJkbloyZG5aMmRuWjJkbloyZGc9PSIsInZhbHVlIjoiaW9LRnlWR2U4RlwvWXRQK08wNEIrTnc9PSIsIm1hYyI6ImQ0MjNjOTY3YTM0YWJmODdmYzk1MWQ2NmUxYzdkYTM3YjhmNDkwNjIxYzFmNmU2OGJhMmJkMTg4ZWY3ZmVhY2MiLCJ0YWciOiIifQ=="),
        ];
        for (cipher, fixture) in fixtures {
            let old = base64::encode(&vec![b'k'; cipher.key_len()]);
            let key = Encryptor::generate_key_for(cipher);
            let ring = KeyRing::with_cipher(&key, &[&old], cipher).unwrap();
            assert_eq!(ring.decrypt(fixture).unwrap(), "Laravel fixture");
            let encrypted = ring.encrypt_bytes(b"").unwrap();
            assert_eq!(ring.decrypt_bytes(&encrypted).unwrap(), b"");
            let mut envelope: LaravelEnvelope =
                serde_json::from_slice(&base64::decode(fixture).unwrap()).unwrap();
            envelope.value = "AA==".into();
            let changed = base64::encode(&serde_json::to_vec(&envelope).unwrap());
            assert!(matches!(
                ring.decrypt(&changed),
                Err(EncryptionError::DecryptionFailed(_))
            ));
        }
    }

    #[test]
    #[ignore = "requires local PHP CLI with OpenSSL"]
    fn php_verifies_and_decrypts_rust_cbc_envelopes() {
        for (cipher, name) in [
            (Cipher::LaravelAes128Cbc, "aes-128-cbc"),
            (Cipher::LaravelAes256Cbc, "aes-256-cbc"),
        ] {
            let key = base64::encode(&vec![b'k'; cipher.key_len()]);
            let encryptor = Encryptor::new().key(&key).cipher(cipher).build().unwrap();
            let ciphertext = encryptor.encrypt("CBC à la Laravel").unwrap();
            let output = std::process::Command::new("php").args(["-r", r#"
                $w = json_decode(base64_decode($argv[1]), true, 512, JSON_THROW_ON_ERROR);
                $key = base64_decode($argv[2]);
                if ($w['tag'] !== '' || !hash_equals(hash_hmac('sha256', $w['iv'].$w['value'], $key), $w['mac'])) exit(1);
                $plaintext = openssl_decrypt($w['value'], $argv[3], $key, 0, base64_decode($w['iv']));
                if ($plaintext === false) exit(2);
                echo $plaintext;
            "#, &ciphertext, &key, name]).output().unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, "CBC à la Laravel".as_bytes());
        }
    }

    #[test]
    fn test_generate_key() {
        let key = Encryptor::generate_key();
        assert!(key.starts_with("base64:"));
        assert!(key.len() > 10);
    }

    #[test]
    fn test_encrypt_decrypt() {
        let key = Encryptor::generate_key();
        let encryptor = Encryptor::new().key(&key).build().unwrap();

        let plaintext = "Hello, World!";
        let encrypted = encryptor.encrypt(plaintext).unwrap();
        let decrypted = encryptor.decrypt(&encrypted).unwrap();

        assert_eq!(plaintext, decrypted);
        assert_ne!(plaintext, encrypted);
    }

    #[test]
    fn test_encrypt_different_each_time() {
        let key = Encryptor::generate_key();
        let encryptor = Encryptor::new().key(&key).build().unwrap();

        let plaintext = "Test";
        let encrypted1 = encryptor.encrypt(plaintext).unwrap();
        let encrypted2 = encryptor.encrypt(plaintext).unwrap();

        // Should be different due to random nonce
        assert_ne!(encrypted1, encrypted2);

        // But both should decrypt to same value
        assert_eq!(encryptor.decrypt(&encrypted1).unwrap(), plaintext);
        assert_eq!(encryptor.decrypt(&encrypted2).unwrap(), plaintext);
    }

    #[test]
    fn test_decrypt_invalid() {
        let key = Encryptor::generate_key();
        let encryptor = Encryptor::new().key(&key).build().unwrap();

        let result = encryptor.decrypt("invalid-data");
        assert!(result.is_err());
    }

    #[test]
    fn test_wrong_key() {
        let key1 = Encryptor::generate_key();
        let key2 = Encryptor::generate_key();

        let encryptor1 = Encryptor::new().key(&key1).build().unwrap();
        let encryptor2 = Encryptor::new().key(&key2).build().unwrap();

        let encrypted = encryptor1.encrypt("secret").unwrap();
        let result = encryptor2.decrypt(&encrypted);

        assert!(result.is_err());
    }
}
