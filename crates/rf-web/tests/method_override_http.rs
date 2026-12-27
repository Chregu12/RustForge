use axum::{
    extract::{Form, Multipart},
    http::{header, Method},
    middleware,
    response::IntoResponse,
    routing::{get, patch, post},
    Extension, Router,
};
use reqwest::{Client, Response, StatusCode};
use rf_web::{
    method_field, session_scope, session_scope_with, CsrfLayer, MethodOverride, OriginalMethod,
    SessionConfig, SessionFacade, SessionMiddleware,
};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

#[tokio::test]
async fn browser_form_override_dispatches_before_routing_with_session_csrf() {
    let writes = Arc::new(AtomicUsize::new(0));
    let csrf = CsrfLayer::new().bind_to_session();
    let token = csrf.clone();
    let record = writes.clone();
    let app = Router::new()
        .route(
            "/token",
            get(move || {
                let token = token.clone();
                async move { token.session_token().unwrap().to_string() }
            }),
        )
        .route(
            "/login",
            post(|| async {
                SessionFacade::regenerate();
                SessionFacade::put("authenticated", json!(true));
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/resource",
            patch(
                move |Extension(original): Extension<OriginalMethod>,
                      Form(fields): Form<HashMap<String, String>>| {
                    let record = record.clone();
                    async move {
                        assert_eq!(original.0, Method::POST);
                        if SessionFacade::get("authenticated") != Some(json!(true)) {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        record.fetch_add(1, Ordering::SeqCst);
                        fields["title"].clone().into_response()
                    }
                },
            ),
        )
        .route(
            "/upload",
            axum::routing::put(|mut form: Multipart| async move {
                let mut attachment = None;
                while let Some(field) = form.next_field().await.unwrap() {
                    if field.name() == Some("file") {
                        attachment = Some(field.text().await.unwrap());
                    }
                }
                attachment.unwrap()
            }),
        )
        .route(
            "/remove",
            axum::routing::delete(|| async { StatusCode::NO_CONTENT }),
        )
        .layer(csrf)
        .layer(middleware::from_fn(session_scope));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, MethodOverride::new(2048).wrap(app))
            .await
            .unwrap();
    });
    let client = Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let get_token = || client.get(format!("{base}/token"));
    let post = |path| client.post(format!("{base}{path}"));
    let cookie = |response: &Response| {
        response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    };
    let initial = get_token().send().await.unwrap();
    let old_cookie = cookie(&initial);
    let old_token = initial.text().await.unwrap();
    let login = post("/login")
        .header(header::COOKIE, &old_cookie)
        .header("X-CSRF-Token", &old_token)
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::NO_CONTENT);
    let current_cookie = cookie(&login);
    assert_ne!(old_cookie, current_cookie);
    let new_token = get_token()
        .header(header::COOKIE, &current_cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let patch = |cookie: &str, token: &str| {
        post("/resource").header(header::COOKIE, cookie).form(&[
            ("_method", "patch"),
            ("_token", token),
            ("title", "untouched & decoded"),
        ])
    };
    assert_eq!(
        patch(&old_cookie, &old_token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        patch(&current_cookie, &old_token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        patch(&current_cookie, &new_token)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "untouched & decoded"
    );
    assert_eq!(writes.load(Ordering::SeqCst), 1);

    let form = |value: &str| {
        post("/resource")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(value.to_owned())
    };
    assert_eq!(
        form("_method=GET").send().await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        form("_method=PUT&%5Fmethod=PUT")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        form(&"x".repeat(4096)).send().await.unwrap().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        form(&"k=&".repeat(257)).send().await.unwrap().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let no_override_header = post("/remove?_method=DELETE")
        .header("X-HTTP-Method-Override", "DELETE")
        .header(header::COOKIE, &current_cookie)
        .header("X-CSRF-Token", &new_token);
    assert_eq!(
        no_override_header.send().await.unwrap().status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        post("/remove")
            .header(header::COOKIE, &current_cookie)
            .form(&[("_method", "DELETE"), ("_token", new_token.as_str())])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );

    let multipart = format!("--fixture\r\nContent-Disposition: form-data; name=\"_token\"\r\n\r\n{new_token}\r\n--fixture\r\nContent-Disposition: form-data; name=\"_method\"\r\n\r\nPUT\r\n--fixture\r\nContent-Disposition: form-data; name=\"file\"; filename=\"fixture.txt\"\r\n\r\nfixture attachment\r\n--fixture--\r\n");
    assert_eq!(
        post("/upload")
            .header(header::COOKIE, &current_cookie)
            .header(
                header::CONTENT_TYPE,
                "multipart/form-data; boundary=fixture"
            )
            .body(multipart)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "fixture attachment"
    );
    assert!(method_field(&Method::PATCH)
        .unwrap()
        .contains("value=\"PATCH\""));
    assert!(method_field(&Method::GET).is_none());
    server.abort();
}

#[tokio::test]
async fn expired_session_cannot_authorize_a_form_override() {
    let lifetime = std::time::Duration::from_millis(100);
    let sessions =
        SessionMiddleware::memory(SessionConfig::new().cookie_name("test_session"), lifetime)
            .unwrap();
    let csrf = CsrfLayer::new().bind_to_session();
    let token = csrf.clone();
    let app = Router::new()
        .route(
            "/token",
            get(move || async move { token.session_token().unwrap().to_string() }),
        )
        .route("/resource", patch(|| async { StatusCode::NO_CONTENT }))
        .layer(csrf)
        .layer(middleware::from_fn_with_state(sessions, session_scope_with));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, MethodOverride::default().wrap(app))
            .await
            .unwrap();
    });
    let client = Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let issued = client.get(format!("{origin}/token")).send().await.unwrap();
    let cookie = issued.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let token = issued.text().await.unwrap();
    tokio::time::sleep(lifetime * 2).await;
    let expired = client
        .post(format!("{origin}/resource"))
        .header(header::COOKIE, cookie)
        .form(&[("_method", "PATCH"), ("_token", token.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(expired.status(), StatusCode::FORBIDDEN);
    server.abort();
}
