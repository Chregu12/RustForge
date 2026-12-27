//! Password hashing and verification
//!
//! Provides secure password hashing using bcrypt or argon2 algorithms.

use crate::error::{AuthError, AuthResult};
use argon2::{password_hash::PasswordHash, Algorithm, Argon2, Params, Version};

/// Password hashing algorithms
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgorithm {
    /// Bcrypt (recommended default)
    Bcrypt,
    /// Argon2 (more resistant to GPU/ASIC attacks)
    Argon2,
}

/// Password hasher for secure password storage
///
/// # Examples
///
/// ```
/// use rf_auth::PasswordHasher;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// // Create hasher with bcrypt (cost = 12)
/// let hasher = PasswordHasher::bcrypt(12)?;
///
/// // Hash password
/// let password = "my_secure_password";
/// let hash = hasher.hash(password)?;
///
/// // Verify password
/// assert!(hasher.verify(password, &hash)?);
/// assert!(!hasher.verify("wrong_password", &hash)?);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct PasswordHasher {
    algorithm: HashAlgorithm,
    bcrypt_cost: u32,
    argon_params: Params,
    argon_variant: Algorithm,
}

impl PasswordHasher {
    /// Create a new password hasher with bcrypt
    ///
    /// # Arguments
    ///
    /// * `cost` - Bcrypt cost factor (4-31, recommended: 12)
    ///
    /// # Errors
    ///
    /// Returns `AuthError::InvalidBcryptCost` if cost is not in range 4-31
    pub fn bcrypt(cost: u32) -> AuthResult<Self> {
        if !(4..=31).contains(&cost) {
            return Err(AuthError::InvalidBcryptCost);
        }

        Ok(Self {
            algorithm: HashAlgorithm::Bcrypt,
            bcrypt_cost: cost,
            argon_params: Params::default(),
            argon_variant: Algorithm::Argon2id,
        })
    }

    /// Create a new password hasher with argon2
    pub fn argon2() -> AuthResult<Self> {
        Ok(Self {
            algorithm: HashAlgorithm::Argon2,
            bcrypt_cost: 0,
            argon_params: Params::default(),
            argon_variant: Algorithm::Argon2id,
        })
    }

    /// Configure Argon2id with application-specific memory (KiB), iterations, and lanes.
    pub fn argon2id(memory_kib: u32, iterations: u32, lanes: u32) -> AuthResult<Self> {
        Self::argon_with_params(Algorithm::Argon2id, memory_kib, iterations, lanes)
    }

    /// Configure Argon2i for applications using Laravel's `argon` hashing driver.
    pub fn argon2i(memory_kib: u32, iterations: u32, lanes: u32) -> AuthResult<Self> {
        Self::argon_with_params(Algorithm::Argon2i, memory_kib, iterations, lanes)
    }

    fn argon_with_params(
        variant: Algorithm,
        memory_kib: u32,
        iterations: u32,
        lanes: u32,
    ) -> AuthResult<Self> {
        let argon_params = Params::new(memory_kib, iterations, lanes, None).map_err(hash_error)?;
        Ok(Self {
            algorithm: HashAlgorithm::Argon2,
            bcrypt_cost: 0,
            argon_params,
            argon_variant: variant,
        })
    }

    /// Check whether a stored hash needs replacement under this hasher's policy.
    /// Call this after successful verification before replacing a stored hash.
    pub fn needs_rehash(&self, hash: &str) -> AuthResult<bool> {
        if hash.starts_with("$2") {
            let hash: bcrypt::HashParts = hash.parse().map_err(hash_error)?;
            return Ok(
                self.algorithm != HashAlgorithm::Bcrypt || hash.get_cost() != self.bcrypt_cost
            );
        }
        let hash = PasswordHash::new(hash).map_err(hash_error)?;
        let algorithm = Algorithm::try_from(hash.algorithm).map_err(hash_error)?;
        let params = Params::try_from(&hash).map_err(hash_error)?;
        Ok(self.algorithm != HashAlgorithm::Argon2
            || algorithm != self.argon_variant
            || hash.version != Some(Version::V0x13.into())
            || params.m_cost() != self.argon_params.m_cost()
            || params.t_cost() != self.argon_params.t_cost()
            || params.p_cost() != self.argon_params.p_cost()
            || params.output_len().unwrap_or(Params::DEFAULT_OUTPUT_LEN)
                != Params::DEFAULT_OUTPUT_LEN)
    }

    /// Verify that a hash uses the configured algorithm before checking the password.
    /// For supervised algorithm migrations, use [`Self::verify`] which accepts supported legacy hashes.
    pub fn verify_configured(&self, password: &str, hash: &str) -> AuthResult<bool> {
        let matches = match self.algorithm {
            HashAlgorithm::Bcrypt => hash.starts_with("$2"),
            HashAlgorithm::Argon2 => {
                let prefix = if self.argon_variant == Algorithm::Argon2i {
                    "$argon2i$"
                } else {
                    "$argon2id$"
                };
                hash.starts_with(prefix)
            }
        };
        if !matches {
            return Err(hash_error("Stored hash uses an unexpected algorithm"));
        }
        self.verify(password, hash)
    }

    pub(crate) fn accepts_password_length(&self, password: &str) -> bool {
        self.algorithm != HashAlgorithm::Bcrypt || password.len() <= 72
    }

    /// Hash a password
    ///
    /// # Arguments
    ///
    /// * `password` - Plain text password to hash
    ///
    /// # Returns
    ///
    /// Hashed password string that can be stored in database
    ///
    /// # Errors
    ///
    /// Returns `AuthError::HashingFailed` if hashing fails
    pub fn hash(&self, password: &str) -> AuthResult<String> {
        if !self.accepts_password_length(password) {
            return Err(hash_error("Bcrypt passwords must be at most 72 bytes"));
        }
        match self.algorithm {
            HashAlgorithm::Bcrypt => {
                let hash = bcrypt::hash(password, self.bcrypt_cost).map_err(hash_error)?;
                Ok(hash)
            }
            HashAlgorithm::Argon2 => {
                use argon2::password_hash::{PasswordHasher as _, SaltString};
                use rand_core::OsRng;

                let salt = SaltString::generate(&mut OsRng);
                let argon2 = Argon2::new(
                    self.argon_variant,
                    Version::V0x13,
                    self.argon_params.clone(),
                );

                let hash = argon2
                    .hash_password(password.as_bytes(), &salt)
                    .map_err(|e| AuthError::HashingFailed {
                        source: anyhow::anyhow!("Argon2 hashing failed: {}", e),
                    })?
                    .to_string();

                Ok(hash)
            }
        }
    }

    /// Verify a password against a hash
    ///
    /// # Arguments
    ///
    /// * `password` - Plain text password to verify
    /// * `hash` - Hash to verify against
    ///
    /// # Returns
    ///
    /// `true` if password matches hash, `false` otherwise
    ///
    /// # Errors
    ///
    /// Returns `AuthError::HashingFailed` if verification fails
    pub fn verify(&self, password: &str, hash: &str) -> AuthResult<bool> {
        // Auto-detect algorithm from hash format
        if hash.starts_with("$2") {
            // Bcrypt hash
            let is_valid =
                bcrypt::verify(password, hash).map_err(|e| AuthError::HashingFailed {
                    source: anyhow::anyhow!("Bcrypt verification failed: {}", e),
                })?;
            Ok(is_valid)
        } else if hash.starts_with("$argon2") {
            // Argon2 hash
            use argon2::{
                password_hash::{PasswordHash, PasswordVerifier},
                Argon2,
            };

            let parsed_hash = PasswordHash::new(hash).map_err(|e| AuthError::HashingFailed {
                source: anyhow::anyhow!("Invalid argon2 hash: {}", e),
            })?;

            let argon2 = Argon2::default();
            let is_valid = argon2
                .verify_password(password.as_bytes(), &parsed_hash)
                .is_ok();

            Ok(is_valid)
        } else {
            Err(AuthError::HashingFailed {
                source: anyhow::anyhow!("Unknown hash format"),
            })
        }
    }

    /// Verify a password with timing-safe comparison
    ///
    /// This method performs verification in constant time to prevent
    /// timing attacks.
    ///
    /// # Arguments
    ///
    /// * `password` - Plain text password to verify
    /// * `hash` - Hash to verify against
    ///
    /// # Returns
    ///
    /// `true` if password matches hash, `false` otherwise
    ///
    /// # Errors
    ///
    /// Returns `AuthError::HashingFailed` if verification fails
    pub fn verify_timing_safe(&self, password: &str, hash: &str) -> AuthResult<bool> {
        // First verify normally
        let is_valid = self.verify(password, hash)?;

        // The actual hash verification in bcrypt/argon2 is already timing-safe
        // This method exists for API consistency and future enhancements
        Ok(is_valid)
    }
}

fn hash_error(error: impl std::fmt::Display) -> AuthError {
    AuthError::HashingFailed {
        source: anyhow::anyhow!("{error}"),
    }
}

impl Default for PasswordHasher {
    fn default() -> Self {
        Self::bcrypt(12).expect("Default bcrypt cost is valid")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_algorithm_rejects_legacy_hashes_and_reports_policy_changes() {
        let old_bcrypt = PasswordHasher::bcrypt(4).unwrap();
        let new_bcrypt = PasswordHasher::bcrypt(5).unwrap();
        let old_argon = PasswordHasher::argon2id(64, 1, 1).unwrap();
        let new_argon = PasswordHasher::argon2id(96, 2, 1).unwrap();
        let password = "fixture password";
        let bcrypt = old_bcrypt.hash(password).unwrap();
        let argon = old_argon.hash(password).unwrap();

        assert!(!old_bcrypt.needs_rehash(&bcrypt).unwrap());
        assert!(!old_argon.needs_rehash(&argon).unwrap());
        assert!(new_bcrypt.needs_rehash(&bcrypt).unwrap());
        assert!(new_argon.needs_rehash(&argon).unwrap());
        assert!(new_argon.needs_rehash(&bcrypt).unwrap());
        assert!(new_argon.verify_configured(password, &bcrypt).is_err());
        assert!(new_argon.verify(password, &bcrypt).unwrap());
        assert!(new_argon.verify_configured(password, &argon).unwrap());
    }

    #[test]
    fn argon2i_obeys_the_configured_variant() {
        let argon_i = PasswordHasher::argon2i(64, 1, 1).unwrap();
        let argon_id = PasswordHasher::argon2id(64, 1, 1).unwrap();
        let hash = argon_i.hash("fixture password").unwrap();
        assert!(hash.starts_with("$argon2i$"));
        assert!(argon_i
            .verify_configured("fixture password", &hash)
            .unwrap());
        assert!(argon_id.verify("fixture password", &hash).unwrap());
        assert!(argon_id
            .verify_configured("fixture password", &hash)
            .is_err());
        assert!(argon_id.needs_rehash(&hash).unwrap());
        assert!(!argon_i.needs_rehash(&hash).unwrap());
    }

    #[test]
    fn test_bcrypt_hashing() {
        let hasher = PasswordHasher::bcrypt(4).unwrap(); // Low cost for tests
        let password = "test_password_123";

        let hash = hasher.hash(password).unwrap();
        assert!(hash.starts_with("$2"));
        assert!(hasher.verify(password, &hash).unwrap());
        assert!(!hasher.verify("wrong_password", &hash).unwrap());
    }

    #[test]
    fn test_argon2_hashing() {
        let hasher = PasswordHasher::argon2().unwrap();
        let password = "test_password_123";

        let hash = hasher.hash(password).unwrap();
        assert!(hash.starts_with("$argon2"));
        assert!(hasher.verify(password, &hash).unwrap());
        assert!(!hasher.verify("wrong_password", &hash).unwrap());
    }

    #[test]
    fn test_bcrypt_auto_detection() {
        let bcrypt_hasher = PasswordHasher::bcrypt(4).unwrap();
        let argon2_hasher = PasswordHasher::argon2().unwrap();

        let password = "test_password";
        let bcrypt_hash = bcrypt_hasher.hash(password).unwrap();

        // Should work with argon2 hasher too (auto-detection)
        assert!(argon2_hasher.verify(password, &bcrypt_hash).unwrap());
    }

    #[test]
    fn test_timing_safe_verify() {
        let hasher = PasswordHasher::bcrypt(4).unwrap();
        let password = "test_password";
        let hash = hasher.hash(password).unwrap();

        assert!(hasher.verify_timing_safe(password, &hash).unwrap());
        assert!(!hasher.verify_timing_safe("wrong", &hash).unwrap());
    }

    #[test]
    fn test_invalid_bcrypt_cost() {
        assert!(PasswordHasher::bcrypt(3).is_err());
        assert!(PasswordHasher::bcrypt(32).is_err());
        assert!(PasswordHasher::bcrypt(12).is_ok());
    }

    #[test]
    fn test_default_hasher() {
        let hasher = PasswordHasher::default();
        let password = "test_password";
        let hash = hasher.hash(password).unwrap();
        assert!(hasher.verify(password, &hash).unwrap());
    }
}
