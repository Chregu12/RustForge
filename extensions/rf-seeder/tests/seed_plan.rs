use async_trait::async_trait;
use rf_seeder::{ContextSeeder, ContextSeeders, Seeder, SeederError, SeederRunner};
use std::sync::{Arc, Mutex};

struct Step {
    name: &'static str,
    depends_on: Vec<&'static str>,
}

#[async_trait]
impl ContextSeeder<Mutex<Vec<String>>> for Step {
    async fn run(&self, context: &Mutex<Vec<String>>) -> Result<(), SeederError> {
        context.lock().unwrap().push(self.name.into());
        Ok(())
    }

    fn name(&self) -> &str {
        self.name
    }

    fn depends_on(&self) -> Vec<&str> {
        self.depends_on.clone()
    }
}

struct LegacyStep {
    step: Step,
    events: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Seeder for LegacyStep {
    async fn run(&self) -> Result<(), SeederError> {
        self.step.run(&self.events).await
    }

    fn name(&self) -> &str {
        self.step.name
    }

    fn depends_on(&self) -> Vec<&str> {
        self.step.depends_on.clone()
    }
}

#[tokio::test]
async fn context_seeders_run_shared_dependencies_once_and_can_retry_whole_transaction() {
    let mut seeders = ContextSeeders::new();
    seeders
        .register(Step {
            name: "a",
            depends_on: vec!["b", "c"],
        })
        .register(Step {
            name: "b",
            depends_on: vec!["d"],
        })
        .register(Step {
            name: "c",
            depends_on: vec!["d"],
        })
        .register(Step {
            name: "d",
            depends_on: vec![],
        });
    let first_context = Mutex::new(Vec::new());
    let names = seeders.run_selected(&first_context, ["a"]).await.unwrap();
    assert_eq!(names, ["d", "b", "c", "a"]);
    assert_eq!(*first_context.lock().unwrap(), names);

    let retry = Mutex::new(Vec::new());
    assert_eq!(seeders.run_all(&retry).await.unwrap(), names);
    assert_eq!(*retry.lock().unwrap(), names);
}

#[tokio::test]
async fn cyclic_or_missing_seeders_are_rejected_before_side_effects() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut seeders = SeederRunner::new();
    for (name, depends_on) in [
        ("independent", vec![]),
        ("cycle_a", vec!["cycle_b"]),
        ("cycle_b", vec!["cycle_a"]),
    ] {
        seeders.register(LegacyStep {
            step: Step { name, depends_on },
            events: events.clone(),
        });
    }
    let cycle = seeders
        .run_selected(["independent", "cycle_a"])
        .await
        .unwrap_err();
    assert!(cycle.to_string().contains("dependency cycle"));
    assert!(events.lock().unwrap().is_empty());
    let missing = seeders
        .run_selected(["independent", "unregistered"])
        .await
        .unwrap_err();
    assert!(missing.to_string().contains("unregistered"));
    assert!(events.lock().unwrap().is_empty());

    seeders.run_seeder("independent").await.unwrap();
    seeders.run_seeder("independent").await.unwrap();
    assert_eq!(*events.lock().unwrap(), ["independent"]);
}
