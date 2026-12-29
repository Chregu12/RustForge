#![cfg(feature = "process")]

use std::env;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::future::poll_fn;
use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::Duration;

use rf_core::process::{PipelineError, Process, ProcessError};
use rf_core::Concurrency;

const WAIT: Duration = Duration::from_secs(5);
// Leave room for the Windows fixture processes to start on shared runners.
const KILL_TEST_TIMEOUT: Duration = Duration::from_secs(if cfg!(windows) { 12 } else { 2 });
const PAIR_WAIT: Duration = if cfg!(windows) {
    Duration::from_secs(15)
} else {
    WAIT
};
const DESCENDANT_EXIT_WAIT: Duration = if cfg!(windows) {
    Duration::from_secs(15)
} else {
    WAIT
};
const MODE: &str = "RF_CORE_PROCESS_TEST_MODE";
const FIXTURE_OUTPUT: &str = "RF_PROCESS_FIXTURE:";
const PIPE_PAYLOAD: u8 = 0x85;
const HARNESS: [&str; 5] = [
    "--exact",
    "process_fixture",
    "--ignored",
    "--nocapture",
    "--",
];

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let directory = env::temp_dir().join(format!(
                "rf process test {}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            match fs::create_dir(&directory) {
                Ok(()) => return Self(directory),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("could not create test directory: {error}"),
            }
        }
    }

    fn lock_file(&self) -> File {
        open_lock(&self.0.join("hold.lock"), true)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open_lock(path: &Path, create: bool) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .open(path)
        .unwrap()
}

fn worker(mode: &str) -> Process {
    Process::new(env::current_exe().unwrap())
        .args(HARNESS)
        .env(MODE, mode)
        .timeout(WAIT)
}

async fn wait_for_file(path: &Path, timeout: Duration) {
    tokio::time::timeout(timeout, async {
        while !path.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("fixture did not create {}", path.display()));
}

#[test]
#[ignore = "child worker invoked by the local process integration tests"]
fn process_fixture() {
    match env::var(MODE).as_deref() {
        Ok("duplex") => {
            io::stdout().write_all(&vec![0x9c; 256 * 1024]).unwrap();
            io::stdout().flush().unwrap();
            let mut input = Vec::new();
            io::stdin().read_to_end(&mut input).unwrap();
            assert_eq!(input, vec![0x92; 512 * 1024]);
            io::stderr().write_all(b"input accepted").unwrap();
            io::stderr().flush().unwrap();
            std::process::exit(0);
        }
        Ok("managed_descendant") => {
            let mut descendant = std::process::Command::new(env::current_exe().unwrap())
                .args(HARNESS)
                .env(MODE, "hold")
                .spawn()
                .unwrap();
            descendant.wait().unwrap();
        }
        Ok("describe") => {
            for (index, argument) in env::args()
                .skip_while(|arg| arg != "--")
                .skip(1)
                .enumerate()
            {
                println!("{FIXTURE_OUTPUT}argument[{index}]={argument}");
            }
            println!(
                "{FIXTURE_OUTPUT}file={}",
                fs::read_to_string("working-directory.txt").unwrap()
            );
            println!(
                "{FIXTURE_OUTPUT}value={}",
                env::var("RF_PROCESS_VALUE").unwrap()
            );
            println!(
                "{FIXTURE_OUTPUT}discarded={}",
                env::var_os("RF_PROCESS_DISCARDED").is_some()
            );
            println!(
                "{FIXTURE_OUTPUT}removed={}",
                env::var_os("RF_PROCESS_REMOVED").is_some()
            );
            io::stdout().flush().unwrap();
            std::process::exit(23);
        }
        Ok("large") => {
            io::stdout().write_all(&vec![0xfe; 256 * 1024]).unwrap();
            io::stdout().flush().unwrap();
            io::stderr().write_all(&vec![0x80; 256 * 1024]).unwrap();
            io::stderr().flush().unwrap();
            std::process::exit(0);
        }
        Ok("pipeline-produce") => {
            io::stderr().write_all(&[0x81; 16 * 1024]).unwrap();
            for _ in 0..32 {
                io::stdout().write_all(&[0xfe; 8192]).unwrap();
            }
            io::stdout().flush().unwrap();
            std::process::exit(11);
        }
        Ok("pipeline-transform") => {
            io::stderr().write_all(&[0x82; 16 * 1024]).unwrap();
            let mut stdin = io::stdin().lock();
            let mut stdout = io::stdout().lock();
            let mut buffer = [0; 8192];
            loop {
                let bytes = stdin.read(&mut buffer).unwrap();
                if bytes == 0 {
                    break;
                }
                for byte in &mut buffer[..bytes] {
                    if *byte == 0xfe {
                        *byte = 0xa5;
                    }
                }
                stdout.write_all(&buffer[..bytes]).unwrap();
            }
            stdout.flush().unwrap();
            std::process::exit(12);
        }
        Ok("pipeline-summarize") => {
            io::stderr().write_all(&[0x83; 16 * 1024]).unwrap();
            let mut stdin = io::stdin().lock();
            let mut buffer = [0; 8192];
            let mut transformed = 0;
            let mut original = 0;
            loop {
                let bytes = stdin.read(&mut buffer).unwrap();
                if bytes == 0 {
                    break;
                }
                for byte in &buffer[..bytes] {
                    transformed += usize::from(*byte == 0xa5);
                    original += usize::from(*byte == 0xfe);
                }
            }
            println!("{FIXTURE_OUTPUT}transformed={transformed} original={original}");
            io::stdout().write_all(&[0x84; 16 * 1024]).unwrap();
            io::stdout().flush().unwrap();
            std::process::exit(0);
        }
        Ok("pipeline-write-until-closed") => {
            let mut stdout = io::stdout().lock();
            loop {
                match stdout.write_all(&[PIPE_PAYLOAD; 8192]) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                        eprintln!("downstream closed");
                        std::process::exit(14);
                    }
                    Err(error) => panic!("unexpected pipeline write error: {error}"),
                }
            }
        }
        Ok("pipeline-close") => {
            // libtest writes its own banner before the producer fixture runs.
            // Closing during that banner makes libtest itself exit with 101.
            // Wait for one data byte, then close while the producer is writing.
            let mut input = io::stdin().lock();
            let mut buffer = [0; 4096];
            loop {
                let read = input.read(&mut buffer).unwrap();
                assert_ne!(read, 0, "producer exited without sending a payload");
                if buffer[..read].contains(&PIPE_PAYLOAD) {
                    std::process::exit(0);
                }
            }
        }
        Ok("hold") => {
            let lock = open_lock(Path::new("hold.lock"), false);
            lock.lock().unwrap();
            fs::write("ready", b"locked").unwrap();
            std::thread::sleep(Duration::from_secs(20));
            drop(lock);
        }
        Ok("start_descendant") => {
            std::process::Command::new(env::current_exe().unwrap())
                .args(HARNESS)
                .env(MODE, "descendant")
                .spawn()
                .unwrap();
            fs::write("descendant-spawned", b"started").unwrap();
            std::process::exit(0);
        }
        Ok("descendant") => {
            fs::write("descendant-ready", b"holding stdout and stderr").unwrap();
            let failsafe = std::time::Instant::now() + Duration::from_secs(20);
            while !Path::new("release-descendant").is_file() {
                assert!(
                    std::time::Instant::now() < failsafe,
                    "test did not release the descendant"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            fs::write("descendant-finished", b"done").unwrap();
        }
        Ok("number") => {
            let index = env::var("RF_PROCESS_NUMBER").unwrap();
            if let Ok(peer) = env::var("RF_PROCESS_PEER") {
                fs::write(format!("ready-{index}"), b"paired").unwrap();
                let deadline = std::time::Instant::now() + PAIR_WAIT;
                while !Path::new(&format!("ready-{peer}")).is_file() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "peer process failed to start"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            println!("{FIXTURE_OUTPUT}number={index}");
            io::stdout().flush().unwrap();
        }
        _ => panic!("fixture mode is required"),
    }
}

fn fixture_lines(output: &str) -> impl Iterator<Item = &str> {
    output
        .lines()
        .filter_map(|line| line.split_once(FIXTURE_OUTPUT).map(|(_, payload)| payload))
}

#[tokio::test]
async fn preserves_native_arguments_and_uses_configured_directory_and_environment() {
    let scratch = Scratch::new();
    let executable = format!("child with spaces{}", env::consts::EXE_SUFFIX);
    fs::copy(env::current_exe().unwrap(), scratch.0.join(&executable)).unwrap();
    fs::write(scratch.0.join("working-directory.txt"), b"workspace").unwrap();

    let output = Process::new(executable)
        .args(HARNESS)
        .args([
            "two words",
            "$(literal) ; & %",
            "quote\" and final \\",
            "--not-an-option",
        ])
        .current_dir(&scratch.0)
        .env("RF_PROCESS_DISCARDED", "discarded")
        .env_clear()
        .env("RF_PROCESS_REMOVED", "removed")
        .env_remove("RF_PROCESS_REMOVED")
        .env(MODE, "describe")
        .env("RF_PROCESS_VALUE", "value with spaces")
        .run()
        .await
        .unwrap();

    assert_eq!(output.exit_code(), Some(23));
    let stdout = String::from_utf8(output.stdout.bytes).unwrap();
    for (index, value) in [
        "two words",
        "$(literal) ; & %",
        "quote\" and final \\",
        "--not-an-option",
    ]
    .into_iter()
    .enumerate()
    {
        assert!(
            fixture_lines(&stdout).any(|line| line == format!("argument[{index}]={value}")),
            "{stdout}"
        );
    }
    for line in [
        "file=workspace",
        "value=value with spaces",
        "discarded=false",
        "removed=false",
    ] {
        assert!(
            fixture_lines(&stdout).any(|candidate| candidate == line),
            "{stdout}"
        );
    }
}

#[tokio::test]
async fn drains_both_pipes_even_after_their_limits() {
    let output = worker("large").output_limit(2048).run().await.unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout.bytes.len(), 2048);
    assert_eq!(output.stderr.bytes, vec![0x80; 2048]);
    assert!(output.stdout.bytes.contains(&0xfe));
    assert!(output.stdout.truncated && output.stderr.truncated);

    let discarded = worker("large").output_limit(0).run().await.unwrap();
    assert!(discarded.status.success());
    assert!(discarded.stdout.bytes.is_empty() && discarded.stderr.bytes.is_empty());
    assert!(discarded.stdout.truncated && discarded.stderr.truncated);
}

#[tokio::test]
async fn timeout_kills_and_reaps_the_direct_child() {
    let scratch = Scratch::new();
    let lock = scratch.lock_file();
    let ready = scratch.0.join("ready");
    let process = worker("hold")
        .current_dir(&scratch.0)
        .timeout(KILL_TEST_TIMEOUT)
        .run();
    tokio::pin!(process);
    tokio::select! {
        outcome = &mut process => panic!("child finished before locking the fixture: {outcome:?}"),
        () = wait_for_file(&ready, KILL_TEST_TIMEOUT) => {}
    }
    assert!(
        matches!(lock.try_lock(), Err(TryLockError::WouldBlock)),
        "the child holds the fixture lock before timing out"
    );

    let outcome = process.await;
    assert!(
        matches!(outcome, Err(ProcessError::TimedOut(duration)) if duration == KILL_TEST_TIMEOUT)
    );
    lock.try_lock().expect("timed out child released its lock");
}

#[tokio::test]
async fn explicit_cancellation_kills_and_reaps_the_direct_child() {
    let scratch = Scratch::new();
    let lock = scratch.lock_file();
    let outcome = worker("hold")
        .current_dir(&scratch.0)
        .run_until(async {
            wait_for_file(&scratch.0.join("ready"), WAIT).await;
            assert!(lock.try_lock().is_err(), "the child still holds the lock");
        })
        .await;
    assert!(matches!(outcome, Err(ProcessError::Cancelled)));
    lock.try_lock().expect("cancelled child released its lock");
}

#[tokio::test]
async fn dropping_the_future_terminates_the_direct_child() {
    let scratch = Scratch::new();
    let lock = scratch.lock_file();
    let process = tokio::spawn(worker("hold").current_dir(&scratch.0).run());
    wait_for_file(&scratch.0.join("ready"), WAIT).await;
    assert!(lock.try_lock().is_err(), "the child still holds the lock");
    process.abort();
    assert!(process.await.unwrap_err().is_cancelled());
    tokio::time::timeout(WAIT, async {
        while lock.try_lock().is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Tokio should terminate the direct child after cancellation");
}

#[tokio::test]
async fn cancelling_before_start_never_launches_the_executable() {
    let outcome = Process::new("missing executable").run_until(async {}).await;
    assert!(matches!(outcome, Err(ProcessError::Cancelled)));
}

#[tokio::test]
async fn deadline_also_bounds_draining_pipes_inherited_by_descendants() {
    let scratch = Scratch::new();
    // The child and grandchild must both start before the deadline. Otherwise
    // the test exercises startup latency rather than inherited handles.
    let deadline = Duration::from_secs(if cfg!(windows) { 12 } else { 3 });
    let child = worker("start_descendant")
        .current_dir(&scratch.0)
        .timeout(deadline)
        .run();
    tokio::pin!(child);
    let ready = scratch.0.join("descendant-ready");
    tokio::select! {
        () = wait_for_file(&ready, deadline) => {}
        result = &mut child => panic!("runner returned before inherited pipes were held: {result:?}"),
    }
    let output = child.await;
    // Keep the inherited pipes open until the process runner has returned.
    fs::write(scratch.0.join("release-descendant"), b"release").unwrap();
    assert!(matches!(output, Err(ProcessError::TimedOut(duration)) if duration == deadline));
    assert!(scratch.0.join("descendant-spawned").is_file());
    wait_for_file(&scratch.0.join("descendant-finished"), DESCENDANT_EXIT_WAIT).await;
}

#[tokio::test]
async fn executes_multiple_child_processes_in_an_ordered_group() {
    let scratch = Scratch::new();
    let outputs = Concurrency::new(NonZeroUsize::new(2).unwrap())
        .run((0..4).map(|index| {
            worker("number")
                .timeout(PAIR_WAIT)
                .current_dir(&scratch.0)
                .env("RF_PROCESS_NUMBER", index.to_string())
                .env("RF_PROCESS_PEER", (index ^ 1).to_string())
                .run()
        }))
        .await;
    for (index, result) in outputs.into_iter().enumerate() {
        let output = result.unwrap().unwrap();
        assert!(output.status.success());
        assert!(
            fixture_lines(&String::from_utf8_lossy(&output.stdout.bytes))
                .any(|line| line == format!("number={index}"))
        );
    }
}

#[tokio::test]
async fn rejects_a_batch_or_text_program_before_launch() {
    let scratch = Scratch::new();
    let program = scratch.0.join("untrusted format.cmd");
    fs::write(&program, b"echo fixture").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(matches!(
        Process::new(program).run().await,
        Err(ProcessError::Executable(_))
    ));
}

#[tokio::test]
async fn pipeline_streams_binary_data_and_keeps_ordered_statuses_and_bounded_diagnostics() {
    // The stage timers start together, before any child is spawned. All
    // three need the same startup budget as the enclosing pipeline.
    let output = Process::pipe([
        worker("pipeline-produce")
            .timeout(PAIR_WAIT)
            .output_limit(61),
        worker("pipeline-transform")
            .timeout(PAIR_WAIT)
            .output_limit(62),
    ])
    .then(
        worker("pipeline-summarize")
            .timeout(PAIR_WAIT)
            .output_limit(512),
    )
    .timeout(PAIR_WAIT)
    .run()
    .await
    .unwrap();
    let statuses: Vec<_> = output
        .stages
        .iter()
        .map(|stage| stage.exit_code())
        .collect();
    assert_eq!(statuses, [Some(11), Some(12), Some(0)]);
    assert_eq!(output.exit_code(), Some(0));
    assert!(!output.success());
    for (stage, (byte, limit)) in output
        .stages
        .iter()
        .zip([(0x81, 61), (0x82, 62), (0x83, 512)])
    {
        assert_eq!(stage.stderr.bytes, vec![byte; limit]);
        assert!(stage.stderr.truncated);
    }
    assert!(output.stdout.truncated);
    assert_eq!(output.stdout.bytes.len(), 512);
    assert!(
        fixture_lines(&String::from_utf8_lossy(&output.stdout.bytes))
            .any(|line| line == "transformed=262144 original=0")
    );
}

#[tokio::test]
async fn early_downstream_exit_closes_pipe_and_returns_both_statuses() {
    let output = Process::pipe([
        worker("pipeline-write-until-closed"),
        worker("pipeline-close"),
    ])
    .timeout(PAIR_WAIT)
    .run()
    .await
    .unwrap();
    assert_eq!(output.stages[0].exit_code(), Some(14), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stages[0].stderr.bytes).contains("downstream closed"));
    assert_eq!(output.stages[1].exit_code(), Some(0));
}

#[tokio::test]
async fn pipeline_spawn_failure_reaps_an_already_running_stage() {
    let scratch = Scratch::new();
    let lock = scratch.lock_file();
    let ready = scratch.0.join("ready");
    let impossible_directory = scratch.0.join("does not exist");
    let mut checks = 0;
    let observe_start = poll_fn(|_| {
        checks += 1;
        if checks == 2 {
            let deadline = std::time::Instant::now() + PAIR_WAIT;
            while !ready.is_file() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "first stage did not start"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
        }
        Poll::Pending
    });

    let outcome = Process::pipe([
        worker("hold").timeout(PAIR_WAIT).current_dir(&scratch.0),
        worker("pipeline-close").current_dir(impossible_directory),
    ])
    .timeout(PAIR_WAIT + WAIT)
    .run_until(observe_start)
    .await;
    assert!(matches!(
        outcome,
        Err(PipelineError::Stage {
            index: 1,
            source: ProcessError::Spawn(_)
        })
    ));
    assert_eq!(checks, 2);
    lock.try_lock()
        .expect("earlier stage was killed and reaped");
}

#[tokio::test]
async fn pipeline_cancellation_reaps_every_started_stage() {
    let first = Scratch::new();
    let second = Scratch::new();
    let first_ready = first.0.join("ready");
    let second_ready = second.0.join("ready");
    let first_lock = first.lock_file();
    let second_lock = second.lock_file();
    let outcome = Process::pipe([
        worker("hold").timeout(PAIR_WAIT).current_dir(&first.0),
        worker("hold").timeout(PAIR_WAIT).current_dir(&second.0),
    ])
    .timeout(PAIR_WAIT + WAIT)
    .run_until(async {
        tokio::join!(
            wait_for_file(&first_ready, PAIR_WAIT),
            wait_for_file(&second_ready, PAIR_WAIT)
        );
        assert!(matches!(
            first_lock.try_lock(),
            Err(TryLockError::WouldBlock)
        ));
        assert!(matches!(
            second_lock.try_lock(),
            Err(TryLockError::WouldBlock)
        ));
    })
    .await;
    assert!(matches!(outcome, Err(PipelineError::Cancelled)));
    first_lock.try_lock().expect("first stage was reaped");
    second_lock.try_lock().expect("second stage was reaped");
}

#[tokio::test]
async fn pipeline_deadlines_and_invalid_configuration_report_the_correct_scope() {
    let first = Scratch::new();
    let second = Scratch::new();
    let first_ready = first.0.join("ready");
    let second_ready = second.0.join("ready");
    let first_lock = first.lock_file();
    let second_lock = second.lock_file();
    let duration = KILL_TEST_TIMEOUT;
    let pipeline = Process::pipe([
        worker("hold").timeout(PAIR_WAIT).current_dir(&first.0),
        worker("hold").timeout(duration).current_dir(&second.0),
    ])
    .timeout(PAIR_WAIT + WAIT)
    .run();
    tokio::pin!(pipeline);
    tokio::select! {
        outcome = &mut pipeline => panic!("pipeline completed too early: {outcome:?}"),
        () = async {
            tokio::join!(
                wait_for_file(&first_ready, duration),
                wait_for_file(&second_ready, duration)
            );
        } => {}
    }
    assert!(matches!(
        first_lock.try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    assert!(matches!(
        second_lock.try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    assert!(matches!(
        pipeline.await,
        Err(PipelineError::Stage { index: 1, source: ProcessError::TimedOut(limit) }) if limit == duration
    ));
    first_lock.try_lock().unwrap();
    second_lock.try_lock().unwrap();

    let timeout = Duration::from_millis(100);
    assert!(matches!(
        Process::pipe([worker("hold").current_dir(&first.0)]).timeout(timeout).run().await,
        Err(PipelineError::TimedOut(limit)) if limit == timeout
    ));
    assert!(matches!(
        Process::pipe([]).run().await,
        Err(PipelineError::Empty)
    ));
    assert!(matches!(
        Process::pipe([worker("pipeline-close")])
            .timeout(Duration::ZERO)
            .run()
            .await,
        Err(PipelineError::InvalidTimeout)
    ));
    assert!(matches!(
        Process::pipe([Process::new("missing executable")])
            .run_until(async {})
            .await,
        Err(PipelineError::Cancelled)
    ));
}

#[tokio::test]
async fn dropping_pipeline_kills_all_owned_children() {
    let first = Scratch::new();
    let second = Scratch::new();
    let first_ready = first.0.join("ready");
    let second_ready = second.0.join("ready");
    let first_lock = first.lock_file();
    let second_lock = second.lock_file();
    let runner = tokio::spawn(
        Process::pipe([
            worker("hold").timeout(PAIR_WAIT).current_dir(&first.0),
            worker("hold").timeout(PAIR_WAIT).current_dir(&second.0),
        ])
        .run(),
    );
    tokio::join!(
        wait_for_file(&first_ready, PAIR_WAIT),
        wait_for_file(&second_ready, PAIR_WAIT)
    );
    assert!(matches!(
        first_lock.try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    assert!(matches!(
        second_lock.try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    runner.abort();
    assert!(runner.await.unwrap_err().is_cancelled());
    tokio::time::timeout(PAIR_WAIT, async {
        for lock in [&first_lock, &second_lock] {
            while lock.try_lock().is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    })
    .await
    .expect("all child locks should be released after dropping the future");
}

async fn verify_descendant_release(fixture: &Scratch, lock: &File) {
    assert!(fixture.0.join("ready").exists());
    tokio::time::timeout(WAIT, async {
        loop {
            match lock.try_lock() {
                Ok(()) => return,
                Err(TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(20)).await
                }
                Err(TryLockError::Error(error)) => panic!("{error}"),
            }
        }
    })
    .await
    .expect("a descendant outlived the managed command");
}

#[tokio::test]
async fn managed_tree_releases_grandchild_on_timeout() {
    let fixture = Scratch::new();
    let lock = fixture.lock_file();
    let task = worker("managed_descendant")
        .current_dir(&fixture.0)
        .managed_tree()
        .timeout(KILL_TEST_TIMEOUT);
    let (result, ()) = tokio::join!(task.run(), async {
        wait_for_file(&fixture.0.join("ready"), PAIR_WAIT).await;
        assert!(lock.try_lock().is_err());
    });
    assert!(
        matches!(result, Err(ProcessError::TimedOut(_))),
        "{result:?}"
    );
    verify_descendant_release(&fixture, &lock).await;
}

#[tokio::test]
async fn managed_tree_releases_grandchild_on_drop_and_pipeline_cancellation() {
    for pipeline in [true, false] {
        let fixture = Scratch::new();
        let lock = fixture.lock_file();
        let task = worker("managed_descendant")
            .managed_tree()
            .current_dir(&fixture.0)
            .timeout(PAIR_WAIT + WAIT);
        let ready = async {
            wait_for_file(&fixture.0.join("ready"), PAIR_WAIT).await;
            assert!(lock.try_lock().is_err());
        };
        if pipeline {
            let result = Process::pipe([task]).run_until(ready).await;
            assert!(
                matches!(result, Err(PipelineError::Cancelled)),
                "{result:?}"
            );
        } else {
            tokio::select! {
                _ = ready => {},
                result = task.run() => panic!("finished before drop: {result:?}"),
            }
        }
        verify_descendant_release(&fixture, &lock).await;
    }
}

#[tokio::test]
async fn process_and_pipe_feed_stdin_while_draining_large_outputs() {
    let command = || {
        worker("duplex")
            .input(vec![0x92; 512 * 1024])
            .output_limit(512)
    };
    let result = command().run().await.unwrap();
    assert!(result.status.success() && result.stdout.truncated);
    assert!(result.stderr.bytes.ends_with(b"input accepted"));
    let result = Process::pipe([command()]).run().await.unwrap();
    assert!(result.stages[0].status.success() && result.stdout.truncated);
    assert!(result.stages[0].stderr.bytes.ends_with(b"input accepted"));
    assert!(matches!(
        Process::pipe([command(), command()]).run().await,
        Err(PipelineError::ConflictingInput { index: 1 })
    ));
}
