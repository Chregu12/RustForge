use crate::Status;
use anyhow::{bail, ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Reload,
    Stop,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Request {
    pub(crate) instance: Uuid,
    pub(crate) id: Uuid,
    pub(crate) action: Action,
}
#[derive(Serialize, Deserialize)]
struct Record {
    status: Status,
    reply: Option<(Uuid, bool)>,
}

/// Readers verify that the OS lock is held, so a stale JSON file cannot make
/// a crashed server appear healthy. A command addresses one process instance.
#[derive(Debug, Clone)]
pub struct Control(PathBuf);

fn linked(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}
impl Control {
    pub fn project(root: impl AsRef<Path>) -> Result<Self> {
        let mut path = root.as_ref().canonicalize()?;
        for part in ["storage", "framework", "octane"] {
            path.push(part);
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            if part == "octane" {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            if let Err(error) = builder.recursive(false).create(&path) {
                if error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(error.into());
                }
            }
            let meta = fs::symlink_metadata(&path)?;
            ensure!(
                meta.is_dir() && !linked(&meta),
                "expected a project-local control directory"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                fs::metadata(&path)?.permissions().mode() & 0o022 == 0,
                "the octane directory must not be writable by other users"
            );
        }
        Ok(Self(path))
    }
    fn file(&self, name: &str) -> Result<PathBuf> {
        let path = self.0.join(name);
        match fs::symlink_metadata(&path) {
            Ok(info) => ensure!(
                info.is_file() && !linked(&info),
                "invalid control file {name}"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(path)
    }
    fn open_lock(&self, name: &str) -> Result<File> {
        Ok(OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.file(name)?)?)
    }
    fn lock(&self, name: &str) -> Result<Option<File>> {
        let file = self.open_lock(name)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }
    fn lock_probe(&self) -> Result<File> {
        // The same short lock protects the lifetime-lock handoff and control
        // files. Windows can refuse to replace a file while a reader has it open.
        let probe = self.open_lock("probe.lock")?;
        probe.lock()?;
        Ok(probe)
    }
    fn read<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        let path = self.file(name)?;
        match File::open(path) {
            Ok(file) => {
                ensure!(
                    file.metadata()?.len() <= 1024 * 1024,
                    "oversized control file"
                );
                Ok(Some(serde_json::from_reader(file)?))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("opening Octane control file {name}")),
        }
    }
    fn write(&self, name: &str, value: &impl Serialize) -> Result<()> {
        let path = self.file(name)?;
        let mut temp = tempfile::NamedTempFile::new_in(&self.0)?;
        serde_json::to_writer(&mut temp, value)?;
        temp.flush()?;
        temp.persist(path)
            .map_err(|e| e.error)
            .with_context(|| format!("replacing Octane control file {name}"))?;
        Ok(())
    }
    fn record(&self) -> Result<Option<Record>> {
        // A status probe must not briefly take the lifetime lock while a
        // worker is starting. Serialize only that short handoff.
        let _probe = self.lock_probe()?;
        if self.lock("server.lock")?.is_some() {
            return Ok(None);
        }
        self.read("status.json")
    }
    pub fn status(&self) -> Result<Option<Status>> {
        Ok(self.record()?.map(|record| record.status))
    }
    /// Wait for an acknowledgement of this exact command. Call from a CLI
    /// thread or use spawn_blocking in an asynchronous operator application.
    pub fn submit(&self, action: Action, timeout: Duration) -> Result<()> {
        let _command = self
            .lock("command.lock")?
            .context("another control request is active")?;
        let current = self.status()?.context("server is not running")?;
        ensure!(!current.stopping, "server is stopping");
        let request = Request {
            action,
            id: Uuid::new_v4(),
            instance: current.instance,
        };
        let start = Instant::now();
        {
            let _probe = self.lock_probe()?;
            self.write("command.json", &request)?;
        }
        while start.elapsed() < timeout {
            if let Some(next) = self.record()? {
                ensure!(
                    current.instance == next.status.instance,
                    "server instance changed"
                );
                if let Some((id, success)) = next.reply {
                    if id == request.id {
                        ensure!(
                            success,
                            "worker reload failed, previous generation retained"
                        );
                        if action == Action::Reload {
                            return Ok(());
                        }
                    }
                }
            } else if action == Action::Stop {
                let _probe = self.lock_probe()?;
                let completed = self.read::<Record>("status.json")?;
                ensure!(
                    completed.is_some_and(|r| r.status.instance == request.instance
                        && r.reply == Some((request.id, true))
                        && r.status.stopping),
                    "server exited before acknowledging stop"
                );
                return Ok(());
            } else {
                bail!("server stopped during reload");
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        bail!("timed out waiting for the control command")
    }

    #[cfg(feature = "server")]
    pub(crate) fn acquire(&self) -> Result<File> {
        let _probe = self.lock_probe()?;
        let guard = self
            .lock("server.lock")?
            .context("an HTTP worker server is already running for this project")?;
        let status = self.file("status.json")?;
        if status.try_exists()? {
            fs::remove_file(status)?;
        }
        Ok(guard)
    }
    #[cfg(feature = "server")]
    pub(crate) fn request(&self) -> Result<Option<Request>> {
        let _probe = self.lock_probe()?;
        self.read("command.json")
    }
    #[cfg(feature = "server")]
    pub(crate) fn publish(&self, status: Status, reply: Option<(Uuid, bool)>) -> Result<()> {
        let _probe = self.lock_probe()?;
        self.write("status.json", &Record { status, reply })
    }
}
