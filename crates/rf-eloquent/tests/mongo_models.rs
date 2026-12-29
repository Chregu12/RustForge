#![cfg(feature = "mongodb")]

use rf_eloquent::mongo::{
    bson::doc, error, MongoDatabase, MongoEntity, MongoModel, MongoMutation, MongoRepository,
};
use serde::{Deserialize, Serialize};
use std::{
    num::NonZeroU32,
    sync::atomic::{AtomicUsize, Ordering},
};

#[derive(Debug, Serialize, Deserialize)]
struct Project {
    #[serde(rename = "_id")]
    id: i32,
}

impl MongoModel for Project {
    const COLLECTION: &'static str = "projects";
    type Id = i32;
}

impl MongoEntity for Project {
    fn id(&self) -> i32 {
        self.id
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Task {
    #[serde(rename = "_id")]
    id: i32,
    project: i32,
    visible: bool,
    title: String,
}

static SAVED: AtomicUsize = AtomicUsize::new(0);

impl MongoModel for Task {
    const COLLECTION: &'static str = "tasks";
    type Id = i32;
}

impl MongoEntity for Task {
    fn id(&self) -> i32 {
        self.id
    }
    fn scope() -> rf_eloquent::mongo::bson::Document {
        doc! { "visible": true }
    }
    fn before_write(_: MongoMutation, model: Option<&Self>) -> error::Result<()> {
        if model.is_some_and(|model| model.title.is_empty()) {
            return Err(error::Error::custom("title required"));
        }
        Ok(())
    }
    fn after_write(_: MongoMutation, _: &Self) {
        SAVED.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Note {
    #[serde(rename = "_id")]
    id: i32,
    task: i32,
}

impl MongoModel for Note {
    const COLLECTION: &'static str = "notes";
    type Id = i32;
}

impl MongoEntity for Note {
    fn id(&self) -> i32 {
        self.id
    }
}

fn task(id: i32, project: i32, visible: bool) -> Task {
    Task {
        id,
        project,
        visible,
        title: "task".into(),
    }
}

#[tokio::test]
#[ignore = "requires an isolated loopback MongoDB replica set in RF_ELOQUENT_MONGO_URL"]
async fn scoped_mongo_models_relations_events_pagination_and_transactions() {
    if let Ok(backend) = std::env::var("RF_ELOQUENT_MONGO_FIXTURE_BACKEND") {
        let address: std::net::SocketAddr = backend.parse().unwrap();
        assert!(address.ip().is_loopback());
        let admin = MongoDatabase::connect(
            &format!("mongodb://{address}/?directConnection=true&tls=false&serverSelectionTimeoutMS=5000"),
            "admin",
        )
        .await
        .unwrap();
        admin
            .database()
            .run_command(doc! {
                "replSetInitiate": {"_id": "tests", "members": [{"_id": 0, "host": backend}]},
            })
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let hello = admin
                .database()
                .run_command(doc! { "hello": 1 })
                .await
                .unwrap();
            if hello.get_bool("isWritablePrimary").unwrap_or(false) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "fixture did not elect a primary"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    let uri = std::env::var("RF_ELOQUENT_MONGO_URL").unwrap();
    assert!(uri.starts_with("mongodb://127.0.0.1:"));
    let name = format!("rf_eloquent_{}", std::process::id());
    let db = MongoDatabase::connect(&uri, &name).await.unwrap();
    let projects = MongoRepository::<Project>::new(&db);
    let tasks = MongoRepository::<Task>::new(&db);
    let one = Project { id: 1 };
    let two = Project { id: 2 };
    projects.create(&one).await.unwrap();
    projects.create(&two).await.unwrap();
    let mut rejected = task(8, 1, true);
    rejected.title.clear();
    assert!(tasks.create(&rejected).await.is_err());
    assert!(tasks.find(8).await.unwrap().is_none());
    tasks.create(&task(1, 1, true)).await.unwrap();
    assert!(tasks.create(&task(1, 1, true)).await.is_err());
    assert_eq!(SAVED.load(Ordering::Relaxed), 1);
    db.collection::<Task>()
        .create_many([&task(2, 1, false), &task(3, 1, true), &task(4, 2, true)])
        .await
        .unwrap();

    assert_eq!(tasks.has_many(&one, "project").count().await.unwrap(), 2);
    assert_eq!(tasks.has_one(&one, "project").await.unwrap().unwrap().id, 1);
    assert_eq!(projects.belongs_to(Some(2)).await.unwrap().unwrap().id, 2);
    assert!(projects.belongs_to(None).await.unwrap().is_none());
    assert_eq!(tasks.belongs_to_many([1, 2, 3]).count().await.unwrap(), 2);
    assert_eq!(
        tasks
            .has_many_for(&[one, two], "project")
            .count()
            .await
            .unwrap(),
        3
    );
    assert_eq!(
        tasks
            .query()
            .and_where(doc! { "visible": false })
            .count()
            .await
            .unwrap(),
        0
    );
    let page = tasks
        .query()
        .sort(doc! { "title": 1 })
        .paginate(NonZeroU32::new(2).unwrap(), NonZeroU32::MIN)
        .await
        .unwrap();
    assert_eq!((page.total, page.data[0].id), (3, 3));

    let cursor = tasks.cursor_page(None, NonZeroU32::MIN).await.unwrap();
    assert_eq!(cursor.data[0].id, 1);
    let cursor = tasks
        .cursor_page(cursor.next, NonZeroU32::new(2).unwrap())
        .await
        .unwrap();
    assert_eq!(
        cursor.data.iter().map(|task| task.id).collect::<Vec<_>>(),
        [3, 4]
    );
    assert!(cursor.next.is_none());
    assert!(projects
        .morph_to("task", "project", Some(1))
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        projects
            .morph_to("project", "project", Some(1))
            .await
            .unwrap()
            .unwrap()
            .id,
        1
    );
    assert_eq!(
        tasks
            .morph_many(&Project { id: 1 }, "project", "title", "task")
            .count()
            .await
            .unwrap(),
        2
    );
    let notes = MongoRepository::<Note>::new(&db);
    for note in [
        Note { id: 11, task: 1 },
        Note { id: 13, task: 1 },
        Note { id: 41, task: 4 },
    ] {
        notes.create(&note).await.unwrap();
    }
    let graph = tasks
        .load_nested(
            vec![Project { id: 1 }, Project { id: 2 }, Project { id: 9 }],
            "project",
            |task| task.project,
            &notes,
            "task",
            |note| note.task,
        )
        .await
        .unwrap();
    assert_eq!(graph[0].related[0].model.id, 1);
    assert_eq!(
        graph[0].related[0]
            .related
            .iter()
            .map(|task| task.id)
            .collect::<Vec<_>>(),
        [11, 13]
    );
    assert_eq!(graph[1].related[0].related[0].id, 41);
    assert!(graph[2].related.is_empty());

    assert!(tasks
        .update(2, doc! { "$set": { "title": "hidden" } })
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        tasks
            .update(1, doc! { "$set": { "title": "renamed" } })
            .await
            .unwrap()
            .unwrap()
            .title,
        "renamed"
    );
    assert!(tasks.replace(&task(2, 1, true)).await.unwrap().is_none());
    assert!(tasks.replace(&task(1, 1, true)).await.unwrap().is_some());
    assert!(tasks.delete(2).await.unwrap().is_none());
    assert!(tasks.delete(1).await.unwrap().is_some());
    assert_eq!(SAVED.load(Ordering::Relaxed), 4);
    assert!(tasks
        .query()
        .limit(NonZeroU32::MIN)
        .delete_many()
        .await
        .is_err());
    assert_eq!(
        tasks
            .query()
            .update_many(doc! { "$set": { "title": "bulk" } })
            .await
            .unwrap()
            .modified_count,
        2
    );
    assert_eq!(
        tasks
            .query()
            .and_where(doc! { "project": 2 })
            .delete_many()
            .await
            .unwrap()
            .deleted_count,
        1
    );
    assert_eq!(
        db.collection::<Task>()
            .find(2)
            .await
            .unwrap()
            .unwrap()
            .title,
        "task"
    );

    let mut session = db.start_session().await.unwrap();
    session.start_transaction().await.unwrap();
    tasks
        .create_in_session(&task(5, 1, true), &mut session)
        .await
        .unwrap();
    session.abort_transaction().await.unwrap();
    assert!(tasks.find(5).await.unwrap().is_none());
    session.start_transaction().await.unwrap();
    tasks
        .create_in_session(&task(6, 1, true), &mut session)
        .await
        .unwrap();
    session.commit_transaction().await.unwrap();
    assert!(tasks.find(6).await.unwrap().is_some());
    assert_eq!(SAVED.load(Ordering::Relaxed), 4);
    let upsert = projects
        .query()
        .and_where(doc! { "_id": 4 })
        .upsert_one(doc! { "$setOnInsert": { "created_by": "fixture" } })
        .await
        .unwrap();
    assert_eq!(upsert.unwrap().id, 4);
    db.database().drop().await.unwrap();
}
