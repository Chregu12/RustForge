//! RustForge flagship vertical slice: request -> validate -> model -> response.
//!
//! A tiny blog API written with ONLY the framework's high-level primitives —
//! `get`/`post` routing, the `capture_request` middleware, the `validate!` DSL,
//! the `Model!`/`create!` ORM macros and `DB` — with NO `Request` argument
//! threaded through handlers and no visible `.await?` in the validation path.
//!
//! Run it:  `cargo run -p blog-slice`  (serves on http://127.0.0.1:3000)
//!   POST /posts       {"title":"Hello","body":"World"}
//!   GET  /posts
//!   GET  /posts/{id}    (the `:id` path param reaches the handler via `input`)
use axum::http::StatusCode;
use rf::prelude::*;

Model!(Post: title, body);

/// POST /posts — validate the request, persist a real row, return it as JSON.
///
/// Returns a real typed response via the `json(..)` global helper (an
/// `application/json` `ResponseBuilder`) rather than a hand-built JSON string.
async fn create_post() -> impl axum::response::IntoResponse {
    if validate! { title: string.max(100), body: string }.is_err() {
        return json(serde_json::json!({"error": "validation failed"}))
            .status(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let title: String = input("title").unwrap_or_default();
    let body: String = input("body").unwrap_or_default();
    match create!(Post, title = title, body = body) {
        Ok(created) => json(created).status(StatusCode::CREATED),
        Err(_) => json(serde_json::json!({"error": "database error"}))
            .status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// GET /posts — list every post as JSON (a real SELECT).
async fn list_posts() -> impl axum::response::IntoResponse {
    match Post::all().await {
        Ok(posts) => json(posts),
        Err(_) => json(serde_json::json!({"error": "database error"}))
            .status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// GET /posts/{id} — show a single post. The `:id` path param is available to the
/// implicit-request globals (no `Request` argument, no explicit `Path` extractor).
async fn show_post() -> impl axum::response::IntoResponse {
    let id: i64 = match input("id") {
        Some(id) => id,
        None => {
            return json(serde_json::json!({"error": "invalid id"})).status(StatusCode::BAD_REQUEST)
        }
    };
    match Post::find(id).await {
        Ok(Some(post)) => json(post),
        Ok(None) => json(serde_json::json!({"error": "not found"})).status(StatusCode::NOT_FOUND),
        Err(_) => json(serde_json::json!({"error": "database error"}))
            .status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// Wire the routes and return the served router (registers on the global router).
fn build_app() -> Application {
    post("/posts", create_post);
    get("/posts", list_posts);
    get("/posts/{id}", show_post);
    Application::from_routes(rf::global_router())
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let Some(port) = listen_port(&std::env::args_os().skip(1).collect::<Vec<_>>()) else {
        eprintln!("Usage: blog-slice [--port 0..65535]");
        std::process::exit(2);
    };
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .inspect_err(|_| {
            eprintln!("Cannot listen on 127.0.0.1:{port}. Try --port 0 for a free port.")
        })?;

    DB::statement(
        "CREATE TABLE IF NOT EXISTS posts (id INTEGER PRIMARY KEY, title TEXT, body TEXT)",
    )
    .map_err(std::io::Error::other)?;
    let app = build_app();
    println!("blog-slice listening on http://{}", listener.local_addr()?);
    app.serve(listener).await
}

fn listen_port(args: &[std::ffi::OsString]) -> Option<u16> {
    match args {
        [] => Some(3000),
        [flag, value] if flag == "--port" => value.to_str()?.parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    async fn call(app: &axum::Router, expected: StatusCode, req: Request<Body>) -> String {
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), expected);
        let media_type = resp.headers()["content-type"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .trim();
        assert!(
            media_type == "application/json"
                || (expected.is_client_error() && media_type == "application/problem+json"),
            "unexpected response content type {media_type} for {expected}"
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[auto_await]
    async fn explicit_show() -> AppResult<impl IntoResponse> {
        let id = input::<i64>("id").or_404()?;
        Ok(json(Post::findOrFail(id).await?))
    }

    #[auto_await]
    async fn typed_show() -> AppResult<impl IntoResponse> {
        let id = input::<i64>("id").or_404()?;
        Ok(json(Post::find_typed(id).or_404()?))
    }

    #[auto_await]
    async fn mixed_queries() -> AppResult<()> {
        let implicit = DB::table("posts").filter("id", 1).first()?.or_404()?;
        let explicit = Post::find(1).await?.or_404()?;
        assert_eq!(implicit, explicit);
        let typed = Post::find_typed(1).or_404()?;
        assert_eq!(typed.title, "Hello");
        let missing = Post::find_typed(404)?;
        assert!(missing.is_none());
        Ok(())
    }

    fn post_json(uri: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[test]
    fn blog_port_defaults_to_3000_and_supports_an_available_port() {
        assert_eq!(listen_port(&[]), Some(3000));
        assert_eq!(listen_port(&["--port".into(), "3100".into()]), Some(3100));
        assert_eq!(listen_port(&["--port".into(), "0".into()]), Some(0));
        for value in ["-1", "65536", "localhost:3000", ""] {
            assert_eq!(listen_port(&["--port".into(), value.into()]), None);
        }
        assert_eq!(listen_port(&["--port".into()]), None);
        assert_eq!(listen_port(&["--host".into(), "0.0.0.0".into()]), None);
    }

    #[test]
    fn readme_points_to_the_runnable_application() {
        let readme = include_str!("../../../README.md");
        assert!(readme.contains("(examples/blog-slice/src/main.rs)"));
        assert!(readme.contains("cargo run --locked -p blog-slice"));
        assert!(readme.contains("http://127.0.0.1:3000/posts"));
        assert!(readme.contains(r#"{"title":"Hello","body":"From RustForge"}"#));
    }

    #[tokio::test]
    async fn request_validate_model_response_slice_is_real() {
        DB::statement(
            "CREATE TABLE IF NOT EXISTS posts (id INTEGER PRIMARY KEY, title TEXT, body TEXT)",
        )
        .unwrap();
        get("/explicit/{id}", explicit_show);
        get("/typed/{id}", typed_show);
        let app = build_app().into_router();

        // Valid create -> persisted with a real id.
        let out = call(
            &app,
            StatusCode::CREATED,
            post_json("/posts", r#"{"title":"Hello","body":"World"}"#),
        )
        .await;
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["title"], "Hello");
        let created_id = v["id"].as_i64().unwrap();
        assert!(created_id >= 1);
        mixed_queries().await.unwrap();
        for prefix in ["explicit", "typed"] {
            let out = call(
                &app,
                StatusCode::OK,
                Request::builder()
                    .uri(format!("/{prefix}/{created_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            let shown: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(shown["title"], "Hello");
            call(
                &app,
                StatusCode::NOT_FOUND,
                Request::builder()
                    .uri(format!("/{prefix}/404"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        }

        // GET /posts/{id} -> the `:id` path param reaches the argument-less handler
        // via the implicit-request globals (`input::<i64>("id")`), and it returns
        // the very row we just created.
        let out = call(
            &app,
            StatusCode::OK,
            Request::builder()
                .uri(format!("/posts/{created_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let shown: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(shown["id"].as_i64().unwrap(), created_id);
        assert_eq!(shown["title"], "Hello");
        assert_eq!(shown["body"], "World");

        // Invalid create (title too long) -> validation rejects it.
        let long = "x".repeat(200);
        let out = call(
            &app,
            StatusCode::UNPROCESSABLE_ENTITY,
            post_json("/posts", &format!(r#"{{"title":"{long}","body":"b"}}"#)),
        )
        .await;
        assert!(out.contains("validation failed"));

        let out = call(
            &app,
            StatusCode::BAD_REQUEST,
            Request::builder()
                .uri("/posts/invalid")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert!(out.contains("invalid id"));

        // List -> exactly the one valid post.
        let out = call(
            &app,
            StatusCode::OK,
            Request::builder()
                .uri("/posts")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let list: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["body"], "World");

        // GET /posts/{id} for a missing row -> the path param is really read and
        // resolved to "not found" (same app instance; the global router is
        // process-wide, so we can't call build_app() twice in another test).
        let out = call(
            &app,
            StatusCode::NOT_FOUND,
            Request::builder()
                .uri("/posts/999999")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert!(out.contains("not found"), "expected not-found, got: {out}");
    }
}
