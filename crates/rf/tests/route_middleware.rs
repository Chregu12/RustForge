use axum::{body::Body, extract::Request, middleware::Next, response::Response, Extension};
use rf::prelude::*;
use std::sync::Arc;
use tower::ServiceExt;

async fn me(Extension(claims): Extension<Claims>) -> String {
    assert!(Auth::check());
    assert_eq!(Auth::id(), Some(claims.user_id as u64));
    let user: serde_json::Value = Auth::user().unwrap();
    assert_eq!(user["email"], claims.sub);
    claims.user_id.to_string()
}

async fn public() -> &'static str {
    "public"
}

// A guard that needs the JWT middleware to have run first.
async fn staff(req: Request, next: Next) -> Response {
    let claims = req
        .extensions()
        .get::<Claims>()
        .expect("JWT guard runs first");
    if !claims.roles.iter().any(|role| role == "staff") {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

async fn send(app: &axum::Router, method: &str, uri: &str, token: Option<&str>) -> (u16, String) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn guards_protect_real_handlers_and_macro_groups() {
    let jwt =
        Arc::new(JwtManager::new("test-only-secret-for-route-middleware-0123456789").unwrap());
    let token = |id, role: &str| {
        jwt.generate_token(&Claims::new(
            id,
            format!("user{id}@example.org"),
            vec![role.to_owned()],
            1,
        ))
        .unwrap()
    };
    let member = token(42, "member");
    let admin = token(7, "staff");

    Route::get("/me", me)
        .middleware(require_auth_with(jwt.clone()))
        .name("me");
    Route::post("/me", public);
    Route::get("/admin", me)
        .name("admin")
        .middleware(require_auth_with(jwt.clone()))
        .middleware(staff);

    let old = Route::get("/replaced", me);
    Route::get("/replaced", public);
    old.middleware(require_auth);

    routes! {
        prefix "/api/" {
            middleware [require_auth_with(jwt.clone())] {
                get "/me" => me,
                prefix "admin" {
                    middleware [staff] {
                        any "/profile" => me,
                        get "/details" => me,
                    }
                }
            }
            middleware ["auth"] {
                get "/account" => me,
            }
            get "/info" => public,
        }
    }

    assert_eq!(
        rf::global_router().url("me", &Default::default()).unwrap(),
        "/me"
    );
    let app = rf::app();
    assert_eq!(
        send(&app, "GET", "/replaced", None).await,
        (200, "public".into())
    );
    assert_eq!(
        send(&app, "GET", "/api/info", None).await,
        (200, "public".into())
    );
    assert_eq!(
        send(&app, "POST", "/me", None).await,
        (200, "public".into())
    );
    assert_eq!(send(&app, "DELETE", "/me", None).await.0, 405);
    // The "auth" alias fails closed without a manager, even for a valid token.
    assert_eq!(
        send(&app, "GET", "/api/account", Some(&member)).await.0,
        401
    );
    let app = app.layer(Extension(jwt));

    for path in ["/me", "/api/me", "/api/account"] {
        assert_eq!(send(&app, "GET", path, None).await.0, 401);
        assert_eq!(send(&app, "GET", path, Some("invalid")).await.0, 401);
        let (a, b) = tokio::join!(
            send(&app, "GET", path, Some(&member)),
            send(&app, "GET", path, Some(&admin))
        );
        assert_eq!(a, (200, "42".into()));
        assert_eq!(b, (200, "7".into()));
        assert_eq!(send(&app, "HEAD", path, None).await.0, 401);
    }
    for (verb, path) in [
        ("GET", "/admin"),
        ("GET", "/api/admin/details"),
        ("GET", "/api/admin/profile"),
        ("POST", "/api/admin/profile"),
        ("PATCH", "/api/admin/profile"),
        ("DELETE", "/api/admin/profile"),
    ] {
        assert_eq!(send(&app, verb, path, None).await.0, 401);
        assert_eq!(send(&app, verb, path, Some(&member)).await.0, 403);
        assert_eq!(
            send(&app, verb, path, Some(&admin)).await,
            (200, "7".into())
        );
    }
}
