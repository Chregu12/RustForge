//! Run with `cargo run -p blog-slice`. The database lives for this process only.
use rf::prelude::*;

Model!(Post: title, body);

struct Posts;

#[controller]
impl Posts {
    pub fn index() -> AppResult<impl IntoResponse> {
        Ok(json(Post::all()?))
    }

    pub fn show() -> AppResult<impl IntoResponse> {
        let id = input::<i64>("id").or_404()?;
        Ok(json(Post::findOrFail(id)?))
    }

    pub fn store() -> AppResult<impl IntoResponse> {
        let data = validate! { title: string.max(100), body: string }?;
        Ok(json(Post::create(data)?).status(StatusCode::CREATED))
    }
}

fn routes() {
    Route::get("/posts", Posts::index);
    Route::get("/posts/{id}", Posts::show).name("posts.show");
    Route::post("/posts", Posts::store);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    DB::statement("CREATE TABLE posts (id INTEGER PRIMARY KEY, title TEXT, body TEXT)")?;
    routes();
    rf::run("127.0.0.1:3000")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn call(
        app: &axum::Router,
        uri: &str,
        body: Option<&str>,
        expected: StatusCode,
    ) -> Value {
        let request = Request::builder().uri(uri);
        let request = match body {
            Some(text) => request
                .method("POST")
                .header("content-type", "application/json")
                .body(Body::from(text.to_owned())),
            None => request.body(Body::empty()),
        };
        let response = app.clone().oneshot(request.unwrap()).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let payload = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, expected, "{payload}");
        payload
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

    #[test]
    fn readme_example_matches_the_runnable_application() {
        let application = include_str!("main.rs")
            .split_once("#[cfg(test)]")
            .unwrap()
            .0
            .split_once("use rf::prelude::*;")
            .unwrap()
            .1;
        let example = format!(
            "```rust\nuse rf::prelude::*;{}\n```",
            application.trim_end()
        );
        assert!(include_str!("../../../README.md").contains(&example));
    }

    #[tokio::test]
    async fn validated_crud_and_errors_through_the_public_facade() {
        DB::statement("CREATE TABLE posts (id INTEGER PRIMARY KEY, title TEXT, body TEXT)")
            .unwrap();
        routes();
        Route::get("/explicit/{id}", explicit_show);
        Route::get("/typed/{id}", typed_show);
        let url = rf::global_router()
            .url("posts.show", &[("id".into(), "1".into())].into())
            .unwrap();
        assert_eq!(url, "/posts/1");
        let app = rf::app();
        let post = call(
            &app,
            "/posts?admin=true",
            Some(r#"{"title":"Hello","body":"World","id":77,"admin":true}"#),
            StatusCode::CREATED,
        )
        .await;
        assert_eq!(post, json!({"id":1,"title":"Hello","body":"World"}));
        mixed_queries().await.unwrap();
        assert_eq!(
            call(&app, "/posts/1?id=99", None, StatusCode::OK).await,
            post
        );
        assert_eq!(call(&app, "/explicit/1", None, StatusCode::OK).await, post);
        for missing in [
            "/posts/999",
            "/posts/invalid",
            "/explicit/999",
            "/typed/999",
        ] {
            call(&app, missing, None, StatusCode::NOT_FOUND).await;
        }
        call(&app, "/posts", Some("{"), StatusCode::BAD_REQUEST).await;
        for invalid in [
            json!({"title":"missing body"}),
            json!({"title":"x".repeat(101),"body":"b"}),
        ] {
            let error = call(
                &app,
                "/posts",
                Some(&invalid.to_string()),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await;
            assert_eq!(error["status"], 422);
        }
        assert_eq!(
            call(&app, "/posts", None, StatusCode::OK).await,
            json!([post])
        );
        DB::statement("INSERT INTO posts (title) VALUES ('missing body')").unwrap();
        assert!(Post::find_typed(2).await.is_err());
        call(&app, "/typed/2", None, StatusCode::INTERNAL_SERVER_ERROR).await;
        DB::statement("DROP TABLE posts").unwrap();
        for path in ["/posts", "/posts/1", "/explicit/1"] {
            let error = call(&app, path, None, StatusCode::INTERNAL_SERVER_ERROR).await;
            assert_eq!(error["status"], 500);
            if matches!(
                std::env::var("APP_ENV").as_deref(),
                Ok("production" | "prod")
            ) {
                assert!(!error.to_string().contains("no such table"));
            }
        }
    }
}
