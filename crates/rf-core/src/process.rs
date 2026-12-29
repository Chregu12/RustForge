//! Native child processes with separate arguments and bounded capture.
//!
//! Supply a trusted local executable path and argument values. Relative paths
//! resolve from the configured working directory or from the parent's working
//! directory. On Unix the launcher checks for native ELF or Mach-O magic bytes.
//! On Windows it accepts files ending in `.exe`. The application is responsible
//! for the executable's integrity and permissions. Some Unix loaders can
//! invoke a shell for an executable that the kernel cannot load.
//!
//! ```no_run
//! use rf_core::process::Process;
//! use std::time::Duration;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let report = Process::new("/opt/application/report-worker")
//!     .args(["--period", "monthly"])
//!     .current_dir("/opt/application")
//!     .timeout(Duration::from_secs(15))
//!     .run()
//!     .await?;
//! assert_eq!(report.exit_code(), Some(0));
//! # Ok(())
//! # }
//! ```

use std::ffi::OsStr;
use std::future::{pending, Future};

mod fake;
pub use fake::{FakeProcessOutput, ProcessFake, ProcessFakeError};
mod managed;
mod pipeline;
use managed::Child;
mod worker;
pub use pipeline::{PipelineError, PipelineOutput, PipelineStageOutput, ProcessPipeline};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;
pub use worker::{JsonWorker, WorkerError};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command as TokioCommand;
use tokio::time::Instant;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_OUTPUT_LIMIT: usize = 64 * 1024;
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Output retained from one pipe. Extra bytes are discarded while draining the pipe.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CapturedOutput {
    /// The retained prefix, including any non-UTF-8 bytes.
    pub bytes: Vec<u8>,
    /// Whether the pipe produced additional bytes beyond the configured limit.
    pub truncated: bool,
}

/// The exit status and bounded output from a completed child process.
#[derive(Debug)]
pub struct ProcessOutput {
    pub status: ExitStatus,
    pub stdout: CapturedOutput,
    pub stderr: CapturedOutput,
}

impl ProcessOutput {
    /// Exit code, when the operating system provides one.
    pub fn exit_code(&self) -> Option<i32> {
        self.status.code()
    }
}

/// Why a local child process could not return a completed result.
#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error("invalid executable path or format: {0}")]
    Executable(#[source] io::Error),
    #[error("could not start child process: {0}")]
    Spawn(#[source] io::Error),
    #[error("could not wait for the child or read its output")]
    Io(#[source] io::Error),
    #[error("the process exceeded its time limit of {0:?}")]
    TimedOut(Duration),
    #[error("the process was cancelled")]
    Cancelled,
    #[error("the process timeout must be positive and fit on the monotonic clock")]
    InvalidTimeout,
    #[error("could not terminate and reap the child process")]
    Cleanup(#[source] io::Error),
    #[error("the operating system did not reap the child within the cleanup window")]
    CleanupTimedOut,
}

impl ProcessError {
    /// Whether an active fake rejected an unmatched invocation.
    pub fn is_unexpected_fake_request(&self) -> bool {
        matches!(self, Self::Spawn(error) if error.get_ref().is_some_and(|source| {
            source.is::<fake::UnexpectedRequest>()
        }))
    }
}

/// A local executable and its explicit arguments. Standard input is closed by default.
///
/// The process has a 60-second deadline and retains a prefix of up to 64 KiB
/// from each output stream by default. The child inherits the parent
/// environment unless [`Self::env_clear`] is used.
pub struct Process {
    command: Command,
    clear_environment: bool,
    tree: bool,
    input: Option<Vec<u8>>,
    timeout: Option<Duration>,
    output_limit: usize,
}

impl Process {
    /// Select the executable file by absolute or relative path.
    pub fn new(executable: impl AsRef<OsStr>) -> Self {
        Self {
            command: Command::new(executable),
            clear_environment: false,
            tree: false,
            input: None,
            timeout: None,
            output_limit: DEFAULT_OUTPUT_LIMIT,
        }
    }

    /// Append one native argument.
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.command.arg(arg);
        self
    }

    /// Append arguments, each passed separately to the executable.
    pub fn args<I, A>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = A>,
        A: AsRef<OsStr>,
    {
        self.command.args(args);
        self
    }

    /// Set the child's working directory.
    pub fn current_dir(mut self, directory: impl AsRef<Path>) -> Self {
        self.command.current_dir(directory);
        self
    }

    /// Add or override an environment variable.
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.command.env(key, value);
        self
    }

    /// Remove an inherited or explicitly set environment variable.
    pub fn env_remove(mut self, key: impl AsRef<OsStr>) -> Self {
        self.command.env_remove(key);
        self
    }

    /// Clear the child environment. Further calls to [`Self::env`] still apply.
    pub fn env_clear(mut self) -> Self {
        self.command.env_clear();
        self.clear_environment = true;
        self
    }

    /// Provide bytes to standard input and close it after the write. The child
    /// can produce output concurrently, even when both streams exceed pipe capacity.
    pub fn input(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.input = Some(bytes.into());
        self
    }

    /// Forward a typed payload to a trusted JSON worker without putting it in argv.
    pub fn json_input<T: serde::Serialize + ?Sized>(self, value: &T) -> serde_json::Result<Self> {
        Ok(self.input(serde_json::to_vec(value)?))
    }

    /// Create a separate Unix process group or Windows Job Object. Timeout,
    /// cancellation or an abandoned future also terminates processes still in
    /// that group. Programs that detach themselves need their own supervision.
    pub const fn managed_tree(mut self) -> Self {
        self.tree = true;
        self
    }

    /// Set the positive deadline for the child and its output capture.
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Set the retained byte limit per stream. Zero drains output without retaining bytes.
    pub const fn output_limit(mut self, bytes_per_stream: usize) -> Self {
        self.output_limit = bytes_per_stream;
        self
    }

    /// Run the child and wait for its status and bounded output.
    /// Timeouts and cancellation return errors without partial output.
    pub async fn run(self) -> Result<ProcessOutput, ProcessError> {
        self.run_until(pending()).await
    }

    /// Run until completion or until the cancellation future returns.
    ///
    /// Timeout and explicit cancellation kill the direct child and wait up to
    /// five seconds for the operating system to reap it. Dropping this future
    /// asks Tokio to kill the direct child and reap it in the background.
    /// Use [`Self::managed_tree`] for commands which spawn descendants.
    pub async fn run_until(
        self,
        cancellation: impl Future<Output = ()>,
    ) -> Result<ProcessOutput, ProcessError> {
        let timeout = self.timeout.unwrap_or(DEFAULT_TIMEOUT);
        let deadline = deadline_from(Instant::now(), timeout)?;
        tokio::pin!(cancellation);
        let fake = tokio::select! {
            biased;
            () = &mut cancellation => return Err(ProcessError::Cancelled),
            fake = async { fake::run(&self) } => fake,
        };
        if let Some(result) = fake {
            return result;
        }
        let mut child = self.spawn(self.stdin(), Stdio::piped())?;

        let result = tokio::select! {
            biased;
            () = &mut cancellation => Err(ProcessError::Cancelled),
            outcome = tokio::time::timeout_at(deadline, capture_child(&mut child, self.output_limit, self.input.as_deref())) => {
                match outcome {
                    Ok(result) => result.map_err(ProcessError::Io),
                    Err(_) => Err(ProcessError::TimedOut(timeout)),
                }
            }
        };
        if result.is_err() {
            child.start_kill().map_err(ProcessError::Cleanup)?;
            tokio::time::timeout(CLEANUP_TIMEOUT, child.wait())
                .await
                .map_err(|_| ProcessError::CleanupTimedOut)?
                .map_err(ProcessError::Cleanup)?;
        }
        result
    }

    /// Connect these processes in order, from each stdout to the next stdin.
    pub fn pipe(stages: impl IntoIterator<Item = Self>) -> ProcessPipeline {
        ProcessPipeline::new(stages)
    }

    fn stdin(&self) -> Stdio {
        if self.input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        }
    }

    fn spawn(&self, stdin: Stdio, stdout: Stdio) -> Result<Child, ProcessError> {
        let program = resolve_executable(
            Path::new(self.command.get_program()),
            self.command.get_current_dir(),
        )
        .map_err(ProcessError::Executable)?;
        let mut command = TokioCommand::new(program);
        command.args(self.command.get_args());
        if let Some(directory) = self.command.get_current_dir() {
            command.current_dir(directory);
        }
        // Apply the same environment policy on each supported platform.
        if self.clear_environment {
            command.env_clear();
        }
        for (key, value) in self.command.get_envs() {
            match value {
                Some(value) => {
                    command.env(key, value);
                }
                None => {
                    command.env_remove(key);
                }
            }
        }
        command.stdin(stdin).stdout(stdout).stderr(Stdio::piped());
        Child::spawn(command, self.tree).map_err(ProcessError::Spawn)
    }
}

fn deadline_from(start: Instant, timeout: Duration) -> Result<Instant, ProcessError> {
    start
        .checked_add(timeout)
        .filter(|_| !timeout.is_zero())
        .ok_or(ProcessError::InvalidTimeout)
}

fn resolve_executable(program: &Path, working_directory: Option<&Path>) -> io::Result<PathBuf> {
    let resolved = match working_directory {
        Some(directory) if program.is_relative() => directory.join(program),
        _ => program.to_owned(),
    };
    let absolute = resolved.canonicalize()?;
    if !absolute.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular executable file",
        ));
    }
    check_executable_format(&absolute)?;
    Ok(absolute)
}

#[cfg(unix)]
fn check_executable_format(program: &Path) -> io::Result<()> {
    use std::io::Read;

    let mut magic = [0; 4];
    std::fs::File::open(program)?.read_exact(&mut magic)?;
    let native = if cfg!(target_vendor = "apple") {
        matches!(
            u32::from_be_bytes(magic),
            0xfeedface
                | 0xcefaedfe
                | 0xfeedfacf
                | 0xcffaedfe
                | 0xcafebabe
                | 0xbebafeca
                | 0xcafebabf
                | 0xbfbafeca
        )
    } else {
        magic == *b"\x7fELF"
    };
    if native {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a native executable binary",
        ))
    }
}

#[cfg(windows)]
fn check_executable_format(program: &Path) -> io::Result<()> {
    if program
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case(OsStr::new("exe")))
    {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an .exe executable",
        ))
    }
}

async fn feed(input: Option<tokio::process::ChildStdin>, data: Option<&[u8]>) -> io::Result<()> {
    if let (Some(mut pipe), Some(bytes)) = (input, data) {
        pipe.write_all(bytes).await?;
        pipe.shutdown().await?;
    }
    Ok(())
}

async fn capture_child(
    child: &mut Child,
    limit: usize,
    data: Option<&[u8]>,
) -> io::Result<ProcessOutput> {
    let input = child.handle.stdin().take();
    let stdout = child
        .handle
        .stdout()
        .take()
        .expect("configured to capture stdout");
    let stderr = child
        .handle
        .stderr()
        .take()
        .expect("configured to capture stderr");
    let (status, stdout, stderr, ()) = tokio::try_join!(
        child.wait(),
        capture(stdout, limit),
        capture(stderr, limit),
        feed(input, data)
    )?;
    child.completed();
    Ok(ProcessOutput {
        status,
        stdout,
        stderr,
    })
}

async fn capture(mut pipe: impl AsyncRead + Unpin, limit: usize) -> io::Result<CapturedOutput> {
    let mut output = CapturedOutput::default();
    let mut buffer = [0; 8192];
    loop {
        let count = pipe.read(&mut buffer).await?;
        if count == 0 {
            return Ok(output);
        }
        let retained = count.min(limit - output.bytes.len());
        output.bytes.extend_from_slice(&buffer[..retained]);
        output.truncated |= retained < count;
    }
}
