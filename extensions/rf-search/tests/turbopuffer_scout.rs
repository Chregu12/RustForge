#![cfg(feature = "turbopuffer")]

use axum::{
    body::to_bytes, extract::Request, http::StatusCode, response::IntoResponse, Json, Router,
};
use rf_search::{drivers::TurbopufferDriver, Scout, SearchDriver, SearchOptions, Searchable};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::num::NonZeroUsize;

#[derive(Clone, Serialize, Deserialize)]
struct Product {
    id: u64,
    title: String,
    category: String,
}

impl Searchable for Product {
    type Model = Self;
    fn searchable_fields() -> Vec<&'static str> {
        vec!["title"]
    }
    fn filterable_fields() -> Vec<&'static str> {
        vec!["category"]
    }
    fn sortable_fields() -> Vec<&'static str> {
        vec!["title"]
    }
    fn to_searchable(&self) -> Self {
        self.clone()
    }
    fn search_id(&self) -> String {
        self.id.to_string()
    }
    fn index_name() -> &'static str {
        "products"
    }
    fn should_be_searchable(&self) -> bool {
        !self.title.is_empty()
    }
}

#[tokio::test]
async fn scout_uses_turbopuffer_upserts_snapshot_queries_and_flush_over_http() {
    let (sender, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().fallback(move |request: Request| {
        let sender = sender.clone();
        async move {
            let (parts, body) = request.into_parts();
            assert_eq!(parts.headers["authorization"], "Bearer fixture");
            let raw = to_bytes(body, 16_384).await.unwrap();
            let body: Value = if raw.is_empty() { Value::Null } else { serde_json::from_slice(&raw).unwrap() };
            sender.send((parts.method.clone(), parts.uri.path().to_owned(), body.clone())).unwrap();
            match (parts.method.as_str(), parts.uri.path()) {
                ("GET","/v1/namespaces") => Json(json!({"namespaces":[]})).into_response(),
                ("POST","/v2/namespaces/products") | ("DELETE","/v2/namespaces/products") =>
                    Json(json!({"status":"OK"})).into_response(),
                ("POST","/v2/namespaces/products/query")
                    if body["rank_by"][1] == "ANN" || body["rerank_by"][0] == "RRF" =>
                    Json(json!({"rows":[{"id":"7","rf_original_id_json":"7",
                        "title":"Rust handbook","category":"book","$dist":0.25}]})).into_response(),
                ("POST","/v2/namespaces/products/query") if body["queries"].is_array() =>
                    Json(json!({"results":[{"rows":[{"id":"7","rf_original_id_json":"7","title":"Rust handbook","category":"book","$dist":2.3,"rf_highlight_result_0":[{"text":"Rust <tag>","fragment_range":[7,17],"match_ranges":[[7,11]]}]}]},
                        {"aggregations":{"total":13}}]})).into_response(),
                ("POST","/v2/namespaces/products/query") =>
                    Json(json!({"aggregations":{"total":13}})).into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let serving = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let driver = TurbopufferDriver::with_endpoint(&endpoint, "fixture").unwrap();
    let scout = Scout::new(&driver);
    let product = Product {
        id: 7,
        title: "Rust handbook".into(),
        category: "book".into(),
    };
    let skipped = Product {
        id: 8,
        title: String::new(),
        category: "book".into(),
    };
    driver.health_check().await.unwrap();
    assert_eq!(
        scout
            .import(
                futures::stream::iter([Ok(product.clone()), Ok(skipped)]),
                NonZeroUsize::new(5).unwrap()
            )
            .await
            .unwrap(),
        1
    );
    let results = driver
        .search::<Product>(
            "Rust",
            Some(
                SearchOptions::new()
                    .filter("category", "book")
                    .where_in("category", ["book", "magazine"])
                    .where_not_in("category", ["internal"])
                    .limit(5)
                    .highlight("title"),
            ),
        )
        .await
        .unwrap();
    assert_eq!(results.total, 13);
    assert_eq!(
        results.hits[0].highlights.as_ref().unwrap()["title"][0],
        "<mark>Rust</mark> &lt;tag&gt;"
    );
    assert_eq!(results.hits[0].document.id, 7);
    assert_eq!(driver.count::<Product>().await.unwrap(), 13);
    scout.sync(&product).await.unwrap();
    scout.remove::<Product>("7").await.unwrap();
    scout.flush::<Product>().await.unwrap();
    assert_eq!(observed.try_recv().unwrap().1, "/v1/namespaces");
    let write = observed.try_recv().unwrap().2;
    assert_eq!(write["upsert_rows"][0]["rf_search_text"], "Rust handbook");
    assert_eq!(write["schema"]["rf_search_text"]["full_text_search"], true);
    let query = observed.try_recv().unwrap().2;
    assert_eq!(
        query["queries"][0]["rank_by"],
        json!(["rf_search_text", "BM25", "Rust"])
    );
    let filters = &query["queries"][0]["filters"];
    assert_eq!(filters, &query["queries"][1]["filters"]);
    assert_eq!(
        filters[1][1],
        json!(["category", "In", ["book", "magazine"]])
    );
    assert_eq!(filters[1][2], json!(["category", "NotIn", ["internal"]]));
    assert_eq!(
        observed.try_recv().unwrap().2["aggregate_by"]["total"],
        json!(["Count"])
    );
    assert_eq!(observed.try_recv().unwrap().2["upsert_rows"][0]["id"], "7");
    assert_eq!(observed.try_recv().unwrap().2["deletes"], json!(["7"]));
    assert_eq!(observed.try_recv().unwrap().0.as_str(), "DELETE");
    assert!(TurbopufferDriver::with_endpoint("http://example.invalid", "fixture").is_err());
    let driver = TurbopufferDriver::with_endpoint(&endpoint, "fixture")
        .unwrap()
        .with_native_embeddings("fixture/model", 2)
        .unwrap();
    driver.index(&product).await.unwrap();
    let similar = driver
        .semantic::<Product>(&[1.0, 0.0], SearchOptions::new().filter("category", "book"))
        .await
        .unwrap();
    assert_eq!(similar[0].score, 0.75);
    assert_eq!(
        driver
            .semantic_text::<Product>("rust", SearchOptions::new())
            .await
            .unwrap()[0]
            .document
            .id,
        7
    );
    assert_eq!(
        driver
            .hybrid::<Product>("rust", &[1.0, 0.0], [1.0, 2.0], SearchOptions::new())
            .await
            .unwrap()[0]
            .score,
        0.25
    );
    assert_eq!(
        driver
            .hybrid_text::<Product>("rust", [2.0, 1.0], SearchOptions::new())
            .await
            .unwrap()[0]
            .document
            .id,
        7
    );
    let native_index = observed.try_recv().unwrap().2;
    assert_eq!(native_index["schema"]["vector"]["ann"], true);
    assert_eq!(native_index["schema"]["rf_search_text"]["embed"]["dims"], 2);
    assert_eq!(
        native_index["schema"]["rf_search_text"]["embed"]["attribute"],
        "vector"
    );
    assert_eq!(
        observed.try_recv().unwrap().2["rank_by"],
        json!(["vector", "ANN", [1.0, 0.0]])
    );
    assert_eq!(
        observed.try_recv().unwrap().2["rank_by"],
        json!(["rf_search_text", "ANN", ["Embed", "rust"]])
    );
    assert_eq!(
        observed.try_recv().unwrap().2["rerank_by"],
        json!(["RRF",{"weights":[1.0,2.0]}])
    );
    assert_eq!(
        observed.try_recv().unwrap().2["queries"][1]["rank_by"][2],
        json!(["Embed", "rust"])
    );
    serving.abort();
}
