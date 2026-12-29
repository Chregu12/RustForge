//! Dispatch and Worker throughput using rf-queue's in-process MemoryQueue.

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use rf_queue::{Job, MemoryQueue, Queue, Worker};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use tokio::{runtime::Runtime, task::JoinSet};

const QUEUE: &str = "default";
const PAYLOAD_BYTES: usize = 100;

#[derive(Serialize, Deserialize, Job)]
struct BenchJob {
    sequence: usize,
    payload: Vec<u8>,
}

#[rf_queue::async_trait::async_trait]
impl rf_queue::JobHandler for BenchJob {
    async fn handle(&self) -> Result<(), rf_queue::QueueError> {
        assert_eq!(
            self.payload.as_slice(),
            [self.sequence as u8; PAYLOAD_BYTES]
        );
        Ok(())
    }
}

fn jobs(count: usize) -> Vec<BenchJob> {
    (0..count)
        .map(|sequence| BenchJob {
            sequence,
            payload: vec![sequence as u8; PAYLOAD_BYTES],
        })
        .collect()
}

async fn dispatch_all(queue: &Arc<dyn Queue>, jobs: &[BenchJob]) {
    for job in jobs {
        job.dispatch(queue).await.unwrap();
    }
}

fn benchmark_dispatch(c: &mut Criterion, runtime: &Runtime) {
    let mut group = c.benchmark_group("queue/dispatch");

    for count in [10, 100, 1000] {
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::new("memory", count), &count, |b, &count| {
            let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
            let batch = jobs(count);
            b.to_async(runtime).iter_custom(|iterations| {
                let (queue, batch) = (&queue, &batch);
                async move {
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iterations {
                        let start = Instant::now();
                        dispatch_all(queue, batch).await;
                        elapsed += start.elapsed();

                        assert_eq!(queue.size(QUEUE).await.unwrap(), count);
                        queue.clear(QUEUE).await.unwrap();
                        assert_eq!(queue.size(QUEUE).await.unwrap(), 0);
                    }
                    elapsed
                }
            });
        });
    }
    group.finish();
}

async fn process_jobs(worker: &Worker, count: usize) {
    for _ in 0..count {
        assert!(worker.work_once().await.unwrap());
    }
}

async fn process_concurrently(worker: &Arc<Worker>, count: usize, workers: usize) {
    let mut tasks = JoinSet::new();
    for index in 0..workers {
        let worker = Arc::clone(worker);
        let jobs_for_worker = count / workers + usize::from(index < count % workers);
        tasks.spawn(async move { process_jobs(&worker, jobs_for_worker).await });
    }
    while let Some(result) = tasks.join_next().await {
        result.unwrap();
    }
}

async fn measure_processing(
    iterations: u64,
    queue: &Arc<dyn Queue>,
    worker: &Arc<Worker>,
    batch: &[BenchJob],
    processed: &[AtomicBool],
    workers: Option<usize>,
) -> Duration {
    let mut elapsed = Duration::ZERO;
    for _ in 0..iterations {
        dispatch_all(queue, batch).await;

        let start = Instant::now();
        if let Some(workers) = workers {
            process_concurrently(worker, batch.len(), workers).await;
        } else {
            process_jobs(worker, batch.len()).await;
        }
        elapsed += start.elapsed();

        assert_eq!(queue.size(QUEUE).await.unwrap(), 0);
        assert!(queue.failed().await.unwrap().is_empty());
        for flag in processed {
            assert!(flag.swap(false, Ordering::Relaxed));
        }
    }
    elapsed
}

fn benchmark_queue(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();

    benchmark_dispatch(c, &runtime);

    for (group_name, scenarios) in [
        ("queue/process", vec![(10, None), (50, None), (100, None)]),
        (
            "queue/workers",
            vec![(100, Some(1)), (100, Some(4)), (100, Some(8))],
        ),
    ] {
        let mut group = c.benchmark_group(group_name);
        for (count, workers) in scenarios {
            group.throughput(Throughput::Elements(count as u64));
            group.bench_function(BenchmarkId::new("memory", workers.unwrap_or(count)), |b| {
                let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
                let batch = jobs(count);
                let processed: Arc<[AtomicBool]> =
                    (0..count).map(|_| AtomicBool::new(false)).collect();
                let handled = Arc::clone(&processed);
                let worker = Arc::new(Worker::new(Arc::clone(&queue)).handle::<BenchJob>(
                    move |job| {
                        let handled = Arc::clone(&handled);
                        Box::pin(async move {
                            rf_queue::JobHandler::handle(&job).await?;
                            assert!(!handled[job.sequence].swap(true, Ordering::Relaxed));
                            Ok(())
                        })
                    },
                ));

                b.to_async(&runtime).iter_custom(|iterations| {
                    measure_processing(iterations, &queue, &worker, &batch, &processed, workers)
                });
            });
        }
        group.finish();
    }
}

criterion_group!(benches, benchmark_queue);
criterion_main!(benches);
