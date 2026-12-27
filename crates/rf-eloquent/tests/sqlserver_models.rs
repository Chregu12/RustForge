#![cfg(feature = "sqlserver")]

use futures::FutureExt;
use rf_eloquent::sqlserver::{
    SqlServerModel, SqlServerModelError, SqlServerPivot, SqlServerRepository,
};
use rf_orm::{
    sqlserver::{SqlServerMigration, SqlServerMigrationError, SqlServerMigrator},
    DB,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    panic::AssertUnwindSafe,
    sync::atomic::{AtomicBool, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Deserialize)]
struct Parent {
    id: i64,
    label: String,
}

impl SqlServerModel for Parent {
    type Id = i64;
    const SCHEMA: &'static str = "dbo";
    const TABLE: &'static str = "parents";
    const COLUMNS: &'static [&'static str] = &["id", "label"];
    fn id(&self) -> i64 {
        self.id
    }
}

#[derive(Debug, Deserialize)]
struct Child {
    id: i64,
    parent_id: i64,
    label: Option<String>,
}

impl SqlServerModel for Child {
    type Id = i64;
    const SCHEMA: &'static str = "dbo";
    const TABLE: &'static str = "children";
    const COLUMNS: &'static [&'static str] = &["id", "parent_id", "label"];
    fn id(&self) -> i64 {
        self.id
    }
}

fn model_error(error: SqlServerModelError) -> String {
    error.to_string()
}

fn transaction_detail(error: SqlServerMigrationError) -> String {
    match error {
        SqlServerMigrationError::Transaction(failure) => failure.into_detail(),
        other => panic!("expected a migration transaction error, received {other}"),
    }
}

#[tokio::test]
#[ignore = "requires a disposable SQL Server database with strict TLS in RF_ORM_TEST_SQLSERVER_CONNECTION"]
async fn sqlserver_typed_models_migrations_and_savepoints() {
    let connection = std::env::var("RF_ORM_TEST_SQLSERVER_CONNECTION").unwrap();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = format!("rf_models_{}_{stamp}", std::process::id());
    DB::register_connection(&schema, &format!("sqlserver:{connection}")).unwrap();
    let created = AtomicBool::new(false);
    let outcome = AssertUnwindSafe(DB::using(&schema, || async {
        let rows = DB::select_from_write_connection("SELECT DB_NAME() AS name", &[])?;
        let database = rows[0]["name"].as_str().unwrap();
        SqlServerMigrator::new(database, &schema, "history", &[])?;
        DB::statement(&format!("CREATE SCHEMA [{schema}]"))?;
        created.store(true, Ordering::Relaxed);
        exercise_fixture(database, &schema, &connection)
            .await
            .map_err(|error| error.to_string())
    }))
    .catch_unwind()
    .await;
    let cleanup = DB::using(&schema, || async {
        if !created.load(Ordering::Relaxed) {
            return Ok(());
        }
        DB::statement(&format!(
            "DROP TABLE IF EXISTS [{schema}].[links];
             DROP TABLE IF EXISTS [{schema}].[children];
             DROP TABLE IF EXISTS [{schema}].[parents];
             DROP TABLE IF EXISTS [{schema}].[history];
             DROP SCHEMA [{schema}];"
        ))?;
        Ok::<_, String>(())
    })
    .await;
    let unregister = DB::unregister_connection(&schema);
    cleanup.expect("clean up the generated model fixture schema");
    unregister.expect("close the generated model fixture connection");
    match outcome {
        Ok(result) => result.unwrap(),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

async fn exercise_fixture(
    database: &str,
    schema: &str,
    connection: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let parents_up = format!(
        "CREATE TABLE [{schema}].[parents] (
        id BIGINT IDENTITY PRIMARY KEY, label NVARCHAR(150) NOT NULL UNIQUE
    )"
    );
    let parents_down = format!("DROP TABLE [{schema}].[parents]");
    let children_up = format!("CREATE TABLE [{schema}].[children] (
        id BIGINT IDENTITY PRIMARY KEY, parent_id BIGINT NOT NULL REFERENCES [{schema}].[parents](id),
        label NVARCHAR(150) NULL
    )");
    let links_up = format!(
        "CREATE TABLE [{schema}].[links] (parent_id BIGINT NOT NULL REFERENCES [{schema}].[parents](id),
         child_id BIGINT NOT NULL REFERENCES [{schema}].[children](id), PRIMARY KEY(parent_id, child_id))"
    );
    let links_down = format!("DROP TABLE [{schema}].[links]");
    let children_down = format!("DROP TABLE [{schema}].[children]");
    let initial = SqlServerMigration {
        id: "001_parents",
        up: &[&parents_up],
        down: &[&parents_down],
    };
    let related = SqlServerMigration {
        id: "002_children",
        up: &[&children_up, &links_up],
        down: &[&links_down, &children_down],
    };
    let invalid = SqlServerMigration {
        id: "003_invalid",
        up: &["THROW 51000, 'synthetic migration failure', 1"],
        down: &["SELECT 1"],
    };
    let broken = [initial, related, invalid];
    let error = SqlServerMigrator::new(database, schema, "history", &broken)?
        .migrate()
        .await
        .expect_err("the deliberate migration failure must roll back its batch");
    assert!(transaction_detail(error).contains("synthetic migration failure"));
    for table in ["parents", "children", "links", "history"] {
        assert!(DB::sqlserver_columns(schema, table)?.is_empty());
    }
    let first_plan = [initial];
    let migrator = SqlServerMigrator::new(database, schema, "history", &first_plan)?;
    assert_eq!(migrator.migrate().await?[0].batch, 1);
    let complete = [initial, related];
    let migrator = SqlServerMigrator::new(database, schema, "history", &complete)?;
    assert_eq!(migrator.migrate().await?[0].batch, 2);
    assert!(migrator.migrate().await?.is_empty());
    let reopened = format!("{schema}_reopened");
    DB::register_connection(&reopened, &format!("sqlserver:{connection}"))?;
    let history = DB::using(&reopened, || async {
        migrator.history().await.map_err(|error| error.to_string())
    })
    .await;
    DB::unregister_connection(&reopened)?;
    assert_eq!(history?.len(), 2);
    let changed = SqlServerMigration {
        down: &["SELECT 1"],
        ..initial
    };
    assert!(transaction_detail(
        SqlServerMigrator::new(database, schema, "history", &[changed, related])?
            .history()
            .await
            .unwrap_err()
    )
    .contains("diverged"));

    let parents = SqlServerRepository::<Parent>::in_schema(schema).map_err(model_error)?;
    let children = SqlServerRepository::<Child>::in_schema(schema).map_err(model_error)?;
    let label = "Zürich'); SELECT 1; --";
    let parent = parents
        .create(json!({"label":label}))
        .map_err(model_error)?;
    assert_eq!(parent.label, label);
    assert!(matches!(
        parents.create(json!({"label":label})),
        Err(SqlServerModelError::Driver(_))
    ));
    let child = children
        .create(json!({"parent_id":parent.id, "label":null}))
        .map_err(model_error)?;
    assert!(child.label.is_none());
    assert_eq!(
        children
            .has_many(&parent, "parent_id")
            .map_err(model_error)?
            .len(),
        1
    );
    assert_eq!(
        children
            .has_one(&parent, "parent_id")
            .map_err(model_error)?
            .unwrap()
            .id,
        child.id
    );
    assert_eq!(
        parents
            .belongs_to(Some(child.parent_id))
            .map_err(model_error)?
            .unwrap()
            .label,
        label
    );

    DB::update(
        &format!("INSERT INTO [{schema}].[links] (parent_id, child_id) VALUES (?, ?)"),
        &[parent.id.into(), child.id.into()],
    )?;
    let linked = children
        .belongs_to_many(
            &parent,
            SqlServerPivot {
                schema,
                table: "links",
                parent_key: "parent_id",
                related_key: "child_id",
            },
        )
        .map_err(model_error)?;
    assert_eq!(linked[0].id, child.id);
    DB::delete(
        &format!("DELETE FROM [{schema}].[links] WHERE parent_id = ? AND child_id = ?"),
        &[parent.id.into(), child.id.into()],
    )?;

    DB::transaction(|| async {
        let updated = children
            .update(child.id, json!({"label":"kept"}))
            .map_err(model_error)?;
        assert_eq!(updated.unwrap().label.as_deref(), Some("kept"));
        let failure: Result<(), String> = DB::savepoint(|| async {
            assert!(children.delete(child.id).map_err(model_error)?.is_some());
            Err("undo child deletion".into())
        })
        .await;
        assert_eq!(failure.unwrap_err(), "undo child deletion");
        assert_eq!(
            children
                .find(child.id)
                .map_err(model_error)?
                .unwrap()
                .label
                .as_deref(),
            Some("kept")
        );
        Ok::<_, String>(())
    })
    .await?;
    assert_eq!(
        children.delete(child.id).map_err(model_error)?.unwrap().id,
        child.id
    );
    assert!(children.delete(child.id).map_err(model_error)?.is_none());
    assert_eq!(
        parents.delete(parent.id).map_err(model_error)?.unwrap().id,
        parent.id
    );

    assert_eq!(migrator.rollback_last_batch().await?[0].id, "002_children");
    assert!(DB::sqlserver_columns(schema, "children")?.is_empty());
    assert_eq!(migrator.rollback_last_batch().await?[0].id, "001_parents");
    assert!(migrator.history().await?.is_empty());
    Ok(())
}
