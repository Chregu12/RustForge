#[allow(dead_code)]
mod support;

use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use rf_ai::{knowledge::XaiCollection, GeminiProvider, OpenAiProvider};
use serde_json::{json, Map, Value};
use support::{HttpFixture, Server};

fn fields() -> Map<String, Value> {
    Map::from_iter([("team".into(), json!("Docs"))])
}

#[tokio::test]
async fn azure_vector_store_upload_search_and_citations_are_deployment_scoped() {
    let mut fixture = HttpFixture::start([
        Json(json!({"id":"vs_docs"})).into_response(),
        Json(json!({"id":"file_fixture"})).into_response(),
        Json(json!({"id":"file_fixture","status":"in_progress"})).into_response(),
        Json(json!({"id":"file_fixture","status":"completed"})).into_response(),
        Json(json!({"data":[{"file_id":"file_fixture","filename":"policy.txt","score":0.98,"content":[{"text":"The limit is 20."}]}]})).into_response(),
        Json(json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{
            "type":"output_text","text":"The limit is 20.","annotations":[{"type":"file_citation","file_id":"file_fixture","filename":"policy.txt","index":0}]}]}]})).into_response(),
    ]).await;
    let client = OpenAiProvider::new("fixture-azure-key").with_azure_endpoint(&fixture.server.url);
    let store = client.create_vector_store("Docs").await.unwrap();
    assert_eq!(store.id(), "vs_docs");
    let create = fixture.request("/openai/v1/vector_stores");
    assert_eq!(create.headers["api-key"], "fixture-azure-key");
    assert!(!create.headers.contains_key("authorization"));

    let file = client
        .upload_vector_file("policy.txt", b"The limit is 20.".to_vec())
        .await
        .unwrap();
    let upload = fixture.request("/openai/v1/files");
    assert!(String::from_utf8_lossy(&upload.bytes).contains("filename=\"policy.txt\""));
    assert_eq!(
        store.attach(&file, fields()).await.unwrap().status,
        "in_progress"
    );
    assert_eq!(
        fixture
            .request("/openai/v1/vector_stores/vs_docs/files")
            .json()["attributes"]["team"],
        "Docs"
    );
    assert_eq!(store.file(&file).await.unwrap().status, "completed");
    fixture.request("/openai/v1/vector_stores/vs_docs/files/file_fixture");
    let hits = store
        .search_filtered("What is the limit?", 3, &fields())
        .await
        .unwrap();
    assert_eq!(hits[0].file_id, file);
    assert_eq!(
        fixture
            .request("/openai/v1/vector_stores/vs_docs/search")
            .json()["filters"]["value"],
        "Docs"
    );
    let answer = store
        .answer_filtered("deployment", "What is the limit?", 3, &fields())
        .await
        .unwrap();
    assert_eq!(answer.citations[0].file_id, file);
    let request = fixture.request("/openai/v1/responses").json();
    assert_eq!(request["model"], "deployment");
    assert_eq!(request["tools"][0]["vector_store_ids"], json!(["vs_docs"]));
    assert_eq!(request["tools"][0]["filters"]["value"], "Docs");
    fixture.finished();
}

#[tokio::test]
async fn gemini_resumes_upload_only_same_origin_and_queries_one_bound_store() {
    let app = Router::new()
        .route("/v1beta/fileSearchStores", post(|Json(body): Json<Value>| async move {
            assert_eq!(body["displayName"], "Docs");
            Json(json!({"name":"fileSearchStores/docs"}))
        }))
        .route("/upload/v1beta/fileSearchStores/docs:uploadToFileSearchStore", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["x-goog-api-key"], "fixture-genai");
            assert_eq!(headers["x-goog-upload-command"], "start");
            assert_eq!(body["customMetadata"][0]["stringValue"], "Docs");
            let host = headers["host"].to_str().unwrap();
            let upload = if body["displayName"] == "reject.txt" {
                "https://different.invalid/session".to_owned()
            } else {
                format!("http://{host}/upload-session?upload_id=fixture")
            };
            ([("x-goog-upload-url", upload)], StatusCode::OK)
        }))
        .route("/upload-session", post(|headers: HeaderMap, body: Bytes| async move {
            assert_eq!(headers["x-goog-upload-command"], "upload, finalize");
            assert_eq!(headers["x-goog-upload-offset"], "0");
            assert_eq!(&body[..], b"Document");
            Json(json!({"name":"fileSearchStores/docs/upload/operations/import1"}))
        }))
        .route("/v1beta/fileSearchStores/docs/upload/operations/import1", get(|| async {
            Json(json!({"name":"fileSearchStores/docs/upload/operations/import1", "done":true,
                "response":{"documentName":"fileSearchStores/docs/documents/doc1"}}))
        }))
        .route("/v1beta/interactions", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["api-revision"], "2026-05-20");
            assert_eq!(body["tools"][0]["file_search_store_names"], json!(["fileSearchStores/docs"]));
            assert_eq!(body["tools"][0]["metadata_filter"], "team=\"Docs\"");
            Json(json!({"status":"completed","steps":[{"type":"model_output","content":[{
                "type":"text","text":"The limit is 20.","annotations":[{"type":"file_citation",
                "file_name":"policy.txt","document_uri":"fileSearchStores/docs/documents/doc1","source":"provider-document","custom_metadata":{"team":"Docs"}}]}]}]}))
        }));
    let server = Server::start(app).await;
    let provider = GeminiProvider::new("fixture-genai", "unused")
        .with_base_url(format!("{}/v1beta", server.url));
    let store = provider.create_file_search_store("Docs").await.unwrap();
    assert!(store
        .upload("reject.txt", "text/plain", b"Document".to_vec(), &fields())
        .await
        .is_err());
    let started = store
        .upload("report.txt", "text/plain", b"Document".to_vec(), &fields())
        .await
        .unwrap();
    assert!(!started.done);
    assert!(store
        .ingestion("fileSearchStores/other/upload/operations/import1")
        .await
        .is_err());
    let ingested = store.ingestion(&started.name).await.unwrap();
    assert_eq!(
        ingested.document_name(),
        Some("fileSearchStores/docs/documents/doc1")
    );
    let answer = store
        .answer_filtered("gemini-helium", "What is the limit?", &fields())
        .await
        .unwrap();
    assert_eq!(answer.citations[0].file_name, "policy.txt");
    assert_eq!(answer.citations[0].custom_metadata["team"], "Docs");
}

#[tokio::test]
async fn xai_separates_management_filters_and_collection_citations() {
    let mut inference = HttpFixture::start([
        Json(json!({"id":"file_policy"})).into_response(),
        Json(json!({"matches":[{"file_id":"file_policy","chunk_id":"chunk1","chunk_content":"The limit is 20.","score":0.8,"collection_ids":["collection_docs"]}]})).into_response(),
        Json(json!({"matches":[{"file_id":"file_foreign","chunk_id":"chunk1","chunk_content":"foreign","score":0.9,"collection_ids":["collection_other"]}]})).into_response(),
        Json(json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{
            "type":"output_text","text":"The limit is 20.","annotations":[{"type":"url_citation","url":"collections://collection_docs/files/file_policy"}]}]}]})).into_response(),
        Json(json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{
            "type":"output_text","text":"Foreign.","annotations":[{"type":"url_citation","url":"collections://collection_other/files/file_policy"}]}]}]})).into_response(),
    ]).await;
    let mut management = HttpFixture::start([
        Json(json!({})).into_response(),
        Json(
            json!({"status":"DOCUMENT_STATUS_PROCESSED","file_metadata":{"file_id":"file_policy"}}),
        )
        .into_response(),
    ])
    .await;
    let collection = XaiCollection::new("fixture-inference", "collection_docs")
        .unwrap()
        .with_inference_endpoint(&inference.server.url)
        .with_management("fixture-management")
        .unwrap()
        .with_management_endpoint(&management.server.url)
        .unwrap();
    let file = collection
        .upload_file("policy.txt", "text/plain", b"Document".to_vec())
        .await
        .unwrap();
    assert_eq!(
        inference.request("/files").headers["authorization"],
        "Bearer fixture-inference"
    );
    collection.attach(&file, &fields()).await.unwrap();
    let attached = management.request("/collections/collection_docs/documents/file_policy");
    assert_eq!(
        attached.headers["authorization"],
        "Bearer fixture-management"
    );
    assert_eq!(attached.json()["fields"]["team"], "Docs");
    assert_eq!(
        collection.document(&file).await.unwrap().status,
        "DOCUMENT_STATUS_PROCESSED"
    );
    management.request("/collections/collection_docs/documents/file_policy");
    let hits = collection
        .search_filtered("limit?", 2, &fields())
        .await
        .unwrap();
    assert_eq!(hits[0].file_id, file);
    let search = inference.request("/documents/search").json();
    assert_eq!(
        search["source"]["collection_ids"],
        json!(["collection_docs"])
    );
    assert_eq!(search["filter"], "team=\"Docs\"");
    assert_eq!(search["limit"], 2);
    assert!(collection
        .search_filtered("limit?", 2, &fields())
        .await
        .is_err());
    inference.request("/documents/search");
    let answer = collection
        .answer("grok-fixture", "limit?", 2)
        .await
        .unwrap();
    assert_eq!(answer.file_ids, ["file_policy"]);
    let answer_request = inference.request("/responses").json();
    assert_eq!(
        answer_request["tools"][0]["vector_store_ids"],
        json!(["collection_docs"])
    );
    assert!(answer_request["tools"][0].get("filters").is_none());
    assert!(collection
        .answer("grok-fixture", "limit?", 2)
        .await
        .is_err());
    inference.request("/responses");
    inference.finished();
    management.finished();
}
