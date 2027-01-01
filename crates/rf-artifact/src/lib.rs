//! Optional RustForge facade for signed, encrypted files. All operations are blocking.
#![forbid(unsafe_code)]

use aes_gcm::{aead::AeadInPlace, Aes256Gcm, KeyInit, Nonce};
use hkdf::Hkdf;
use ml_dsa::{Generate, Keypair, MlDsa87, Signature, Signer, SigningKey, Verifier, VerifyingKey};
use ml_kem::{
    kem::{Decapsulate, Encapsulate, Kem},
    ml_kem_1024::{Ciphertext, DecapsulationKey, EncapsulationKey},
    MlKem1024,
};
use pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey, LineEnding};
use sha2::Sha256;
use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

const MAGIC: &[u8] = b"RustForge-artifact\x01";
const KEM_END: usize = MAGIC.len() + 1568;
const HEADER: usize = KEM_END + 12;
const SIGNATURE: usize = 4627;
const OVERHEAD: usize = HEADER + 16 + SIGNATURE;
const MAX_SIZE: usize = 256 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ArtifactError {
    #[error("set RF_ARTIFACT_KEYS or configure a home directory")]
    Configuration,
    #[error("artifact keys missing: run forge artifact:install or check RF_ARTIFACT_KEYS")]
    MissingKeys,
    #[error("expected an artifact name with or without .rfa")]
    Extension,
    #[error("invalid or incompatible artifact key")]
    Key,
    #[error("artifact authentication failed")]
    Authentication,
    #[error("invalid or unsupported artifact format")]
    Format,
    #[error("artifact exceeds the 256 MiB payload limit")]
    TooLarge,
    #[error("encryption or signing failed")]
    Crypto,
    #[error(transparent)]
    Io(#[from] io::Error),
}

type Result<T> = std::result::Result<T, ArtifactError>;
use ArtifactError::{Authentication, Crypto, Key};

/// Laravel-style file encryption. Paths refer to files on disk, never inline text.
///
/// ```no_run
/// use rf_artifact::Crypt;
/// # fn main() -> Result<(), rf_artifact::ArtifactError> {
/// Crypt::encrypt.aes256_gcm("app")?;
/// Crypt::encrypt("other")?;
/// Crypt::decrypt("incoming/app")?;
/// # Ok(())
/// # }
/// ```
pub struct Crypt<P = ()>(std::marker::PhantomData<P>);

/// Callable selector for the artifact encryption suite.
pub struct Encrypt<P>(fn(P) -> Result<PathBuf>);

impl<P: AsRef<Path>> Crypt<P> {
    /// Use the default suite with `Crypt::encrypt(path)` or select AES-256-GCM
    /// explicitly with `Crypt::encrypt.aes256_gcm(path)`.
    #[allow(non_upper_case_globals)]
    pub const encrypt: Encrypt<P> = Encrypt(Artifact::encrypt);
}

// Dereferencing to a function pointer preserves the original call syntax
// for both borrowed and owned paths on stable Rust.
impl<P> std::ops::Deref for Encrypt<P> {
    type Target = fn(P) -> Result<PathBuf>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<P: AsRef<Path>> Encrypt<P> {
    /// AES-256-GCM with ML-KEM-1024 key encapsulation and ML-DSA-87 signing.
    pub fn aes256_gcm(&self, input: P) -> Result<PathBuf> {
        Artifact::encrypt(input)
    }
}

impl Crypt {
    /// Generate both key pairs locally once. Never replaces an existing directory.
    pub fn install() -> Result<PathBuf> {
        let dir = key_root()?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        if let Some(parent) = dir.parent() {
            builder.recursive(true).create(parent)?;
        }
        builder.recursive(false).create(&dir)?;
        let signer = dir.join("signer");
        let recipient = dir.join("recipient");
        Artifact::generate_signer(&signer)?;
        Artifact::generate_recipient(&recipient)?;
        publish(
            &signer.join("peer.pem"),
            &fs::read(recipient.join("public.pem"))?,
        )?;
        publish(
            &recipient.join("peer.pem"),
            &fs::read(signer.join("public.pem"))?,
        )?;
        Ok(dir)
    }

    /// Restore `app.rfa` to `app`. Both `app` and `app.rfa` select the same package.
    pub fn decrypt(input: impl AsRef<Path>) -> Result<PathBuf> {
        let package = package_path(input.as_ref())?;
        let output = package.with_extension("");
        Artifact::decrypt(package, &output)?;
        Ok(output)
    }

    /// Restore a package to a different path without replacing an existing file.
    pub fn decrypt_to(input: impl AsRef<Path>, output: impl AsRef<Path>) -> Result<()> {
        Artifact::decrypt(package_path(input.as_ref())?, output)
    }
}

fn package_path(input: &Path) -> Result<PathBuf> {
    let name = input.file_name().ok_or(ArtifactError::Extension)?;
    if input.extension() == Some("rfa".as_ref()) {
        if matches!(input.file_stem().and_then(|s| s.to_str()), Some("." | "..")) {
            return Err(ArtifactError::Extension);
        }
        return Ok(input.to_owned());
    }
    let mut file = name.to_owned();
    file.push(".rfa");
    Ok(input.with_file_name(file))
}

/// File encryption and signing with explicit key generation and destination paths.
pub struct Artifact;

impl Artifact {
    /// Create a new directory with the release host's ML-DSA-87 key pair.
    pub fn generate_signer(dir: impl AsRef<Path>) -> Result<()> {
        let key = SigningKey::<MlDsa87>::generate();
        save_pair(dir.as_ref(), &key, &key.verifying_key())
    }

    /// Create a new directory with the deployment host's ML-KEM-1024 key pair.
    pub fn generate_recipient(dir: impl AsRef<Path>) -> Result<()> {
        let (private, public) = MlKem1024::generate_keypair();
        save_pair(dir.as_ref(), &private, &public)
    }

    /// Sign and encrypt a file into a new sibling file with .rfa appended.
    pub fn encrypt(input: impl AsRef<Path>) -> Result<PathBuf> {
        encrypt(input.as_ref(), &key_dir("signer")?)
    }

    /// Verify and decrypt into a new file. The caller controls the destination.
    pub fn decrypt(input: impl AsRef<Path>, output: impl AsRef<Path>) -> Result<()> {
        decrypt(input.as_ref(), output.as_ref(), &key_dir("recipient")?)
    }
}

fn key_root() -> Result<PathBuf> {
    match env::var_os("RF_ARTIFACT_KEYS") {
        Some(value) if !value.is_empty() => Ok(value.into()),
        Some(_) => Err(ArtifactError::Configuration),
        None => env::home_dir()
            .filter(|p| p.is_absolute())
            .map(|p| p.join(".rustforge/artifacts"))
            .ok_or(ArtifactError::Configuration),
    }
}

fn key_dir(role: &str) -> Result<PathBuf> {
    let root = key_root()?;
    // An explicit single-host role directory remains compatible with v1.
    let dir = if root.join("private.pem").try_exists()? {
        root
    } else {
        root.join(role)
    };
    if !dir.join("private.pem").try_exists()? || !dir.join("peer.pem").try_exists()? {
        return Err(ArtifactError::MissingKeys);
    }
    Ok(dir)
}

fn save_pair(
    dir: &Path,
    private: &impl EncodePrivateKey,
    public: &impl EncodePublicKey,
) -> Result<()> {
    let secret = private.to_pkcs8_pem(LineEnding::LF).map_err(|_| Key)?;
    let public = public.to_public_key_pem(LineEnding::LF).map_err(|_| Key)?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    publish(&dir.join("private.pem"), secret.as_bytes())?;
    publish(&dir.join("public.pem"), public.as_bytes())
}

fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    tmp.write_all(bytes)?;
    tmp.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(())
}

fn read(path: &Path, limit: usize) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(Vec::new());
    fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(ArtifactError::TooLarge);
    }
    Ok(bytes)
}

fn cipher(secret: &[u8]) -> Result<Aes256Gcm> {
    let mut key = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(None, secret)
        .expand(MAGIC, &mut *key)
        .map_err(|_| Crypto)?;
    Aes256Gcm::new_from_slice(&*key).map_err(|_| Crypto)
}

fn encrypt(input: &Path, dir: &Path) -> Result<PathBuf> {
    let private = Zeroizing::new(fs::read_to_string(dir.join("private.pem"))?);
    let signer = SigningKey::<MlDsa87>::from_pkcs8_pem(&private).map_err(|_| Key)?;
    let recipient =
        EncapsulationKey::from_public_key_pem(&fs::read_to_string(dir.join("peer.pem"))?)
            .map_err(|_| Key)?;
    let mut data = read(input, MAX_SIZE)?;
    let (capsule, secret) = recipient.encapsulate();
    let secret = Zeroizing::new(secret);
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|_| Crypto)?;
    let mut package = Vec::with_capacity(data.len() + OVERHEAD);
    package.extend_from_slice(MAGIC);
    package.extend_from_slice(&capsule);
    package.extend_from_slice(&nonce);
    let tag = cipher(&secret[..])?
        .encrypt_in_place_detached(Nonce::from_slice(&nonce), &package, &mut data)
        .map_err(|_| Crypto)?;
    package.extend_from_slice(&data);
    package.extend_from_slice(&tag);
    let signature = signer.try_sign(&package).map_err(|_| Crypto)?;
    package.extend_from_slice(&signature.encode());
    let output = input.with_added_extension("rfa");
    publish(&output, &package)?;
    Ok(output)
}

fn decrypt(input: &Path, output: &Path, dir: &Path) -> Result<()> {
    let mut package = read(input, MAX_SIZE + OVERHEAD)?;
    if package.len() < OVERHEAD || !package.starts_with(MAGIC) {
        return Err(ArtifactError::Format);
    }
    let signer =
        VerifyingKey::<MlDsa87>::from_public_key_pem(&fs::read_to_string(dir.join("peer.pem"))?)
            .map_err(|_| Key)?;
    let signed_len = package.len() - SIGNATURE;
    let (body, sig) = package.split_at_mut(signed_len);
    let signature = Signature::try_from(&*sig).map_err(|_| Authentication)?;
    signer
        .verify(body, &signature)
        .map_err(|_| Authentication)?;

    let private = Zeroizing::new(fs::read_to_string(dir.join("private.pem"))?);
    let recipient = DecapsulationKey::from_pkcs8_pem(&private).map_err(|_| Key)?;
    let (header, payload) = body.split_at_mut(HEADER);
    let capsule =
        Ciphertext::try_from(&header[MAGIC.len()..KEM_END]).map_err(|_| ArtifactError::Format)?;
    let secret = Zeroizing::new(recipient.decapsulate(&capsule));
    let (data, tag) = payload.split_at_mut(payload.len() - 16);
    cipher(&secret[..])?
        .decrypt_in_place_detached(
            Nonce::from_slice(&header[KEM_END..]),
            header,
            data,
            aes_gcm::Tag::from_slice(tag),
        )
        .map_err(|_| Authentication)?;
    publish(output, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn setup(root: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
        let s = root.join("signer");
        let r = root.join("recipient");
        Artifact::generate_signer(&s)?;
        Artifact::generate_recipient(&r)?;
        fs::copy(s.join("public.pem"), r.join("peer.pem"))?;
        fs::copy(r.join("public.pem"), s.join("peer.pem"))?;
        let input = root.join("release.bin");
        fs::write(&input, b"RustForge\x00\xff")?;
        Ok((s, r, input))
    }

    #[test]
    fn short_and_full_names_resolve_to_the_same_package() -> Result<()> {
        for name in ["app", "incoming/app.bin", "my app.tar.gz"] {
            let package = PathBuf::from(format!("{name}.rfa"));
            assert_eq!(package_path(Path::new(name))?, package);
            assert_eq!(package_path(&package)?, package);
        }
        for invalid in ["", "..", "..rfa", "...rfa"] {
            assert!(matches!(
                package_path(Path::new(invalid)),
                Err(ArtifactError::Extension)
            ));
        }
        Ok(())
    }

    #[test]
    fn round_trip_and_fresh_encryption() -> Result<()> {
        let tmp = tempdir()?;
        let (s, r, input) = setup(tmp.path())?;
        let output = tmp.path().join("restored");
        let package = encrypt(&input, &s)?;
        assert_eq!(package, tmp.path().join("release.bin.rfa"));
        let original = fs::read(&package)?;
        fs::remove_file(&package)?;
        encrypt(&input, &s)?;
        assert_ne!(original, fs::read(&package)?);
        decrypt(&package, &output, &r)?;
        assert_eq!(fs::read(&input)?, fs::read(&output)?);
        #[cfg(unix)]
        for path in [output, s.join("private.pem"), r.join("private.pem")] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata()?.permissions().mode() & 0o077, 0);
        }
        Ok(())
    }

    #[test]
    fn refuses_overwrites() -> Result<()> {
        let tmp = tempdir()?;
        let (s, r, input) = setup(tmp.path())?;
        let package = encrypt(&input, &s)?;
        let original = fs::read(&package)?;
        assert!(encrypt(&input, &s).is_err());
        assert_eq!(fs::read(&package)?, original);
        assert!(decrypt(&package, &input, &r).is_err());
        assert_eq!(fs::read(&input)?, b"RustForge\x00\xff");
        assert!(Artifact::generate_signer(&s).is_err());
        Ok(())
    }

    #[test]
    fn rejects_corruption_without_output() -> Result<()> {
        let tmp = tempdir()?;
        let (s, r, input) = setup(tmp.path())?;
        let package = encrypt(&input, &s)?;
        let output = tmp.path().join("out");
        let original = fs::read(&package)?;
        for i in [MAGIC.len(), KEM_END, HEADER, original.len() - 1] {
            let mut changed = original.clone();
            changed[i] ^= 1;
            fs::write(&package, changed)?;
            assert!(matches!(
                decrypt(&package, &output, &r),
                Err(Authentication)
            ));
            assert!(!output.exists());
        }
        fs::write(&package, &original[..OVERHEAD - 1])?;
        assert!(matches!(
            decrypt(&package, &output, &r),
            Err(ArtifactError::Format)
        ));
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn rejects_wrong_keys() -> Result<()> {
        let tmp = tempdir()?;
        let (s, r, input) = setup(tmp.path())?;
        let package = encrypt(&input, &s)?;
        let output = tmp.path().join("out");
        let other = tempdir()?;
        let (_, wrong, _) = setup(other.path())?;
        fs::copy(wrong.join("peer.pem"), r.join("peer.pem"))?;
        assert!(matches!(
            decrypt(&package, &output, &r),
            Err(Authentication)
        ));
        fs::copy(s.join("public.pem"), wrong.join("peer.pem"))?;
        assert!(matches!(
            decrypt(&package, &output, &wrong),
            Err(Authentication)
        ));
        assert!(!output.exists());
        Ok(())
    }
}
