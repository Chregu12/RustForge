#![cfg(feature = "semantic")]

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use rf_ai::{CohereRerankProvider, OpenAiProvider, Reranker};
use rf_search::semantic::{
    AnnIndex, AnnTuning, DistanceMetric, SemanticDocument, SemanticIndex, SemanticOptions,
};
use serde_json::{json, Value};
use sqlx::{postgres::PgPoolOptions, AssertSqlSafe};
use tokio::{net::TcpListener, sync::mpsc};

async fn embeddings(
    State(recorded): State<mpsc::UnboundedSender<Value>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> (StatusCode, Json<Value>) {
    assert_eq!(headers["authorization"], "Bearer local-search-key");
    assert_eq!(request["model"], "fixture-vector-model");
    assert_eq!(request["dimensions"], 2);
    let input = request["input"].as_array().unwrap();
    let rows = input
        .iter()
        .enumerate()
        .rev()
        .map(|(index, text)| {
            let vector = match text.as_str().unwrap() {
                "nearest" | "query" => json!([1.0, 0.0]),
                "second" => json!([0.8, 0.2]),
                "wrong-size" => json!([1.0]),
                _ => json!([0.0, 1.0]),
            };
            json!({"index":index,"embedding":vector})
        })
        .collect::<Vec<_>>();
    recorded.send(request).unwrap();
    (StatusCode::OK, Json(json!({"data":rows})))
}

async fn reranker(headers: HeaderMap, Json(request): Json<Value>) -> Json<Value> {
    assert_eq!(headers["authorization"], "Bearer local-rank-key");
    assert_eq!(request["documents"], json!(["nearest", "second"]));
    assert_eq!(request["top_n"], 1);
    Json(json!({"results":[{"index":1,"relevance_score":0.95}]}))
}

fn document(id: &str, revision: i64, text: &str) -> SemanticDocument {
    SemanticDocument {
        id: id.into(),
        revision,
        text: text.into(),
        metadata: json!({"title": text}),
    }
}

#[tokio::test]
#[ignore = "requires a disposable local PostgreSQL database with pgvector 0.8 or later"]
async fn native_embeddings_postgres_lifecycle_and_ann_indexes() {
    let url = std::env::var("RF_SEARCH_TEST_POSTGRES_URL").unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect(&url)
        .await
        .unwrap();
    let schema = format!("rf_semantic_{}", std::process::id());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&pool)
        .await
        .unwrap();

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (recorded, mut requests) = mpsc::unbounded_channel();
    let app = Router::new()
        .route("/embeddings", post(embeddings))
        .route("/rerank", post(reranker))
        .with_state(recorded);
    let fixture = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider = OpenAiProvider::new("local-search-key")
        .with_base_url(&base)
        .with_embedding_model("fixture-vector-model")
        .with_embedding_dimensions(2);

    let index =
        SemanticIndex::new(pool.clone(), provider.clone(), &schema, "documents", 2).unwrap();
    let another_handle =
        SemanticIndex::new(pool.clone(), provider.clone(), &schema, "documents", 2).unwrap();
    let (first, second) = tokio::join!(index.initialize(), another_handle.initialize());
    first.unwrap();
    second.unwrap();
    let wrong_index = SemanticIndex::new(pool.clone(), provider, &schema, "documents", 3).unwrap();
    assert!(wrong_index.initialize().await.is_err());

    let scope = "tenant '1'";
    assert_eq!(
        index
            .upsert(
                scope,
                &[
                    document("near", 1, "nearest"),
                    document("second", 1, "second"),
                    document("third", 1, "third"),
                ]
            )
            .await
            .unwrap(),
        3
    );
    assert_eq!(
        requests.recv().await.unwrap()["input"],
        json!(["nearest", "second", "third"])
    );
    assert_eq!(
        index
            .upsert("other-tenant", &[document("other", 1, "nearest")])
            .await
            .unwrap(),
        1
    );
    assert!(index
        .upsert(
            scope,
            &[
                document("new", 1, "nearest"),
                document("invalid", 1, "wrong-size")
            ]
        )
        .await
        .is_err());
    assert!(index.document(scope, "new").await.unwrap().is_none());

    let mut options = SemanticOptions::new(3);
    options.max_distance = Some(0.5);
    let exact = index.search(scope, "query", &options).await.unwrap();
    assert_eq!(
        exact.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(),
        ["near", "second"]
    );

    let ranker = Reranker::new(
        CohereRerankProvider::new("local-rank-key", "fixture")
            .unwrap()
            .with_base_url(&base),
    );
    let ranked = index
        .rerank(scope, "query", &options, &ranker, 1)
        .await
        .unwrap();
    assert_eq!(ranked[0].document.id, "second");
    assert_eq!(ranked[0].relevance_score, 0.95);
    assert_eq!(ranked[0].document.metadata["title"], "second");

    index
        .create_ann_index(
            "semantic_hnsw_idx",
            DistanceMetric::Cosine,
            AnnIndex::Hnsw {
                m: 16,
                ef_construction: 64,
            },
            true,
        )
        .await
        .unwrap();
    let hnsw = index
        .search_ann(
            scope,
            "query",
            &options,
            AnnTuning::Hnsw {
                ef_search: 40,
                iterative: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(hnsw, exact);
    assert!(index.drop_ann_index("semantic_hnsw_idx").await.unwrap());
    assert!(!index.drop_ann_index("semantic_hnsw_idx").await.unwrap());

    index
        .create_ann_index(
            "semantic_ivf_idx",
            DistanceMetric::Cosine,
            AnnIndex::IvfFlat { lists: 1 },
            false,
        )
        .await
        .unwrap();
    let ivf = index
        .search_ann(scope, "query", &options, AnnTuning::IvfFlat { probes: 1 })
        .await
        .unwrap();
    assert_eq!(ivf, exact);
    assert!(index.delete(scope, "near", 3).await.unwrap());
    assert_eq!(
        index
            .upsert(scope, &[document("near", 2, "nearest")])
            .await
            .unwrap(),
        0
    );
    assert!(index.document(scope, "near").await.unwrap().is_none());
    assert_eq!(
        index
            .upsert(scope, &[document("near", 4, "second")])
            .await
            .unwrap(),
        1
    );
    let stored = index.document(scope, "near").await.unwrap().unwrap();
    assert_eq!(stored.revision, 4);
    assert_eq!(stored.metadata["title"], "second");

    assert!(index.delete(scope, "unseen", 5).await.unwrap());
    assert_eq!(
        index
            .upsert(scope, &[document("unseen", 1, "nearest")])
            .await
            .unwrap(),
        0
    );
    assert!(index.document(scope, "unseen").await.unwrap().is_none());
    assert!(index
        .document("other-tenant", "other")
        .await
        .unwrap()
        .is_some());
    fixture.abort();
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await
        .unwrap();
}
