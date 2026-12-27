#![cfg(all(feature = "eloquent", feature = "database"))]

use rf_eloquent::{EagerLoadable, EagerLoader};
use rf_queue::{
    models::ModelReferences, Job, JobHandler, JobMetadata, MemoryQueue, Queue, QueueError,
    WorkOutcome, Worker,
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, Database, DatabaseConnection, EntityTrait, QueryFilter,
};
use serde::{Deserialize, Serialize};
use std::{any::Any, collections::HashMap, sync::Arc};

mod invoice {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "invoices")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub tenant: i32,
        pub name: String,
    }

    #[derive(Clone, Copy, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

mod item {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "invoice_items")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub invoice_id: i32,
        pub visible: bool,
    }

    #[derive(Clone, Copy, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

struct Hydrated {
    row: invoice::Model,
    relations: HashMap<String, Box<dyn Any + Send + Sync>>,
}

impl EagerLoadable for Hydrated {
    type PrimaryKey = i32;

    fn primary_key(&self) -> i32 {
        self.row.id
    }

    fn set_loaded_relation(&mut self, name: &str, data: Box<dyn Any + Send + Sync>) {
        self.relations.insert(name.to_owned(), data);
    }

    fn get_loaded_relation(&self, name: &str) -> Option<&(dyn Any + Send + Sync)> {
        self.relations.get(name).map(Box::as_ref)
    }
}

fn hydrate(row: invoice::Model) -> Hydrated {
    Hydrated {
        row,
        relations: HashMap::new(),
    }
}

fn loader(db: DatabaseConnection) -> EagerLoader {
    let mut loader = EagerLoader::new(db);
    loader
        .register_has_many_where::<Hydrated, item::Entity>(
            "items",
            item::Column::InvoiceId,
            item::Column::Visible.eq(true),
        )
        .unwrap();
    loader
}

#[derive(Clone, Serialize, Deserialize, Job)]
#[job(without_relations = [invoices], delete_when_missing_models = true)]
struct CleanJob {
    #[serde(rename = "references")]
    invoices: ModelReferences<i32>,
}

#[rf_queue::async_trait::async_trait]
impl JobHandler for CleanJob {
    async fn handle(&self) -> Result<(), QueueError> {
        unreachable!("test registers a handler with a database")
    }
}

#[derive(Serialize, Deserialize, Job)]
struct FullJob {
    invoices: ModelReferences<i32>,
}

#[rf_queue::async_trait::async_trait]
impl JobHandler for FullJob {
    async fn handle(&self) -> Result<(), QueueError> {
        unreachable!("test registers a handler with a database")
    }
}

async fn restore(
    references: ModelReferences<i32>,
    db: DatabaseConnection,
    allowed: &[&str],
) -> Result<Vec<Hydrated>, QueueError> {
    let loader = loader(db);
    let scope = invoice::Entity::find().filter(invoice::Column::Tenant.eq(7));
    Ok(references.restore(scope, &loader, allowed, hydrate).await?)
}

#[tokio::test]
async fn worker_restores_fresh_scoped_models_and_acknowledges_configured_missing_rows() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    for statement in [
        "CREATE TABLE invoices (id INTEGER PRIMARY KEY, tenant INTEGER NOT NULL, name TEXT NOT NULL)",
        "CREATE TABLE invoice_items (id INTEGER PRIMARY KEY, invoice_id INTEGER NOT NULL, visible BOOLEAN NOT NULL)",
        "INSERT INTO invoices VALUES (1, 7, 'draft'), (2, 7, 'delete-me')",
        "INSERT INTO invoice_items VALUES (1, 1, true), (2, 1, false)",
    ] {
        db.execute_unprepared(statement).await.unwrap();
    }

    let mut upstream = hydrate(
        invoice::Entity::find_by_id(1)
            .one(&db)
            .await
            .unwrap()
            .unwrap(),
    );
    upstream.set_loaded_relation("items", Box::new(vec![1]));
    let loaded = ModelReferences::capture(&[upstream], |row| row.row.id, |_| vec!["items".into()]);
    let gone = hydrate(
        invoice::Entity::find_by_id(2)
            .one(&db)
            .await
            .unwrap()
            .unwrap(),
    );
    let gone = ModelReferences::capture(&[gone], |row| row.row.id, |_| Vec::new());

    let snapshot = JobMetadata::new(&CleanJob {
        invoices: loaded.clone(),
    })
    .unwrap();
    let wire: serde_json::Value = serde_json::from_slice(&snapshot.data).unwrap();
    assert_eq!(
        wire["references"]["models"][0],
        serde_json::json!({"id": 1})
    );
    let producer: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    CleanJob {
        invoices: loaded.clone(),
    }
    .dispatch(&producer)
    .await
    .unwrap();
    FullJob { invoices: loaded }
        .dispatch(&producer)
        .await
        .unwrap();
    CleanJob {
        invoices: gone.clone(),
    }
    .dispatch(&producer)
    .await
    .unwrap();
    FullJob { invoices: gone }
        .dispatch(&producer)
        .await
        .unwrap();
    db.execute_unprepared("DELETE FROM invoices WHERE id = 2")
        .await
        .unwrap();
    db.execute_unprepared("UPDATE invoices SET name = 'sent' WHERE id = 1")
        .await
        .unwrap();
    db.execute_unprepared("INSERT INTO invoice_items VALUES (3, 1, true)")
        .await
        .unwrap();

    let worker = Worker::new(producer.clone())
        .handle::<CleanJob>({
            let db = db.clone();
            move |job| {
                let db = db.clone();
                Box::pin(async move {
                    let rows = restore(job.invoices, db, &[]).await?;
                    assert_eq!(rows[0].row.name, "sent");
                    assert!(rows[0].get_loaded_relation("items").is_none());
                    Ok(())
                })
            }
        })
        .handle::<FullJob>(move |job| {
            let db = db.clone();
            Box::pin(async move {
                let rows = restore(job.invoices, db, &["items"]).await?;
                assert_eq!(rows[0].row.name, "sent");
                let items = rows[0]
                    .get_loaded_relation("items")
                    .unwrap()
                    .downcast_ref::<Vec<item::Model>>()
                    .unwrap();
                let mut ids: Vec<_> = items.iter().map(|row| row.id).collect();
                ids.sort_unstable();
                assert_eq!(ids, [1, 3]);
                Ok(())
            })
        });

    for expected in [
        WorkOutcome::Completed,
        WorkOutcome::Completed,
        WorkOutcome::Completed,
        WorkOutcome::Failed,
    ] {
        assert_eq!(worker.work_once_outcome().await.unwrap(), Some(expected));
    }
    assert_eq!(worker.work_once_outcome().await.unwrap(), None);
    let failed = producer.failed().await.unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].attempts, 1);
    assert_eq!(
        failed[0].last_error.as_deref(),
        Some("A referenced model is missing or inaccessible")
    );
}
