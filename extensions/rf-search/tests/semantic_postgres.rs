#![cfg(feature = "semantic")]

use std::time::Duration;

use async_trait::async_trait;
use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
use rf_ai::{AiError, AiResult, EmbeddingProvider};
use rf_search::semantic::{
    DistanceMetric, PgVectorQuery, SemanticHit, SemanticOptions, SemanticSearch,
    SemanticSearchError,
};
use rf_vector::{pgvector::BindVectorError, Vector};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use tokio::{net::TcpListener, sync::mpsc, time::timeout};

const SCOPE: &str = "owner's workspace";
const CATEGORY: &str = "writer's draft \\ archive";
const TEXT: &str = "où est le document 'Sol' ?";
const WAIT: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
struct EmbedRequest {
    texts: Vec<String>,
}

async fn embed(
    State(requests): State<mpsc::UnboundedSender<Vec<String>>>,
    Json(request): Json<EmbedRequest>,
) -> (StatusCode, Json<Value>) {
    let response = match request.texts.first().map(String::as_str) {
        Some(TEXT) => (StatusCode::OK, json!([[1.0, 0.0]])),
        Some("rate-limited") => (StatusCode::TOO_MANY_REQUESTS, json!({"error": "quota"})),
        Some("unexpected-count") => (StatusCode::OK, json!([[1.0, 0.0], [0.0, 1.0]])),
        Some("unexpected-dimensions") => (StatusCode::OK, json!([[1.0]])),
        _ => (
            StatusCode::BAD_REQUEST,
            json!({"error": "unexpected query"}),
        ),
    };
    requests.send(request.texts).unwrap();
    (response.0, Json(response.1))
}

struct HttpEmbeddingMock {
    client: reqwest::Client,
    url: String,
}

#[async_trait]
impl EmbeddingProvider for HttpEmbeddingMock {
    async fn embed(&self, texts: &[String]) -> AiResult<Vec<Vec<f32>>> {
        let response = self
            .client
            .post(&self.url)
            .json(&json!({"texts": texts}))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(AiError::Api {
                status: response.status().as_u16(),
                body: response.text().await?,
            });
        }
        Ok(response.json().await?)
    }
}

fn query() -> PgVectorQuery {
    PgVectorQuery::new("pg_temp.SemanticDocs", "DocKey", "Vector", "workspace", 2)
        .unwrap()
        .with_filter_columns(&["group"])
        .unwrap()
}

fn build_options(limit: u32) -> SemanticOptions {
    SemanticOptions::new(limit).with_filter("group", CATEGORY)
}

fn match_ids(hits: &[SemanticHit]) -> Vec<&str> {
    hits.iter().map(|hit| hit.id.as_str()).collect()
}

#[test]
fn rejects_invalid_table_column_and_dimension_configuration() {
    for table in [
        "workspace.docs.extra",
        ".docs",
        "schema.",
        "café",
        "1doc",
        "doc name",
    ] {
        assert!(matches!(
            PgVectorQuery::new(table, "DocKey", "Vector", "workspace", 2),
            Err(SemanticSearchError::Configuration(_)),
        ));
    }
    for column in ["", "bad.column", "some\"column", &"a".repeat(64)] {
        assert!(matches!(
            PgVectorQuery::new("schema.docs", column, "Vector", "workspace", 2),
            Err(SemanticSearchError::Configuration(_)),
        ));
    }
    assert!(matches!(
        PgVectorQuery::new("schema.docs", "DocKey", "Vector", "workspace", 0),
        Err(SemanticSearchError::Configuration(_)),
    ));
    assert!(query().with_filter_columns(&["unqualified.only"]).is_err());
}

#[tokio::test]
async fn rejects_invalid_search_before_running_database_queries() {
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(100))
        .connect_lazy("postgresql://127.0.0.1:1/postgres")
        .unwrap();
    let valid = Vector::new(vec![1.0, 0.0]);
    let query = query();
    let mut options = SemanticOptions::default();
    assert!(matches!(
        query.search(&pool, &valid, "", &options).await,
        Err(SemanticSearchError::InvalidQuery(_))
    ));
    assert!(matches!(
        query
            .search(&pool, &Vector::new(vec![1.0]), SCOPE, &options)
            .await,
        Err(SemanticSearchError::Dimensions {
            expected: 2,
            actual: 1
        }),
    ));
    assert!(matches!(
        query
            .search(&pool, &Vector::new(vec![0.0, f32::NAN]), SCOPE, &options)
            .await,
        Err(SemanticSearchError::InvalidVector(
            BindVectorError::NonFinite(1)
        )),
    ));
    assert!(matches!(
        query
            .search(&pool, &Vector::new(vec![0.0, -0.0]), SCOPE, &options)
            .await,
        Err(SemanticSearchError::InvalidQuery(_)),
    ));
    options.max_distance = Some(f64::NAN);
    assert!(matches!(
        query.search(&pool, &valid, SCOPE, &options).await,
        Err(SemanticSearchError::InvalidQuery(_))
    ));
    assert!(matches!(
        query
            .search(&pool, &valid, SCOPE, &SemanticOptions::new(0))
            .await,
        Err(SemanticSearchError::InvalidQuery(_))
    ));
}

#[tokio::test]
#[ignore = "requires a disposable local PostgreSQL database with pgvector installed"]
async fn http_embedding_and_scoped_pgvector_search() {
    let url = std::env::var("RF_SEARCH_TEST_POSTGRES_URL")
        .expect("use a disposable local PostgreSQL database with pgvector");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(WAIT)
        .connect(&url)
        .await
        .unwrap();
    sqlx::query(
        r#"CREATE TEMP TABLE "SemanticDocs" (
            "DocKey" bigint PRIMARY KEY,
            workspace varchar NOT NULL,
            "group" text NOT NULL,
            "Vector" vector(2)
        )"#,
    )
    .execute(&pool)
    .await
    .unwrap();

    for (id, scope, category, vector) in [
        (1, SCOPE, CATEGORY, Some("[1,0]")),
        (2, SCOPE, CATEGORY, Some("[2,0]")),
        (3, SCOPE, CATEGORY, Some("[1,1]")),
        (4, SCOPE, CATEGORY, Some("[0,1]")),
        (5, SCOPE, CATEGORY, Some("[-1,0]")),
        (6, SCOPE, CATEGORY, None),
        (7, SCOPE, CATEGORY, Some("[0,0]")),
        (8, "other workspace", CATEGORY, Some("[1,0]")),
        (9, SCOPE, "published", Some("[1,0]")),
    ] {
        sqlx::query(r#"INSERT INTO pg_temp."SemanticDocs" VALUES ($1, $2, $3, $4::text::vector)"#)
            .bind(i64::from(id))
            .bind(scope)
            .bind(category)
            .bind(vector)
            .execute(&pool)
            .await
            .unwrap();
    }

    let (request_sender, mut requests) = mpsc::unbounded_channel();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mock = HttpEmbeddingMock {
        client: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(WAIT)
            .build()
            .unwrap(),
        url: format!("http://{}/embeddings", listener.local_addr().unwrap()),
    };
    let router = Router::new()
        .route("/embeddings", post(embed))
        .with_state(request_sender);
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let query = query();
    let search = SemanticSearch::new(query.clone(), mock);
    let mut options = build_options(3);
    options.max_distance = Some(1.0);
    let hits = search.search(&pool, TEXT, SCOPE, &options).await.unwrap();
    assert_eq!(match_ids(&hits), ["1", "2", "3"]);
    assert_eq!(hits[0].distance, 0.0);
    assert_eq!(hits[1].distance, 0.0);
    assert!((hits[2].distance - (1.0 - 1.0 / 2.0f64.sqrt())).abs() < 1e-6);
    assert_eq!(
        timeout(WAIT, requests.recv()).await.unwrap().unwrap(),
        [TEXT]
    );

    let embedding = search.embed_query(TEXT).await.unwrap();
    assert_eq!(
        timeout(WAIT, requests.recv()).await.unwrap().unwrap(),
        [TEXT]
    );
    let hits = query
        .search(&pool, &embedding, SCOPE, &build_options(10))
        .await
        .unwrap();
    assert_eq!(match_ids(&hits), ["1", "2", "3", "4", "5"]);
    let hits = query
        .search(&pool, &embedding, "other workspace", &build_options(10))
        .await
        .unwrap();
    assert_eq!(match_ids(&hits), ["8"]);
    let hits = query
        .search(
            &pool,
            &embedding,
            SCOPE,
            &SemanticOptions::new(2).with_filter("group", "published"),
        )
        .await
        .unwrap();
    assert_eq!(match_ids(&hits), ["9"]);
    assert!(query
        .search(&pool, &embedding, "owner workspace", &build_options(10))
        .await
        .unwrap()
        .is_empty());

    options.limit = 10;
    options.max_distance = Some(0.0);
    assert_eq!(
        match_ids(
            &query
                .search(&pool, &embedding, SCOPE, &options)
                .await
                .unwrap()
        ),
        ["1", "2"]
    );
    options.max_distance = None;
    options.metric = DistanceMetric::Euclidean;
    let hits = query
        .search(&pool, &embedding, SCOPE, &options)
        .await
        .unwrap();
    assert_eq!(match_ids(&hits), ["1", "2", "3", "7", "4", "5"]);
    assert!((hits[4].distance - 2.0f64.sqrt()).abs() < 1e-6);
    options.metric = DistanceMetric::DotProduct;
    options.max_distance = Some(-1.0);
    let hits = query
        .search(&pool, &embedding, SCOPE, &options)
        .await
        .unwrap();
    assert_eq!(match_ids(&hits), ["2", "1", "3"]);
    assert_eq!(hits[0].distance, -2.0);

    let mut transaction = pool.begin().await.unwrap();
    sqlx::query(r#"INSERT INTO pg_temp."SemanticDocs" VALUES (0, $1, $2, '[1,0]')"#)
        .bind(SCOPE)
        .bind(CATEGORY)
        .execute(&mut *transaction)
        .await
        .unwrap();
    let hits = query
        .search(&mut *transaction, &embedding, SCOPE, &build_options(1))
        .await
        .unwrap();
    assert_eq!(match_ids(&hits), ["0"]);
    transaction.rollback().await.unwrap();
    let hits = query
        .search(&pool, &embedding, SCOPE, &build_options(1))
        .await
        .unwrap();
    assert_eq!(match_ids(&hits), ["1"]);

    assert!(matches!(
        search.search(&pool, "rate-limited", SCOPE, &options).await,
        Err(SemanticSearchError::Provider(AiError::Api {
            status: 429,
            ..
        })),
    ));
    assert_eq!(
        timeout(WAIT, requests.recv()).await.unwrap().unwrap(),
        ["rate-limited"]
    );
    assert!(matches!(
        search
            .search(&pool, "unexpected-count", SCOPE, &options)
            .await,
        Err(SemanticSearchError::EmbeddingCount(2)),
    ));
    assert_eq!(
        timeout(WAIT, requests.recv()).await.unwrap().unwrap(),
        ["unexpected-count"]
    );
    assert!(matches!(
        search
            .search(&pool, "unexpected-dimensions", SCOPE, &options)
            .await,
        Err(SemanticSearchError::Dimensions {
            expected: 2,
            actual: 1
        }),
    ));
    assert_eq!(
        timeout(WAIT, requests.recv()).await.unwrap().unwrap(),
        ["unexpected-dimensions"]
    );
    assert!(matches!(
        search
            .search(
                &pool,
                TEXT,
                SCOPE,
                &options.with_filter("workspace", "other workspace")
            )
            .await,
        Err(SemanticSearchError::InvalidQuery(_)),
    ));
    assert!(matches!(
        search.search(&pool, "  ", SCOPE, &build_options(1)).await,
        Err(SemanticSearchError::InvalidQuery(_)),
    ));
    assert!(requests.try_recv().is_err());
    server.abort();
    pool.close().await;
}
