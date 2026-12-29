use axum::{
    body::{to_bytes, Body},
    extract::{Path, Request},
    http::{header, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Extension, Json, Router,
};
use rf::{controller, Route};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};
use tower::ServiceExt;

struct UserController {
    prefix: &'static str,
}

#[derive(Deserialize)]
struct CreateUser {
    name: String,
}

#[controller(prefix = "/v1/users", name_prefix = "users.", routing = rf::web)]
#[middleware("auth", except(index))]
#[middleware("audit", only(show))]
impl UserController {
    #[route(GET, "/", name = "index")]
    async fn index() -> &'static str {
        "public"
    }

    #[route(GET, "/{id}", name = "show")]
    #[route(GET, "/alias/{id}", name = "alias")]
    #[middleware("audit")]
    #[middleware("profile")]
    async fn show(
        &self,
        Path(id): Path<u64>,
        Extension(scope): Extension<&'static str>,
    ) -> Json<Value> {
        Json(json!({ "id": id, "profile": format!("{}{scope}", self.prefix) }))
    }

    #[route(POST, "/", name = "store")]
    async fn store(Json(input): Json<CreateUser>) -> (StatusCode, Json<Value>) {
        (StatusCode::CREATED, Json(json!({ "name": input.name })))
    }

    #[cfg(any())]
    #[route(GET, "/disabled")]
    async fn disabled() -> &'static str {
        unreachable!()
    }

    #[cfg_attr(all(), cfg(any()))]
    #[route(GET, "/also-disabled")]
    async fn also_disabled() -> &'static str {
        unreachable!()
    }
}

struct LegacyController;

#[controller]
impl LegacyController {
    pub fn index() -> &'static str {
        "legacy"
    }
}

async fn auth(request: Request, next: Next) -> Response {
    if request.headers().get(header::AUTHORIZATION)
        != Some(&HeaderValue::from_static("Bearer test"))
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(request).await
}

async fn audit(mut request: Request, next: Next) -> Response {
    request.extensions_mut().insert("audited");
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .append("x-middleware", HeaderValue::from_static("audit"));
    response
}

async fn profile(mut request: Request, next: Next) -> Response {
    assert_eq!(request.extensions().get::<&str>(), Some(&"audited"));
    request.extensions_mut().insert("member");
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .append("x-middleware", HeaderValue::from_static("profile"));
    response
}

async fn send(app: &Router, method: &str, uri: &str, authorized: bool, body: &str) -> Response {
    let mut request = axum::http::Request::builder().method(method).uri(uri);
    if authorized {
        request = request.header(header::AUTHORIZATION, "Bearer test");
    }
    if !body.is_empty() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    app.clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap()
}

async fn json_response(response: Response) -> Value {
    let bytes = to_bytes(response.into_body(), 4_096).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn registered_controller_serves_typed_actions_names_and_ordered_middleware() {
    assert_eq!(LegacyController::index().await, "legacy");
    let registry = Route::registry();
    registry.clear();
    Arc::new(UserController { prefix: "user:" }).register_routes();
    registry.bind_middleware("audit", audit);
    registry.bind_middleware("profile", profile);
    let unbound = Route::router().unwrap_err().to_string();
    assert!(unbound.contains("unbound middleware \"auth\""), "{unbound}");

    registry.bind_middleware("auth", auth);
    let app = Route::router().unwrap();

    let params = HashMap::from([("id".to_owned(), "42".to_owned())]);
    assert_eq!(
        registry.url("users.show", &params).as_deref(),
        Some("/v1/users/42")
    );
    assert_eq!(
        registry.url("users.alias", &params).as_deref(),
        Some("/v1/users/alias/42")
    );
    assert_eq!(
        registry.url("users.store", &HashMap::new()).as_deref(),
        Some("/v1/users")
    );

    let public = send(&app, "GET", "/v1/users", false, "").await;
    assert_eq!(public.status(), StatusCode::OK);
    assert!(public.headers().get("x-middleware").is_none());

    let denied = send(&app, "GET", "/v1/users/42", false, "").await;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert!(denied.headers().get("x-middleware").is_none());
    let denied_post = send(&app, "POST", "/v1/users", false, r#"{"name":"Ari"}"#).await;
    assert_eq!(denied_post.status(), StatusCode::UNAUTHORIZED);

    for path in ["/v1/users/42", "/v1/users/alias/42"] {
        let allowed = send(&app, "GET", path, true, "").await;
        assert_eq!(allowed.status(), StatusCode::OK);
        let order: Vec<_> = allowed.headers().get_all("x-middleware").iter().collect();
        assert_eq!(order, ["profile", "audit"]);
        assert_eq!(
            json_response(allowed).await,
            json!({ "id": 42, "profile": "user:member" })
        );
    }

    let invalid_id = send(&app, "GET", "/v1/users/not-a-number", true, "").await;
    assert_eq!(invalid_id.status(), StatusCode::BAD_REQUEST);
    let post = send(&app, "POST", "/v1/users", true, r#"{"name":"Ari"}"#).await;
    assert_eq!(post.status(), StatusCode::CREATED);
    assert!(post.headers().get("x-middleware").is_none());
    assert_eq!(json_response(post).await, json!({ "name": "Ari" }));
    assert!(registry
        .routes()
        .iter()
        .all(|route| !route.uri.contains("disabled")));
    registry.clear();
}
