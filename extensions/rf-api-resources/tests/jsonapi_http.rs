use axum::{
    body::{to_bytes, Body},
    http::{header, Request, StatusCode},
    response::Response,
    routing::get,
    Router,
};
use rf_api_resources::{
    JsonApiDocument, JsonApiRequest, JsonApiRequestError, Relationship, RelationshipMap,
    ResourceIdentifier, ResourceObject, JSON_API_MEDIA_TYPE,
};
use serde_json::{json, Value};
use tower::ServiceExt;

fn resource(
    resource_type: &str,
    id: &str,
    attributes: Value,
    relationships: impl IntoIterator<Item = (&'static str, Relationship)>,
) -> ResourceObject {
    let relationships: RelationshipMap = relationships
        .into_iter()
        .map(|(name, relation)| (name.into(), relation))
        .collect();
    ResourceObject {
        resource_type: resource_type.into(),
        id: id.into(),
        attributes: attributes.as_object().unwrap().clone(),
        relationships: (!relationships.is_empty()).then_some(relationships),
        links: None,
    }
}

async fn articles(request: JsonApiRequest) -> Result<Response, JsonApiRequestError> {
    const ALLOWED: &[&str] = &["comments", "comments.author", "empty"];
    request.validate_includes(ALLOWED)?;

    let article = |id| {
        resource(
            "articles",
            id,
            json!({ "title": "RustForge", "body": "Long article body" }),
            [
                (
                    "comments",
                    Relationship::to_many(vec![ResourceIdentifier::new("comments", "1")]),
                ),
                (
                    "editor",
                    Relationship::to_one(Some(ResourceIdentifier::new("people", "3"))),
                ),
                ("empty", Relationship::to_one(None)),
            ],
        )
    };
    let comment = resource(
        "comments",
        "1",
        json!({ "body": "First comment", "timestamp": 123 }),
        [(
            "author",
            Relationship::to_one(Some(ResourceIdentifier::new("people", "2"))),
        )],
    );
    let author = resource("people", "2", json!({ "name": "Ari", "city": "Bern" }), []);
    let editor = resource("people", "3", json!({ "name": "Eli" }), []);
    let unrelated = resource("people", "1", json!({ "name": "Unexpected" }), []);

    request.respond(
        JsonApiDocument::collection(vec![article("10"), article("11")])
            .with_included(vec![editor, unrelated, author, comment])
            .with_meta(json!({ "total": 2 })),
        ALLOWED,
    )
}

async fn list_without_includes(request: JsonApiRequest) -> Result<Response, JsonApiRequestError> {
    request.respond(JsonApiDocument::collection(Vec::new()), &[])
}

async fn call(uri: &str, headers: &[(&str, &str)]) -> (StatusCode, Value) {
    let app = Router::new()
        .route("/articles", get(articles))
        .route("/no-includes", get(list_without_includes));
    let mut request = Request::builder().uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    assert_eq!(parts.headers[header::CONTENT_TYPE], JSON_API_MEDIA_TYPE);
    assert_eq!(parts.headers[header::VARY], "Accept");
    let bytes = to_bytes(body, 1_048_576).await.unwrap();
    (parts.status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn sparse_fieldsets_filter_primary_and_included_resources_after_linkage() {
    let target = "/articles?include=comments.author,comments&fields%5Barticles%5D=title&fields%5Bcomments%5D=body&fields%5Bpeople%5D=name";
    let (status, body) = call(target, &[("accept", JSON_API_MEDIA_TYPE)]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "data": [
                { "type": "articles", "id": "10", "attributes": { "title": "RustForge" } },
                { "type": "articles", "id": "11", "attributes": { "title": "RustForge" } }
            ],
            "included": [
                { "type": "comments", "id": "1", "attributes": { "body": "First comment" } },
                { "type": "people", "id": "2", "attributes": { "name": "Ari" } }
            ],
            "meta": { "total": 2 },
            "links": { "self": target }
        }),
    );
}

#[tokio::test]
async fn requested_includes_distinguish_absent_empty_and_linked() {
    let (_, default) = call("/articles", &[]).await;
    assert!(default.get("included").is_none());
    let (_, empty) = call("/articles?include=&fields%5Barticles%5D=", &[]).await;
    assert_eq!(empty["included"], json!([]));
    assert_eq!(empty["data"][0], json!({ "type": "articles", "id": "10" }));
    let (_, empty_relation) = call("/articles?include=empty", &[]).await;
    assert_eq!(empty_relation["included"], json!([]));
    let (_, linked) = call("/articles?include=comments", &[]).await;
    assert_eq!(linked["included"].as_array().unwrap().len(), 1);
    assert_eq!(linked["included"][0]["type"], "comments");
    assert_eq!(
        linked["data"][0]["relationships"]["comments"]["data"],
        json!([{ "type": "comments", "id": "1" }]),
    );
}

#[tokio::test]
async fn unsupported_paths_and_malformed_options_are_rejected() {
    for uri in [
        "/articles?include=editor",
        "/articles?include=comments.author.profile",
        "/no-includes?include=",
        "/articles?include=comments..author",
        "/articles?include=comments&include=empty",
        "/articles?fields%5Barticles%5D=title&fields%5Barticles%5D=body",
        "/articles?fields%5Barticles%5D=title,",
        "/articles?fields%5Barticles=title",
    ] {
        let (status, body) = call(uri, &[]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(body["errors"][0]["status"], "400", "{uri}");
    }
}

#[tokio::test]
async fn request_limits_reject_oversized_options() {
    let (status, body) = call(&format!("/articles?filter[name]={}", "a".repeat(8192)), &[]).await;
    assert_eq!(status, StatusCode::URI_TOO_LONG);
    assert_eq!(body["errors"][0]["status"], "414");
}

#[tokio::test]
async fn negotiation_observes_explicit_rejection_and_base_media_type() {
    for header in [
        "application/json",
        "application/vnd.api+json;q=0, */*;q=1",
        "application/*;q=0, */*;q=1",
        "application/vnd.api+json;charset=utf-8, */*",
        "application/vnd.api+json;ext=\"https://example.test/ext/unknown\"",
    ] {
        let (status, body) = call("/articles", &[("accept", header)]).await;
        assert_eq!(status, StatusCode::NOT_ACCEPTABLE, "{header}");
        assert_eq!(body["errors"][0]["status"], "406", "{header}");
    }

    for header in [
        "*/*",
        "application/*;q=0.5",
        "text/html, application/vnd.api+json;q=0.2",
        "application/vnd.api+json;ext=\"https://example.test/ext/a,b\", application/vnd.api+json",
        "application/vnd.api+json;profile=\"https://example.test/profile/a,b\"",
    ] {
        let (status, _) = call("/articles", &[("accept", header)]).await;
        assert_eq!(status, StatusCode::OK, "{header}");
    }
}

#[tokio::test]
async fn unsupported_request_content_types_are_rejected() {
    for header in [
        "application/json",
        "application/vnd.api+json;charset=utf-8",
        "application/vnd.api+json;ext=\"https://example.test/ext/unknown\"",
    ] {
        let (status, body) = call("/articles", &[("content-type", header)]).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{header}");
        assert_eq!(body["errors"][0]["status"], "415");
    }

    let (status, _) = call(
        "/articles",
        &[(
            "content-type",
            "application/vnd.api+json;profile=\"https://example.test/profile\"",
        )],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}
