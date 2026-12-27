//! Assertions for native console programs using the bounded process runner.

use rf_core::process::{Process, ProcessError, ProcessOutput};
use std::time::Duration;

pub struct ConsoleResult(ProcessOutput);

impl ConsoleResult {
    /// Run a command in a managed process tree. Its arguments, environment
    /// and captured output are omitted from assertion failures.
    pub async fn run(process: Process, timeout: Duration) -> Result<Self, ProcessError> {
        process
            .managed_tree()
            .timeout(timeout)
            .output_limit(64 * 1024)
            .run()
            .await
            .map(Self)
    }

    pub fn assert_exit(self, code: i32) -> Self {
        assert_eq!(self.0.exit_code(), Some(code), "Unexpected exit code");
        self
    }

    /// Feed a scripted conversation to a native program, then close stdin.
    pub async fn run_with_input(
        process: Process,
        input: impl Into<Vec<u8>>,
        timeout: Duration,
    ) -> Result<Self, ProcessError> {
        Self::run(process.input(input), timeout).await
    }

    pub fn assert_success(self) -> Self {
        self.assert_exit(0)
    }

    pub fn assert_failed(self) -> Self {
        assert!(
            self.0.exit_code().is_some_and(|code| code != 0),
            "Expected a nonzero exit code"
        );
        self
    }

    pub fn assert_stdout_contains(self, bytes: impl AsRef<[u8]>) -> Self {
        let bytes = bytes.as_ref();
        assert!(
            bytes.is_empty()
                || self
                    .0
                    .stdout
                    .bytes
                    .windows(bytes.len())
                    .any(|window| window == bytes),
            "Standard output did not contain expected bytes"
        );
        self
    }

    pub fn assert_stdout(self, bytes: impl AsRef<[u8]>) -> Self {
        assert!(
            !self.0.stdout.truncated && self.0.stdout.bytes == bytes.as_ref(),
            "Standard output did not match"
        );
        self
    }

    pub fn assert_stderr(self, bytes: impl AsRef<[u8]>) -> Self {
        assert!(
            !self.0.stderr.truncated && self.0.stderr.bytes == bytes.as_ref(),
            "Standard error did not match"
        );
        self
    }

    /// Explicitly opt in to inspecting potentially sensitive output.
    pub fn into_output(self) -> ProcessOutput {
        self.0
    }
}
