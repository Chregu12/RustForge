use rf_eloquent::{
    CastRegistry, CastType, EagerLoadRelation, EagerLoadable, EagerLoader, HasCasts,
    ModelCollection, ModelSerialization,
};
use rf_orm::Collection;
use sea_orm::{ColumnTrait, ConnectionTrait, Database, EntityTrait, QueryOrder};
use serde::Serialize;
use serde_json::json;
use std::{
    any::Any,
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

mod pet {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, DeriveEntityModel)]
    #[sea_orm(table_name = "pets")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub owner_id: i32,
        #[sea_orm(primary_key)]
        pub number: i32,
        pub label: String,
        pub visible: bool,
        pub private_notes: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

#[derive(Serialize)]
struct Owner {
    id: i32,
    name: String,
    raw_tags: String,
    joined: jiff::Timestamp,
    #[serde(skip)]
    relationships: HashMap<String, Box<dyn Any + Send + Sync>>,
}

impl EagerLoadable for Owner {
    type PrimaryKey = i32;

    fn primary_key(&self) -> Self::PrimaryKey {
        self.id
    }

    fn set_loaded_relation(&mut self, name: &str, data: Box<dyn Any + Send + Sync>) {
        self.relationships.insert(name.into(), data);
    }

    fn get_loaded_relation(&self, name: &str) -> Option<&(dyn Any + Send + Sync)> {
        self.relationships.get(name).map(Box::as_ref)
    }
}

impl HasCasts for Owner {
    fn casts() -> CastRegistry {
        CastRegistry::new().cast("tags", CastType::Array)
    }
}

#[tokio::test]
async fn eager_loaded_models_serialize_scoped_relations_and_support_composite_key_collections() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared(
        "CREATE TABLE pets (
            owner_id INTEGER, number INTEGER, label TEXT, visible BOOLEAN, private_notes TEXT,
            PRIMARY KEY (owner_id, number)
         );
         INSERT INTO pets VALUES (1, 1, 'Fido', true, 'private'), (1, 2, 'Hidden', false, 'private'),
                                 (3, 1, 'Kitty', true, 'private');",
    ).await.unwrap();
    let mut owners: Vec<_> = (1..=2)
        .map(|id| Owner {
            id,
            name: format!("Owner {id}"),
            raw_tags: "[\"member\",\"staff\"]".into(),
            joined: "2026-01-01T11:12:13Z".parse().unwrap(),
            relationships: HashMap::new(),
        })
        .collect();
    let count = Arc::new(AtomicUsize::new(0));
    let appends = count.clone();
    let nested = ModelSerialization::<pet::Model>::new()
        .only(["label", "private_notes"])
        .make_hidden(["private_notes"]);
    let projection = ModelSerialization::<Owner>::new()
        .only([
            "id",
            "name",
            "tags",
            "joined",
            "joined_at",
            "pets",
            "expensive",
        ])
        .make_hidden(["expensive"])
        .append("expensive", move |_| appends.fetch_add(1, Ordering::SeqCst))
        .cast("tags", |owner| Some(&owner.raw_tags))
        .date("joined", "%Y-%m-%d", |owner| Some(owner.joined))
        .unwrap()
        .date("joined_at", "%%+ %+", |owner| Some(owner.joined))
        .unwrap()
        .eager_many("pets", nested);
    let unloaded = projection.to_value(&owners[0]).unwrap();
    assert!(unloaded.get("pets").is_none());
    assert_eq!(unloaded["tags"], json!(["member", "staff"]));
    assert_eq!(unloaded["joined"], "2026-01-01");
    assert_eq!(unloaded["joined_at"], "%+ 2026-01-01T11:12:13+00:00");
    assert!(unloaded.get("raw_tags").is_none());
    assert_eq!(count.load(Ordering::SeqCst), 0);

    let mut loader = EagerLoader::new(db.clone());
    loader
        .register_has_many_where::<Owner, pet::Entity>(
            "pets",
            pet::Column::OwnerId,
            pet::Column::Visible.eq(true),
        )
        .unwrap();
    loader
        .load(&mut owners, &[EagerLoadRelation::new("pets")])
        .await
        .unwrap();
    let rows = projection.collection(&owners).unwrap();
    assert_eq!(rows[0]["pets"], json!([{ "label": "Fido" }]));
    assert_eq!(rows[1]["pets"], json!([]));
    assert!(projection
        .attributes(&owners[0])
        .unwrap()
        .get("pets")
        .is_none());
    assert_eq!(
        serde_json::to_value(projection.view(&owners[0])).unwrap(),
        rows[0]
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);

    let models: Collection<pet::Model> = pet::Entity::find()
        .order_by_asc(pet::Column::OwnerId)
        .order_by_asc(pet::Column::Number)
        .all(&db)
        .await
        .unwrap()
        .into();
    assert_eq!(models.model_keys().len(), 3);
    assert_eq!(models.find_model((1i32, 2i32)).unwrap().label, "Hidden");
    assert_eq!(models.find_model((3i32, 1i32)).unwrap().label, "Kitty");

    let replacement = pet::Model {
        label: "Renamed".into(),
        ..models.find_model((1i32, 1i32)).unwrap().clone()
    };
    let incoming = Collection::new(vec![replacement]);
    let merged = models.clone().merge_models(incoming.clone());
    assert_eq!(merged.count(), 3);
    assert_eq!(merged.first().unwrap().label, "Renamed");
    assert_eq!(merged.clone().intersect_models(&incoming).count(), 1);
    assert_eq!(merged.diff_models(&incoming).count(), 2);
}

mod persisted_owner {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "owners")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub tenant: i32,
        pub name: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

fn hydrate_owner(model: persisted_owner::Model) -> Owner {
    Owner {
        id: model.id,
        name: model.name,
        raw_tags: "[]".into(),
        joined: "2026-01-01T00:00:00Z".parse().unwrap(),
        relationships: HashMap::new(),
    }
}

async fn connect_file(path: &std::path::Path) -> sea_orm::DatabaseConnection {
    use sea_orm::{
        sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions},
        SqlxSqliteConnector,
    };
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)
}

fn pets_loader(db: sea_orm::DatabaseConnection) -> EagerLoader {
    let mut loader = EagerLoader::new(db);
    loader
        .register_has_many_where::<Owner, pet::Entity>(
            "pets",
            pet::Column::OwnerId,
            pet::Column::Visible.eq(true),
        )
        .unwrap();
    loader
}

#[tokio::test]
async fn queued_model_references_restore_loaded_relationships_in_a_new_process() {
    use rf_eloquent::ModelReferences;
    use std::time::{SystemTime, UNIX_EPOCH};
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory =
        std::env::temp_dir().join(format!("rf-model-ref-{}-{stamp}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let directory = Scratch(directory);
    let database = directory.0.join("worker data.sqlite");
    let payload_path = directory.0.join("job.json");
    let db = connect_file(&database).await;
    db.execute_unprepared(
        "CREATE TABLE owners (id INTEGER PRIMARY KEY, tenant INTEGER, name TEXT);
         CREATE TABLE pets (owner_id INTEGER, number INTEGER, label TEXT, visible BOOLEAN,
             private_notes TEXT, PRIMARY KEY (owner_id, number));
         INSERT INTO owners VALUES (1, 5, 'Initial'), (2, 5, 'Second'), (3, 9, 'Not authorized');
         INSERT INTO pets VALUES (1, 1, 'old pet', true, 'secret'), (2, 1, 'second pet', true, 'secret');",
    ).await.unwrap();
    let loader = pets_loader(db.clone());
    let mut owners: Vec<_> = persisted_owner::Entity::find()
        .order_by_asc(persisted_owner::Column::Id)
        .all(&db)
        .await
        .unwrap()
        .into_iter()
        .map(hydrate_owner)
        .collect();
    loader
        .load(&mut owners[..1], &[EagerLoadRelation::new("pets")])
        .await
        .unwrap();
    owners.swap(0, 1);
    let references =
        ModelReferences::capture(&owners[..2], |owner| owner.id, |_| vec!["pets".into()]);
    let json = serde_json::to_string(&references).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&json).unwrap(),
        serde_json::json!({
            "version": 1, "models": [{"id": 2}, {"id": 1, "relations": ["pets"]}]
        })
    );
    std::fs::write(&payload_path, json).unwrap();

    db.execute_unprepared(
        "UPDATE owners SET name = 'Restored' WHERE id = 1;
         UPDATE pets SET label = 'fresh pet' WHERE owner_id = 1;
         INSERT INTO pets VALUES (1, 2, 'hidden', false, 'secret');",
    )
    .await
    .unwrap();
    drop(loader);
    db.close().await.unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "restores_reference_from_child_process",
        ])
        .env("RF_MODEL_REFERENCE_FIXTURE", &database)
        .env("RF_MODEL_REFERENCE_PAYLOAD", &payload_path)
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
}

#[tokio::test]
#[ignore = "subprocess of the durable model reference integration test"]
async fn restores_reference_from_child_process() {
    use rf_eloquent::{ModelReferences, RestoreModelsError};
    use sea_orm::QueryFilter;

    let database = std::env::var_os("RF_MODEL_REFERENCE_FIXTURE").expect("database fixture");
    let db = connect_file(std::path::Path::new(&database)).await;
    let payload = std::fs::read(std::env::var_os("RF_MODEL_REFERENCE_PAYLOAD").unwrap()).unwrap();
    let loader = pets_loader(db.clone());
    let allowed = persisted_owner::Entity::find().filter(persisted_owner::Column::Tenant.eq(5));
    let references: ModelReferences<i32> = serde_json::from_slice(&payload).unwrap();
    let rows = references
        .restore(allowed.clone(), &loader, &["pets"], hydrate_owner)
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|owner| owner.id).collect::<Vec<_>>(),
        [2, 1]
    );
    let projection = ModelSerialization::new()
        .only(["id", "name", "pets"])
        .eager_many(
            "pets",
            ModelSerialization::<pet::Model>::new().only(["label"]),
        );
    assert_eq!(
        projection.collection(&rows).unwrap(),
        [
            json!({"id": 2, "name": "Second"}),
            json!({"id": 1, "name": "Restored", "pets": [{"label": "fresh pet"}]}),
        ]
    );

    let historical: ModelReferences<i32> =
        serde_json::from_str(r#"{"models":[{"id":1}]}"#).unwrap();
    assert!(historical
        .restore(allowed.clone(), &loader, &[], hydrate_owner)
        .await
        .unwrap()[0]
        .get_loaded_relation("pets")
        .is_none());
    let denied: ModelReferences<i32> = serde_json::from_str(r#"{"models":[{"id":3}]}"#).unwrap();
    assert!(matches!(
        denied
            .restore(allowed.clone(), &loader, &[], hydrate_owner)
            .await,
        Err(RestoreModelsError::MissingModel(0))
    ));
    let unapproved: ModelReferences<i32> = serde_json::from_slice(&payload).unwrap();
    assert!(
        matches!(unapproved.restore(allowed, &loader, &[], hydrate_owner).await,
        Err(RestoreModelsError::UnapprovedRelation(path)) if path == "pets")
    );
    drop(loader);
    db.close().await.unwrap();
}
