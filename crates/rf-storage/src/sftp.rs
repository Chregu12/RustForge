//! SFTP v3 subsystem over a dedicated TLS 1.3 endpoint.
//!
//! The gateway must enforce client authentication and isolate the filesystem.
//! This disk never invokes an SSH client, opens a shell or accepts SSH fallbacks.

use crate::{Storage, StorageError, StorageResult};
use async_trait::async_trait;
use bytes::BytesMut;
use futures::TryStreamExt;
use jiff::Timestamp;
use openssh_sftp_client::{error::SftpErrorKind, metadata::MetaData, Error, Sftp, SftpOptions};
use rf_tls::rustls::{
    client::{ResolvesClientCert, Resumption},
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName},
    sign::CertifiedKey,
    ClientConfig, SignatureScheme,
};
use std::{
    future::Future,
    net::Shutdown,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{net::TcpStream, sync::Semaphore, time::timeout};
use tokio_rustls::TlsConnector;
use uuid::Uuid;

const TEMP: &str = ".rf-stage-";

/// Credentials are parsed once. Neither PEM bytes nor key material are logged.
pub struct SftpConfig {
    host: String,
    port: u16,
    root: String,
    tls: ClientConfig,
    timeout: Duration,
    concurrency: usize,
}

impl SftpConfig {
    /// `host` is a DNS name or bare IP matching the server certificate.
    /// `root` must be an existing, absolute POSIX directory without symlinks.
    pub fn from_pem(
        host: &str,
        port: u16,
        root: &str,
        server_ca: &[u8],
        client_chain: &[u8],
        client_key: &[u8],
    ) -> StorageResult<Self> {
        if port == 0 || ServerName::try_from(host).is_err() {
            return Err(failure("invalid SFTP endpoint"));
        }
        if root != "/" {
            validate(root.strip_prefix('/').ok_or_else(invalid)?)?;
        }
        let roots = rf_tls::roots_from_pem(server_ca).map_err(|_| failure("invalid SFTP CA"))?;
        let chain = CertificateDer::pem_slice_iter(client_chain)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| failure("invalid SFTP client chain"))?;
        let key = PrivateKeyDer::from_pem_slice(client_key)
            .map_err(|_| failure("invalid SFTP client key"))?;
        let mut tls = rf_tls::client_config_builder(Default::default())
            .map_err(|_| failure("SFTP TLS configuration failed"))?
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, key)
            .map_err(|_| failure("invalid SFTP client identity"))?;
        tls.resumption = Resumption::disabled();
        tls.enable_early_data = false;
        Ok(Self {
            host: host.to_owned(),
            port,
            root: root.into(),
            tls,
            timeout: Duration::from_secs(30),
            concurrency: 16,
        })
    }

    /// Bound each operation including permit wait, DNS, TLS and file transfer.
    pub fn limits(mut self, deadline: Duration, concurrency: usize) -> StorageResult<Self> {
        if deadline.is_zero() || !(1..=Semaphore::MAX_PERMITS).contains(&concurrency) {
            return Err(failure("invalid SFTP limits"));
        }
        self.timeout = deadline;
        self.concurrency = concurrency;
        Ok(self)
    }
}

#[derive(Debug)]
struct ClientIdentity {
    delegate: Arc<dyn ResolvesClientCert>,
    requested: AtomicBool,
}

impl ResolvesClientCert for ClientIdentity {
    fn resolve(&self, hints: &[&[u8]], schemes: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        let key = self.delegate.resolve(hints, schemes)?;
        key.key.choose_scheme(schemes)?;
        self.requested.store(true, Ordering::Release);
        Some(key)
    }

    fn has_certs(&self) -> bool {
        self.delegate.has_certs()
    }
}

// Sftp::new spawns IO tasks. Ensure a cancelled or timed-out future also ends
// those tasks if the peer has stopped replying.
struct SocketGuard(std::net::TcpStream);
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

/// An authenticated, private disk. Every operation negotiates a fresh
/// ML-KEM-768 session. Concurrent calls share the limit across clones.
#[derive(Clone)]
pub struct SftpStorage {
    config: Arc<SftpConfig>,
    admission: Arc<Semaphore>,
}

impl SftpStorage {
    /// Check the connection, client certificate request, SFTP version and root.
    pub async fn connect(config: SftpConfig) -> StorageResult<Self> {
        let admission = Arc::new(Semaphore::new(config.concurrency));
        let disk = Self {
            config: Arc::new(config),
            admission,
        };
        disk.run(|_| async { Ok(()) }).await?;
        Ok(disk)
    }

    async fn run<T, F: Future<Output = StorageResult<T>>>(
        &self,
        action: impl FnOnce(Sftp) -> F,
    ) -> StorageResult<T> {
        let cfg = &self.config;
        timeout(cfg.timeout, async {
            let _permit = self
                .admission
                .acquire()
                .await
                .map_err(|_| failure("SFTP disk closed"))?;
            let mut tls = cfg.tls.clone();
            let identity = Arc::new(ClientIdentity {
                delegate: tls.client_auth_cert_resolver.clone(),
                requested: AtomicBool::new(false),
            });
            tls.client_auth_cert_resolver = identity.clone();
            let name = ServerName::try_from(cfg.host.clone())
                .map_err(|_| failure("invalid SFTP endpoint"))?;
            let socket = TcpStream::connect((cfg.host.as_str(), cfg.port)).await?;
            socket.set_nodelay(true)?;
            let socket = socket.into_std()?;
            let _guard = SocketGuard(socket.try_clone()?);
            let socket = TcpStream::from_std(socket)?;
            let stream = TlsConnector::from(Arc::new(tls))
                .connect(name, socket)
                .await
                .map_err(|_| failure("SFTP TLS handshake failed"))?;
            if !identity.requested.load(Ordering::Acquire) {
                return Err(failure(
                    "SFTP endpoint did not request client authentication",
                ));
            }
            let (read, write) = tokio::io::split(stream);
            let sftp = Sftp::new(
                write,
                read,
                SftpOptions::new().flush_interval(Duration::ZERO),
            )
            .await
            .map_err(remote)?;
            if !checked_dir(&sftp, &cfg.root, false).await? {
                return Err(failure("missing SFTP root"));
            }
            action(sftp).await
        })
        .await
        .map_err(|_| StorageError::IoError(std::io::ErrorKind::TimedOut.into()))?
    }

    fn path(&self, key: &str) -> StorageResult<String> {
        validate(key)?;
        Ok(format!("{}/{key}", self.config.root.trim_end_matches('/')))
    }

    async fn publish(
        &self,
        key: &str,
        data: Vec<u8>,
        exclusive: bool,
    ) -> StorageResult<Option<bool>> {
        let target = self.path(key)?;
        self.run(|sftp| async move {
            if exclusive && !sftp.support_hardlink() {
                return Ok(None);
            }
            if !exclusive && !sftp.support_posix_rename() {
                return Err(failure("SFTP endpoint lacks atomic rename"));
            }
            let (dir, _) = target.rsplit_once('/').ok_or_else(invalid)?;
            checked_dir(&sftp, dir, true).await?;
            if regular(&sftp, &target).await?.is_some() && exclusive {
                return Ok(Some(false));
            }
            let tmp = format!("{dir}/{TEMP}{}", Uuid::new_v4());
            let mut file = sftp
                .options()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .await
                .map_err(remote)?;
            let result = async {
                file.write_all(&data).await.map_err(remote)?;
                if sftp.support_fsync() {
                    file.sync_all().await.map_err(remote)?;
                }
                file.close().await.map_err(remote)?;
                if exclusive {
                    if let Err(e) = sftp.fs().hard_link(&tmp, &target).await {
                        // SFTP v3 can report a generic failure for EEXIST.
                        if regular(&sftp, &target).await?.is_some() {
                            return Ok(Some(false));
                        }
                        return Err(remote(e));
                    }
                } else {
                    sftp.fs().rename(&tmp, &target).await.map_err(remote)?;
                }
                Ok(Some(true))
            }
            .await;
            if exclusive || result.is_err() {
                let _ = sftp.fs().remove_file(&tmp).await;
            }
            result
        })
        .await
    }

    async fn stat(&self, key: &str) -> StorageResult<MetaData> {
        let path = self.path(key)?;
        self.run(|sftp| async move { require_file(&sftp, &path, key).await })
            .await
    }
}

fn failure(what: &str) -> StorageError {
    StorageError::Other(what.into())
}
fn invalid() -> StorageError {
    StorageError::InvalidPath("invalid SFTP path or node type".into())
}
fn remote(error: Error) -> StorageError {
    match error {
        Error::SftpError(SftpErrorKind::NoSuchFile, _) => {
            StorageError::FileNotFound("SFTP object".into())
        }
        Error::SftpError(SftpErrorKind::PermDenied, _) => {
            std::io::Error::from(std::io::ErrorKind::PermissionDenied).into()
        }
        _ => failure("SFTP operation failed"),
    }
}

fn component(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && !part.starts_with(TEMP)
        && !part.contains(['/', '\\', ':'])
        && !part.chars().any(char::is_control)
}

fn validate(key: &str) -> StorageResult<()> {
    if !key.split('/').all(component) {
        return Err(invalid());
    }
    Ok(())
}

async fn metadata(sftp: &Sftp, path: &str) -> StorageResult<Option<MetaData>> {
    match sftp.fs().symlink_metadata(path).await {
        Ok(meta) => Ok(Some(meta)),
        Err(Error::SftpError(SftpErrorKind::NoSuchFile, _)) => Ok(None),
        Err(err) => Err(remote(err)),
    }
}

// Inspect every component with lstat. The server must additionally enforce
// isolation against other processes renaming a directory between requests.
async fn checked_dir(sftp: &Sftp, dir: &str, create: bool) -> StorageResult<bool> {
    let mut prefix = String::new();
    for part in dir.split('/').filter(|s| !s.is_empty()) {
        prefix.push('/');
        prefix.push_str(part);
        let mut meta = metadata(sftp, &prefix).await?;
        if meta.is_none() {
            if !create {
                return Ok(false);
            }
            if let Err(err) = sftp.fs().create_dir(&prefix).await {
                // Another writer may have created the directory concurrently.
                meta = metadata(sftp, &prefix).await?;
                if meta.is_none() {
                    return Err(remote(err));
                }
            } else {
                meta = metadata(sftp, &prefix).await?;
            }
        }
        if !meta.and_then(|m| m.file_type()).is_some_and(|t| t.is_dir()) {
            return Err(invalid());
        }
    }
    Ok(true)
}

async fn regular(sftp: &Sftp, path: &str) -> StorageResult<Option<MetaData>> {
    let meta = metadata(sftp, path).await?;
    if meta
        .as_ref()
        .is_some_and(|m| !m.file_type().is_some_and(|t| t.is_file()))
    {
        return Err(invalid());
    }
    Ok(meta)
}

async fn require_file(sftp: &Sftp, path: &str, key: &str) -> StorageResult<MetaData> {
    let (dir, _) = path.rsplit_once('/').ok_or_else(invalid)?;
    if checked_dir(sftp, dir, false).await? {
        if let Some(m) = regular(sftp, path).await? {
            return Ok(m);
        }
    }
    Err(StorageError::FileNotFound(key.into()))
}

#[async_trait]
impl Storage for SftpStorage {
    async fn put(&self, path: &str, contents: Vec<u8>) -> StorageResult<()> {
        self.publish(path, contents, false).await.map(|_| ())
    }

    async fn put_if_absent(&self, path: &str, contents: Vec<u8>) -> StorageResult<Option<bool>> {
        self.publish(path, contents, true).await
    }

    async fn get(&self, path: &str) -> StorageResult<Vec<u8>> {
        self.get_bounded(path, usize::MAX).await
    }

    async fn get_bounded(&self, key: &str, limit: usize) -> StorageResult<Vec<u8>> {
        let path = self.path(key)?;
        self.run(|sftp| async move {
            let meta = require_file(&sftp, &path, key).await?;
            if meta.len().is_some_and(|size| size > limit as u64) {
                return Err(StorageError::ReadLimit { limit });
            }
            let mut file = sftp.open(&path).await.map_err(remote)?;
            let mut out = Vec::new();
            loop {
                let bytes = (limit - out.len()).saturating_add(1).min(64 * 1024) as u32;
                let Some(data) = file.read(bytes, BytesMut::new()).await.map_err(remote)? else {
                    break;
                };
                if data.len() > limit - out.len() {
                    return Err(StorageError::ReadLimit { limit });
                }
                if data.is_empty() {
                    return Err(failure("empty SFTP read before EOF"));
                }
                out.extend_from_slice(&data);
            }
            file.close().await.map_err(remote)?;
            Ok(out)
        })
        .await
    }

    async fn exists(&self, key: &str) -> StorageResult<bool> {
        match self.stat(key).await {
            Ok(_) => Ok(true),
            Err(StorageError::FileNotFound(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    async fn delete(&self, key: &str) -> StorageResult<()> {
        let path = self.path(key)?;
        self.run(|sftp| async move {
            require_file(&sftp, &path, key).await?;
            sftp.fs().remove_file(&path).await.map_err(remote)
        })
        .await
    }

    async fn size(&self, key: &str) -> StorageResult<u64> {
        self.stat(key)
            .await?
            .len()
            .ok_or_else(|| failure("SFTP server omitted file size"))
    }

    async fn last_modified(&self, key: &str) -> StorageResult<Option<Timestamp>> {
        Ok(self
            .stat(key)
            .await?
            .modified()
            .and_then(|time| Timestamp::try_from(time.as_system_time()).ok()))
    }

    async fn list(&self, prefix: &str) -> StorageResult<Vec<String>> {
        if prefix.starts_with('/') {
            return Err(invalid());
        }
        let prefix = prefix.strip_suffix('/').unwrap_or(prefix);
        let path = if prefix.is_empty() {
            self.config.root.clone()
        } else {
            self.path(prefix)?
        };
        self.run(|sftp| async move {
            if !checked_dir(&sftp, &path, false).await? {
                return Ok(Vec::new());
            }
            let dir = sftp.fs().open_dir(&path).await.map_err(remote)?;
            let entries = dir.read_dir();
            tokio::pin!(entries);
            let mut result = Vec::new();
            while let Some(entry) = entries.try_next().await.map_err(remote)? {
                let Some(name) = entry.filename().to_str().filter(|name| component(name)) else {
                    continue;
                };
                if entry
                    .file_type()
                    .is_some_and(|ty| ty.is_file() || ty.is_dir())
                {
                    result.push(if prefix.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{prefix}/{name}")
                    });
                }
            }
            result.sort_unstable();
            Ok(result)
        })
        .await
    }

    async fn move_file(&self, from: &str, to: &str) -> StorageResult<()> {
        let src = self.path(from)?;
        let dst = self.path(to)?;
        self.run(|sftp| async move {
            if !sftp.support_posix_rename() {
                return Err(failure("SFTP endpoint lacks atomic rename"));
            }
            require_file(&sftp, &src, from).await?;
            if src == dst {
                return Ok(());
            }
            let (dir, _) = dst.rsplit_once('/').ok_or_else(invalid)?;
            checked_dir(&sftp, dir, true).await?;
            regular(&sftp, &dst).await?;
            sftp.fs().rename(&src, &dst).await.map_err(remote)
        })
        .await
    }

    /// Private disks never expose remote host names, credentials or public URLs.
    fn url(&self, _: &str) -> String {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_keys_are_relative_platform_independent_and_never_stage_names() {
        for bad in [
            "",
            ".",
            "..",
            "/a",
            "a/",
            "a//b",
            "a/../b",
            "a/./b",
            "a\\b",
            "C:x",
            "a\0b",
            "a\n",
            ".rf-stage-123",
            "a/.rf-stage-id",
        ] {
            assert!(matches!(validate(bad), Err(StorageError::InvalidPath(_))));
        }
        assert!(validate("Grüezi/現代 🔑.txt").is_ok());
    }
}
