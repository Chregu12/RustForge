use super::{
    capture, deadline_from, fake, feed, CapturedOutput, Child, Process, ProcessError,
    CLEANUP_TIMEOUT, DEFAULT_TIMEOUT,
};
use std::future::{pending, poll_fn, Future};
use std::io::{self, pipe};
use std::process::{ExitStatus, Stdio};
use std::task::Poll;
use std::time::Duration;
use tokio::time::{sleep_until, timeout_at, Instant};

/// The status and captured standard error for one pipeline stage.
#[derive(Debug)]
pub struct PipelineStageOutput {
    pub status: ExitStatus,
    pub stderr: CapturedOutput,
}

impl PipelineStageOutput {
    /// Exit code, when the operating system provides one.
    pub fn exit_code(&self) -> Option<i32> {
        self.status.code()
    }
}

/// Results in pipeline order and captured standard output of the final stage.
#[derive(Debug)]
pub struct PipelineOutput {
    pub stages: Vec<PipelineStageOutput>,
    pub stdout: CapturedOutput,
}

impl PipelineOutput {
    /// Every stage exited successfully.
    pub fn success(&self) -> bool {
        !self.stages.is_empty() && self.stages.iter().all(|stage| stage.status.success())
    }

    /// Exit code of the final stage, when the operating system provides one.
    pub fn exit_code(&self) -> Option<i32> {
        self.stages.last()?.exit_code()
    }
}

/// Why the pipeline could not return a completed result.
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    #[error("a process pipeline requires at least one stage")]
    Empty,
    #[error("pipeline input is only supported on the first stage, found it on stage {index}")]
    ConflictingInput { index: usize },
    #[error("the pipeline was cancelled")]
    Cancelled,
    #[error("the pipeline request did not match the active fake")]
    UnexpectedFakeRequest,
    #[error("the pipeline timeout must be positive and fit on the monotonic clock")]
    InvalidTimeout,
    #[error("the pipeline exceeded its time limit of {0:?}")]
    TimedOut(Duration),
    #[error("could not create the pipe after stage {index}")]
    Pipe {
        index: usize,
        #[source]
        source: io::Error,
    },
    #[error("pipeline stage {index}: {source}")]
    Stage {
        index: usize,
        #[source]
        source: ProcessError,
    },
    #[error("{cause}; cleanup of pipeline stage {index} failed: {source}")]
    Cleanup {
        index: usize,
        cause: Box<PipelineError>,
        #[source]
        source: ProcessError,
    },
}

/// An ordered sequence of native child processes connected by OS pipes.
///
/// The first stdin is closed. Every stage's stderr and the final stage's
/// stdout are captured with that stage's limit. Intermediate stdout flows
/// directly to the next stage, with backpressure from the OS pipe.
pub struct ProcessPipeline {
    stages: Vec<Process>,
    timeout: Duration,
}

impl ProcessPipeline {
    /// Build a pipeline without launching any children.
    pub fn new(stages: impl IntoIterator<Item = Process>) -> Self {
        Self {
            stages: stages.into_iter().collect(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Append a stage.
    pub fn then(mut self, stage: Process) -> Self {
        self.stages.push(stage);
        self
    }

    /// Set the deadline for the whole pipeline, including startup and capture.
    ///
    /// This defaults to 60 seconds. Each explicitly configured
    /// [`Process::timeout`] can impose a shorter limit for its stage,
    /// measured from the start of the pipeline.
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub(super) fn stages(&self) -> &[Process] {
        &self.stages
    }

    pub(super) fn pipeline_timeout(&self) -> Duration {
        self.timeout
    }

    /// Start all stages and return their statuses, including nonzero exits.
    pub async fn run(self) -> Result<PipelineOutput, PipelineError> {
        self.run_until(pending()).await
    }

    /// Cancel when the supplied future resolves.
    ///
    /// On cancellation, timeout or startup/I/O failure, the pipeline signals
    /// all started children and waits up to five seconds to reap them.
    /// Each stage may opt into [`Process::managed_tree`] to include descendants.
    pub async fn run_until(
        self,
        cancellation: impl Future<Output = ()>,
    ) -> Result<PipelineOutput, PipelineError> {
        if self.stages.is_empty() {
            return Err(PipelineError::Empty);
        }
        if let Some((index, _)) = self
            .stages
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, stage)| stage.input.is_some())
        {
            return Err(PipelineError::ConflictingInput { index });
        }
        let start = Instant::now();
        let deadline =
            deadline_from(start, self.timeout).map_err(|_| PipelineError::InvalidTimeout)?;
        let stage_deadlines = self
            .stages
            .iter()
            .enumerate()
            .map(|(index, stage)| {
                stage
                    .timeout
                    .map(|timeout| {
                        deadline_from(start, timeout)
                            .map(|deadline| (deadline, timeout))
                            .map_err(|source| PipelineError::Stage { index, source })
                    })
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;

        tokio::pin!(cancellation);
        if fake::is_active() {
            return tokio::select! {
                biased;
                () = &mut cancellation => Err(PipelineError::Cancelled),
                result = async { fake::run_pipeline(&self) } => result,
            };
        }
        let mut children = Vec::with_capacity(self.stages.len());
        let outcome = match self
            .spawn(&mut children, cancellation.as_mut(), deadline)
            .await
        {
            Err(error) => Err(error),
            Ok(()) => tokio::select! {
                biased;
                () = &mut cancellation => Err(PipelineError::Cancelled),
                () = sleep_until(deadline) => Err(PipelineError::TimedOut(self.timeout)),
                result = capture_stages(&mut children, &self.stages, stage_deadlines) => result,
            },
        };
        if let Err(cause) = outcome {
            return match cleanup(&mut children).await {
                Ok(()) => Err(cause),
                Err((index, source)) => Err(PipelineError::Cleanup {
                    index,
                    cause: Box::new(cause),
                    source,
                }),
            };
        }
        outcome
    }

    async fn spawn(
        &self,
        children: &mut Vec<Child>,
        mut cancellation: impl Future<Output = ()> + Unpin,
        deadline: Instant,
    ) -> Result<(), PipelineError> {
        let mut input = self.stages[0].stdin();
        for (index, stage) in self.stages.iter().enumerate() {
            let (next, output) = if index + 1 == self.stages.len() {
                (Stdio::null(), Stdio::piped())
            } else {
                let (reader, writer) =
                    pipe().map_err(|source| PipelineError::Pipe { index, source })?;
                (reader.into(), writer.into())
            };
            let child = tokio::select! {
                biased;
                () = &mut cancellation => return Err(PipelineError::Cancelled),
                () = sleep_until(deadline) => return Err(PipelineError::TimedOut(self.timeout)),
                child = async { stage.spawn(input, output) } => {
                    child.map_err(|source| PipelineError::Stage { index, source })?
                }
            };
            children.push(child);
            input = next;
        }
        Ok(())
    }
}

async fn capture_stages(
    children: &mut [Child],
    stages: &[Process],
    deadlines: Vec<Option<(Instant, Duration)>>,
) -> Result<PipelineOutput, PipelineError> {
    let mut pending = children
        .iter_mut()
        .zip(stages)
        .zip(deadlines)
        .enumerate()
        .map(|(index, ((child, stage), deadline))| {
            Some(Box::pin(async move {
                let capture = capture_stage(child, stage.output_limit, stage.input.as_deref());
                match deadline {
                    Some((deadline, duration)) => timeout_at(deadline, capture)
                        .await
                        .unwrap_or(Err(ProcessError::TimedOut(duration))),
                    None => capture.await,
                }
                .map_err(|source| PipelineError::Stage { index, source })
            }))
        })
        .collect::<Vec<_>>();
    let mut results: Vec<_> = (0..stages.len()).map(|_| None).collect();

    // Poll every child's wait and output together, retaining ownership of
    // the child handles so the caller can reap all of them on failure.
    poll_fn(|cx| {
        let mut waiting = false;
        for (future, result) in pending.iter_mut().zip(&mut results) {
            let Some(capture) = future else { continue };
            match capture.as_mut().poll(cx) {
                Poll::Pending => waiting = true,
                Poll::Ready(outcome) => {
                    *result = Some(outcome?);
                    *future = None;
                }
            }
        }
        if waiting {
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    })
    .await?;

    let mut stdout = CapturedOutput::default();
    let stages = results
        .into_iter()
        .map(|result| {
            let (stage, output) = result.expect("all stages completed");
            if let Some(output) = output {
                stdout = output;
            }
            stage
        })
        .collect();
    Ok(PipelineOutput { stages, stdout })
}

async fn capture_stage(
    child: &mut Child,
    limit: usize,
    input: Option<&[u8]>,
) -> Result<(PipelineStageOutput, Option<CapturedOutput>), ProcessError> {
    let stdin = child.handle.stdin().take();
    let stderr = child
        .handle
        .stderr()
        .take()
        .expect("configured to capture stderr");
    let stdout = child.handle.stdout().take();
    let output = async {
        match stdout {
            Some(stdout) => capture(stdout, limit).await.map(Some),
            None => Ok(None),
        }
    };
    let (status, stderr, stdout, ()) = tokio::try_join!(
        child.wait(),
        capture(stderr, limit),
        output,
        feed(stdin, input)
    )
    .map_err(ProcessError::Io)?;
    child.completed();
    Ok((PipelineStageOutput { status, stderr }, stdout))
}

async fn cleanup(children: &mut [Child]) -> Result<(), (usize, ProcessError)> {
    let kill_errors: Vec<_> = children
        .iter_mut()
        .map(|child| child.start_kill().err())
        .collect();
    let mut failure = None;
    let deadline = Instant::now() + CLEANUP_TIMEOUT;
    for (index, (child, kill_error)) in children.iter_mut().zip(kill_errors).enumerate() {
        let error = match timeout_at(deadline, child.wait()).await {
            Ok(Ok(_)) => continue,
            Ok(Err(error)) => ProcessError::Cleanup(error),
            Err(_) => kill_error.map_or(ProcessError::CleanupTimedOut, ProcessError::Cleanup),
        };
        failure.get_or_insert((index, error));
    }
    failure.map_or(Ok(()), Err)
}
