//! Real-time metrics collection for queue monitoring

use crate::metrics::{JobHistoryEntry, JobHistoryStatus, QueueMetrics, WorkerInfo};
use jiff::Timestamp;
use rf_jobs::QueueManager;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio::time::{interval, Duration};

pub(crate) const HISTORY_LIMIT: usize = 1000;

/// Metrics collector that periodically gathers queue statistics
#[derive(Clone)]
pub struct MetricsCollector {
    queue_manager: QueueManager,
    metrics: Arc<RwLock<HashMap<String, QueueMetrics>>>,
    job_history: Arc<RwLock<VecDeque<JobHistoryEntry>>>,
    workers: Arc<RwLock<Vec<WorkerInfo>>>,
    monitored_queues: Vec<String>,
}

impl MetricsCollector {
    /// Create a new metrics collector
    pub fn new(queue_manager: QueueManager, monitored_queues: Vec<String>) -> Self {
        Self {
            queue_manager,
            metrics: Arc::new(RwLock::new(HashMap::new())),
            job_history: Arc::new(RwLock::new(VecDeque::new())),
            workers: Arc::new(RwLock::new(Vec::new())),
            monitored_queues,
        }
    }

    /// Start collecting metrics in the background
    pub async fn start(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = interval(Duration::from_secs(5));

            loop {
                interval.tick().await;
                if let Err(e) = self.collect().await {
                    eprintln!("Metrics collection error: {}", e);
                }
            }
        })
    }

    /// Collect metrics for all monitored queues
    pub(crate) async fn collect(&self) -> anyhow::Result<()> {
        let mut ready = Vec::with_capacity(self.monitored_queues.len());
        for queue in &self.monitored_queues {
            ready.push((queue, self.queue_manager.size(queue).await?));
        }

        let mut metrics_map = self.metrics.write().await;
        for (queue, pending) in ready {
            metrics_map
                .entry(queue.clone())
                .or_insert_with(|| QueueMetrics::new(queue))
                .set_pending(pending);
        }

        Ok(())
    }

    /// Get current metrics snapshot
    pub async fn get_metrics(&self) -> HashMap<String, QueueMetrics> {
        let mut metrics = self.metrics.read().await.clone();
        let workers = self.workers.read().await;
        let history = self.job_history.read().await;
        let cutoff = Timestamp::now() - jiff::SignedDuration::from_mins(1);

        for worker in workers.iter() {
            if matches!(worker.status, crate::WorkerStatus::Processing { .. })
                && self.monitored_queues.contains(&worker.queue)
            {
                metrics
                    .entry(worker.queue.clone())
                    .or_insert_with(|| QueueMetrics::new(&worker.queue))
                    .jobs_processing += 1;
            }
        }
        for job in history.iter() {
            if job.status == JobHistoryStatus::Completed
                && job
                    .completed_at
                    .is_some_and(|completed| completed >= cutoff)
            {
                if let Some(metric) = metrics.get_mut(&job.queue) {
                    metric.throughput_per_minute += 1.0;
                }
            }
        }
        metrics
    }

    /// Get job history
    pub async fn get_job_history(&self, limit: usize) -> Vec<JobHistoryEntry> {
        let history = self.job_history.read().await;
        history.iter().rev().take(limit).cloned().collect()
    }

    /// Find the newest retained record for an ID visible to the caller.
    pub(crate) async fn get_job(
        &self,
        id: &str,
        visible_queues: &[String],
    ) -> Option<JobHistoryEntry> {
        self.job_history
            .read()
            .await
            .iter()
            .rev()
            .find(|entry| entry.id == id && visible_queues.contains(&entry.queue))
            .cloned()
    }

    /// Get worker information
    pub async fn get_workers(&self) -> Vec<WorkerInfo> {
        self.workers.read().await.clone()
    }

    /// Record a job start
    pub async fn record_job_start(
        &self,
        job_id: impl Into<String>,
        queue: impl Into<String>,
        job_name: impl Into<String>,
    ) {
        let mut entry = JobHistoryEntry::new(job_id, queue, job_name);
        entry.status = JobHistoryStatus::Processing;
        let mut history = self.job_history.write().await;
        if history.len() == HISTORY_LIMIT {
            history.pop_front();
        }
        history.push_back(entry);
    }

    /// Record a job success
    pub async fn record_job_success(&self, job_id: &str, queue: &str, processing_time_ms: f64) {
        // Update metrics
        if self.monitored_queues.iter().any(|name| name == queue) {
            self.metrics
                .write()
                .await
                .entry(queue.to_owned())
                .or_insert_with(|| QueueMetrics::new(queue))
                .record_success(processing_time_ms);
        }

        let mut history = self.job_history.write().await;
        if let Some(entry) = history.iter_mut().rev().find(|entry| {
            entry.id == job_id
                && entry.queue == queue
                && entry.status == JobHistoryStatus::Processing
        }) {
            entry.complete();
        }
    }

    /// Record a job failure
    pub async fn record_job_failure(&self, job_id: &str, queue: &str, error: impl Into<String>) {
        // Update metrics
        if self.monitored_queues.iter().any(|name| name == queue) {
            self.metrics
                .write()
                .await
                .entry(queue.to_owned())
                .or_insert_with(|| QueueMetrics::new(queue))
                .record_failure();
        }

        let mut history = self.job_history.write().await;
        if let Some(entry) = history.iter_mut().rev().find(|entry| {
            entry.id == job_id
                && entry.queue == queue
                && entry.status == JobHistoryStatus::Processing
        }) {
            entry.fail(error);
        }
    }

    /// Register a worker
    pub async fn register_worker(&self, worker_id: impl Into<String>, queue: impl Into<String>) {
        let mut workers = self.workers.write().await;
        workers.push(WorkerInfo::new(worker_id, queue));
    }

    /// Update worker status
    pub async fn update_worker_status(&self, worker_id: &str, processing: Option<String>) {
        let mut workers = self.workers.write().await;
        if let Some(worker) = workers.iter_mut().find(|w| w.id == worker_id) {
            if let Some(job_name) = processing {
                worker.start_processing(job_name);
            } else {
                worker.finish_processing();
            }
        }
    }

    /// Remove inactive workers
    pub async fn cleanup_workers(&self, timeout_secs: i64) {
        let mut workers = self.workers.write().await;
        let now = Timestamp::now();
        workers.retain(|w| now.duration_since(w.last_activity).as_secs() < timeout_secs);
    }

    /// Get metrics for a specific queue
    pub async fn get_queue_metrics(&self, queue_name: &str) -> Option<QueueMetrics> {
        self.get_metrics().await.remove(queue_name)
    }

    /// Calculate aggregate statistics
    pub async fn get_aggregate_stats(&self) -> AggregateStats {
        let metrics_map = self.get_metrics().await;
        let history = self.job_history.read().await;

        let mut total_processed = 0u64;
        let mut total_failed = 0u64;
        let mut total_pending = 0u64;
        let mut total_throughput = 0.0;

        for metrics in metrics_map.values() {
            total_processed += metrics.jobs_processed;
            total_failed += metrics.jobs_failed;
            total_pending += metrics.jobs_pending;
            total_throughput += metrics.throughput_per_minute;
        }

        let recent_jobs = history.iter().rev().take(100).cloned().collect();

        AggregateStats {
            total_processed,
            total_failed,
            total_pending,
            total_throughput,
            recent_jobs,
            queues: metrics_map.len(),
        }
    }
}

/// Aggregate statistics across all queues
#[derive(Debug, Clone, serde::Serialize)]
pub struct AggregateStats {
    pub total_processed: u64,
    pub total_failed: u64,
    pub total_pending: u64,
    pub total_throughput: f64,
    pub recent_jobs: Vec<JobHistoryEntry>,
    pub queues: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JobHistoryStatus;

    async fn test_queue_manager() -> QueueManager {
        let url = std::env::var("RF_HORIZON_TEST_REDIS_URL")
            .expect("RF_HORIZON_TEST_REDIS_URL must point to a disposable Redis");
        QueueManager::new(&url)
            .await
            .expect("Failed to connect to the test Redis")
    }

    #[tokio::test]
    #[ignore = "requires RF_HORIZON_TEST_REDIS_URL"]
    async fn test_metrics_collector_creation() {
        let queue_manager = test_queue_manager().await;
        let collector = MetricsCollector::new(
            queue_manager,
            vec!["default".to_string(), "emails".to_string()],
        );

        let metrics = collector.get_metrics().await;
        assert!(metrics.is_empty()); // No metrics collected yet
    }

    #[tokio::test]
    #[ignore = "requires RF_HORIZON_TEST_REDIS_URL"]
    async fn test_record_job_lifecycle() {
        let queue_manager = test_queue_manager().await;
        let collector = MetricsCollector::new(queue_manager, vec!["default".to_string()]);

        // Record job start
        collector
            .record_job_start("job-1", "default", "SendEmailJob")
            .await;

        // Record job success
        collector
            .record_job_success("job-1", "default", 150.0)
            .await;

        let history = collector.get_job_history(10).await;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, "job-1");
        assert_eq!(history[0].status, JobHistoryStatus::Completed);
    }

    #[tokio::test]
    #[ignore = "requires RF_HORIZON_TEST_REDIS_URL"]
    async fn test_record_job_failure() {
        let queue_manager = test_queue_manager().await;
        let collector = MetricsCollector::new(queue_manager, vec!["default".to_string()]);

        collector
            .record_job_start("job-2", "default", "ProcessOrderJob")
            .await;

        collector
            .record_job_failure("job-2", "default", "Database connection failed")
            .await;

        let history = collector.get_job_history(10).await;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].status, JobHistoryStatus::Failed);
        assert!(history[0].error.is_some());
    }

    #[tokio::test]
    #[ignore = "requires RF_HORIZON_TEST_REDIS_URL"]
    async fn test_worker_registration() {
        let queue_manager = test_queue_manager().await;
        let collector = MetricsCollector::new(queue_manager, vec!["default".to_string()]);

        collector.register_worker("worker-1", "default").await;

        let workers = collector.get_workers().await;
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].id, "worker-1");
    }

    #[tokio::test]
    #[ignore = "requires RF_HORIZON_TEST_REDIS_URL"]
    async fn test_aggregate_stats() {
        let queue_manager = test_queue_manager().await;
        let collector = MetricsCollector::new(
            queue_manager,
            vec!["default".to_string(), "emails".to_string()],
        );

        // Record some jobs
        for i in 0..5 {
            let job_id = format!("job-{}", i);
            collector
                .record_job_start(&job_id, "default", "TestJob")
                .await;
            collector
                .record_job_success(&job_id, "default", 100.0)
                .await;
        }

        let stats = collector.get_aggregate_stats().await;
        assert_eq!(stats.recent_jobs.len(), 5);
    }
}
