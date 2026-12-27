use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use rf_validation::{
    rules::{database::SimpleUniqueRule, EmailRule, RegexRule, RequiredRule},
    validator::Rule,
};
use sea_orm::{ConnectionTrait, Database};
use serde_json::json;
use std::collections::HashMap;

fn benchmark_validation(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let context = HashMap::new();
    let required = RequiredRule;
    let email = EmailRule;
    let regex = RegexRule::new(r"^\w+\d+$").unwrap();
    let db = runtime.block_on(async {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE);
             INSERT INTO users (email) VALUES ('taken@example.com')",
        )
        .await
        .unwrap();
        db
    });
    let unique = SimpleUniqueRule::new(db, "users", "email");
    runtime.block_on(async {
        assert_eq!(
            unique.validate(&json!("taken@example.com"), &context).await,
            Err(unique.message())
        );
    });

    for (name, rule, input) in [
        (
            "validation/simple/required",
            &required as &dyn Rule,
            json!("test value"),
        ),
        ("validation/simple/email", &email, json!("user@example.com")),
        ("validation/complex/regex", &regex, json!("test123")),
        (
            "validation/complex/unique_database",
            &unique,
            json!("new@example.com"),
        ),
    ] {
        c.bench_function(name, |b| {
            b.to_async(&runtime).iter(|| async {
                rule.validate(black_box(&input), &context).await.unwrap();
            });
        });
    }

    let mut group = c.benchmark_group("validation/bulk");
    for count in [10, 100, 1000] {
        let values: Vec<_> = (0..count)
            .map(|index| json!(format!("user{index}@example.com")))
            .collect();
        group.throughput(Throughput::Elements(count));
        group.bench_function(BenchmarkId::new("email", count), |b| {
            b.to_async(&runtime).iter(|| async {
                for value in &values {
                    email.validate(black_box(value), &context).await.unwrap();
                }
            });
        });
    }
    group.finish();
}

criterion_group!(benches, benchmark_validation);
criterion_main!(benches);
