//! SQLx SQLite cases included in the explicit orm_benchmarks Criterion target.

use criterion::{black_box, BenchmarkId, Criterion, Throughput};
use sqlx::{sqlite::SqlitePoolOptions, Connection, QueryBuilder, SqliteConnection, SqlitePool};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

async fn fixture() -> SqlitePool {
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE users (
             id INTEGER PRIMARY KEY, indexed_key INTEGER NOT NULL, unindexed_key INTEGER NOT NULL
         );
         CREATE INDEX users_key_idx ON users(indexed_key);
         CREATE TABLE posts (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL);
         CREATE INDEX posts_user_idx ON posts(user_id);
         CREATE TABLE scratch (id INTEGER PRIMARY KEY, active INTEGER NOT NULL);
         WITH RECURSIVE ids(i) AS (
             VALUES (1) UNION ALL SELECT i + 1 FROM ids WHERE i < 1000
         ) INSERT INTO users SELECT i, i * 2, i * 2 FROM ids;
         INSERT INTO posts SELECT id, id FROM users;",
    )
    .execute(&db)
    .await
    .unwrap();
    db
}

fn benchmark_queries(c: &mut Criterion, runtime: &Runtime, db: &SqlitePool) {
    let mut group = c.benchmark_group("database/query_execution");
    group.bench_function("simple_select", |b| {
        b.to_async(runtime).iter(|| async {
            let rows: Vec<i64> =
                sqlx::query_scalar("SELECT id FROM users WHERE id <= ? ORDER BY id")
                    .bind(black_box(5))
                    .fetch_all(db)
                    .await
                    .unwrap();
            assert_eq!(rows, [1, 2, 3, 4, 5]);
        });
    });
    group.bench_function("complex_join", |b| {
        b.to_async(runtime).iter(|| async {
            let rows: Vec<(i64, i64)> = sqlx::query_as(
                "SELECT u.id, COUNT(p.id) FROM users u JOIN posts p ON p.user_id = u.id
                 WHERE u.id <= ? GROUP BY u.id ORDER BY u.id",
            )
            .bind(black_box(5))
            .fetch_all(db)
            .await
            .unwrap();
            assert_eq!(rows, [(1, 1), (2, 1), (3, 1), (4, 1), (5, 1)]);
        });
    });
    group.bench_function("aggregation", |b| {
        b.to_async(runtime).iter(|| async {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
                .fetch_one(db)
                .await
                .unwrap();
            assert_eq!(black_box(count), 1000);
        });
    });
    group.finish();

    let mut group = c.benchmark_group("database/index_performance");
    for (label, query) in [
        (
            "indexed_lookup",
            "SELECT id FROM users WHERE indexed_key = ?",
        ),
        (
            "non_indexed_lookup",
            "SELECT id FROM users WHERE unindexed_key = ?",
        ),
    ] {
        group.bench_function(label, |b| {
            b.to_async(runtime).iter(|| async {
                let id: i64 = sqlx::query_scalar(query)
                    .bind(black_box(1000))
                    .fetch_one(db)
                    .await
                    .unwrap();
                assert_eq!(id, 500);
            });
        });
    }
    group.finish();
}

async fn insert_rows(db: &SqlitePool, count: usize) -> u64 {
    let mut inserted = 0;
    for start in (1..=count).step_by(200) {
        let end = (start + 199).min(count);
        let mut statement = QueryBuilder::new("INSERT INTO scratch (id, active) ");
        statement.push_values(start..=end, |mut row, id| {
            row.push_bind(id as i64).push_bind(true);
        });
        inserted += statement.build().execute(db).await.unwrap().rows_affected();
    }
    inserted
}

async fn clear_scratch(db: &SqlitePool) -> u64 {
    sqlx::query("DELETE FROM scratch")
        .execute(db)
        .await
        .unwrap()
        .rows_affected()
}

fn benchmark_writes(c: &mut Criterion, runtime: &Runtime, db: &SqlitePool) {
    let mut group = c.benchmark_group("database/bulk_operations");
    for count in [10, 100, 1000] {
        group.throughput(Throughput::Elements(count as u64));
        group.bench_function(BenchmarkId::new("bulk_insert", count), |b| {
            b.to_async(runtime).iter_custom(|iterations| async move {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iterations {
                    let start = Instant::now();
                    let inserted = insert_rows(db, count).await;
                    elapsed += start.elapsed();

                    assert_eq!(inserted, count as u64);
                    assert_eq!(clear_scratch(db).await, inserted);
                }
                elapsed
            });
        });
        group.bench_function(BenchmarkId::new("bulk_update", count), |b| {
            assert_eq!(runtime.block_on(insert_rows(db, count)), count as u64);
            b.to_async(runtime).iter(|| async {
                let result = sqlx::query("UPDATE scratch SET active = NOT active")
                    .execute(db)
                    .await
                    .unwrap();
                assert_eq!(result.rows_affected(), count as u64);
            });
            assert_eq!(runtime.block_on(clear_scratch(db)), count as u64);
        });
    }
    group.finish();

    let mut group = c.benchmark_group("database/transactions");
    for (label, commit) in [("begin_commit", true), ("begin_rollback", false)] {
        group.bench_function(label, |b| {
            b.to_async(runtime).iter_custom(|iterations| async move {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iterations {
                    let start = Instant::now();
                    let mut tx = db.begin().await.unwrap();
                    let result = sqlx::query("INSERT INTO scratch VALUES (1, true)")
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                    if commit {
                        tx.commit().await.unwrap();
                    } else {
                        tx.rollback().await.unwrap();
                    }
                    elapsed += start.elapsed();

                    assert_eq!(result.rows_affected(), 1);
                    assert_eq!(clear_scratch(db).await, u64::from(commit));
                }
                elapsed
            });
        });
    }
    group.finish();

    c.bench_function("database/migrations/apply_migration", |b| {
        b.to_async(runtime).iter_custom(|iterations| async move {
            let mut elapsed = Duration::ZERO;
            for _ in 0..iterations {
                let start = Instant::now();
                let mut tx = db.begin().await.unwrap();
                sqlx::raw_sql(
                    "CREATE TABLE migration_items (id INTEGER PRIMARY KEY, name TEXT);
                     CREATE INDEX migration_items_name_idx ON migration_items(name);",
                )
                .execute(&mut *tx)
                .await
                .unwrap();
                tx.commit().await.unwrap();
                elapsed += start.elapsed();

                let objects: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM sqlite_schema
                     WHERE name IN ('migration_items', 'migration_items_name_idx')",
                )
                .fetch_one(db)
                .await
                .unwrap();
                assert_eq!(objects, 2);
                sqlx::query("DROP TABLE migration_items")
                    .execute(db)
                    .await
                    .unwrap();
            }
            elapsed
        });
    });
}

fn benchmark_connections(c: &mut Criterion, runtime: &Runtime) {
    c.bench_function("database/connections/sqlite_in_memory", |b| {
        b.to_async(runtime).iter_custom(|iterations| async move {
            let mut elapsed = Duration::ZERO;
            for _ in 0..iterations {
                let start = Instant::now();
                let connection = SqliteConnection::connect("sqlite::memory:").await.unwrap();
                elapsed += start.elapsed();
                connection.close().await.unwrap();
            }
            elapsed
        });
    });

    let pool = runtime
        .block_on(
            SqlitePoolOptions::new()
                .max_connections(4)
                .min_connections(4)
                .connect("sqlite::memory:"),
        )
        .unwrap();
    c.bench_function("database/connection_pool/acquire_release", |b| {
        b.to_async(runtime).iter(|| async {
            let connection = pool.acquire().await.unwrap();
            drop(black_box(connection));
        });
    });
    c.bench_function("database/connection_pool/concurrent_queries", |b| {
        b.to_async(runtime).iter(|| async {
            let result: (i64, i64, i64) = tokio::try_join!(
                sqlx::query_scalar("SELECT ? + 10")
                    .bind(11)
                    .fetch_one(&pool),
                sqlx::query_scalar("SELECT ? + 20")
                    .bind(22)
                    .fetch_one(&pool),
                sqlx::query_scalar("SELECT ? + 30")
                    .bind(33)
                    .fetch_one(&pool),
            )
            .unwrap();
            assert_eq!(result, (21, 42, 63));
        });
    });
}

pub(super) fn benchmark_database(c: &mut Criterion, runtime: &Runtime) {
    let db = runtime.block_on(fixture());
    benchmark_queries(c, runtime, &db);
    benchmark_writes(c, runtime, &db);
    benchmark_connections(c, runtime);
}
