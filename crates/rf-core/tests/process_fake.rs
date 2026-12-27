#![cfg(feature = "process")]

use rf_core::process::{PipelineError, ProcessError};
use rf_core::{FakeProcessOutput, Process, ProcessFake, ProcessFakeError};
use std::future::{pending, poll_fn, Future};
use std::task::Poll;
use std::time::Duration;

fn command() -> Process {
    Process::new("fake worker")
        .args(["--mode", "two words"])
        .current_dir("configured directory")
        .env_clear()
        .env("FLAG", "private synthetic value")
        .env_remove("REMOVE")
        .timeout(Duration::from_secs(3))
        .output_limit(4)
}

fn result_with_code(exit_code: u8) -> FakeProcessOutput {
    FakeProcessOutput {
        exit_code,
        stdout: vec![0xfe; 8],
        stderr: vec![0x80; 9],
    }
}

#[tokio::test]
async fn strict_expectation_matches_native_arguments_and_configuration() {
    let fake = ProcessFake::new().expect(command(), Ok(result_with_code(22)));
    let output = Process::with_fake(fake, command().run())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.exit_code(), Some(22));
    assert_eq!(output.stdout.bytes, vec![0xfe; 4]);
    assert_eq!(output.stderr.bytes, vec![0x80; 4]);
    assert!(output.stdout.truncated && output.stderr.truncated);
    assert!(matches!(
        command().run().await,
        Err(ProcessError::Executable(_))
    ));
}

#[tokio::test]
async fn unexpected_calls_fail_closed_and_unmet_calls_fail_scope_verification() {
    for changed in [
        Process::new("another worker"),
        command().arg("--extra"),
        command().current_dir("other directory"),
        command().env("FLAG", "other value"),
        command().env_remove("FLAG"),
        command().output_limit(5),
        command().timeout(Duration::from_secs(4)),
    ] {
        let fake = ProcessFake::new().expect(command(), Ok(result_with_code(0)));
        let verified = Process::with_fake(fake, async {
            let error = changed.run().await.unwrap_err();
            assert!(error.is_unexpected_fake_request());
            assert!(!format!("{error:?}").contains("other value"));
            // A later match cannot hide the earlier missed expectation.
            assert!(command().run().await.is_ok());
        })
        .await;
        assert_eq!(
            verified,
            Err(ProcessFakeError::UnexpectedRequest { index: 0 })
        );
    }

    let fake = ProcessFake::new()
        .expect(command(), Ok(result_with_code(0)))
        .expect(command(), Ok(result_with_code(0)));
    let verified = Process::with_fake(fake, async {
        assert!(command().run().await.is_ok());
    })
    .await;
    assert_eq!(
        verified,
        Err(ProcessFakeError::UnmetExpectations {
            first_missing: 1,
            remaining: 1
        })
    );
}

#[tokio::test]
async fn nested_scopes_restore_outer_expectations_after_success_or_cancellation() {
    let fake = ProcessFake::new()
        .expect(command(), Ok(result_with_code(1)))
        .expect(command(), Ok(result_with_code(3)));
    Process::with_fake(fake, async {
        assert_eq!(command().run().await.unwrap().exit_code(), Some(1));
        let fake = ProcessFake::new().expect(command(), Ok(result_with_code(2)));
        let output = Process::with_fake(fake, command().run())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output.exit_code(), Some(2));
        let mut nested = Box::pin(Process::with_fake(ProcessFake::new(), pending::<()>()));
        poll_fn(|cx| {
            assert!(nested.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(nested);
        assert_eq!(command().run().await.unwrap().exit_code(), Some(3));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn sibling_scopes_do_not_interfere_with_each_other_or_spawned_tokio_tasks() {
    let (a, b) = tokio::join!(
        Process::with_fake(
            ProcessFake::new().expect(command(), Ok(result_with_code(1))),
            async {
                tokio::task::yield_now().await;
                assert_eq!(command().run().await.unwrap().exit_code(), Some(1));
            }
        ),
        Process::with_fake(
            ProcessFake::new().expect(command(), Ok(result_with_code(2))),
            async {
                assert!(matches!(
                    tokio::spawn(command().run()).await.unwrap(),
                    Err(ProcessError::Executable(_))
                ));
                assert_eq!(command().run().await.unwrap().exit_code(), Some(2));
            }
        )
    );
    a.unwrap();
    b.unwrap();
}

#[tokio::test]
async fn pipeline_fakes_are_ordered_and_apply_real_capture_limits() {
    let pipeline = || {
        Process::pipe([
            command().arg("first"),
            command().arg("last").output_limit(0),
        ])
    };
    let fake = ProcessFake::new()
        .expect(
            command(),
            Err(ProcessError::TimedOut(Duration::from_secs(3))),
        )
        .expect_pipeline(
            pipeline(),
            Ok(vec![result_with_code(12), result_with_code(0)]),
        );
    Process::with_fake(fake, async {
        assert!(matches!(
            command().run().await,
            Err(ProcessError::TimedOut(_))
        ));
        let output = pipeline().run().await.unwrap();
        assert_eq!(output.exit_code(), Some(0));
        assert_eq!(output.stages[0].exit_code(), Some(12));
        assert_eq!(output.stages[0].stderr.bytes, vec![0x80; 4]);
        assert!(output.stages[1].stderr.bytes.is_empty() && output.stages[1].stderr.truncated);
        assert!(output.stdout.bytes.is_empty() && output.stdout.truncated);
        assert!(!output.success());
    })
    .await
    .unwrap();

    let fake = ProcessFake::new().expect_pipeline(pipeline(), Err(PipelineError::Cancelled));
    let result = Process::with_fake(fake, async {
        let reversed = Process::pipe([
            command().arg("last").output_limit(0),
            command().arg("first"),
        ]);
        assert!(matches!(
            reversed.run().await,
            Err(PipelineError::UnexpectedFakeRequest)
        ));
    })
    .await;
    assert_eq!(
        result,
        Err(ProcessFakeError::UnexpectedRequest { index: 0 })
    );
}

#[tokio::test]
async fn invalid_timeouts_and_prelaunch_cancellation_do_not_consume_expectations() {
    let fake = ProcessFake::new().expect(command(), Ok(result_with_code(0)));
    Process::with_fake(fake, async {
        assert!(matches!(
            command().run_until(async {}).await,
            Err(ProcessError::Cancelled)
        ));
        assert!(matches!(
            command().timeout(Duration::ZERO).run().await,
            Err(ProcessError::InvalidTimeout)
        ));
        assert!(command().run().await.unwrap().status.success());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn json_process_groups_preserve_order_and_reject_truncation_failure_and_invalid_json() {
    use rf_core::{process::WorkerError, Concurrency};
    let command = |n: usize| {
        Process::new("fake worker")
            .json_input(&n)
            .unwrap()
            .output_limit(3)
    };
    let mut fake = ProcessFake::new();
    for (index, (code, value)) in [(0, "7"), (0, "1234"), (1, "88"), (0, "bad"), (0, "42")]
        .into_iter()
        .enumerate()
    {
        fake = fake.expect(
            command(index).managed_tree(),
            Ok(FakeProcessOutput {
                exit_code: code,
                stdout: value.as_bytes().to_vec(),
                stderr: vec![],
            }),
        );
    }
    let pool = Concurrency::new(std::num::NonZeroUsize::new(3).unwrap());
    let results = Process::with_fake(fake, pool.json_processes::<u64>((0..5).map(command)))
        .await
        .unwrap();
    assert!(matches!(
        results.as_slice(),
        [
            Ok(7),
            Err(WorkerError::Truncated),
            Err(WorkerError::Exit(_)),
            Err(WorkerError::Json(_)),
            Ok(42)
        ]
    ));
}
