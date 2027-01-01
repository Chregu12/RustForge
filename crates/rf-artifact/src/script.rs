//! Convenience facade for release scripts. Every operation panics on failure.
//! Use [crate::Crypt] when the caller needs to handle errors.

use crate::{Crypt as Fallible, Encrypt, Result};
use std::path::{Path, PathBuf};

/// File operations for scripts that must stop on the first error.
///
/// ```no_run
/// use rf_artifact::script::*;
/// Crypt::encrypt("app");
/// Crypt::decrypt("incoming/app");
/// ```
pub struct Crypt<P = ()>(std::marker::PhantomData<P>);

#[track_caller]
fn require<T>(operation: &str, result: Result<T>) -> T {
    result.unwrap_or_else(|error| panic!("Crypt::{operation} failed: {error}"))
}

impl<P: AsRef<Path>> Crypt<P> {
    /// Sign and encrypt a file. Panics if encryption or publication fails.
    #[allow(non_upper_case_globals)]
    pub const encrypt: Encrypt<P, PathBuf> =
        Encrypt(|input| require("encrypt", Fallible::encrypt(input)));
}

impl Crypt {
    /// Create local keys. Panics if setup fails or keys already exist.
    #[track_caller]
    pub fn install() -> PathBuf {
        require("install", Fallible::install())
    }

    /// Restore a package. Panics on verification, decryption or filesystem errors.
    #[track_caller]
    pub fn decrypt(input: impl AsRef<Path>) -> PathBuf {
        require("decrypt", Fallible::decrypt(input))
    }

    /// Restore to a new destination. Panics on failure, including an existing output.
    #[track_caller]
    pub fn decrypt_to(input: impl AsRef<Path>, output: impl AsRef<Path>) {
        require("decrypt_to", Fallible::decrypt_to(input, output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "Crypt::decrypt failed: expected an artifact name")]
    fn invalid_paths_stop_the_script() {
        Crypt::decrypt("");
    }
}
