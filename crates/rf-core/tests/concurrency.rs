use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rf_core::concurrency::{Concurrency, TaskError};

struct Running(Arc<AtomicUsize>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn bounds_active_tasks_and_returns_results_in_input_order() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let tasks = (0..8).map(|index| {
        let active = active.clone();
        let peak = peak.clone();
        async move {
            let count = active.fetch_add(1, Ordering::SeqCst) + 1;
            let _guard = Running(active);
            peak.fetch_max(count, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(if index % 2 == 0 { 20 } else { 5 })).await;
            index
        }
    });
    let results = Concurrency::new(NonZeroUsize::new(2).unwrap())
        .run(tasks)
        .await;
    assert_eq!(peak.load(Ordering::SeqCst), 2);
    assert_eq!(active.load(Ordering::SeqCst), 0);
    assert_eq!(
        results.into_iter().map(Result::unwrap).collect::<Vec<_>>(),
        (0..8).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn preserves_task_identity_for_panics_and_timeouts() {
    let limit = Duration::from_millis(20);
    let results = Concurrency::new(NonZeroUsize::new(2).unwrap())
        .timeout(limit)
        .run((0..3).map(|index| async move {
            match index {
                0 => std::future::pending().await,
                1 => panic!("fixture panic"),
                _ => index,
            }
        }))
        .await;
    assert!(matches!(results[0], Err(TaskError::TimedOut(duration)) if duration == limit));
    assert!(matches!(&results[1], Err(TaskError::Join(error)) if error.is_panic()));
    assert_eq!(*results[2].as_ref().unwrap(), 2);
}

#[tokio::test]
async fn dropping_the_group_aborts_started_tasks() {
    let active = Arc::new(AtomicUsize::new(0));
    let count = active.clone();
    let group = tokio::spawn(async move {
        Concurrency::new(NonZeroUsize::new(1).unwrap())
            .run([async move {
                count.fetch_add(1, Ordering::SeqCst);
                let _guard = Running(count);
                std::future::pending::<()>().await;
            }])
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while active.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    group.abort();
    assert!(group.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(3), async {
        while active.load(Ordering::SeqCst) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn inline_driver_borrows_local_values_and_applies_a_deadline_per_task() {
    let labels = ["one", "late", "three"].map(String::from);
    let results = Concurrency::new(NonZeroUsize::new(3).unwrap())
        .timeout(Duration::from_millis(30))
        .run_inline(labels.iter().map(|label| async move {
            if label == "late" {
                std::future::pending::<()>().await;
            }
            label.as_str()
        }))
        .await;
    assert!(matches!(
        results.as_slice(),
        [Ok("one"), Err(TaskError::TimedOut(_)), Ok("three")]
    ));
}
