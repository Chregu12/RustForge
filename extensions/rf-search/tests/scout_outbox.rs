#![cfg(feature = "scout-orm")]

use std::{process::Stdio, time::Duration};

use rf_orm::DB;
use rf_search::{
    drivers::InMemoryDriver,
    orm_integration::{OrmSearchHelper, SearchableOrmModel},
    scout_outbox::{DrainOutcome, ScoutOutbox},
    SearchError,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

const SOURCE: &str = "outbox_fixture";

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Article {
    id: String,
    title: String,
}

impl SearchableOrmModel for Article {
    type SearchDocument = Self;
    fn search_id(&self) -> String {
        self.id.clone()
    }
    fn index_name() -> &'static str {
        "outbox-articles"
    }
    fn searchable_fields() -> Vec<&'static str> {
        vec!["title"]
    }
    fn to_search_document(&self) -> Self {
        self.clone()
    }
}

async fn load(key: String) -> rf_search::Result<Option<Article>> {
    let rows = DB::select_from_write_connection(
        "SELECT id,title FROM rf_scout_fixture_articles WHERE id=?",
        &[json!(key)],
    )
    .map_err(SearchError::ConnectionError)?;
    Ok(rows.into_iter().next().map(|row| Article {
        id: row["id"].as_str().unwrap().into(),
        title: row["title"].as_str().unwrap().into(),
    }))
}

fn write(key: &str, title: &str) -> Result<((), String), String> {
    DB::update(
        "INSERT INTO rf_scout_fixture_articles(id,title) VALUES (?,?)
         ON CONFLICT(id) DO UPDATE SET title=excluded.title",
        &[json!(key), json!(title)],
    )?;
    Ok(((), key.into()))
}

async fn open(source: &str, name: &str) -> ScoutOutbox {
    DB::register_connection(name, source).unwrap();
    ScoutOutbox::open::<Article>(name)
        .await
        .unwrap()
        .with_timings(Duration::from_secs(1), Duration::from_secs(1))
        .unwrap()
}

#[tokio::test]
async fn scout_outbox_child() {
    let Ok(source) = std::env::var("RF_SCOUT_OUTBOX_CHILD_SOURCE") else {
        return;
    };
    let outbox = open(&source, SOURCE).await;
    match std::env::var("RF_SCOUT_OUTBOX_CHILD_PHASE")
        .unwrap()
        .as_str()
    {
        "commit" => {
            DB::using(SOURCE, || async {
                outbox
                    .mutate(|| async { write("committed", "first article") })
                    .await
                    .map_err(|error| error.to_string())
            })
            .await
            .unwrap();
            std::process::exit(70);
        }
        "lease" => {
            outbox
                .drain_once::<_, Article, _, _>(&InMemoryDriver::new(), |key| async move {
                    assert_eq!(key, "committed");
                    assert!(load(key).await.unwrap().is_some());
                    std::process::exit(71)
                })
                .await
                .unwrap();
            panic!("expected a claimed event");
        }
        _ => panic!("unknown child phase"),
    }
}

async fn process(source: &str, phase: &str, expected: i32) {
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "scout_outbox_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("RF_SCOUT_OUTBOX_CHILD_SOURCE", source)
            .env("RF_SCOUT_OUTBOX_CHILD_PHASE", phase)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected),
        "fixture {phase}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn recovery(source: &str, name: &str) {
    let outbox = open(source, name).await;
    DB::using(name, || async {
        DB::statement(
            "CREATE TABLE rf_scout_fixture_articles (id TEXT PRIMARY KEY,title TEXT NOT NULL)",
        )?;
        let aborted = DB::transaction(|| async {
            outbox
                .mutate(|| async { write("rolled-back", "hidden article") })
                .await
                .map_err(|e| e.to_string())?;
            Err::<(), String>("fixture rollback".into())
        })
        .await;
        assert!(aborted.is_err());
        Ok(())
    })
    .await
    .unwrap();

    process(source, "commit", 70).await;
    process(source, "lease", 71).await;
    DB::using(name, || async {
        outbox
            .mutate(|| async { write("committed", "latest article") })
            .await
            .map_err(|e| e.to_string())
    })
    .await
    .unwrap();

    let driver = InMemoryDriver::new();
    let recovered = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let result = outbox.drain_once(&driver, load).await.unwrap();
            if result != DrainOutcome::Idle {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        recovered,
        DrainOutcome::Indexed {
            key: "committed".into()
        }
    );
    let hits = OrmSearchHelper::search::<_, Article>(&driver, "article", None)
        .await
        .unwrap()
        .hits;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].document.title, "latest article");
    assert_eq!(
        outbox.drain_once(&driver, load).await.unwrap(),
        DrainOutcome::Idle
    );

    DB::using(name, || async {
        outbox
            .mutate(|| async {
                DB::delete(
                    "DELETE FROM rf_scout_fixture_articles WHERE id=?",
                    &[json!("committed")],
                )?;
                Ok(((), "committed".to_owned()))
            })
            .await
            .map_err(|e| e.to_string())
    })
    .await
    .unwrap();
    assert_eq!(
        outbox.drain_once(&driver, load).await.unwrap(),
        DrainOutcome::Indexed {
            key: "committed".into()
        }
    );
    assert!(
        OrmSearchHelper::search::<_, Article>(&driver, "article", None)
            .await
            .unwrap()
            .hits
            .is_empty()
    );
    DB::unregister_connection(name).unwrap();
}

#[tokio::test]
async fn sqlite_outbox_recovers_after_writer_and_worker_exit() {
    let folder = std::env::temp_dir().join(format!(
        "rf-scout-outbox-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    std::fs::create_dir(&folder).unwrap();
    recovery(
        folder.join("source.sqlite").to_str().unwrap(),
        "outbox_parent_sqlite",
    )
    .await;
    std::fs::remove_dir_all(folder).unwrap();
}

#[tokio::test]
#[ignore = "requires disposable local RF_SCOUT_TEST_POSTGRES_URL"]
async fn postgres_outbox_recovers_after_writer_and_worker_exit() {
    let source = std::env::var("RF_SCOUT_TEST_POSTGRES_URL").unwrap();
    recovery(&source, "outbox_parent_postgres").await;
}
