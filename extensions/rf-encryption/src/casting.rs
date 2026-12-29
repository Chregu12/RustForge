//! Encrypted field casting support

use crate::{Encryptor, Result};
use serde::{Deserialize, Serialize};

/// Trait for encrypted fields
pub trait EncryptedField {
    /// Encrypt the field value
    fn encrypt(&self, encryptor: &Encryptor) -> Result<String>;

    /// Decrypt the field value
    fn decrypt(encrypted: &str, encryptor: &Encryptor) -> Result<Self>
    where
        Self: Sized;
}

/// Wrapper for encrypted fields. An inbound value is plaintext until
/// [`Encrypted::encrypt`] is called. Serialization fails while no ciphertext
/// is available. For values loaded from storage use [`Encrypted::decrypt`].
#[derive(Clone)]
pub struct Encrypted<T> {
    value: T,
    encrypted: Option<String>,
}

impl<T> std::fmt::Debug for Encrypted<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Encrypted").finish_non_exhaustive()
    }
}

impl<T> Encrypted<T> {
    /// Create a new encrypted value
    pub fn new(value: T) -> Self {
        Self {
            value,
            encrypted: None,
        }
    }

    /// Get the decrypted value
    pub fn value(&self) -> &T {
        &self.value
    }

    /// Get the encrypted string (if available)
    pub fn encrypted(&self) -> Option<&str> {
        self.encrypted.as_deref()
    }

    /// Supply externally encrypted data for serialization. Only pass trusted
    /// ciphertext here. Use [`Encrypted::decrypt`] to authenticate stored values.
    pub fn set_encrypted(&mut self, encrypted: String) {
        self.encrypted = Some(encrypted);
    }
}

impl<T: ToString> Encrypted<T> {
    /// Encrypt the value
    pub fn encrypt(&mut self, encryptor: &Encryptor) -> Result<String> {
        let encrypted = encryptor.encrypt(&self.value.to_string())?;
        self.encrypted = Some(encrypted.clone());
        Ok(encrypted)
    }
}

impl<T: std::str::FromStr> Encrypted<T> {
    /// Decrypt a value
    pub fn decrypt(encrypted: &str, encryptor: &Encryptor) -> Result<Self> {
        let decrypted = encryptor.decrypt(encrypted)?;
        let value = decrypted.parse::<T>().map_err(|_| {
            crate::EncryptionError::DecryptionFailed("Invalid decrypted field type".into())
        })?;

        Ok(Self {
            value,
            encrypted: Some(encrypted.to_string()),
        })
    }
}

// Implement Serialize/Deserialize for Encrypted<T>
impl<T> Serialize for Encrypted<T> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if let Some(ref encrypted) = self.encrypted {
            encrypted.serialize(serializer)
        } else {
            Err(serde::ser::Error::custom(
                "Encrypt this field before serialization",
            ))
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Encrypted<T> {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = T::deserialize(deserializer)?;
        Ok(Self::new(value))
    }
}

/// Macro to mark a field as encrypted
#[macro_export]
macro_rules! encrypted {
    ($field:expr, $encryptor:expr) => {
        $crate::Encrypted::new($field).encrypt($encryptor)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encrypted_wrapper() {
        let encrypted = Encrypted::new("secret".to_string());
        assert_eq!(encrypted.value(), "secret");
        assert!(encrypted.encrypted().is_none());
    }

    #[test]
    fn test_encrypt_decrypt() {
        let encryptor = Encryptor::new()
            .key(Encryptor::generate_key())
            .build()
            .unwrap();

        let mut encrypted = Encrypted::new("secret".to_string());
        let encrypted_str = encrypted.encrypt(&encryptor).unwrap();

        let decrypted = Encrypted::<String>::decrypt(&encrypted_str, &encryptor).unwrap();
        assert_eq!(decrypted.value(), "secret");
    }

    #[test]
    fn test_encrypted_numbers() {
        let encryptor = Encryptor::new()
            .key(Encryptor::generate_key())
            .build()
            .unwrap();

        let mut encrypted = Encrypted::new(42);
        let encrypted_str = encrypted.encrypt(&encryptor).unwrap();

        let decrypted = Encrypted::<i32>::decrypt(&encrypted_str, &encryptor).unwrap();
        assert_eq!(*decrypted.value(), 42);
    }

    #[test]
    fn serialization_requires_ciphertext_and_debug_redacts_the_field() {
        let mut field: Encrypted<String> = serde_json::from_str(r#""private-value""#).unwrap();
        assert!(serde_json::to_string(&field).is_err());
        assert!(!format!("{field:?}").contains("private-value"));
        let key = Encryptor::new()
            .key(Encryptor::generate_key())
            .build()
            .unwrap();
        let ciphertext = field.encrypt(&key).unwrap();
        let wire = serde_json::to_string(&field).unwrap();
        assert_eq!(serde_json::from_str::<String>(&wire).unwrap(), ciphertext);
        assert!(!format!("{field:?}").contains(&ciphertext));
        assert_eq!(
            Encrypted::<String>::decrypt(&ciphertext, &key)
                .unwrap()
                .value(),
            "private-value"
        );
    }
}
