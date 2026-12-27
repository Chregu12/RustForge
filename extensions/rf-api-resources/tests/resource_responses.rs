use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    routing::get,
    Router,
};
use rf_api_resources::{ResourceBuilder, ResourceResponse};
use serde_json::{json, Value};
use tower::ServiceExt;

#[derive(serde::Serialize)]
struct ResourceWithEmbeddedMeta {
    id: i32,
    meta: &'static str,
}

impl rf_api_resources::Resource for ResourceWithEmbeddedMeta {}

#[test]
fn response_metadata_has_one_serialized_value() {
    use rf_api_resources::Resource;

    let resource = ResourceWithEmbeddedMeta {
        id: 1,
        meta: "overridden",
    }
    .with_meta(std::collections::HashMap::from([(
        "version".into(),
        json!(2),
    )]));
    let serialized = serde_json::to_string(&resource).unwrap();
    assert_eq!(serialized.matches("\"meta\"").count(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&serialized).unwrap(),
        resource.to_json().unwrap()
    );
}

async fn show() -> Result<ResourceResponse<Value>, StatusCode> {
    let loaded: &[&str] = &[];
    let manager: Option<&str> = None;
    let data = ResourceBuilder::new()
        .try_add("name", "Zürich")
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .loaded_relation("posts", Some(loaded))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .loaded_relation("manager", Some(&manager))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .loaded_relation::<str>("unloaded", None)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .when_present("posts_count", Some(0))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .attribute_when(false, "internal", || -> &'static str {
            panic!("hidden fields must not execute")
        })
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .build();
    Ok(ResourceResponse::new(data)
        .with_meta(serde_json::Map::from_iter([("version".into(), json!(1))]))
        .with_link("self", "/people/1")
        .status(StatusCode::CREATED))
}

#[tokio::test]
async fn resource_response_distinguishes_unloaded_empty_and_null_fields() {
    let app = Router::new().route("/people/1", get(show));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/people/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["content-type"], "application/json");
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    let document: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        document,
        json!({
            "data": {"name": "Zürich", "posts": [], "manager": null, "posts_count": 0},
            "meta": {"version": 1},
            "links": {"self": "/people/1"}
        })
    );
}
