pub mod app;

#[cfg(test)]
mod scaffold_application;

#[cfg(test)]
mod tests {
    use super::{app, scaffold_application};
    use axum::{
        body::{to_bytes, Body},
        http::{header, Request, StatusCode},
        routing::get,
        Extension, Router,
    };
    use rf_api::{error::HttpError, FoundryInvoker, HttpServer, JsonResponse};
    use serde_json::{json, Value};
    use std::path::Path;
    use tower::ServiceExt;

    const CREDENTIALS: &str = "fixture-only-password#123";

    struct ClientResponse {
        status: StatusCode,
        body: Value,
        cookie: Option<String>,
        cookie_header: Option<String>,
        cache_control: Option<String>,
    }

    async fn call(
        router: &Router,
        method: &str,
        path: &str,
        user_cookie: Option<&str>,
        csrf: Option<&str>,
        payload: Option<Value>,
    ) -> ClientResponse {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(cookie) = user_cookie {
            request = request.header(header::COOKIE, cookie);
        }
        if let Some(token) = csrf {
            request = request.header("x-csrf-token", token);
        }
        let body = if let Some(payload) = payload {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(payload.to_string())
        } else {
            Body::empty()
        };
        let response = router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let (head, body) = response.into_parts();
        let cookie_header = head
            .headers
            .get(header::SET_COOKIE)
            .map(|value| value.to_str().unwrap().to_owned());
        let cookie = cookie_header
            .as_ref()
            .map(|value| value.split(';').next().unwrap().to_owned());
        let cache_control = head
            .headers
            .get(header::CACHE_CONTROL)
            .map(|value| value.to_str().unwrap().to_owned());
        let body = to_bytes(body, 8192).await.unwrap();
        ClientResponse {
            status: head.status,
            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
            cookie,
            cookie_header,
            cache_control,
        }
    }

    fn kernel(root: &Path) -> Router {
        let application = scaffold_application::scaffold_app(root, json!({}));
        app::http::kernel::build(HttpServer::new(FoundryInvoker::new(application)))
    }

    async fn configured(root: &Path, database: &Path) -> Router {
        let backend = app::http::routes::auth::AuthBackend::open(database, "fixture", true)
            .await
            .unwrap();
        let router = kernel(root).route(
            "/private",
            get(
                |Extension(auth): Extension<app::http::routes::auth::AuthBackend>| async move {
                    let user_id = auth.authenticated_user_id().await?;
                    Ok::<_, HttpError>(JsonResponse::ok(json!({"user_id": user_id})))
                },
            ),
        );
        app::http::routes::auth::with_backend(router, backend)
    }

    async fn csrf(router: &Router, cookie: Option<&str>) -> (String, String) {
        let response = call(router, "GET", "/auth/csrf", cookie, None, None).await;
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.cache_control.as_deref(), Some("no-store"));
        let header = response.cookie_header.unwrap();
        assert!(header.contains("HttpOnly"));
        assert!(header.contains("Secure"));
        assert!(header.contains("SameSite=Lax"));
        assert!(header.contains("Path=/"));
        let cookie = response.cookie.unwrap();
        assert!(cookie.starts_with("__Host-foundry-auth="));
        let token = response.body["data"]["csrf_token"]
            .as_str()
            .unwrap()
            .to_owned();
        (cookie, token)
    }

    #[tokio::test]
    async fn sqlite_auth_requires_startup_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let response = call(
            &kernel(directory.path()),
            "GET",
            "/auth/csrf",
            None,
            None,
            None,
        )
        .await;
        assert_eq!(response.status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(response.body["code"], "AUTH_NOT_CONFIGURED");
        assert!(response.cookie.is_none());
    }

    #[tokio::test]
    async fn configured_sqlite_auth_persists_accounts_and_revokes_sessions_across_restarts() {
        let directory = tempfile::Builder::new()
            .prefix("SQLite Auth Zürich ")
            .tempdir()
            .unwrap();
        let database = directory.path().join("accounts.sqlite");
        let router = configured(directory.path(), &database).await;
        let (anonymous, token) = csrf(&router, None).await;

        let short = call(&router, "POST", "/auth/register", Some(&anonymous), Some(&token),
            Some(json!({"email":"test@example.com", "password":"short", "password_confirmation":"short"})))
            .await;
        assert_eq!(short.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(short.body["code"], "VALIDATION");

        let registration = |email| {
            json!({
                "email": email,
                "name": "Test account",
                "password": CREDENTIALS,
                "password_confirmation": CREDENTIALS,
            })
        };
        let response = call(
            &router,
            "POST",
            "/auth/register",
            Some(&anonymous),
            None,
            Some(registration("Test@Example.com")),
        )
        .await;
        assert_eq!(response.status, StatusCode::FORBIDDEN);
        let response = call(
            &router,
            "POST",
            "/auth/register",
            Some(&anonymous),
            Some(&token),
            Some(registration("Test@Example.com")),
        )
        .await;
        assert_eq!(response.status, StatusCode::CREATED);
        let user_id = response.body["data"]["user_id"].as_i64().unwrap();
        assert!(response.body["data"].get("token").is_none());
        assert!(!response.body.to_string().contains(CREDENTIALS));
        assert_eq!(
            call(&router, "GET", "/auth/me", Some(&anonymous), None, None)
                .await
                .status,
            StatusCode::UNAUTHORIZED
        );

        let duplicate = call(
            &router,
            "POST",
            "/auth/register",
            Some(&anonymous),
            Some(&token),
            Some(registration("test@example.COM")),
        )
        .await;
        assert_eq!(duplicate.status, StatusCode::CONFLICT);
        assert_eq!(duplicate.body["code"], "ACCOUNT_EXISTS");

        let db = sqlx::SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new().filename(&database),
        )
        .await
        .unwrap();
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT email, password_hash FROM rf_foundry_auth_accounts",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "test@example.com");
        assert!(rows[0].1.starts_with("$argon2id$"));
        assert_ne!(rows[0].1, CREDENTIALS);
        db.close().await;

        let login = |password| json!({"email":"TEST@example.com","password":password});
        let failed = call(
            &router,
            "POST",
            "/auth/login",
            Some(&anonymous),
            Some(&token),
            Some(login("wrong-fixture-password")),
        )
        .await;
        assert_eq!(failed.status, StatusCode::UNAUTHORIZED);
        assert_eq!(failed.body["code"], "INVALID_CREDENTIALS");
        assert!(!failed.body.to_string().contains("wrong-fixture-password"));

        let authenticated = call(
            &router,
            "POST",
            "/auth/login",
            Some(&anonymous),
            Some(&token),
            Some(login(CREDENTIALS)),
        )
        .await;
        assert_eq!(authenticated.status, StatusCode::OK);
        assert_eq!(authenticated.body["data"]["user_id"], user_id);
        assert!(authenticated.body["data"].get("token").is_none());
        let session = authenticated.cookie.unwrap();
        assert_ne!(session, anonymous);
        assert_eq!(
            call(&router, "GET", "/auth/me", Some(&anonymous), None, None)
                .await
                .status,
            StatusCode::UNAUTHORIZED
        );

        drop(router);
        let reopened = configured(directory.path(), &database).await;
        let account = call(&reopened, "GET", "/auth/me", Some(&session), None, None).await;
        assert_eq!(account.status, StatusCode::OK);
        assert_eq!(account.body["data"]["user_id"], user_id);
        let private = call(&reopened, "GET", "/private", Some(&session), None, None).await;
        assert_eq!(private.status, StatusCode::OK);
        assert_eq!(private.body["data"]["user_id"], user_id);
        let rejected_logout = call(
            &reopened,
            "POST",
            "/auth/logout",
            Some(&session),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(
            rejected_logout.status,
            StatusCode::FORBIDDEN,
            "login must renew the CSRF token"
        );
        let (_, new_token) = csrf(&reopened, Some(&session)).await;
        let revoked = call(
            &reopened,
            "POST",
            "/auth/logout",
            Some(&session),
            Some(&new_token),
            None,
        )
        .await;
        assert_eq!(revoked.status, StatusCode::NO_CONTENT);
        assert_ne!(revoked.cookie.as_deref(), Some(session.as_str()));

        drop(reopened);
        let reopened = configured(directory.path(), &database).await;
        assert_eq!(
            call(&reopened, "GET", "/auth/me", Some(&session), None, None)
                .await
                .status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(&reopened, "GET", "/private", Some(&session), None, None)
                .await
                .status,
            StatusCode::UNAUTHORIZED
        );
    }
}
