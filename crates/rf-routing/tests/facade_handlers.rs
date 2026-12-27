use axum::{body::Body, extract::Path, http::Request};
use http_body_util::BodyExt;
use rf_routing::{global_router, RouteFacade as Route};
use tower::ServiceExt;

#[tokio::test]
async fn callable_routes_dispatch_and_strings_remain_metadata() {
    async fn show(Path(id): Path<u64>) -> String {
        format!("get {id}")
    }
    Route::get("/posts/{id}", show).name("posts.show");
    Route::post("/posts/{id}", || async { "post" });
    Route::put("/posts/{id}", || async { "put" });
    Route::patch("/posts/{id}", || async { "patch" });
    Route::delete("/posts/{id}", || async { "delete" });
    Route::options("/posts/{id}", || async { "options" });
    Route::get("/legacy", "Controller@index")
        .name("legacy.index")
        .middleware("auth");

    let registry = global_router();
    assert!(registry.get_route("legacy.index").is_some());
    let path = registry
        .url("posts.show", &[("id".into(), "7".into())].into())
        .unwrap();
    assert_eq!(path, "/posts/7");
    assert!(registry.try_build_router().is_err());
    registry.bind("Controller@index", || async { "protected" });
    assert!(registry.try_build_router().is_err());
    registry.bind_middleware("auth", |_request, _next| async {
        axum::http::StatusCode::NOT_FOUND
    });
    let app = registry.build_router();
    for (verb, expected) in [
        ("GET", "get 7"),
        ("POST", "post"),
        ("PUT", "put"),
        ("PATCH", "patch"),
        ("DELETE", "delete"),
        ("OPTIONS", "options"),
    ] {
        let request = Request::builder()
            .uri(&path)
            .method(verb)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), 200);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, expected);
    }
    let legacy = Request::builder()
        .uri("/legacy")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(legacy).await.unwrap().status(), 404);
}
