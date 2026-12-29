#![cfg(any(feature = "algolia", feature = "meilisearch"))]

use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    Json, Router,
};
use rf_search::{SearchDriver, SearchError, SearchOptions, Searchable};
use serde::{ser::Error as _, Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

const INDEX: &str = "test_documents";
const DOCUMENT_ID: &str = "document-42";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct TestDoc {
    id: String,
    title: String,
}

impl TestDoc {
    fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            title: "Rust search".into(),
        }
    }
}

impl Searchable for TestDoc {
    type Model = Self;

    fn searchable_fields() -> Vec<&'static str> {
        vec!["title"]
    }

    fn to_searchable(&self) -> Self::Model {
        self.clone()
    }

    fn search_id(&self) -> String {
        self.id.clone()
    }

    fn index_name() -> &'static str {
        INDEX
    }

    fn filterable_fields() -> Vec<&'static str> {
        vec!["title"]
    }

    fn sortable_fields() -> Vec<&'static str> {
        vec!["title"]
    }
}

#[derive(Clone, Deserialize)]
enum TestModel {
    Document(TestDoc),
    Scalar,
    Broken,
}

impl Serialize for TestModel {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Document(document) => document.serialize(serializer),
            Self::Scalar => serializer.serialize_str("not an object"),
            Self::Broken => Err(S::Error::custom("fixture serialization failed")),
        }
    }
}

impl Searchable for TestModel {
    type Model = Self;

    fn searchable_fields() -> Vec<&'static str> {
        TestDoc::searchable_fields()
    }

    fn to_searchable(&self) -> Self::Model {
        self.clone()
    }

    fn search_id(&self) -> String {
        match self {
            Self::Document(document) => document.search_id(),
            Self::Scalar | Self::Broken => "invalid-document".into(),
        }
    }

    fn index_name() -> &'static str {
        INDEX
    }
}

struct ObservedRequest {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Option<Value>,
}

#[derive(Clone)]
struct ServerState {
    observed: mpsc::UnboundedSender<ObservedRequest>,
    responses: Arc<Mutex<VecDeque<(StatusCode, Value)>>>,
}

async fn record(State(state): State<ServerState>, request: Request) -> (StatusCode, Json<Value>) {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, 65_536).await.unwrap();
    let body = (!bytes.is_empty()).then(|| serde_json::from_slice(&bytes).unwrap());
    state
        .observed
        .send(ObservedRequest {
            method: parts.method,
            uri: parts.uri,
            headers: parts.headers,
            body,
        })
        .unwrap();
    let (status, json) = state.responses.lock().unwrap().pop_front().unwrap_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "message": "unexpected fixture request" }),
    ));
    (status, Json(json))
}

struct HttpFixture {
    origin: String,
    observed: mpsc::UnboundedReceiver<ObservedRequest>,
    server: JoinHandle<()>,
}

impl HttpFixture {
    async fn start(responses: impl Into<VecDeque<(StatusCode, Value)>>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (sender, observed) = mpsc::unbounded_channel();
        let app = Router::new().fallback(record).with_state(ServerState {
            observed: sender,
            responses: Arc::new(Mutex::new(responses.into())),
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            origin,
            observed,
            server,
        }
    }

    fn next(&mut self, method: Method, path: &str) -> ObservedRequest {
        let request = self.observed.try_recv().expect("expected one HTTP request");
        assert_eq!(request.method, method);
        assert_eq!(request.uri.path(), path);
        request
    }

    fn assert_no_requests(&mut self) {
        assert!(matches!(
            self.observed.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn assert_rejects_invalid_documents(driver: &impl SearchDriver) {
    let valid = TestModel::Document(TestDoc::new(DOCUMENT_ID));
    for (invalid, message) in [
        (TestModel::Scalar, "expected a JSON object"),
        (TestModel::Broken, "fixture serialization failed"),
    ] {
        let single = driver.index(&invalid).await.unwrap_err();
        assert!(matches!(single, SearchError::IndexError(ref text) if text.contains(message)));

        let batch = driver.index_many(vec![&valid, &invalid]).await.unwrap_err();
        assert!(matches!(batch, SearchError::IndexError(ref text) if text.contains(message)));
    }
    driver.index_many::<TestDoc>(vec![]).await.unwrap();
}

#[cfg(feature = "algolia")]
mod algolia {
    use super::*;
    use rf_search::drivers::{AlgoliaConfig, AlgoliaDriver};

    fn driver(fixture: &HttpFixture) -> AlgoliaDriver {
        AlgoliaDriver::new(
            AlgoliaConfig::new("FIXTURE_APP", "fixture-key")
                .api_url(format!("{}/algolia/", fixture.origin))
                .timeout(5),
        )
    }

    #[tokio::test]
    async fn writes_object_payloads_and_encodes_ids_as_single_segments() {
        let ok = (StatusCode::OK, json!({ "taskID": 1 }));
        let mut fixture = HttpFixture::start([ok.clone(), ok.clone(), ok]).await;
        let driver = driver(&fixture);
        let document = TestDoc::new("section/α?draft#100%");
        let second = TestDoc::new(DOCUMENT_ID);

        driver.index(&document).await.unwrap();
        driver.index_many(vec![&document, &second]).await.unwrap();
        driver.delete::<TestDoc>(&document.id).await.unwrap();
        for id in ["", ".", "..", "a\tb"] {
            assert!(matches!(
                driver.delete::<TestDoc>(id).await,
                Err(SearchError::InvalidQuery(_))
            ));
        }

        let document_path = "/algolia/1/indexes/test_documents/section%2F%CE%B1%3Fdraft%23100%25";
        let put = fixture.next(Method::PUT, document_path);
        assert_eq!(put.headers["x-algolia-application-id"], "FIXTURE_APP");
        assert_eq!(put.headers["x-algolia-api-key"], "fixture-key");
        assert_eq!(put.headers["content-type"], "application/json");
        assert_eq!(put.uri.query(), None);
        assert_eq!(put.body, Some(json!(document)));

        let batch = fixture.next(Method::POST, "/algolia/1/indexes/test_documents/batch");
        assert_eq!(
            batch.body,
            Some(json!({"requests": [
                {"action": "addObject", "body": {
                    "objectID": document.id, "id": document.id, "title": document.title
                }},
                {"action": "addObject", "body": {
                    "objectID": second.id, "id": second.id, "title": second.title
                }}
            ]}))
        );
        let delete = fixture.next(Method::DELETE, document_path);
        assert_eq!(delete.uri.query(), None);
        assert_eq!(delete.body, None);
        fixture.assert_no_requests();
    }

    #[tokio::test]
    async fn invalid_documents_fail_before_any_http_request() {
        let mut fixture = HttpFixture::start([]).await;
        assert_rejects_invalid_documents(&driver(&fixture)).await;
        fixture.assert_no_requests();
    }

    #[tokio::test]
    async fn search_sends_exact_offset_and_length_and_preserves_provider_errors() {
        let mut fixture = HttpFixture::start([
            (
                StatusCode::OK,
                json!({
                    "hits": [{
                        "id": DOCUMENT_ID,
                        "objectID": DOCUMENT_ID,
                        "title": "Rust search",
                        "_highlightResult": {"title": {"value": "<em>Rust</em> search"}}
                    }],
                    "nbHits": 42,
                    "processingTimeMS": 7
                }),
            ),
            (StatusCode::OK, json!({"hits": [], "nbHits": 42})),
            (
                StatusCode::BAD_REQUEST,
                json!({"message": "fixture rejected the query"}),
            ),
        ])
        .await;
        let driver = driver(&fixture);
        let results = driver
            .search::<TestDoc>(
                "Rust",
                Some(SearchOptions::new().offset(17).limit(5).highlight("title")),
            )
            .await
            .unwrap();
        assert_eq!(results.total, 42);
        assert_eq!(results.hits[0].document, TestDoc::new(DOCUMENT_ID));
        assert_eq!(
            results.hits[0].highlights.as_ref().unwrap()["title"],
            ["<em>Rust</em> search"]
        );
        assert_eq!(results.processing_time_ms, 7);
        assert_eq!((results.page, results.per_page), (Some(3), Some(5)));

        let empty = driver
            .search::<TestDoc>("Rust", Some(SearchOptions::new().offset(17).limit(0)))
            .await
            .unwrap();
        assert_eq!(empty.total, 42);
        assert!(empty.hits.is_empty());
        assert_eq!((empty.page, empty.per_page), (None, Some(0)));

        let error = driver.search::<TestDoc>("Rust", None).await.unwrap_err();
        assert!(matches!(error, SearchError::QueryError(ref message)
            if message.contains("400") && message.contains("fixture rejected the query")));

        let query_path = "/algolia/1/indexes/test_documents/query";
        assert_eq!(
            fixture.next(Method::POST, query_path).body,
            Some(json!({"query":"Rust","offset":17,"length":5,"attributesToHighlight":["title"]}))
        );
        assert_eq!(
            fixture.next(Method::POST, query_path).body,
            Some(json!({"query":"Rust","offset":17,"length":0}))
        );
        assert_eq!(
            fixture.next(Method::POST, query_path).body,
            Some(json!({"query":"Rust","offset":0,"length":10}))
        );
        fixture.assert_no_requests();
    }

    #[tokio::test]
    async fn scout_applies_algolia_settings_waits_for_replicas_and_routes_sorted_queries() {
        let accepted = (StatusCode::OK, json!({"taskID":17}));
        let done = (StatusCode::OK, json!({"status":"published"}));
        let mut fixture = HttpFixture::start([
            accepted.clone(),
            done.clone(),
            (StatusCode::OK, json!({"replicas":["existing-replica"]})),
            accepted.clone(),
            done.clone(),
            accepted.clone(),
            done.clone(),
            accepted,
            done,
            (StatusCode::OK, json!({"hits":[],"nbHits":0})),
        ])
        .await;
        let driver = driver(&fixture);
        rf_search::Scout::new(&driver)
            .sync_settings::<TestDoc>()
            .await
            .unwrap();
        let prefix = "/algolia/1/indexes";
        let settings = fixture
            .next(Method::PUT, &format!("{prefix}/{INDEX}/settings"))
            .body
            .unwrap();
        assert_eq!(settings["attributesForFaceting"], json!(["title"]));
        fixture.next(Method::GET, &format!("{prefix}/{INDEX}/task/17"));
        fixture.next(Method::GET, &format!("{prefix}/{INDEX}/settings"));
        let replicas = fixture
            .next(Method::PUT, &format!("{prefix}/{INDEX}/settings"))
            .body
            .unwrap();
        assert_eq!(
            replicas["replicas"],
            json!([
                "existing-replica",
                "test_documents_title_asc",
                "test_documents_title_desc"
            ])
        );
        fixture.next(Method::GET, &format!("{prefix}/{INDEX}/task/17"));
        for direction in ["asc", "desc"] {
            let name = format!("test_documents_title_{direction}");
            let replica = fixture
                .next(Method::PUT, &format!("{prefix}/{name}/settings"))
                .body
                .unwrap();
            assert_eq!(replica["ranking"][0], format!("{direction}(title)"));
            fixture.next(Method::GET, &format!("{prefix}/{name}/task/17"));
        }
        driver
            .search::<TestDoc>(
                "Rust",
                Some(
                    SearchOptions::new()
                        .filter("title", r#"Rust "search""#)
                        .where_in("title", ["Rust search", "Rust guide"])
                        .where_not_in("title", ["draft", "removed"])
                        .sort_by("title", false),
                ),
            )
            .await
            .unwrap();
        let request = fixture
            .next(
                Method::POST,
                &format!("{prefix}/test_documents_title_desc/query"),
            )
            .body
            .unwrap();
        assert_eq!(
            request["filters"],
            r#"title:"Rust \"search\"" AND (title:"Rust search" OR title:"Rust guide") AND NOT title:"draft" AND NOT title:"removed""#
        );
        fixture.assert_no_requests();
    }
}

#[cfg(feature = "meilisearch")]
mod meilisearch {
    use super::*;
    use rf_search::drivers::MeilisearchDriver;

    fn driver(fixture: &HttpFixture) -> MeilisearchDriver {
        MeilisearchDriver::new(&fixture.origin, Some("fixture-key")).unwrap()
    }

    fn task(kind: &str) -> (StatusCode, Value) {
        (
            StatusCode::ACCEPTED,
            json!({
                "taskUid": 1,
                "indexUid": INDEX,
                "status": "enqueued",
                "type": kind,
                "enqueuedAt": "2026-01-01T00:00:00Z"
            }),
        )
    }

    #[tokio::test]
    async fn sends_documents_and_keeps_delete_ids_in_the_payload() {
        let write = task("documentAdditionOrUpdate");
        let mut fixture =
            HttpFixture::start([write.clone(), write, task("documentDeletion")]).await;
        let driver = driver(&fixture);
        let first = TestDoc::new(DOCUMENT_ID);
        let second = TestDoc::new("document-43");
        let id = "section/α?draft#100%";

        driver.index(&first).await.unwrap();
        driver.index_many(vec![&first, &second]).await.unwrap();
        driver.delete::<TestDoc>(id).await.unwrap();

        let single = fixture.next(Method::POST, "/indexes/test_documents/documents");
        assert_eq!(single.uri.query(), Some("primaryKey=id"));
        assert_eq!(single.headers["authorization"], "Bearer fixture-key");
        assert_eq!(single.headers["content-type"], "application/json");
        assert_eq!(single.body, Some(json!([first])));
        let batch = fixture.next(Method::POST, "/indexes/test_documents/documents");
        assert_eq!(batch.uri.query(), Some("primaryKey=id"));
        assert_eq!(batch.body, Some(json!([first, second])));
        let delete = fixture.next(
            Method::POST,
            "/indexes/test_documents/documents/delete-batch",
        );
        assert_eq!(delete.uri.query(), None);
        assert_eq!(delete.body, Some(json!([id])));
        fixture.assert_no_requests();
    }

    #[tokio::test]
    async fn invalid_documents_fail_before_any_http_request() {
        let mut fixture = HttpFixture::start([]).await;
        assert_rejects_invalid_documents(&driver(&fixture)).await;
        fixture.assert_no_requests();
    }

    #[tokio::test]
    async fn search_sends_exact_offset_and_limit_and_preserves_provider_errors() {
        let mut fixture = HttpFixture::start([
            (
                StatusCode::OK,
                json!({
                    "hits": [TestDoc::new(DOCUMENT_ID)],
                    "estimatedTotalHits": 42,
                    "offset": 17,
                    "limit": 5,
                    "processingTimeMs": 7,
                    "query": "Rust"
                }),
            ),
            (
                StatusCode::OK,
                json!({
                    "hits": [],
                    "estimatedTotalHits": 42,
                    "offset": 17,
                    "limit": 0,
                    "processingTimeMs": 4,
                    "query": "Rust"
                }),
            ),
            (
                StatusCode::BAD_REQUEST,
                json!({
                    "code":"invalid_search_q",
                    "type":"invalid_request",
                    "message":"fixture rejected the query",
                    "link":"http://127.0.0.1/fixture-error"
                }),
            ),
        ])
        .await;
        let driver = driver(&fixture);
        let results = driver
            .search::<TestDoc>("Rust", Some(SearchOptions::new().offset(17).limit(5)))
            .await
            .unwrap();
        assert_eq!(results.total, 42);
        assert_eq!(results.hits[0].document, TestDoc::new(DOCUMENT_ID));
        assert_eq!((results.page, results.per_page), (Some(3), Some(5)));

        let empty = driver
            .search::<TestDoc>("Rust", Some(SearchOptions::new().offset(17).limit(0)))
            .await
            .unwrap();
        assert_eq!(empty.total, 42);
        assert!(empty.hits.is_empty());
        assert_eq!((empty.page, empty.per_page), (None, Some(0)));

        let error = driver.search::<TestDoc>("Rust", None).await.unwrap_err();
        assert!(matches!(error, SearchError::SearchError(ref message)
            if message.contains("fixture rejected the query")));

        for (offset, limit) in [(17, 5), (17, 0), (0, 10)] {
            let request = fixture.next(Method::POST, "/indexes/test_documents/search");
            let body = request.body.unwrap();
            assert_eq!(body["q"], "Rust");
            assert_eq!(body["offset"], offset);
            assert_eq!(body["limit"], limit);
        }
        fixture.assert_no_requests();
    }

    #[tokio::test]
    async fn scout_waits_for_meilisearch_import_and_maps_search_options_over_http() {
        let timestamp = "2026-01-01T00:00:00Z";
        let mut fixture = HttpFixture::start([
            task("documentAdditionOrUpdate"),
            (StatusCode::OK, json!({
                "uid":1, "indexUid":INDEX, "status":"succeeded", "type":"documentAdditionOrUpdate",
                "enqueuedAt":timestamp, "startedAt":timestamp, "finishedAt":timestamp, "duration":"PT0.1S",
                "details":{"receivedDocuments":1,"indexedDocuments":1},
            })),
            (StatusCode::OK, json!({
                "hits":[{"id":DOCUMENT_ID,"title":"Rust search","_rankingScore":0.92,
                  "_formatted":{"title":"<em>Rust</em> search"}}],
                "estimatedTotalHits":1,"offset":0,"limit":10,"processingTimeMs":3,"query":"Rust",
            })),
        ]).await;
        let driver = driver(&fixture).with_confirmed_writes(std::time::Duration::from_secs(2));
        let scout = rf_search::Scout::new(&driver);
        let source = futures::stream::iter([Ok(TestDoc::new(DOCUMENT_ID))]);
        assert_eq!(
            scout
                .import(source, std::num::NonZeroUsize::MIN)
                .await
                .unwrap(),
            1
        );
        fixture.next(Method::POST, "/indexes/test_documents/documents");
        fixture.next(Method::GET, "/tasks/1");

        let results = driver
            .search::<TestDoc>(
                "Rust",
                Some(
                    SearchOptions::new()
                        .filter("title", r#"Rust "search""#)
                        .where_in("title", ["Rust search", "Rust guide"])
                        .where_not_in("title", ["draft", "removed"])
                        .sort_by("title", false)
                        .highlight("title"),
                ),
            )
            .await
            .unwrap();
        assert_eq!(results.hits[0].score, 0.92);
        assert_eq!(
            results.hits[0].highlights.as_ref().unwrap()["title"],
            ["<em>Rust</em> search"]
        );
        let search = fixture
            .next(Method::POST, "/indexes/test_documents/search")
            .body
            .unwrap();
        assert_eq!(
            search["filter"],
            r#"title = "Rust \"search\"" AND title IN ["Rust search", "Rust guide"] AND title NOT IN ["draft", "removed"]"#
        );
        assert_eq!(search["sort"], json!(["title:desc"]));
        assert_eq!(search["attributesToHighlight"], json!(["title"]));
        assert_eq!(search["showRankingScore"], true);
        let invalid = driver
            .search::<TestDoc>(
                "Rust",
                Some(SearchOptions::new().filter("unconfigured", "search")),
            )
            .await;
        assert!(matches!(invalid, Err(SearchError::InvalidQuery(_))));
        fixture.assert_no_requests();
    }
}

#[cfg(feature = "meilisearch")]
#[tokio::test]
async fn meilisearch_transport_does_not_follow_provider_redirects() {
    use axum::{http::header, response::IntoResponse};
    use rf_search::drivers::MeilisearchDriver;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let sink = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let location = format!("http://{}/sink", sink.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let target = Router::new().fallback(move || {
        let count = count.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            Json(json!({"status":"available"}))
        }
    });
    let sink = tokio::spawn(async move { axum::serve(sink, target).await.unwrap() });
    let source = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}", source.local_addr().unwrap());
    let source_app = Router::new().fallback(move || {
        let location = location.clone();
        async move {
            (
                StatusCode::TEMPORARY_REDIRECT,
                [(header::LOCATION, location)],
            )
                .into_response()
        }
    });
    let source = tokio::spawn(async move { axum::serve(source, source_app).await.unwrap() });
    let driver = MeilisearchDriver::new(&base, Some("fixture-key")).unwrap();
    assert!(driver.health_check().await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    source.abort();
    sink.abort();
}

#[cfg(all(feature = "meilisearch", feature = "typesense"))]
#[test]
fn search_credentials_cannot_use_remote_plaintext() {
    use rf_search::drivers::{MeilisearchDriver, TypesenseDriver};
    assert!(MeilisearchDriver::new("http://remote.invalid", Some("fixture")).is_err());
    assert!(TypesenseDriver::new("http://remote.invalid", "fixture").is_err());
    assert!(MeilisearchDriver::new("http://127.0.0.1:1", Some("fixture")).is_ok());
    assert!(TypesenseDriver::new("http://127.0.0.1:1", "fixture").is_ok());
}
