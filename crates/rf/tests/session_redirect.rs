//! A real HTTP redirect chain using only the public session and redirect helpers.
use rf::prelude::*;
use rf::web::axum::{
    body::{to_bytes, Body},
    http::{header, Request},
    response::Response,
    Router,
};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn request(app: &Router, method: &str, path: &str, cookie: &str) -> Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(request).await.unwrap()
}

fn session_cookie(response: &Response) -> String {
    let cookies = response.headers().get_all(header::SET_COOKIE);
    assert_eq!(cookies.iter().count(), 1);
    let cookie = cookies.iter().next().unwrap().to_str().unwrap();
    assert!(cookie.starts_with("rf_session="));
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax"));
    if std::env::var("APP_ENV").as_deref() == Ok("production") {
        assert!(cookie.contains("; Secure"));
    }
    cookie.split(';').next().unwrap().to_owned()
}

async fn read(response: Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
}

#[tokio::test]
async fn submission_redirect_carries_flash_once_for_the_same_visitor() {
    Route::get("/form", || async {
        json(json!({
            "success": Session::get("success"),
            "input": Session::get("_old_input"),
            "errors": Session::get("errors"),
            "saved": Session::get("saved"),
        }))
    })
    .middleware(rf::session_scope);
    Route::post("/save", || async {
        Session::put("saved", true.into());
        Session::regenerate();
        redirect("/form")
            .with_success("Welcome")
            .with_input([("name".into(), "Ada".into())].into())
            .with_errors(vec![("email", vec!["Check address"])])
    })
    .middleware(rf::session_scope);
    Route::get("/plain", || async { redirect("/form") });
    Route::get("/keep", || async {
        assert_eq!(Session::old("name").as_deref(), Some("Ada"));
        assert_eq!(Session::flashed().len(), 3);
        Session::keep("success");
        Session::keep("saved");
        Session::keep("absent");
    })
    .middleware(rf::session_scope);
    Route::get("/reflash", || async {
        assert_eq!(Session::old("name"), None);
        assert_eq!(Session::flashed().len(), 1);
        Session::reflash();
    })
    .middleware(rf::session_scope);
    Route::get("/clear", || async {
        assert_eq!(Session::get("success"), Some(json!("Welcome")));
        Session::clear_flash();
        assert!(Session::flashed().is_empty());
        assert_eq!(Session::get("saved"), Some(json!(true)));
    })
    .middleware(rf::session_scope);
    let app = rf::app();
    let initial = session_cookie(&request(&app, "GET", "/form", "").await);
    let other = session_cookie(&request(&app, "GET", "/form", "").await);
    assert_ne!(initial, other);

    let response = request(&app, "POST", "/save", &initial).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    assert_eq!(location, "/form");
    let cookie = session_cookie(&response);
    assert_ne!(cookie, initial);

    let empty = json!({"success":null,"input":null,"errors":null,"saved":null});
    for unrelated in [&other, &initial] {
        assert_eq!(
            read(request(&app, "GET", location, unrelated).await).await,
            empty
        );
    }
    let first = request(&app, "GET", location, &cookie).await;
    assert_eq!(session_cookie(&first), cookie);
    assert_eq!(
        read(first).await,
        json!({
            "success":"Welcome", "input":{"name":"Ada"},
            "errors":{"email":["Check address"]}, "saved":true
        })
    );
    let refresh = read(request(&app, "GET", location, &cookie).await).await;
    assert_eq!(
        refresh,
        json!({"success":null,"input":null,"errors":null,"saved":true})
    );
    let plain = request(&app, "GET", "/plain", "").await;
    assert_eq!(plain.status(), StatusCode::SEE_OTHER);
    assert!(!plain.headers().contains_key(header::SET_COOKIE));
    let response = request(&app, "POST", "/save", &cookie).await;
    let rotated = session_cookie(&response);
    for path in ["/keep", "/reflash", "/clear"] {
        let response = request(&app, "GET", path, &rotated).await;
        assert_eq!(response.status(), StatusCode::OK);
    }
}
