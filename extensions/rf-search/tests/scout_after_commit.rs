#![cfg(feature = "scout-orm")]

use rf_orm::DB;
use rf_search::{
    drivers::InMemoryDriver,
    orm_integration::{OrmSearchHelper, SearchableOrmModel},
    scout_observer::{IndexCommitError, MutationError, ScheduleError, ScoutIndexer},
    SearchDriver, SearchError, SearchOptions,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Article {
    id: String,
    title: String,
    published: bool,
}

impl SearchableOrmModel for Article {
    type SearchDocument = Self;
    fn search_id(&self) -> String {
        self.id.clone()
    }
    fn index_name() -> &'static str {
        "rf_scout_transactions"
    }
    fn searchable_fields() -> Vec<&'static str> {
        vec!["title"]
    }
    fn filterable_fields() -> Vec<&'static str> {
        vec!["id"]
    }
    fn to_search_document(&self) -> Self {
        self.clone()
    }
    fn should_be_searchable(&self) -> bool {
        self.published
    }
}

async fn load(key: String) -> rf_search::Result<Option<Article>> {
    if key == "failure" {
        return Err(SearchError::IndexError("fixture indexing failure".into()));
    }
    let rows = DB::select_from_write_connection(
        "SELECT id,title,published FROM articles WHERE id = ?",
        &[json!(key)],
    )
    .map_err(SearchError::ConnectionError)?;
    rows.into_iter()
        .next()
        .map(|row| {
            Ok(Article {
                id: row["id"].as_str().unwrap().to_owned(),
                title: row["title"].as_str().unwrap().to_owned(),
                published: row["published"].as_i64().unwrap() == 1,
            })
        })
        .transpose()
}

fn upsert(key: &str, title: &str, published: bool) -> std::result::Result<((), String), String> {
    DB::insert(
        "INSERT INTO articles VALUES (?,?,?) ON CONFLICT(id) DO UPDATE SET
         title=excluded.title,published=excluded.published",
        &[json!(key), json!(title), json!(u8::from(published))],
    )?;
    Ok(((), key.into()))
}

async fn titles<D: SearchDriver>(driver: &D, id: &str) -> Vec<String> {
    OrmSearchHelper::search::<D, Article>(
        driver,
        "article",
        Some(SearchOptions::new().filter("id", id)),
    )
    .await
    .unwrap()
    .hits
    .into_iter()
    .map(|hit| hit.document.title)
    .collect()
}

async fn transaction_workflow<D: SearchDriver + 'static>(driver: Arc<D>, source: &str) {
    DB::register_connection(source, ":memory:").unwrap();
    DB::using(source, || async {
        DB::statement("CREATE TABLE articles (id TEXT PRIMARY KEY,title TEXT NOT NULL,published INTEGER NOT NULL)")?;
        let (indexer, worker) = ScoutIndexer::new(driver.clone(), source, NonZeroUsize::new(2).unwrap(), load).unwrap();

        let mut dropped = None;
        let mut outer_rollback = None;
        let aborted = DB::transaction(|| async {
            let (_, receipt) = indexer.mutate(|| async { upsert("aborted", "invisible article", true) })
                .await.map_err(|error| error.to_string())?;
            outer_rollback = Some(receipt);
            Err::<(), _>("outer rollback".into())
        }).await;
        assert!(aborted.is_err());
        assert!(matches!(outer_rollback.take().unwrap().wait().await, Err(IndexCommitError::Discarded)));

        let (first, second) = DB::transaction(|| async {
            let (_, first) = indexer.mutate(|| async { upsert("article", "initial article", true) })
                .await.map_err(|error| error.to_string())?;
            let rejected = DB::savepoint(|| async {
                let (_, receipt) = indexer.mutate(|| async { upsert("draft", "nested rolled back article", true) })
                    .await.map_err(|error| error.to_string())?;
                dropped = Some(receipt);
                Err::<(), _>("rollback child".into())
            }).await;
            assert!(rejected.is_err());
            let (_, second) = indexer.mutate(|| async { upsert("article", "committed article", true) })
                .await.map_err(|error| error.to_string())?;
            let overloaded = indexer.mutate::<(), _, _>(|| async {
                panic!("capacity must be checked before changing the database");
            }).await;
            assert!(matches!(overloaded, Err(MutationError::Schedule(ScheduleError::Backpressure))));
            assert!(titles(driver.as_ref(), "article").await.is_empty());
            Ok((first, second))
        }).await?;
        assert!(matches!(dropped.take().unwrap().wait().await, Err(IndexCommitError::Discarded)));
        assert!(DB::select_from_write_connection("SELECT id FROM articles WHERE id IN ('aborted','draft')", &[])?.is_empty());

        let errors = Arc::new(Mutex::new(Vec::new()));
        let failed_keys = errors.clone();
        let running = tokio::spawn(async move {
            worker.run(move |key, _| failed_keys.lock().unwrap().push(key.to_owned())).await;
        });
        tokio::time::timeout(Duration::from_secs(5), first.wait()).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(5), second.wait()).await.unwrap().unwrap();
        assert_eq!(titles(driver.as_ref(), "article").await, ["committed article"]);
        assert!(titles(driver.as_ref(), "draft").await.is_empty());

        let (_, hidden) = indexer.mutate(|| async { upsert("article", "private article", false) })
            .await.map_err(|error| error.to_string())?;
        hidden.wait().await.unwrap();
        assert!(titles(driver.as_ref(), "article").await.is_empty());

        let (_, shown) = indexer.mutate(|| async { upsert("article", "public article", true) })
            .await.map_err(|error| error.to_string())?;
        shown.wait().await.unwrap();
        let (_, deleted) = indexer.mutate(|| async {
            DB::delete("DELETE FROM articles WHERE id = ?", &[json!("article")])?;
            Ok(((), "article".to_owned()))
        }).await.map_err(|error| error.to_string())?;
        deleted.wait().await.unwrap();
        assert!(titles(driver.as_ref(), "article").await.is_empty());

        let (_, failed) = indexer.mutate(|| async { upsert("failure", "saved article", true) })
            .await.map_err(|error| error.to_string())?;
        assert!(matches!(failed.wait().await, Err(IndexCommitError::Index(_))));
        assert_eq!(errors.lock().unwrap().as_slice(), ["failure"]);
        assert_eq!(DB::select_from_write_connection("SELECT id FROM articles WHERE id = 'failure'", &[])?.len(), 1);

        drop(indexer);
        tokio::time::timeout(Duration::from_secs(5), running).await.unwrap().unwrap();
        Ok(())
    }).await.unwrap();
    DB::unregister_connection(source).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scout_routes_sqlite_model_changes_only_after_outer_commit() {
    transaction_workflow(Arc::new(InMemoryDriver::new()), "scout_observer").await;
}

#[tokio::test]
async fn scout_receipts_distinguish_active_transaction_discard_and_worker_shutdown() {
    let source = "scout_receipt";
    DB::register_connection(source, ":memory:").unwrap();
    let (indexer, worker) = ScoutIndexer::new(
        Arc::new(InMemoryDriver::new()),
        source,
        NonZeroUsize::MIN,
        load,
    )
    .unwrap();
    assert!(matches!(
        indexer.sync_after_commit("default_db"),
        Err(ScheduleError::SourceMismatch { .. })
    ));
    DB::using(source, || async {
        DB::transaction(|| async {
            let receipt = indexer.sync_after_commit("never_committed").unwrap();
            assert!(matches!(
                receipt.wait().await,
                Err(IndexCommitError::ActiveTransaction)
            ));
            Err::<(), _>("rollback".into())
        })
        .await
        .unwrap_err();
        let sent = indexer.sync_after_commit("worker_pending").unwrap();
        drop(worker);
        assert!(matches!(
            sent.wait().await,
            Err(IndexCommitError::WorkerStopped)
        ));
        assert!(matches!(
            indexer.sync_after_commit("closed"),
            Err(ScheduleError::WorkerClosed)
        ));
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection(source).unwrap();
}

#[cfg(feature = "typesense")]
impl rf_search::Searchable for Article {
    type Model = Self;
    fn searchable_fields() -> Vec<&'static str> {
        vec!["title"]
    }
    fn search_id(&self) -> String {
        self.id.clone()
    }
    fn to_searchable(&self) -> Self {
        self.clone()
    }
    fn index_name() -> &'static str {
        "rf_scout_transactions"
    }
}

#[cfg(feature = "typesense")]
#[tokio::test]
#[ignore = "requires fresh disposable RF_TYPESENSE_TEST_URL and RF_TYPESENSE_TEST_KEY"]
async fn real_typesense_updates_only_committed_scout_models() {
    use rf_search::{drivers::TypesenseDriver, Scout};
    let driver = Arc::new(
        TypesenseDriver::new(
            &std::env::var("RF_TYPESENSE_TEST_URL").unwrap(),
            &std::env::var("RF_TYPESENSE_TEST_KEY").unwrap(),
        )
        .unwrap(),
    );
    driver
        .create_collection::<Article>(vec![
            json!({"name":"title","type":"string"}),
            json!({"name":"published","type":"bool"}),
        ])
        .await
        .unwrap();
    transaction_workflow(driver.clone(), "scout_native_typesense").await;
    Scout::new(driver.as_ref())
        .flush::<Article>()
        .await
        .unwrap();
}
