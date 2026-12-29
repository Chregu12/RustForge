use async_trait::async_trait;

use rf_scheduler::{Scheduler, Task, TaskRunOutcome};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

struct CountingTask(Arc<AtomicUsize>);

#[async_trait]
impl Task for CountingTask {
    async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn name(&self) -> &str {
        "tz-task"
    }
}

#[tokio::test]
async fn schedules_in_local_time_and_reconciles_the_dst_transition() {
    let scheduler = Scheduler::new();
    let starts = Arc::new(AtomicUsize::new(0));
    scheduler
        .schedule_builder()
        .timezone("Europe/Zurich")
        .daily()
        .at("02:30")
        .between("02:10", "02:50")
        .schedule(&scheduler, CountingTask(starts.clone()))
        .await
        .unwrap();

    // Spring moves from 01:59 CET to 03:00 CEST. There is no local 02:30.
    for hour in 0..=2 {
        let nonexistent = rf_scheduler::TimeZone::UTC
            .to_timestamp(jiff::civil::DateTime::new(2026, 3, 29, hour, 30, 0, 0).unwrap())
            .unwrap();
        assert!(scheduler.run_due_at(nonexistent).await.unwrap().is_empty());
    }
    // October's repeated local 02:30 owns two distinct UTC occurrences.
    for hour in 0..=1 {
        let repeated = rf_scheduler::TimeZone::UTC
            .to_timestamp(jiff::civil::DateTime::new(2026, 10, 25, hour, 30, 0, 0).unwrap())
            .unwrap();
        let runs = scheduler.run_due_at(repeated).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].scheduled_for, repeated);
        assert!(matches!(runs[0].outcome, TaskRunOutcome::Completed));
        assert!(scheduler.run_due_at(repeated).await.unwrap().is_empty());
    }
    assert_eq!(starts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn direct_schedule_uses_zone_rules() {
    let scheduler = Scheduler::new();
    let starts = Arc::new(AtomicUsize::new(0));
    let timezone = rf_scheduler::TimeZone::get("America/Los_Angeles").unwrap();
    scheduler
        .schedule_in("0 9 * * *", timezone, CountingTask(starts.clone()))
        .await
        .unwrap();

    assert!(scheduler
        .run_due_at(
            rf_scheduler::TimeZone::UTC
                .to_timestamp(jiff::civil::DateTime::new(2026, 12, 1, 9, 0, 0, 0).unwrap())
                .unwrap()
        )
        .await
        .unwrap()
        .is_empty());
    let winter = rf_scheduler::TimeZone::UTC
        .to_timestamp(jiff::civil::DateTime::new(2026, 12, 1, 17, 0, 34, 0).unwrap())
        .unwrap();
    let runs = scheduler.run_due_at(winter).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert!(matches!(runs[0].outcome, TaskRunOutcome::Completed));
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(scheduler
        .schedule_builder()
        .timezone("Europe/Imaginary")
        .daily()
        .schedule(&scheduler, CountingTask(starts))
        .await
        .is_err());
}
