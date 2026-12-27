use super::{
    CapturedOutput, PipelineError, PipelineOutput, PipelineStageOutput, Process, ProcessError,
    ProcessOutput, ProcessPipeline,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::process::ExitStatus;

tokio::task_local! {
    static ACTIVE_FAKE: RefCell<ActiveFake>;
}

/// Synthetic bytes and exit status returned by a fake process.
#[derive(Default)]
pub struct FakeProcessOutput {
    pub exit_code: u8,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Ordered expectations for a task-local process fake.
#[derive(Default)]
pub struct ProcessFake {
    expectations: VecDeque<Expectation>,
}

/// Verification failure from a process-fake scope. Call indices are zero-based.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProcessFakeError {
    #[error("process request {index} did not match the next expectation")]
    UnexpectedRequest { index: usize },
    #[error("{remaining} process expectations remain, starting at index {first_missing}")]
    UnmetExpectations {
        first_missing: usize,
        remaining: usize,
    },
}

#[derive(Debug, thiserror::Error)]
#[error("the process request did not match the active fake")]
pub(super) struct UnexpectedRequest;

enum Expectation {
    Run(Box<Process>, Result<FakeProcessOutput, ProcessError>),
    Pipe(
        ProcessPipeline,
        Result<Vec<FakeProcessOutput>, PipelineError>,
    ),
}

struct ActiveFake {
    expectations: VecDeque<Expectation>,
    calls: usize,
    first_mismatch: Option<usize>,
}

impl ProcessFake {
    /// Start with no expected invocations.
    pub fn new() -> Self {
        Self::default()
    }

    /// Expect one matching invocation in the order declared.
    pub fn expect(
        mut self,
        process: Process,
        result: Result<FakeProcessOutput, ProcessError>,
    ) -> Self {
        self.expectations
            .push_back(Expectation::Run(Box::new(process), result));
        self
    }

    /// Expect the whole pipeline. Each stage returns an exit status and stderr.
    /// The last stage also provides the pipeline's stdout.
    ///
    /// Panics if a successful response does not provide one entry per stage.
    pub fn expect_pipeline(
        mut self,
        pipeline: ProcessPipeline,
        result: Result<Vec<FakeProcessOutput>, PipelineError>,
    ) -> Self {
        if let Ok(stages) = &result {
            assert!(
                !stages.is_empty(),
                "a successful fake pipeline needs stages"
            );
            assert_eq!(
                stages.len(),
                pipeline.stages().len(),
                "provide one fake result per stage"
            );
        }
        self.expectations
            .push_back(Expectation::Pipe(pipeline, result));
        self
    }
}

impl Process {
    /// Scope ordered process expectations to this future.
    ///
    /// Matching compares native executable paths, ordered arguments, working
    /// directory, explicit environment changes, timeouts and capture limits.
    /// Nothing is launched in this scope. Unexpected calls fail immediately
    /// and also fail scope verification even if the calling code handles the
    /// invocation error. Verification also requires every expectation to run.
    ///
    /// Nested scopes use only their own expectations and restore the enclosing
    /// scope when they return or are cancelled. A separate Tokio task does
    /// not inherit the fake. Give that task an explicit scope if it launches
    /// processes. Synthetic replies resolve immediately and can represent
    /// timeout or I/O errors through the expectation's `Result`.
    pub async fn with_fake<F: Future>(
        fake: ProcessFake,
        future: F,
    ) -> Result<F::Output, ProcessFakeError> {
        ACTIVE_FAKE
            .scope(
                RefCell::new(ActiveFake {
                    expectations: fake.expectations,
                    calls: 0,
                    first_mismatch: None,
                }),
                async {
                    let outcome = future.await;
                    ACTIVE_FAKE.with(|fake| fake.borrow().verify())?;
                    Ok(outcome)
                },
            )
            .await
    }
}

impl ActiveFake {
    fn take(&mut self, matches: impl FnOnce(&Expectation) -> bool) -> Option<Expectation> {
        let index = self.calls;
        self.calls += 1;
        if self.expectations.front().is_some_and(matches) {
            self.expectations.pop_front()
        } else {
            self.first_mismatch.get_or_insert(index);
            None
        }
    }

    fn verify(&self) -> Result<(), ProcessFakeError> {
        if let Some(index) = self.first_mismatch {
            return Err(ProcessFakeError::UnexpectedRequest { index });
        }
        if !self.expectations.is_empty() {
            return Err(ProcessFakeError::UnmetExpectations {
                first_missing: self.calls,
                remaining: self.expectations.len(),
            });
        }
        Ok(())
    }
}

pub(super) fn is_active() -> bool {
    ACTIVE_FAKE.try_with(|_| ()).is_ok()
}

pub(super) fn run(process: &Process) -> Option<Result<ProcessOutput, ProcessError>> {
    ACTIVE_FAKE
        .try_with(|fake| {
            let expectation = fake.borrow_mut().take(|expected| match expected {
                Expectation::Run(expected, _) => same_process(expected, process),
                Expectation::Pipe(..) => false,
            });
            match expectation {
                Some(Expectation::Run(_, result)) => {
                    result.map(|value| value.into_output(process.output_limit))
                }
                _ => Err(ProcessError::Spawn(std::io::Error::other(
                    UnexpectedRequest,
                ))),
            }
        })
        .ok()
}

pub(super) fn run_pipeline(pipeline: &ProcessPipeline) -> Result<PipelineOutput, PipelineError> {
    ACTIVE_FAKE.with(|fake| {
        let expectation = fake.borrow_mut().take(|expected| match expected {
            Expectation::Pipe(expected, _) => {
                expected.pipeline_timeout() == pipeline.pipeline_timeout()
                    && expected.stages().len() == pipeline.stages().len()
                    && expected
                        .stages()
                        .iter()
                        .zip(pipeline.stages())
                        .all(|(left, right)| same_process(left, right))
            }
            Expectation::Run(..) => false,
        });
        match expectation {
            Some(Expectation::Pipe(_, result)) => result.map(|outputs| {
                let mut stdout = CapturedOutput::default();
                let last = outputs.len() - 1;
                let stages = outputs
                    .into_iter()
                    .zip(pipeline.stages())
                    .enumerate()
                    .map(|(index, (value, process))| {
                        if index == last {
                            stdout = bounded(value.stdout, process.output_limit);
                        }
                        PipelineStageOutput {
                            status: status_from_code(value.exit_code),
                            stderr: bounded(value.stderr, process.output_limit),
                        }
                    })
                    .collect();
                PipelineOutput { stages, stdout }
            }),
            _ => Err(PipelineError::UnexpectedFakeRequest),
        }
    })
}

fn same_process(left: &Process, right: &Process) -> bool {
    left.command.get_program() == right.command.get_program()
        && left.command.get_args().eq(right.command.get_args())
        && left.command.get_current_dir() == right.command.get_current_dir()
        && left.clear_environment == right.clear_environment
        && left.tree == right.tree
        && left.input == right.input
        && left.command.get_envs().eq(right.command.get_envs())
        && left.timeout == right.timeout
        && left.output_limit == right.output_limit
}

impl FakeProcessOutput {
    fn into_output(self, limit: usize) -> ProcessOutput {
        ProcessOutput {
            status: status_from_code(self.exit_code),
            stdout: bounded(self.stdout, limit),
            stderr: bounded(self.stderr, limit),
        }
    }
}

fn bounded(bytes: Vec<u8>, limit: usize) -> CapturedOutput {
    let truncated = bytes.len() > limit;
    let bytes = if truncated {
        bytes[..limit].to_vec()
    } else {
        bytes
    };
    CapturedOutput { bytes, truncated }
}

#[cfg(unix)]
fn status_from_code(code: u8) -> ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    ExitStatus::from_raw(i32::from(code) << 8)
}

#[cfg(windows)]
fn status_from_code(code: u8) -> ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    ExitStatus::from_raw(u32::from(code))
}
