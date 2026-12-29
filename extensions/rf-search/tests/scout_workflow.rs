use std::num::NonZeroUsize;

use futures::stream;
use rf_search::{drivers::InMemoryDriver, Scout, SearchDriver, SearchOptions, Searchable};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
struct Article {
    id: String,
    title: String,
    published: bool,
}

impl Searchable for Article {
    type Model = Self;
    fn searchable_fields() -> Vec<&'static str> {
        vec!["title"]
    }
    fn filterable_fields() -> Vec<&'static str> {
        vec!["id", "published"]
    }
    fn search_id(&self) -> String {
        self.id.clone()
    }
    fn to_searchable(&self) -> Self {
        self.clone()
    }
    fn index_name() -> &'static str {
        "articles"
    }
    fn should_be_searchable(&self) -> bool {
        self.published
    }
}

fn article(id: &str, published: bool) -> Article {
    Article {
        id: id.to_owned(),
        title: format!("Rust article {id}"),
        published,
    }
}

#[tokio::test]
async fn scout_import_sync_delete_and_flush_share_the_model_index() {
    let engine = InMemoryDriver::new();
    let scout = Scout::new(&engine);
    let prepare = || {
        stream::iter(vec![
            Ok(article("1", true)),
            Ok(article("2", true)),
            Ok(article("3", false)),
        ])
    };
    let batch_size = NonZeroUsize::new(1).unwrap();
    assert_eq!(scout.import(prepare(), batch_size).await.unwrap(), 2);
    assert_eq!(scout.import(prepare(), batch_size).await.unwrap(), 2);
    assert_eq!(engine.count::<Article>().await.unwrap(), 2);

    scout.sync(&article("1", false)).await.unwrap();
    scout.sync(&article("3", true)).await.unwrap();
    scout.remove::<Article>("2").await.unwrap();
    let hits = engine
        .search::<Article>("Rust article", Some(SearchOptions::new().limit(10)))
        .await
        .unwrap()
        .hits;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].document.id, "3");

    scout.flush::<Article>().await.unwrap();
    assert_eq!(engine.count::<Article>().await.unwrap(), 0);
}

#[tokio::test]
async fn suppressed_model_sync_is_scoped_and_manual_import_still_runs() {
    let engine = InMemoryDriver::new();
    let scout = Scout::new(&engine);
    scout.sync(&article("1", true)).await.unwrap();
    let paused = scout.without_syncing();
    paused.sync(&article("2", true)).await.unwrap();
    paused.remove::<Article>("1").await.unwrap();
    let kept = engine
        .search::<Article>("Rust article", None)
        .await
        .unwrap();
    assert_eq!(kept.hits.len(), 1);
    assert_eq!(kept.hits[0].document.id, "1");
    scout.sync(&article("3", true)).await.unwrap();
    paused
        .import(
            stream::iter([Ok(article("4", true))]),
            NonZeroUsize::new(1).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(engine.count::<Article>().await.unwrap(), 3);
}

#[tokio::test]
async fn scout_membership_filters_apply_before_totals_and_pagination() {
    let engine = InMemoryDriver::new();
    let scout = Scout::new(&engine);
    for id in ["1", "2", "3", "4"] {
        scout.sync(&article(id, true)).await.unwrap();
    }
    let options = SearchOptions::new()
        .filter("published", "true")
        .where_in("id", ["1", "2", "3"])
        .where_not_in("id", ["2"])
        .where_not_in("id", std::iter::empty::<&str>());
    for number in 1..=3 {
        let page = scout
            .paginate::<Article>(
                "Rust",
                NonZeroUsize::new(number).unwrap(),
                NonZeroUsize::MIN,
                options.clone(),
            )
            .await
            .unwrap();
        assert_eq!(page.page, Some(number));
        assert_eq!(page.per_page, Some(1));
        assert_eq!(page.total, 2);
        assert_eq!(page.has_more_pages(), number == 1);
        assert_eq!(page.hits.len(), usize::from(number < 3));
        assert!(page
            .hits
            .iter()
            .all(|hit| matches!(hit.document.id.as_str(), "1" | "3")));
    }
    assert!(matches!(
        scout
            .paginate::<Article>("Rust", NonZeroUsize::MAX, NonZeroUsize::MAX, options,)
            .await,
        Err(rf_search::SearchError::InvalidQuery(_))
    ));
    let empty = SearchOptions::new().where_in("id", std::iter::empty::<&str>());
    assert_eq!(
        engine
            .search::<Article>("Rust", Some(empty))
            .await
            .unwrap()
            .total,
        0
    );
    let unconfigured = SearchOptions::new().where_not_in("title", ["private"]);
    assert!(matches!(
        engine.search::<Article>("Rust", Some(unconfigured)).await,
        Err(rf_search::SearchError::InvalidQuery(_))
    ));
}
