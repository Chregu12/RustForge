//! RustForge ORM reads, relation loading, and writes against in-memory SQLite.

mod database_benchmarks;

use criterion::{
    black_box, criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput,
};
use rf_orm::{eager_load, Collection, Model, RelationshipHelpers, Transaction};
use sea_orm::{
    sea_query::Expr, ColumnTrait, ConnectOptions, ConnectionTrait, Database, DatabaseConnection,
    DbErr, EntityTrait, QueryFilter, QueryOrder, Schema, Set,
};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

const USERS: usize = 100;
const POSTS_PER_USER: usize = 2;
const INSERT_CHUNK: usize = 200;

mod user {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "users")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
        pub name: String,
        pub email: String,
        pub active: bool,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(has_many = "super::post::Entity")]
        Posts,
    }

    impl Related<super::post::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Posts.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

mod post {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "posts")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
        pub user_id: i64,
        pub title: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::user::Entity",
            from = "Column::UserId",
            to = "super::user::Column::Id"
        )]
        User,
    }

    impl Related<super::user::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::User.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

fn users(count: usize) -> Vec<user::Model> {
    (1..=count)
        .map(|id| {
            let domain = if id.is_multiple_of(2) {
                "example.com"
            } else {
                "example.org"
            };
            user::Model {
                id: id as i64,
                name: format!("User {id}"),
                email: format!("user{id}@{domain}"),
                active: true,
            }
        })
        .collect()
}

async fn insert_users(db: &impl ConnectionTrait, users: &[user::Model]) -> Result<u64, DbErr> {
    let mut inserted = 0;
    for batch in users.chunks(INSERT_CHUNK) {
        inserted +=
            user::Entity::insert_many(batch.iter().cloned().map(|user| user::ActiveModel {
                id: Set(user.id),
                name: Set(user.name),
                email: Set(user.email),
                active: Set(user.active),
            }))
            .exec_without_returning(db)
            .await?;
    }
    Ok(inserted)
}

async fn sqlite() -> DatabaseConnection {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options).await.unwrap();
    let backend = db.get_database_backend();
    let schema = Schema::new(backend);
    for table in [
        schema.create_table_from_entity(user::Entity),
        schema.create_table_from_entity(post::Entity),
    ] {
        db.execute_raw(backend.build(&table)).await.unwrap();
    }
    db.execute_unprepared("CREATE INDEX posts_user_id_idx ON posts(user_id)")
        .await
        .unwrap();
    db
}

async fn seed_relations(db: &DatabaseConnection) {
    assert_eq!(insert_users(db, &users(USERS)).await.unwrap(), USERS as u64);
    let posts = (1..=USERS).flat_map(|user_id| {
        (0..POSTS_PER_USER).map(move |offset| {
            let id = (user_id - 1) * POSTS_PER_USER + offset + 1;
            post::ActiveModel {
                id: Set(id as i64),
                user_id: Set(user_id as i64),
                title: Set(format!("Post {id}")),
            }
        })
    });
    assert_eq!(
        post::Entity::insert_many(posts)
            .exec_without_returning(db)
            .await
            .unwrap(),
        (USERS * POSTS_PER_USER) as u64
    );
}

async fn all_users(db: &DatabaseConnection) -> Vec<user::Model> {
    user::Entity::query(db.clone())
        .order_by_asc(user::Column::Id)
        .get()
        .await
        .unwrap()
}

fn verify_relations(rows: &[(user::Model, Vec<post::Model>)]) {
    assert_eq!(rows.len(), USERS);
    for (user, posts) in rows {
        assert_eq!(posts.len(), POSTS_PER_USER);
        assert!(posts.iter().all(|post| post.user_id == user.id));
    }
}

fn benchmark_reads(c: &mut Criterion, runtime: &Runtime) {
    let db = runtime.block_on(sqlite());
    runtime.block_on(seed_relations(&db));

    c.bench_function("orm/single_fetch", |b| {
        b.to_async(runtime).iter(|| async {
            let user = user::Entity::query(db.clone())
                .where_eq(user::Column::Id, black_box(1))
                .first_or_fail()
                .await
                .unwrap();
            assert_eq!(user.name, "User 1");
            black_box(user);
        });
    });

    c.bench_function("orm/n_plus_1_queries", |b| {
        b.to_async(runtime).iter(|| async {
            let mut result = Vec::with_capacity(USERS);
            for user in all_users(&db).await {
                let posts = user.load_has_many::<post::Entity>(&db).await.unwrap();
                result.push((user, posts));
            }
            verify_relations(&result);
            black_box(result);
        });
    });

    c.bench_function("orm/eager_loading", |b| {
        b.to_async(runtime).iter(|| async {
            let result = eager_load::<user::Entity, post::Entity>(all_users(&db).await, &db)
                .await
                .unwrap();
            verify_relations(&result);
            black_box(result);
        });
    });

    let mut group = c.benchmark_group("orm/query_builder");
    group.bench_function("simple_where", |b| {
        b.to_async(runtime).iter(|| async {
            let rows = user::Entity::query(db.clone())
                .where_lte(user::Column::Id, black_box(10))
                .get()
                .await
                .unwrap();
            assert_eq!(rows.len(), 10);
            black_box(rows);
        });
    });
    group.bench_function("complex_query", |b| {
        b.to_async(runtime).iter(|| async {
            let rows = user::Entity::query(db.clone())
                .where_eq(user::Column::Active, true)
                .where_like(user::Column::Email, "%@example.com")
                .where_gt(user::Column::Id, 20)
                .order_by_desc(user::Column::Id)
                .limit(10)
                .get()
                .await
                .unwrap();
            assert_eq!(rows.len(), 10);
            assert_eq!(rows[0].id, USERS as i64);
            black_box(rows);
        });
    });
    group.bench_function("join_query", |b| {
        b.to_async(runtime).iter(|| async {
            let rows = post::Entity::find()
                .inner_join(user::Entity)
                .filter(user::Column::Id.lte(black_box(10)))
                .order_by_asc(post::Column::Id)
                .all(&db)
                .await
                .unwrap();
            assert_eq!(rows.len(), 10 * POSTS_PER_USER);
            black_box(rows);
        });
    });
    group.bench_function("aggregation", |b| {
        b.to_async(runtime).iter(|| async {
            let count = user::Entity::query(db.clone()).count().await.unwrap();
            assert_eq!(black_box(count), USERS as u64);
        });
    });
    group.finish();
}

fn benchmark_writes(c: &mut Criterion, runtime: &Runtime) {
    for operation in ["bulk_insert", "bulk_update"] {
        let mut group = c.benchmark_group(format!("orm/{operation}"));
        for count in [100, 1000, 10_000] {
            group.throughput(Throughput::Elements(count as u64));
            group.bench_with_input(BenchmarkId::from_parameter(count), &count, |b, &count| {
                let db = runtime.block_on(sqlite());
                let batch = users(count);
                if operation == "bulk_update" {
                    assert_eq!(
                        runtime.block_on(insert_users(&db, &batch)).unwrap(),
                        count as u64
                    );
                }

                b.to_async(runtime).iter_custom(|iterations| {
                    let (db, batch) = (&db, &batch);
                    async move {
                        let mut elapsed = Duration::ZERO;
                        let mut active = user::Entity::query(db.clone())
                            .where_eq(user::Column::Id, 1)
                            .first()
                            .await
                            .unwrap()
                            .is_some_and(|row| row.active);
                        for _ in 0..iterations {
                            let start = Instant::now();
                            let affected = if operation == "bulk_update" {
                                active = !active;
                                user::Entity::update_many()
                                    .col_expr(user::Column::Active, Expr::val(active))
                                    .exec(db)
                                    .await
                                    .unwrap()
                                    .rows_affected
                            } else {
                                insert_users(db, batch).await.unwrap()
                            };
                            elapsed += start.elapsed();

                            assert_eq!(affected, count as u64);
                            if operation == "bulk_update" {
                                let updated = user::Entity::query(db.clone())
                                    .where_eq(user::Column::Active, active)
                                    .count()
                                    .await
                                    .unwrap();
                                assert_eq!(updated, affected);
                            } else {
                                assert_eq!(
                                    user::Entity::delete_many()
                                        .exec(db)
                                        .await
                                        .unwrap()
                                        .rows_affected,
                                    affected
                                );
                            }
                        }
                        elapsed
                    }
                });
            });
        }
        group.finish();
    }

    let db = runtime.block_on(sqlite());
    c.bench_function("orm/transaction", |b| {
        let row = users(1);
        b.to_async(runtime).iter_custom(|iterations| {
            let (db, row) = (&db, &row);
            async move {
                let mut elapsed = Duration::ZERO;
                for _ in 0..iterations {
                    let start = Instant::now();
                    let tx = Transaction::begin(db).await.unwrap();
                    let inserted = insert_users(&tx, row).await.unwrap();
                    tx.commit().await.unwrap();
                    elapsed += start.elapsed();

                    assert_eq!(inserted, 1);
                    assert_eq!(
                        user::Entity::delete_by_id(1)
                            .exec(db)
                            .await
                            .unwrap()
                            .rows_affected,
                        1
                    );
                }
                elapsed
            }
        });
    });
}

fn benchmark_collection_operations(c: &mut Criterion) {
    let mut group = c.benchmark_group("orm/collection");
    let batch = users(1000);
    group.throughput(Throughput::Elements(batch.len() as u64));

    group.bench_function("map", |b| {
        b.iter_batched(
            || Collection::new(batch.clone()),
            |users| {
                let emails = users.map(|user| user.email);
                assert_eq!(emails.count(), batch.len());
                black_box(emails)
            },
            BatchSize::LargeInput,
        );
    });
    group.bench_function("filter", |b| {
        b.iter_batched(
            || Collection::new(batch.clone()),
            |users| {
                let even = users.filter(|user| user.id % 2 == 0);
                assert_eq!(even.count(), batch.len() / 2);
                black_box(even)
            },
            BatchSize::LargeInput,
        );
    });
    group.bench_function("group_by", |b| {
        b.iter_batched(
            || Collection::new(batch.clone()),
            |users| {
                let by_domain =
                    users.group_by(|user| user.email.split_once('@').unwrap().1.to_owned());
                assert_eq!(by_domain.len(), 2);
                assert_eq!(by_domain["example.com"].count(), batch.len() / 2);
                assert_eq!(by_domain["example.org"].count(), batch.len() / 2);
                black_box(by_domain)
            },
            BatchSize::LargeInput,
        );
    });
    group.finish();
}

fn benchmark_orm(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    benchmark_reads(c, &runtime);
    benchmark_writes(c, &runtime);
    benchmark_collection_operations(c);
    database_benchmarks::benchmark_database(c, &runtime);
}

criterion_group!(benches, benchmark_orm);
criterion_main!(benches);
