use rf::data::{
    sea_orm::Database, Migration, MigrationError, MigrationResult, Migrator, SchemaContext,
};
use rf::DB;
use rf_testing::{Factory, FactoryDefinition, FactoryError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;

const TABLE: &str = "factory_posts";

struct CreateFactoryPosts;

#[async_trait::async_trait]
impl Migration for CreateFactoryPosts {
    fn name(&self) -> &str {
        "create_factory_posts"
    }

    async fn up(&self, schema: &SchemaContext) -> MigrationResult<()> {
        schema
            .create(TABLE, |table| {
                table.id();
                table.string("title");
                table.text("body");
            })
            .await
            .map_err(|error| MigrationError::SchemaError(error.to_string()))
    }

    async fn down(&self, schema: &SchemaContext) -> MigrationResult<()> {
        schema
            .drop(TABLE)
            .await
            .map_err(|error| MigrationError::SchemaError(error.to_string()))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct PostDraft {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<i64>,
    title: String,
    body: String,
}

struct PostFactory {
    model: PostDraft,
}

impl Default for PostFactory {
    fn default() -> Self {
        Self {
            model: <Self as FactoryDefinition>::definition(),
        }
    }
}

impl FactoryDefinition for PostFactory {
    type Model = PostDraft;

    fn definition() -> Self::Model {
        PostDraft {
            id: None,
            title: "Fixture title".into(),
            body: "Fixture body".into(),
        }
    }
}

async fn save_post(post: PostDraft) -> Result<PostDraft, FactoryError> {
    let inserted = DB::table(TABLE)
        .create(post)
        .await
        .map_err(FactoryError::DatabaseError)?;
    serde_json::from_value(inserted).map_err(|error| FactoryError::DatabaseError(error.to_string()))
}

rf_testing::impl_factory!(PostFactory, PostDraft, persist = save_post);

struct TestDirectory(PathBuf);

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = DB::connection(":memory:");
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn persists_factory_override_and_rolls_back() -> Result<(), Box<dyn std::error::Error>> {
    let directory = std::env::temp_dir().join(format!("rf-factory-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory)?;
    let directory = TestDirectory(directory);
    let database = directory.0.join("fixtures.sqlite");

    // The migrator and facade use separate connection pools against one file.
    DB::connection(database.to_str().expect("UTF-8 temporary path"))?;
    let migration_connection =
        Database::connect(format!("sqlite://{}", database.display())).await?;
    let mut migrator = Migrator::new(migration_connection);
    migrator.add_migration(Box::new(CreateFactoryPosts));

    let applied = migrator.run().await?;
    assert_eq!(applied.successful, ["create_factory_posts"], "{applied:?}");
    assert!(applied.failed.is_empty(), "{applied:?}");
    assert_eq!(DB::table(TABLE).count().await?, 0);

    let draft = PostFactory::new()
        .state(|post| post.title = "Overridden title".into())
        .build();
    assert_eq!(draft.title, "Overridden title");
    assert_eq!(draft.id, None);
    assert_eq!(DB::table(TABLE).count().await?, 0);

    let inserted = PostFactory::new()
        .state(|post| post.title = "Overridden title".into())
        .create()
        .await?;
    let id = inserted.id.expect("generated database ID");
    let reloaded = DB::table(TABLE)
        .filter("id", id)
        .first()
        .await?
        .expect("persisted post");
    assert_eq!(
        reloaded,
        json!({"id": id, "title": "Overridden title", "body": "Fixture body"})
    );

    let batch = PostFactory::count(2)
        .state(|post| post.title = "Batch".into())
        .state(|post| post.title.push_str(" override"))
        .create()
        .await?;
    assert_eq!(batch.len(), 2);
    assert_ne!(batch[0].id, batch[1].id);
    let batch_count = DB::table(TABLE)
        .filter("title", "Batch override")
        .count()
        .await?;
    assert_eq!(batch_count, 2);

    let rolled_back = migrator.rollback(None).await?;
    assert_eq!(
        rolled_back.successful,
        ["create_factory_posts"],
        "{rolled_back:?}"
    );
    assert!(rolled_back.failed.is_empty(), "{rolled_back:?}");
    assert!(DB::select(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
        &[Value::from(TABLE)],
    )?
    .is_empty());
    assert!(DB::select("SELECT migration FROM migrations", &[])?.is_empty());
    assert!(matches!(
        PostFactory::new().create().await,
        Err(FactoryError::DatabaseError(_))
    ));

    migrator.connection().close_by_ref().await?;
    Ok(())
}
