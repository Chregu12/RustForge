use async_trait::async_trait;
use rf_eloquent::{
    eager_loading_optimized::OptimizedEagerLoader, EagerLoadBuilder, EagerLoadError,
    EagerLoadRelation, EagerLoadResult, EagerLoadable, EagerLoader, RelationshipLoader,
    WithEagerLoad,
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder,
};
use std::{
    any::Any,
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

mod node {
    use sea_orm::entity::prelude::*;
    use std::collections::HashMap;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "rf_eager_nodes")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub parent_id: i32,
        #[sea_orm(ignore)]
        pub loaded: HashMap<String, Vec<Model>>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

impl EagerLoadable for node::Model {
    type PrimaryKey = i32;

    fn primary_key(&self) -> i32 {
        self.id
    }

    fn set_loaded_relation(&mut self, name: &str, rows: Box<dyn Any + Send + Sync>) {
        self.loaded
            .insert(name.into(), *rows.downcast::<Vec<Self>>().unwrap());
    }

    fn get_loaded_relation(&self, name: &str) -> Option<&(dyn Any + Send + Sync)> {
        Some(self.loaded.get(name)?)
    }
}

fn root(id: i32) -> node::Model {
    node::Model {
        id,
        parent_id: 0,
        loaded: HashMap::new(),
    }
}

pub(super) async fn exercise(db: &DatabaseConnection) {
    db.execute_unprepared(
        "CREATE TEMPORARY TABLE rf_eager_nodes (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL);
         INSERT INTO rf_eager_nodes VALUES (1,0),(2,0),(3,0),(4,0),(11,1),(12,1),(21,2),(41,4),
             (111,11),(211,21),(411,41);",
    ).await.unwrap();

    let mut plan = OptimizedEagerLoader::new(db)
        .with("children")
        .with_nested("children.children")
        .with_nested("children.children")
        .batch_size(2);
    plan.loaders_mut()
        .register_has_many::<node::Model, node::Entity>("children", node::Column::ParentId)
        .unwrap();
    let roots = || {
        node::Entity::find()
            .filter(node::Column::Id.lte(3))
            .order_by_desc(node::Column::Id)
    };
    let rows = plan.load_query(roots()).await.unwrap();
    assert_eq!(rows.iter().map(|n| n.id).collect::<Vec<_>>(), [3, 2, 1]);
    assert!(rows[0].loaded["children"].is_empty());
    let second = &rows[1].loaded["children"];
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].id, 21);
    assert_eq!(second[0].loaded["children"][0].id, 211);
    let first = &rows[2].loaded["children"];
    assert_eq!(first.len(), 2);
    for child in first {
        match child.id {
            11 => assert_eq!(child.loaded["children"][0].id, 111),
            12 => assert!(child.loaded["children"].is_empty()),
            _ => panic!("unexpected child in scoped relationship"),
        }
    }
    let metrics = plan.metrics();
    assert_eq!(metrics.relations_loaded, 2);
    assert_eq!(metrics.models_loaded, 3 + 3 + 2);
    assert_eq!(metrics.queries_executed, 1 + 2 + 2);
    plan.reset_metrics();
    let mut duplicates = [root(2), root(1), root(2)];
    plan.load_into(&mut duplicates).await.unwrap();
    assert_eq!(duplicates[0], rows[1]);
    assert_eq!(duplicates[0], duplicates[2]);
    assert_eq!(duplicates[1].loaded["children"].len(), 2);
    assert_eq!(plan.metrics().queries_executed, 1 + 2);

    plan.reset_metrics();
    assert!(plan
        .load_query(roots().filter(node::Column::Id.eq(-1)))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(plan.metrics().queries_executed, 1);
    assert_eq!(plan.metrics().relations_loaded, 0);
    let plain = EagerLoadBuilder::new(roots())
        .with("children.children")
        .all(plan.loaders_mut())
        .await
        .unwrap();
    assert_eq!(plain[1], rows[1]);
    assert_eq!(plan.load::<node::Model>().await.unwrap().len(), 11);

    // The second branch matches a different parent. The scope is applied
    // inside the foreign-key restriction even when it contains OR.
    plan.loaders_mut()
        .register_has_many_where::<node::Model, node::Entity>(
            "selected",
            node::Column::ParentId,
            sea_orm::Condition::any()
                .add(node::Column::Id.eq(12))
                .add(node::Column::Id.eq(41)),
        )
        .unwrap();
    let filtered = roots()
        .with_where("selected")
        .all(plan.loaders_mut())
        .await
        .unwrap();
    assert!(filtered[0].loaded["selected"].is_empty());
    assert!(filtered[1].loaded["selected"].is_empty());
    assert_eq!(filtered[2].loaded["selected"].len(), 1);
    assert_eq!(filtered[2].loaded["selected"][0].id, 12);
}

#[derive(Default)]
struct Activity {
    active: AtomicUsize,
    peak: AtomicUsize,
    calls: AtomicUsize,
}

enum Response {
    Valid,
    Unrequested,
    Failing,
}

struct Probe(Arc<Activity>, Response);

#[async_trait]
impl RelationshipLoader for Probe {
    type Parent = node::Model;
    type Related = node::Model;
    type ForeignKey = i32;

    async fn load_for_keys(
        &self,
        db: &DatabaseConnection,
        keys: &[i32],
    ) -> EagerLoadResult<Vec<node::Model>> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        let active = self.0.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.0.peak.fetch_max(active, Ordering::SeqCst);
        tokio::task::yield_now().await;
        self.0.active.fetch_sub(1, Ordering::SeqCst);
        match self.1 {
            Response::Failing => {
                db.execute_unprepared("SELECT id FROM missing_rf_eager_table")
                    .await?;
                panic!("a missing table must report an error")
            }
            Response::Unrequested => Ok(vec![node::Model {
                parent_id: keys[0] + 1,
                ..root(99)
            }]),
            Response::Valid => Ok(keys
                .iter()
                .map(|&parent_id| node::Model {
                    parent_id,
                    ..root(parent_id * 10)
                })
                .collect()),
        }
    }

    fn extract_foreign_key(&self, row: &node::Model) -> i32 {
        row.parent_id
    }

    fn map_parent_key(&self, key: &i32) -> i32 {
        *key
    }
}

#[tokio::test]
async fn bounded_parallelism_executes_all_siblings_once() {
    let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    for limit in [1, 2] {
        let state = Arc::new(Activity::default());
        let names = ["one", "two", "three"];
        let mut plan = OptimizedEagerLoader::new(&db)
            .with_parallel(&names)
            .with("two")
            .max_parallel_tasks(limit);
        for name in names {
            plan.loaders_mut()
                .register(name, Probe(state.clone(), Response::Valid))
                .unwrap();
        }
        let mut rows = [root(1), root(1)];
        plan.load_into(&mut rows).await.unwrap();
        assert_eq!(rows[0].loaded.len(), 3);
        assert_eq!(rows[0], rows[1]);
        assert_eq!(state.calls.load(Ordering::SeqCst), 3);
        assert_eq!(state.peak.load(Ordering::SeqCst), limit);
        assert_eq!(plan.metrics().models_loaded, 3);
        assert_eq!(
            plan.metrics().parallel_tasks,
            if limit == 1 { 0 } else { 3 }
        );
    }
}

#[tokio::test]
async fn invalid_paths_and_failed_batches_leave_the_callers_models_intact() {
    let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    let state = Arc::new(Activity::default());
    let mut loader = EagerLoader::new(db.clone());
    loader
        .register("valid", Probe(state.clone(), Response::Valid))
        .unwrap();
    loader
        .register("broken", Probe(state.clone(), Response::Failing))
        .unwrap();
    assert!(loader
        .register("valid", Probe(state.clone(), Response::Valid))
        .is_err());
    let mut rows = [root(1), root(2)];
    rows[0].loaded.insert("valid".into(), vec![root(73)]);
    let before = rows.clone();
    for path in [
        "valid.unknown",
        "valid..valid",
        " valid",
        "",
        &["valid"; 33].join("."),
    ] {
        assert!(loader
            .load(&mut rows, &[EagerLoadRelation::from_path(path)])
            .await
            .is_err());
    }
    assert_eq!(state.calls.load(Ordering::SeqCst), 0);
    let failure = loader
        .load(
            &mut rows,
            &[
                EagerLoadRelation::new("valid"),
                EagerLoadRelation::new("broken"),
            ],
        )
        .await;
    assert!(matches!(failure, Err(EagerLoadError::DatabaseError(_))));
    assert_eq!(state.calls.load(Ordering::SeqCst), 2);
    assert_eq!(rows, before);

    // The wrong row belongs to the second batch. Reject it before even
    // starting the nested query or the second batch.
    let mut plan = OptimizedEagerLoader::new(&db)
        .with("bad.valid")
        .batch_size(1);
    plan.loaders_mut()
        .register("bad", Probe(state.clone(), Response::Unrequested))
        .unwrap()
        .register("valid", Probe(state.clone(), Response::Valid))
        .unwrap();
    let err = plan.load_into(&mut rows).await.unwrap_err();
    assert!(err.to_string().contains("unrequested parent"));
    assert_eq!(state.calls.load(Ordering::SeqCst), 3);
    assert_eq!(rows, before);
}
