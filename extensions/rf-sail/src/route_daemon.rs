//! Project-local proxy ownership and shutdown without PID files.

use super::{parent_path, prepare, serve_with_transport};
use crate::{SailError, SailResult};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions, TryLockError},
    io::{ErrorKind, Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tokio::time::{sleep, timeout, Instant};
use uuid::Uuid;

const READY_LIMIT: Duration = Duration::from_secs(8);
const GRACE: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(50);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct State {
    instance: Uuid,
    listener: SocketAddr,
    https: bool,
}

impl State {
    fn address(&self) -> String {
        format!(
            "{}://localhost:{}",
            if self.https { "https" } else { "http" },
            self.listener.port(),
        )
    }
}

struct Paths {
    config: PathBuf,
    dir: PathBuf,
}

impl Paths {
    fn new(file: &Path, create: bool) -> SailResult<Option<Self>> {
        let directory = parent_path(file).canonicalize()?;
        let name = file
            .file_name()
            .ok_or_else(|| config_error("expected a route configuration file"))?;
        let config = directory.join(name);
        let mut sidecar = OsString::from(".rf-sail-");
        sidecar.push(name);
        let dir = directory.join(sidecar);
        if create {
            let builder = fs::DirBuilder::new();
            #[cfg(unix)]
            let builder = {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = builder;
                builder.mode(0o700);
                builder
            };
            match builder.create(&dir) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        match fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.is_dir() && !metadata.is_symlink() => {
                Ok(Some(Self { config, dir }))
            }
            Ok(_) => Err(config_error("proxy state path must be a real directory")),
            Err(error) if !create && error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn owner(&self) -> SailResult<Option<File>> {
        try_lock(&self.dir.join("owner.lock"))
    }

    async fn operator(&self) -> SailResult<File> {
        let deadline = Instant::now() + READY_LIMIT;
        loop {
            if let Some(lock) = try_lock(&self.dir.join("operator.lock"))? {
                return Ok(lock);
            }
            if Instant::now() >= deadline {
                return Err(config_error("another proxy operation is still running"));
            }
            sleep(POLL).await;
        }
    }

    fn state(&self) -> SailResult<Option<State>> {
        read_small(&self.dir.join("state.json"))?
            .map(|raw| {
                serde_json::from_slice(&raw)
                    .map_err(|_| config_error("malformed proxy state"))
                    .and_then(|state: State| {
                        if !state.listener.ip().is_loopback() || state.listener.port() == 0 {
                            return Err(config_error("invalid local proxy endpoint"));
                        }
                        Ok(state)
                    })
            })
            .transpose()
    }
}

fn config_error(message: &str) -> SailError {
    SailError::ConfigError(message.into())
}

fn verify_file(path: &Path) -> SailResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.is_symlink() => Ok(true),
        Ok(_) => Err(config_error("proxy files must be regular files")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn try_lock(path: &Path) -> SailResult<Option<File>> {
    verify_file(path)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

fn read_small(path: &Path) -> SailResult<Option<Vec<u8>>> {
    if !verify_file(path)? {
        return Ok(None);
    }
    let mut raw = Vec::new();
    File::open(path)?.take(4097).read_to_end(&mut raw)?;
    if raw.len() > 4096 {
        return Err(config_error("proxy state exceeds its permitted size"));
    }
    Ok(Some(raw))
}

fn atomic_write(dir: &Path, name: &str, contents: &[u8]) -> SailResult<()> {
    let path = dir.join(name);
    verify_file(&path)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(contents)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn remove_state(path: &Path) -> SailResult<()> {
    if verify_file(path)? {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub(super) async fn start(file: &Path) -> SailResult<()> {
    let paths = Paths::new(file, true)?.expect("create returns a proxy state directory");
    let _operator = paths.operator().await?;
    if paths.owner()?.is_none() {
        return Err(config_error("proxy is already running or starting"));
    }
    if !verify_file(&paths.config)? {
        return Err(config_error("route configuration file is missing"));
    }
    remove_state(&paths.dir.join("state.json"))?;
    remove_state(&paths.dir.join("stop"))?;
    let log_path = paths.dir.join("proxy.log");
    verify_file(&log_path)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("route")
        .arg("--file")
        .arg(&paths.config)
        .arg("__serve-daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x00000008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let mut child = command.spawn()?;
    let readiness = timeout(READY_LIMIT, async {
        loop {
            if let Some(status) = child.try_wait()? {
                return Err(SailError::CommandError(format!(
                    "proxy exited with {status}; see {}",
                    log_path.display()
                )));
            }
            if let Some(state) = paths.state()? {
                if paths.owner()?.is_none() {
                    return Ok(state);
                }
            }
            sleep(POLL).await;
        }
    })
    .await;
    match readiness {
        Ok(Ok(state)) => {
            println!("Started proxy at {}", state.address());
            Ok(())
        }
        result => {
            // This is the original child handle allocated by this invocation.
            let _ = child.kill();
            let _ = child.wait();
            match result {
                Ok(Err(error)) => Err(error),
                Err(_) => Err(SailError::CommandError(format!(
                    "proxy did not become ready; see {}",
                    log_path.display()
                ))),
                Ok(Ok(_)) => unreachable!(),
            }
        }
    }
}

pub(super) async fn stop(file: &Path) -> SailResult<()> {
    let Some(paths) = Paths::new(file, false)? else {
        println!("Proxy is stopped");
        return Ok(());
    };
    let _operator = paths.operator().await?;
    if paths.owner()?.is_some() {
        println!("Proxy is stopped");
        return Ok(());
    }
    let state = paths
        .state()?
        .ok_or_else(|| config_error("proxy is starting; wait before stopping it"))?;
    atomic_write(&paths.dir, "stop", state.instance.to_string().as_bytes())?;
    timeout(GRACE + Duration::from_secs(3), async {
        while paths.owner()?.is_none() {
            sleep(POLL).await;
        }
        Ok::<_, SailError>(())
    })
    .await
    .map_err(|_| SailError::CommandError("proxy did not stop within the grace period".into()))??;
    println!("Stopped proxy");
    Ok(())
}

pub(super) async fn status(file: &Path) -> SailResult<()> {
    if let Some(paths) = Paths::new(file, false)? {
        let _operator = paths.operator().await?;
        if paths.owner()?.is_none() {
            if let Some(state) = paths.state()? {
                println!("Proxy is running at {}", state.address());
            } else {
                println!("Proxy is starting");
            }
            return Ok(());
        }
    }
    println!("Proxy is stopped");
    Ok(())
}

pub(super) async fn run(file: &Path) -> SailResult<()> {
    let paths = Paths::new(file, true)?.expect("create returns a proxy state directory");
    let _owner = paths
        .owner()?
        .ok_or_else(|| config_error("proxy is already running"))?;
    remove_state(&paths.dir.join("state.json"))?;
    remove_state(&paths.dir.join("stop"))?;
    let (listener, routes, tls) = prepare(&paths.config).await?;
    let state = State {
        instance: Uuid::new_v4(),
        listener: listener.local_addr()?,
        https: tls.is_some(),
    };
    let bytes = serde_json::to_vec(&state).map_err(|_| config_error("invalid proxy endpoint"))?;
    atomic_write(&paths.dir, "state.json", &bytes)?;

    let token = state.instance.to_string();
    let stop_file = paths.dir.join("stop");
    let requested = async {
        loop {
            if read_small(&stop_file)?.as_deref() == Some(token.as_bytes()) {
                return Ok::<_, SailError>(());
            }
            sleep(POLL).await;
        }
    };
    let (signal, shutdown) = tokio::sync::oneshot::channel();
    let server = serve_with_transport(listener, routes, tls, async move {
        let _ = shutdown.await;
    });
    tokio::pin!(server);
    let result = tokio::select! {
        result = &mut server => result,
        request = requested => {
            let _ = signal.send(());
            let stopped = timeout(GRACE, &mut server).await.unwrap_or(Ok(()));
            request.and(stopped)
        }
    };
    let state_result = remove_state(&paths.dir.join("state.json"));
    let stop_result = remove_state(&stop_file);
    result.and(state_result).and(stop_result)
}
