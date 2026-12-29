#![cfg(feature = "typesense")]

use axum::{
    body::to_bytes, extract::Request, http::StatusCode, response::IntoResponse, Json, Router,
};
use rf_search::{
    drivers::TypesenseDriver, Scout, SearchDriver, SearchError, SearchOptions, Searchable,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex},
};

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Document {
    id: String,
    title: String,
}

impl Searchable for Document {
    type Model = Self;
    fn searchable_fields() -> Vec<&'static str> {
        vec!["title"]
    }
    fn filterable_fields() -> Vec<&'static str> {
        vec!["title"]
    }
    fn sortable_fields() -> Vec<&'static str> {
        vec!["title"]
    }
    fn to_searchable(&self) -> Self::Model {
        self.clone()
    }
    fn search_id(&self) -> String {
        self.id.clone()
    }
    fn index_name() -> &'static str {
        "rf_scout_test"
    }
    fn should_be_searchable(&self) -> bool {
        !self.title.is_empty()
    }
}

async fn lifecycle(driver: &TypesenseDriver) {
    let scout = Scout::new(driver);
    driver.health_check().await.unwrap();
    driver
        .create_collection::<Document>(vec![
            json!({"name":"title","type":"string","facet":true,"sort":true}),
        ])
        .await
        .unwrap();
    let document = Document {
        id: "product-1".into(),
        title: "Rust Guide".into(),
    };
    let ineligible = Document {
        id: "skip".into(),
        title: String::new(),
    };
    assert_eq!(
        scout
            .import(
                futures::stream::iter([Ok(document.clone()), Ok(ineligible)]),
                NonZeroUsize::new(2).unwrap()
            )
            .await
            .unwrap(),
        1
    );
    assert_eq!(driver.count::<Document>().await.unwrap(), 1);
    let options = SearchOptions {
        sort: Some(("title".into(), true)),
        highlight_fields: vec!["title".into()],
        ..Default::default()
    }
    .where_in("title", ["Rust Guide", "Rust reference"])
    .where_not_in("title", ["Private notes", "Rust reference"]);
    let result = scout
        .paginate::<Document>("Rust", NonZeroUsize::MIN, NonZeroUsize::MIN, options)
        .await
        .unwrap();
    assert_eq!(result.total, 1);
    assert_eq!(result.page, Some(1));
    assert!(!result.has_more_pages());
    assert_eq!(result.hits[0].document.id, "product-1");
    assert!(result.hits[0].highlights.is_some());
    scout
        .sync(&Document {
            title: "Rust Systems".into(),
            ..document.clone()
        })
        .await
        .unwrap();
    scout.remove::<Document>(&document.id).await.unwrap();
    scout.remove::<Document>(&document.id).await.unwrap();
    scout.flush::<Document>().await.unwrap();
    assert_eq!(driver.count::<Document>().await.unwrap(), 0);
}

#[tokio::test]
async fn scout_runs_typesense_lifecycle_over_http() {
    let rows = Arc::new(Mutex::new(Vec::<Value>::new()));
    let app = Router::new().fallback(move |request: Request| {
        let rows = rows.clone();
        async move {
            let (request, body) = request.into_parts();
            assert_eq!(request.headers["x-typesense-api-key"], "fixture-key");
            let data = to_bytes(body, 4096).await.unwrap();
            let query = request.uri.query().unwrap_or_default();
            let mut rows = rows.lock().unwrap();
            match (request.method.as_str(), request.uri.path()) {
                ("GET", "/health") => Json(json!({"ok":true})).into_response(),
                ("POST", "/collections") => {
                    assert_eq!(serde_json::from_slice::<Value>(&data).unwrap()["name"], "rf_scout_test");
                    (StatusCode::CREATED, Json(json!({}))).into_response()
                },
                ("POST", "/collections/rf_scout_test/documents/import") => {
                    assert_eq!(query,"action=upsert");
                    let doc: Value = serde_json::from_slice(&data).unwrap();
                    if doc["title"] == "rejected" {
                        return "{\"success\":false,\"error\":\"private fixture\"}\n".into_response();
                    }
                    rows.retain(|row| row["id"] != doc["id"]);
                    rows.push(doc);
                    "{\"success\":true}\n".into_response()
                },
                ("GET", "/collections/rf_scout_test") => Json(json!({"num_documents":rows.len()})).into_response(),
                ("GET", "/collections/rf_scout_test/documents/search") => {
                    assert!(query.contains("title%3A%3D%5B%60Rust+Guide%60%2C%60Rust+reference%60%5D"));
                    assert!(query.contains("title%3A%21%3D%5B%60Private+notes%60%2C%60Rust+reference%60%5D"));
                    assert!(query.contains("sort_by=title%3Aasc"));
                    Json(json!({"found":rows.len(),"search_time_ms":1,"hits":[{
                        "document":&rows[0],"text_match":32,"highlights":[{"field":"title","snippet":"<mark>Rust</mark> Guide"}]
                    }]})).into_response()
                },
                ("DELETE", "/collections/rf_scout_test/documents/product-1") => {
                    assert_eq!(query,"ignore_not_found=true");
                    rows.clear();
                    Json(json!({})).into_response()
                },
                ("DELETE", "/collections/rf_scout_test/documents") => {
                    assert_eq!(query,"truncate=true");
                    rows.clear();
                    Json(json!({"num_deleted":0})).into_response()
                },
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let driver = TypesenseDriver::new(&host, "fixture-key").unwrap();
    lifecycle(&driver).await;
    let rejected = driver
        .index(&Document {
            id: "error".into(),
            title: "rejected".into(),
        })
        .await
        .unwrap_err();
    assert!(matches!(rejected, SearchError::IndexError(_)));
    assert!(!rejected.to_string().contains("private fixture"));
    assert!(matches!(
        driver
            .search::<Document>(
                "Rust",
                Some(SearchOptions::new().filter("title", "x` || y"))
            )
            .await,
        Err(SearchError::InvalidQuery(_))
    ));
    assert!(matches!(
        driver
            .search::<Document>("Rust", Some(SearchOptions::new().limit(0)))
            .await,
        Err(SearchError::InvalidQuery(_))
    ));
    server.abort();
}

#[tokio::test]
#[ignore = "requires a fresh disposable Typesense service with RF_TYPESENSE_TEST_URL and RF_TYPESENSE_TEST_KEY"]
async fn real_typesense_scout_lifecycle() {
    let url = std::env::var("RF_TYPESENSE_TEST_URL").unwrap();
    let key = std::env::var("RF_TYPESENSE_TEST_KEY").unwrap();
    let driver = TypesenseDriver::new(&url, &key).unwrap();
    lifecycle(&driver).await;
    let documents = ["Rust Guide", "Rust reference", "Rust internal"]
        .into_iter()
        .enumerate()
        .map(|(index, title)| Document {
            id: format!("membership-{index}"),
            title: title.into(),
        })
        .collect::<Vec<_>>();
    driver.index_many(documents.iter().collect()).await.unwrap();
    let scout = Scout::new(&driver);
    let report = scout
        .paginate::<Document>(
            "Rust",
            NonZeroUsize::MIN,
            NonZeroUsize::MIN,
            SearchOptions::new()
                .where_in("title", ["Rust Guide", "Rust reference"])
                .where_not_in("title", ["Rust reference"]),
        )
        .await
        .unwrap();
    assert_eq!(report.total, 1);
    assert_eq!(report.hits[0].document.id, "membership-0");
    assert!(!report.has_more_pages());
    scout.flush::<Document>().await.unwrap();
}
