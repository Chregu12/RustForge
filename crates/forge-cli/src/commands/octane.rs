//! Project-local control for the generated application's HTTP worker pool.
use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Subcommand};
use rf_octane::{Action, Control, Options};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime},
};
use tokio::process::{Child, Command};

const CONFIG: &str = "config/octane.json";
#[derive(Subcommand)]
pub enum OctaneCommands {
    /// Write a new configuration without replacing an existing file
    Install,
    /// Compile the project and start the server in the foreground
    Start(Start),
    /// Query the process holding this project's server lock
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Rebuild application instances and switch all workers together
    Reload(Wait),
    /// Stop accepting connections and wait for graceful shutdown
    Stop(Wait),
}
#[derive(Args)]
pub struct Wait {
    /// Seconds to wait for the server's acknowledgement
    #[arg(long,default_value_t=60,value_parser=clap::value_parser!(u64).range(1..=86400))]
    timeout: u64,
}
#[derive(Args)]
pub struct Start {
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 8000)]
    port: u16,
    #[arg(long)]
    workers: Option<usize>,
    #[arg(long)]
    task_workers: Option<usize>,
    #[arg(long)]
    max_requests: Option<u64>,
    /// Seconds to process a request, including the response body. Zero disables the deadline.
    #[arg(long)]
    max_execution_time: Option<u64>,
    #[arg(long)]
    max_in_flight: Option<usize>,
    #[arg(long)]
    release: bool,
    /// Development only. Rebuild when source, configuration or asset files change.
    #[arg(long)]
    watch: bool,
}
fn config_directory() -> Result<()> {
    match fs::create_dir("config") {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    ensure!(
        fs::symlink_metadata("config")?.file_type().is_dir(),
        "config must be a project directory"
    );
    Ok(())
}
fn install() -> Result<()> {
    config_directory()?;
    let mut file = tempfile::NamedTempFile::new_in("config")?;
    serde_json::to_writer_pretty(&mut file, &Options::default())?;
    writeln!(file)?;
    file.persist_noclobber(CONFIG)
        .map_err(|e| e.error)
        .context("could not create config/octane.json")?;
    println!("Wrote {CONFIG}");
    Ok(())
}
impl Start {
    fn options(&self) -> Result<Options> {
        ensure!(
            !self.host.trim().is_empty() && !self.host.contains(char::is_whitespace),
            "invalid host"
        );
        config_directory()?;
        let mut settings = match fs::symlink_metadata(CONFIG) {
            Ok(meta) => {
                ensure!(meta.is_file() && meta.len() <= 65536, "invalid {CONFIG}");
                serde_json::from_slice::<Options>(&fs::read(CONFIG)?).map_err(|e| {
                    anyhow::anyhow!(
                        "invalid {CONFIG} at line {}, column {}",
                        e.line(),
                        e.column()
                    )
                })?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Options::default(),
            Err(e) => return Err(e.into()),
        };
        if let Some(value) = self.workers {
            settings.workers = value;
        }
        if let Some(value) = self.task_workers {
            settings.task_workers = value;
        }
        if let Some(value) = self.max_in_flight {
            settings.max_in_flight = value;
        }
        if let Some(value) = self.max_requests {
            settings.max_requests = value;
        }
        if let Some(value) = self.max_execution_time {
            settings.max_execution_ms = value
                .checked_mul(1000)
                .context("execution deadline too large")?;
        }
        settings.validate()?;
        Ok(settings)
    }

    async fn build(&self) -> Result<Application> {
        let options = self.options()?;
        let manifest = fs::read_to_string("Cargo.toml")?.parse::<toml::Value>()?;
        let pkg = manifest
            .get("package")
            .context("expected an application manifest")?;
        let bin = pkg
            .get("default-run")
            .or_else(|| pkg.get("name"))
            .and_then(toml::Value::as_str)
            .context("missing package name")?;
        let mut command = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        command
            .args([
                "build",
                "--bin",
                bin,
                "--message-format=json-render-diagnostics",
            ])
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if self.release {
            command.arg("--release");
        }
        let output = command.output().await.context("building the application")?;
        ensure!(output.status.success(), "application build failed");
        let executable = output
            .stdout
            .split(|b| *b == b'\n')
            .filter_map(|line| {
                let obj = serde_json::from_slice::<serde_json::Value>(line).ok()?;
                if obj["reason"] != "compiler-artifact" || obj["target"]["name"] != bin {
                    return None;
                }
                obj["executable"].as_str().map(PathBuf::from)
            })
            .next()
            .context("Cargo did not report a binary")?;
        let mut app = Application {
            executable,
            _directory: None,
            options,
        };
        if self.watch {
            // Keep the Cargo output replaceable on Windows while the old server
            // continues accepting requests during compilation.
            let path = &app.executable;
            let dir = tempfile::Builder::new()
                .prefix(".octane-")
                .tempdir_in(path.parent().context("missing binary directory")?)?;
            let copy = dir
                .path()
                .join(path.file_name().context("missing binary name")?);
            fs::copy(path, &copy)?;
            app.executable = copy;
            app._directory = Some(dir);
        }
        Ok(app)
    }
}
struct Application {
    executable: PathBuf,
    _directory: Option<tempfile::TempDir>,
    options: Options,
}
impl Application {
    fn command(&self, start: &Start) -> Result<Command> {
        let mut cmd = Command::new(&self.executable);
        cmd.arg("--forge-octane")
            .arg(serde_json::to_string(&self.options)?)
            .arg(&start.host)
            .arg(start.port.to_string())
            .kill_on_drop(true);
        Ok(cmd)
    }
}
type WatchFiles = BTreeMap<PathBuf, (SystemTime, u64)>;
fn inputs() -> Result<WatchFiles> {
    fn scan(known: &mut WatchFiles, path: &Path) -> Result<()> {
        let meta = match fs::symlink_metadata(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            value => value?,
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                return Ok(());
            }
        }
        if meta.is_dir() {
            for child in fs::read_dir(path)? {
                scan(known, &child?.path())?;
            }
        } else if meta.is_file() {
            known.insert(path.to_owned(), (meta.modified()?, meta.len()));
        }
        Ok(())
    }
    let mut known = BTreeMap::new();
    for entry in [
        "Cargo.toml",
        "Cargo.lock",
        "build.rs",
        "src",
        "resources",
        "config",
        "database/seeders",
    ] {
        scan(&mut known, Path::new(entry))?;
    }
    Ok(known)
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            result=tokio::signal::ctrl_c()=>result?,
            _=term.recv()=>{},
        }
    }
    #[cfg(windows)]
    {
        let mut trigger = tokio::signal::windows::ctrl_break()?;
        tokio::select! {
            result=tokio::signal::ctrl_c()=>result?,
            _=trigger.recv()=>{},
        }
    }
    #[cfg(not(any(unix, windows)))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

async fn stop_child(child: &mut Child, control: &Control, options: &Options) -> Result<()> {
    let timeout = Duration::from_millis(options.drain_ms) + Duration::from_secs(5);
    if let Some(status) = control.status()? {
        if Some(status.pid) == child.id() && !status.stopping {
            let ctl = control.clone();
            let result =
                tokio::task::spawn_blocking(move || ctl.submit(Action::Stop, timeout)).await?;
            if child.try_wait()?.is_none() {
                result?;
            }
        }
    }
    let exit = tokio::time::timeout(timeout, child.wait())
        .await
        .context("application did not stop")??;
    ensure!(exit.success(), "application exited with {exit}");
    Ok(())
}

async fn start(args: Start) -> Result<()> {
    ensure!(super::project::has_runner("octane-runner")?,"this project needs an octane-runner = 1 entry point. Use forge new --framework-path with a current checkout.");
    let control = Control::project(".")?;
    ensure!(
        control.status()?.is_none(),
        "an HTTP worker server is already running for this project"
    );
    if args.watch {
        ensure!(
            env::var("APP_ENV").map_or_else(
                |err| err == env::VarError::NotPresent,
                |mode| !mode.trim().eq_ignore_ascii_case("production")
            ),
            "--watch is for development"
        );
    }
    let mut app = args.build().await?;
    #[cfg(unix)]
    if !args.watch {
        use std::os::unix::process::CommandExt;
        return Err(app.command(&args)?.as_std_mut().exec().into());
    }
    let mut known = if args.watch {
        inputs()?
    } else {
        BTreeMap::new()
    };
    let mut child = app.command(&args)?.spawn()?;
    let signal = shutdown_signal();
    tokio::pin!(signal);
    loop {
        tokio::select! {
            result=child.wait()=>{
                let status=result?;
                ensure!(status.success(),"application exited with {status}");
                return Ok(());
            }
            signal=&mut signal=>{
                signal?;
                return stop_child(&mut child,&control,&app.options).await;
            }
            _=tokio::time::sleep(Duration::from_millis(350)), if args.watch=>{
                let current=inputs()?;
                if current==known{continue;}
                known=current;
                let build=tokio::select!{
                    signal=&mut signal=>{
                        signal?;
                        return stop_child(&mut child,&control,&app.options).await;
                    },
                    result=child.wait()=>{
                        let status=result?;
                        ensure!(status.success(),"application exited with {status}");
                        return Ok(());
                    }
                    result=args.build()=>result,
                };
                let next=match build{
                    Ok(next)=>next,
                    Err(error)=>{eprintln!("Keeping the previous application running. {error:#}"); continue;}
                };
                let Some(state)=control.status()? else{
                    bail!("application stopped during rebuild");
                };
                ensure!(Some(state.pid)==child.id()&&!state.stopping,"server instance changed during rebuild");
                stop_child(&mut child,&control,&app.options).await?;
                app=next;
                child=app.command(&args)?.spawn()?;
            }
        }
    }
}
pub async fn run(command: OctaneCommands) -> Result<()> {
    super::ensure_forge_project()?;
    match command {
        OctaneCommands::Install => install(),
        OctaneCommands::Start(args) => start(args).await,
        OctaneCommands::Status { json } => {
            let state = Control::project(".")?.status()?;
            if json {
                println!("{}", serde_json::to_string(&state)?);
            } else if let Some(s) = state {
                println!(
                    "{} at {}://{} (PID {}, generation {}, {} workers, {} requests)",
                    if s.stopping { "Stopping" } else { "Running" },
                    if s.https { "https" } else { "http" },
                    s.listen,
                    s.pid,
                    s.generation,
                    s.workers.len(),
                    s.requests
                );
            } else {
                println!("Stopped");
            }
            Ok(())
        }
        OctaneCommands::Reload(wait) => {
            Control::project(".")?.submit(Action::Reload, Duration::from_secs(wait.timeout))
        }
        OctaneCommands::Stop(wait) => {
            Control::project(".")?.submit(Action::Stop, Duration::from_secs(wait.timeout))
        }
    }
}
