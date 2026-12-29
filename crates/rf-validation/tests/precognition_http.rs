use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{header, Request as HttpRequest, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use rf_validation::{
    precognitive_json,
    rules::{EmailRule, RequiredRule, SameRule},
    Rule, ValidationRejection, ValidationRules, Validator,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};
use tower::ServiceExt;

mod multipart_preview {
    use super::*;
    use axum::{
        body::Bytes,
        extract::{DefaultBodyLimit, Multipart},
    };
    use rf_validation::{
        precognitive_files, precognitive_multipart, FilePreviewRule, FilePreviewRules,
        MULTIPART_JSON_FIELD,
    };
    use std::sync::Mutex;

    const AUTH: &str = "Authorization: Bearer fixture\r\n";
    const PREVIEW: &str = "Precognition: true\r\n";
    const TYPE: &str = "multipart/form-data; boundary=fixture-boundary";
    const PICTURE: &[u8] = b"\x89PNG\r\n\x1a\n\0\xff";

    fn validate_picture(bytes: Option<&[u8]>) -> Result<(), String> {
        match bytes {
            Some(PICTURE) => Ok(()),
            Some(_) => Err("Invalid image bytes".into()),
            None => Err("Upload is required".into()),
        }
    }

    fn rules() -> FilePreviewRules {
        HashMap::from([
            ("avatar", validate_picture as FilePreviewRule),
            ("attachments.1", validate_picture as FilePreviewRule),
        ])
    }

    type Writes = Arc<Mutex<HashMap<String, Bytes>>>;

    async fn store_files(
        State(writes): State<Writes>,
        mut multipart: Multipart,
    ) -> Result<StatusCode, StatusCode> {
        let mut files = HashMap::new();
        while let Some(field) = multipart
            .next_field()
            .await
            .map_err(|error| error.status())?
        {
            if let Some(name) = field
                .name()
                .filter(|_| field.file_name().is_some())
                .map(str::to_owned)
            {
                let bytes = field.bytes().await.map_err(|error| error.status())?;
                if files.insert(name, bytes).is_some() {
                    return Err(StatusCode::BAD_REQUEST);
                }
            }
        }
        for (name, check) in rules() {
            check(files.get(name).map(Bytes::as_ref))
                .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        }
        *writes.lock().unwrap() = files;
        Ok(StatusCode::CREATED)
    }

    fn router(writes: Writes, limit: DefaultBodyLimit) -> Router {
        Router::new()
            .route("/images", post(store_files))
            .route_layer(middleware::from_fn(|request, next| {
                precognitive_files(request, next, rules)
            }))
            .route_layer(limit)
            .route_layer(middleware::from_fn(authorize_nested))
            .with_state(writes)
    }

    fn multipart_body(parts: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, filename, bytes) in parts {
            body.extend_from_slice(
                format!("--fixture-boundary\r\nContent-Disposition: form-data; name=\"{name}\"")
                    .as_bytes(),
            );
            if let Some(filename) = filename {
                let content_type = if *name == MULTIPART_JSON_FIELD {
                    "application/json"
                } else {
                    "image/png"
                };
                body.extend_from_slice(
                    format!("; filename=\"{filename}\"\r\nContent-Type: {content_type}").as_bytes(),
                );
            }
            body.extend_from_slice(b"\r\n\r\n");
            body.extend_from_slice(bytes);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"--fixture-boundary--\r\n");
        body
    }

    async fn call(
        address: std::net::SocketAddr,
        headers: &str,
        body: &[u8],
    ) -> (StatusCode, String, String) {
        let request = format!(
            "POST /images HTTP/1.1\r\nHost: localhost\r\nContent-Type: {TYPE}\r\n\
             Content-Length: {}\r\nConnection: close\r\n{headers}\r\n",
            body.len(),
        );
        tcp_call(address, &request, body).await
    }

    #[tokio::test]
    async fn tcp_multipart_preview_checks_only_selected_files_before_submission() {
        let writes = Writes::default();
        let app = router(writes.clone(), DefaultBodyLimit::max(1024));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });

        let avatar = "Precognition-Validate-Only: avatar\r\n";
        let both = "Precognition-Validate-Only: avatar,attachments.1\r\n";
        let partial = multipart_body(&[
            ("avatar", Some("image.png"), PICTURE),
            ("attachments.1", Some("forged.png"), b"wrong contents"),
        ]);
        for (auth, status) in [
            ("", StatusCode::UNAUTHORIZED),
            ("Authorization: Bearer readonly\r\n", StatusCode::FORBIDDEN),
        ] {
            assert_eq!(
                call(
                    address,
                    &format!("{auth}{PREVIEW}{avatar}"),
                    b"malformed body"
                )
                .await
                .0,
                status
            );
        }

        let (status, headers, body) =
            call(address, &format!("{AUTH}{PREVIEW}{avatar}"), &partial).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(headers.contains("precognition-success: true"));
        assert!(headers.contains("cache-control: no-store"));
        assert!(headers.contains("vary: precognition, precognition-validate-only"));
        assert!(body.is_empty());

        let (status, _, body) = call(address, &format!("{AUTH}{PREVIEW}{both}"), &partial).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            body["errors"],
            serde_json::json!({"attachments.1": ["Invalid image bytes"]})
        );

        let missing = multipart_body(&[("unrelated", None, b"some text")]);
        let (status, _, body) = call(address, &format!("{AUTH}{PREVIEW}{avatar}"), &missing).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["errors"]["avatar"][0], "Upload is required");

        let mut trailing = partial.clone();
        trailing.resize(1025, b'x');
        assert_eq!(
            call(address, &format!("{AUTH}{PREVIEW}{avatar}"), &trailing)
                .await
                .0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            call(address, AUTH, &partial).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(writes.lock().unwrap().is_empty());

        let complete = multipart_body(&[
            ("avatar", Some("image.png"), PICTURE),
            ("attachments.1", Some("second.png"), PICTURE),
        ]);
        assert_eq!(call(address, AUTH, &complete).await.0, StatusCode::CREATED);
        let saved = writes.lock().unwrap().clone();
        assert_eq!(saved["avatar"].as_ref(), PICTURE);
        assert_eq!(saved["attachments.1"].as_ref(), PICTURE);
        shutdown.send(()).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn tcp_mixed_preview_keeps_nested_values_and_checks_only_selected_files() {
        let writes = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/images",
                post(
                    |State(writes): State<Arc<AtomicUsize>>, _body: Bytes| async move {
                        writes.fetch_add(1, Ordering::SeqCst);
                        StatusCode::CREATED
                    },
                ),
            )
            .route_layer(middleware::from_fn(|request, next| {
                precognitive_multipart(request, next, || {
                    (
                        HashMap::from([(
                            "users.*.email",
                            vec![Box::new(EmailRule) as Box<dyn Rule>],
                        )]),
                        rules(),
                    )
                })
            }))
            .route_layer(DefaultBodyLimit::max(1024))
            .route_layer(middleware::from_fn(authorize_nested))
            .with_state(writes.clone());
        #[cfg(feature = "localization")]
        let app = app.layer(axum::Extension(Arc::new(
            rf_i18n::I18n::new("fr").add_catalog(
                rf_i18n::TranslationCatalog::new("fr")
                    .load_json(r#"{"validation":{"email":"Courriel invalide."}}"#)
                    .unwrap(),
            ),
        )));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let headers =
            format!("{AUTH}{PREVIEW}Precognition-Validate-Only: users.*.email,avatar\r\n",);
        let json = (
            MULTIPART_JSON_FIELD,
            Some("fields.json"),
            br#"{"users":[{"email":"bad"},{"email":"valid@example.test"}]}"#.as_slice(),
        );
        let file = ("avatar", Some("avatar.png"), b"invalid".as_slice());
        let body = multipart_body(&[json, file, ("attachments.1", None, b"unselected")]);
        let (status, response_headers, response) = call(address, &headers, &body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(response_headers
            .to_ascii_lowercase()
            .contains("precognition: true"));
        let body: Value = serde_json::from_str(&response).unwrap();
        let errors = body["errors"].as_object().unwrap();
        assert_eq!(errors.len(), 2);
        #[cfg(feature = "localization")]
        assert_eq!(errors["users.0.email"][0], "Courriel invalide.");
        assert!(errors.contains_key("users.0.email"));
        assert_eq!(errors["avatar"][0], "Invalid image bytes");

        for invalid_body in [
            multipart_body(&[json, json, file]),
            multipart_body(&[file]),
            multipart_body(&[(MULTIPART_JSON_FIELD, Some("fields.json"), b"[]"), file]),
        ] {
            assert_eq!(
                call(address, &headers, &invalid_body).await.0,
                StatusCode::BAD_REQUEST
            );
        }
        let large = vec![0; 1024];
        assert_eq!(
            call(
                address,
                &headers,
                &multipart_body(&[json, ("ignored", None, &large)])
            )
            .await
            .0,
            StatusCode::PAYLOAD_TOO_LARGE,
        );
        assert_eq!(writes.load(Ordering::SeqCst), 0);
        assert_eq!(
            call(address, AUTH, &multipart_body(&[json, file])).await.0,
            StatusCode::CREATED
        );
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn multipart_preview_rejects_ambiguous_inputs_and_enforces_independent_limits() {
        let writes = Writes::default();
        let app = router(writes.clone(), DefaultBodyLimit::disable());
        let proper = multipart_body(&[("avatar", Some("image.png"), PICTURE)]);
        let duplicate = multipart_body(&[
            ("avatar", Some("1.png"), PICTURE),
            ("avatar", Some("2.png"), PICTURE),
        ]);
        let impostor = multipart_body(&[("avatar", None, PICTURE)]);
        let crowd = multipart_body(&vec![("other", None, b"x".as_slice()); 65]);
        let mut oversized = proper.clone();
        oversized.resize(2 * 1024 * 1024 + 1, b'x');

        for (selection, body, status) in [
            (None, &proper, StatusCode::BAD_REQUEST),
            (Some("attachments.*"), &proper, StatusCode::BAD_REQUEST),
            (Some("avatar,avatar"), &proper, StatusCode::BAD_REQUEST),
            (Some("avatar"), &duplicate, StatusCode::BAD_REQUEST),
            (Some("avatar"), &impostor, StatusCode::BAD_REQUEST),
            (Some("avatar"), &crowd, StatusCode::PAYLOAD_TOO_LARGE),
            (Some("avatar"), &oversized, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let mut request = HttpRequest::builder()
                .method("POST")
                .uri("/images")
                .header(header::AUTHORIZATION, "Bearer fixture")
                .header(header::CONTENT_TYPE, TYPE)
                .header("precognition", "true");
            if let Some(selection) = selection {
                request = request.header("precognition-validate-only", selection);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::from(body.clone())).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), status, "selection {selection:?}");
        }
        assert!(writes.lock().unwrap().is_empty());
    }
}

const VALID_FORM: &str = r#"{"email":"user@example.com","password":"development-only","confirmation":"development-only"}"#;

fn user_rules() -> ValidationRules {
    HashMap::from([
        (
            "email",
            vec![Box::new(RequiredRule) as Box<dyn Rule>, Box::new(EmailRule)],
        ),
        ("password", vec![Box::new(RequiredRule) as Box<dyn Rule>]),
        (
            "confirmation",
            vec![
                Box::new(RequiredRule) as Box<dyn Rule>,
                Box::new(SameRule::new("password")),
            ],
        ),
    ])
}

async fn store(
    State(writes): State<Arc<AtomicUsize>>,
    Json(input): Json<HashMap<String, Value>>,
) -> Result<StatusCode, ValidationRejection> {
    Validator::quick_validate(input, user_rules())
        .await
        .map_err(ValidationRejection::ValidationError)?;
    writes.fetch_add(1, Ordering::SeqCst);
    Ok(StatusCode::CREATED)
}

async fn authorize(request: Request, next: Next) -> Response {
    if request
        .headers()
        .get(header::AUTHORIZATION)
        .is_some_and(|value| value == "Bearer fixture")
    {
        next.run(request).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

fn app(writes: Arc<AtomicUsize>) -> Router {
    Router::new()
        .route("/users", post(store))
        .route_layer(middleware::from_fn(|request, next| {
            precognitive_json(request, next, user_rules)
        }))
        .route_layer(middleware::from_fn(authorize))
        .with_state(writes)
}

async fn call(app: &Router, body: &str, hints: &[(&str, &str)]) -> Response {
    let mut request = HttpRequest::builder()
        .method("POST")
        .uri("/users")
        .header(header::AUTHORIZATION, "Bearer fixture")
        .header(header::CONTENT_TYPE, "application/json");
    for (key, value) in hints {
        request = request.header(*key, *value);
    }
    app.clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn validation_requests_accept_full_or_selected_fields_without_writes() {
    let writes = Arc::new(AtomicUsize::new(0));
    let app = app(writes.clone());
    let full = call(&app, VALID_FORM, &[("precognition", "true")]).await;
    assert_eq!(full.status(), StatusCode::NO_CONTENT);
    let selected = call(
        &app,
        r#"{"email":"user@example.com"}"#,
        &[
            ("precognition", "true"),
            ("precognition-validate-only", "email"),
        ],
    )
    .await;
    assert_eq!(selected.status(), StatusCode::NO_CONTENT);
    assert_eq!(selected.headers()["precognition"], "true");
    assert_eq!(selected.headers()["precognition-success"], "true");
    assert_eq!(selected.headers()[header::CACHE_CONTROL], "no-store");
    assert!(selected.headers()[header::VARY]
        .to_str()
        .unwrap()
        .contains("Precognition-Validate-Only"));
    assert!(to_bytes(selected.into_body(), 1024)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn invalid_selected_fields_return_messages_and_cross_field_rules_keep_the_payload() {
    let writes = Arc::new(AtomicUsize::new(0));
    let app = app(writes.clone());
    let invalid = call(
        &app,
        r#"{"email":"bad","password":"one","confirmation":"two"}"#,
        &[
            ("precognition", "true"),
            ("precognition-validate-only", "confirmation"),
        ],
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(invalid.headers().get("precognition-success").is_none());
    let body = to_bytes(invalid.into_body(), 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert!(body["errors"]["confirmation"][0].is_string());
    assert!(body["errors"].get("email").is_none());

    let valid = call(
        &app,
        r#"{"password":"same","confirmation":"same"}"#,
        &[
            ("precognition", "true"),
            ("precognition-validate-only", "confirmation"),
        ],
    )
    .await;
    assert_eq!(valid.status(), StatusCode::NO_CONTENT);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ambiguous_headers_unknown_fields_and_missing_authorization_cannot_call_the_write() {
    let writes = Arc::new(AtomicUsize::new(0));
    let app = app(writes.clone());
    for hints in [
        &[("precognition", "false")][..],
        &[("precognition-validate-only", "email")],
        &[("precognition", "true"), ("precognition", "true")],
        &[("precognition", "true"), ("precognition-validate-only", "")],
        &[
            ("precognition", "true"),
            ("precognition-validate-only", "unknown"),
        ],
        &[
            ("precognition", "true"),
            ("precognition-validate-only", "email.*"),
        ],
    ] {
        let response = call(&app, VALID_FORM, hints).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{hints:?}");
    }
    let bad_body = call(&app, "{", &[("precognition", "true")]).await;
    assert_eq!(bad_body.status(), StatusCode::BAD_REQUEST);

    let denied = app
        .oneshot(
            HttpRequest::builder()
                .method("POST")
                .uri("/users")
                .header("precognition", "true")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(VALID_FORM))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn tcp_preview_skips_the_handler_and_regular_submission_still_writes() {
    let writes = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = app(writes.clone());
    let (shutdown, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });

    for (headers, status, expected_writes) in [("Precognition: true\r\n", "204", 0), ("", "201", 1)]
    {
        let mut client = TcpStream::connect(address).await.unwrap();
        let request = format!(
            "POST /users HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{VALID_FORM}",
            VALID_FORM.len(),
        );
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            client.write_all(request.as_bytes()).await.unwrap();
            client.read_to_string(&mut response).await.unwrap();
        })
        .await
        .expect("HTTP response");
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
        assert_eq!(writes.load(Ordering::SeqCst), expected_writes);
    }

    shutdown.send(()).unwrap();
    server.await.unwrap();
}

#[derive(Default)]
struct NestedFixture {
    writes: AtomicUsize,
    readiness_checks: AtomicUsize,
    attachment_checks: AtomicUsize,
}

struct Readiness(Arc<NestedFixture>);

#[async_trait::async_trait]
impl Rule for Readiness {
    fn name(&self) -> &str {
        "readiness"
    }

    async fn validate(&self, value: &Value, _: &HashMap<String, Value>) -> Result<(), String> {
        self.0.readiness_checks.fetch_add(1, Ordering::SeqCst);
        if value == "approved" {
            Ok(())
        } else {
            Err(self.message())
        }
    }

    fn message(&self) -> String {
        "The draft is not ready".to_owned()
    }
}

struct AttachmentTicket(Arc<NestedFixture>);

#[async_trait::async_trait]
impl Rule for AttachmentTicket {
    fn name(&self) -> &str {
        "attachment"
    }

    async fn validate(&self, value: &Value, _: &HashMap<String, Value>) -> Result<(), String> {
        use rf_validation::rules::{kb, FileSizeRule, ImageRule};

        self.0.attachment_checks.fetch_add(1, Ordering::SeqCst);
        // A test fixture for a server-side upload lookup. The JSON supplies
        // only the opaque reference. Its MIME and size come from the fixture.
        if value != "issued-image-ticket" {
            return Err(self.message());
        }
        ImageRule::new().check(Some("image/png"))?;
        FileSizeRule::new().max(kb(8)).check(1024)
    }

    fn message(&self) -> String {
        "The upload reference is invalid".to_owned()
    }
}

fn nested_rules(fixture: Arc<NestedFixture>) -> ValidationRules {
    use rf_validation::{rules::ArrayRule, SubmitOnlyRule};

    HashMap::from([
        (
            "teams",
            vec![Box::new(RequiredRule) as Box<dyn Rule>, Box::new(ArrayRule)],
        ),
        (
            "teams.*.members",
            vec![Box::new(RequiredRule) as Box<dyn Rule>, Box::new(ArrayRule)],
        ),
        (
            "teams.*.members.*.email",
            vec![Box::new(RequiredRule) as Box<dyn Rule>, Box::new(EmailRule)],
        ),
        (
            "profile.code",
            vec![
                Box::new(RequiredRule) as Box<dyn Rule>,
                Box::new(SameRule::new("account_code")),
            ],
        ),
        (
            "draft_ready",
            vec![Box::new(Readiness(fixture.clone())) as Box<dyn Rule>],
        ),
        (
            "upload_ticket",
            vec![
                Box::new(SubmitOnlyRule(RequiredRule)) as Box<dyn Rule>,
                Box::new(SubmitOnlyRule(AttachmentTicket(fixture))),
            ],
        ),
    ])
}

async fn store_nested(
    State(fixture): State<Arc<NestedFixture>>,
    Json(input): Json<HashMap<String, Value>>,
) -> Result<StatusCode, ValidationRejection> {
    Validator::quick_validate_nested(input, nested_rules(fixture.clone()))
        .await
        .map_err(ValidationRejection::ValidationError)?;
    fixture.writes.fetch_add(1, Ordering::SeqCst);
    Ok(StatusCode::CREATED)
}

async fn authorize_nested(request: Request, next: Next) -> Response {
    if request
        .headers()
        .get(header::AUTHORIZATION)
        .is_some_and(|value| value == "Bearer readonly")
    {
        StatusCode::FORBIDDEN.into_response()
    } else {
        authorize(request, next).await
    }
}

fn nested_app(fixture: Arc<NestedFixture>) -> Router {
    use rf_validation::precognitive_json_nested;

    let counters = fixture.clone();
    Router::new()
        .route("/teams", post(store_nested))
        .route_layer(middleware::from_fn(move |request, next| {
            let counters = counters.clone();
            precognitive_json_nested(request, next, move || nested_rules(counters))
        }))
        .route_layer(middleware::from_fn(authorize_nested))
        .with_state(fixture)
}

async fn nested_call(
    address: std::net::SocketAddr,
    auth: &str,
    hints: &str,
    body: &Value,
) -> (StatusCode, String, String) {
    let body = body.to_string();
    let request = format!(
        "POST /teams HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n{hints}\r\n",
        body.len(),
    );
    tcp_call(address, &request, body.as_bytes()).await
}

async fn tcp_call(
    address: std::net::SocketAddr,
    request: &str,
    body: &[u8],
) -> (StatusCode, String, String) {
    let mut client = TcpStream::connect(address).await.unwrap();
    let mut response = String::new();
    // An authorization failure can close the connection as soon as the
    // headers arrive. Send the small binary fixture in the same write.
    let request = [request.as_bytes(), body].concat();
    tokio::time::timeout(Duration::from_secs(5), async {
        client.write_all(&request).await.unwrap();
        client.read_to_string(&mut response).await.unwrap();
    })
    .await
    .unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    let status =
        StatusCode::from_bytes(headers.split_whitespace().nth(1).unwrap().as_bytes()).unwrap();
    (status, headers.to_ascii_lowercase(), body.to_owned())
}

#[tokio::test]
async fn tcp_nested_precognition_selects_concrete_fields_without_touching_submissions() {
    use serde_json::json;

    const AUTH: &str = "Authorization: Bearer fixture\r\n";
    const FULL_PREVIEW: &str = "Precognition: true\r\n";
    let fixture = Arc::new(NestedFixture::default());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = nested_app(fixture.clone());
    let (shutdown, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });

    let mut input = json!({
        "teams": [
            {"members": [{"email":"one@example.test"}, {"email":"invalid"}]},
            {"members": [{}]}
        ],
        "profile": {"code":"checked"},
        "account_code":"checked",
        "draft_ready":"incomplete",
        "upload_ticket":"unknown-ticket"
    });
    let selected = "Precognition: true\r\nPrecognition-Validate-Only: teams.0.members.0.email, profile.code, upload_ticket\r\n";
    for (credential, status) in [
        ("", StatusCode::UNAUTHORIZED),
        ("Authorization: Bearer readonly\r\n", StatusCode::FORBIDDEN),
    ] {
        assert_eq!(
            nested_call(address, credential, selected, &input).await.0,
            status
        );
    }
    let (status, headers, body) = nested_call(address, AUTH, selected, &input).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(headers.contains("precognition-success: true"));
    assert!(headers.contains("cache-control: no-store"));
    assert!(body.is_empty());

    let overlapping = "Precognition: true\r\nPrecognition-Validate-Only: teams.*.members.*.email,teams.0.members.1.email\r\n";
    let (status, headers, body) = nested_call(address, AUTH, overlapping, &input).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!headers.contains("precognition-success"));
    let errors: Value = serde_json::from_str(&body).unwrap();
    let errors = errors["errors"].as_object().unwrap();
    assert_eq!(errors.len(), 2);
    assert_eq!(
        errors["teams.0.members.1.email"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        errors["teams.1.members.0.email"].as_array().unwrap().len(),
        1
    );

    // An otherwise valid selector must not begin running rules when a later
    // selector refers to an index that is absent from the submitted array.
    let invalid =
        "Precognition: true\r\nPrecognition-Validate-Only: draft_ready,teams.9.members.0.email\r\n";
    assert_eq!(
        nested_call(address, AUTH, invalid, &input).await.0,
        StatusCode::BAD_REQUEST
    );
    for headers in [
        "Precognition: true\r\nPrecognition-Validate-Only: teams.0.members.*x.email\r\n",
        "Precognition: true\r\nPrecognition-Validate-Only: teams.0.members.0.unknown\r\n",
        "Precognition-Validate-Only: teams.0.members.0.email\r\n",
    ] {
        assert_eq!(
            nested_call(address, AUTH, headers, &input).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(fixture.readiness_checks.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.attachment_checks.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.writes.load(Ordering::SeqCst), 0);

    let (status, _, body) = nested_call(address, AUTH, "", &input).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let submission_errors: Value = serde_json::from_str(&body).unwrap();
    let submission_errors = submission_errors["errors"].as_object().unwrap();
    assert!(submission_errors.contains_key("teams.0.members.1.email"));
    assert!(submission_errors.contains_key("teams.1.members.0.email"));
    assert!(submission_errors.contains_key("draft_ready"));
    assert!(submission_errors.contains_key("upload_ticket"));
    assert_eq!(fixture.attachment_checks.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.writes.load(Ordering::SeqCst), 0);

    input["teams"][0]["members"][1]["email"] = json!("two@example.test");
    input["teams"][1]["members"][0]["email"] = json!("three@example.test");
    input["draft_ready"] = json!("approved");
    input.as_object_mut().unwrap().remove("upload_ticket");
    assert_eq!(
        nested_call(address, AUTH, FULL_PREVIEW, &input).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(fixture.attachment_checks.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.writes.load(Ordering::SeqCst), 0);
    let (status, _, body) = nested_call(address, AUTH, "", &input).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let errors: Value = serde_json::from_str(&body).unwrap();
    assert!(errors["errors"]["upload_ticket"].is_array());
    input["upload_ticket"] = json!("unknown-ticket");
    assert_eq!(
        nested_call(address, AUTH, "", &input).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(fixture.attachment_checks.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.writes.load(Ordering::SeqCst), 0);

    input["upload_ticket"] = json!("issued-image-ticket");
    assert_eq!(
        nested_call(address, AUTH, "", &input).await.0,
        StatusCode::CREATED
    );
    assert_eq!(fixture.attachment_checks.load(Ordering::SeqCst), 3);
    assert_eq!(fixture.writes.load(Ordering::SeqCst), 1);
    shutdown.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn nested_validation_keeps_literal_keys_separate_and_reports_concrete_paths() {
    use serde_json::json;

    let data = HashMap::from([
        ("items".to_owned(), json!([{}, {"email":"invalid"}])),
        ("items.0.email".to_owned(), json!("spoofed@example.test")),
    ]);
    let mut validator = Validator::new(data);
    validator.rules(HashMap::from([(
        "items.*.email",
        vec![Box::new(RequiredRule) as Box<dyn Rule>, Box::new(EmailRule)],
    )]));
    validator.messages(HashMap::from([
        ("items.*.email.required", "Every member needs an email"),
        ("items.1.email.email", "The second address is invalid"),
    ]));
    let error = validator.validate_nested().await.unwrap_err();
    assert_eq!(
        error.get("items.0.email").unwrap()[0].message,
        "Every member needs an email"
    );
    assert_eq!(
        error.get("items.1.email").unwrap()[0].message,
        "The second address is invalid"
    );
    assert!(error.get("items.*.email").is_none());

    let mut literal = Validator::new(HashMap::from([(
        "items.0.email".to_owned(),
        json!("literal@example.test"),
    )]));
    literal.rules(HashMap::from([(
        "items.0.email",
        vec![Box::new(RequiredRule) as Box<dyn Rule>],
    )]));
    assert!(literal.validate().await.is_ok());
    assert!(literal.validate_nested().await.is_err());
}

#[derive(serde::Deserialize)]
struct TeamForm {
    email: Option<String>,
}

#[async_trait::async_trait]
impl rf_validation::FormRequest for TeamForm {
    type Validated = String;

    fn rules(&self) -> ValidationRules {
        user_rules()
            .into_iter()
            .filter(|(field, _)| *field == "email")
            .collect()
    }

    fn messages(&self) -> rf_validation::ValidationMessages {
        HashMap::from([("email.required", "Enter the team contact email")])
    }

    fn prepare_for_validation(&mut self) {
        self.email = self.email.take().map(|email| email.trim().to_owned());
    }

    fn prepare_validation_data(&self, data: &mut HashMap<String, Value>) {
        if let Some(email) = &self.email {
            data.insert("email".into(), Value::String(email.clone()));
        }
    }

    fn fail_validation(
        &self,
        mut errors: rf_validation::ValidationErrors,
    ) -> rf_validation::FormRequestError {
        errors.add(
            "team",
            rf_validation::FieldError::new("invalid", "Check the team fields"),
        );
        rf_validation::FormRequestError::ValidationFailed(errors)
    }

    async fn validate(self) -> rf_validation::FormRequestResult<String> {
        self.email.ok_or_else(|| {
            rf_validation::FormRequestError::MissingData("Missing typed contact email".into())
        })
    }
}

#[tokio::test]
async fn tcp_form_request_enforces_declared_rules_and_route_limits() {
    use axum::extract::DefaultBodyLimit;
    use rf_validation::Validated;
    use serde_json::json;

    let writes = Arc::new(AtomicUsize::new(0));
    let app =
        Router::new()
            .route(
                "/teams",
                post(
                    |State(writes): State<Arc<AtomicUsize>>,
                     Validated(email): Validated<TeamForm>| async move {
                        writes.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::CREATED, email)
                    },
                ),
            )
            .route_layer(middleware::from_fn(authorize_nested))
            .layer(DefaultBodyLimit::max(256))
            .with_state(writes.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let authorization = "Authorization: Bearer fixture\r\n";

    let (status, _, _) = nested_call(
        address,
        "Authorization: Bearer readonly\r\n",
        "",
        &json!({ "email": "contact@example.com" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, body) = nested_call(address, authorization, "", &json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let errors: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(errors["errors"]["email"][0]["code"], "required");
    assert_eq!(
        errors["errors"]["email"][0]["message"],
        "Enter the team contact email"
    );
    assert_eq!(
        errors["errors"]["team"][0]["message"],
        "Check the team fields"
    );

    let (status, _, _) = nested_call(
        address,
        authorization,
        "",
        &json!({ "email": "not an email" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _, _) = nested_call(
        address,
        authorization,
        "",
        &json!({ "email": "x".repeat(512) }),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(writes.load(Ordering::SeqCst), 0);

    let (status, _, body) = nested_call(
        address,
        authorization,
        "",
        &json!({ "email": " contact@example.com  " }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body, "contact@example.com");
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    server.abort();
}

#[cfg(feature = "localization")]
#[tokio::test]
async fn tcp_localizes_form_requests_and_precognition_in_isolated_request_locales() {
    use axum::Extension;
    use rf_i18n::{I18n, TranslationCatalog};
    use rf_validation::Validated;

    let en = TranslationCatalog::new("en")
        .load_json(r#"{"validation":{"email":"The :attribute is invalid.", "attributes":{"email":"email address"}}}"#)
        .unwrap();
    let fr = TranslationCatalog::new("fr")
        .load_json(r#"{"validation":{"email":"Le champ :attribute est invalide.", "attributes":{"email":"courriel"}}}"#)
        .unwrap();
    let shared = Arc::new(
        I18n::new("en")
            .fallback("en")
            .add_catalog(en)
            .add_catalog(fr),
    );
    let app = Router::new()
        .route(
            "/form",
            post(|_: Validated<TeamForm>| async { StatusCode::OK }),
        )
        .route(
            "/preview",
            post(|| async { StatusCode::OK }).route_layer(middleware::from_fn(
                |request: Request, next: Next| async {
                    precognitive_json(request, next, user_rules).await
                },
            )),
        )
        .layer(Extension(shared));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let invalid = br#"{"email":"fixture"}"#;
    let check = |path: &'static str, locale: &'static str, preview: &'static str| async move {
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Type: application/json\r\nAccept-Language: {locale}\r\n{preview}Content-Length: {}\r\n\r\n",
            invalid.len(),
        );
        let (status, _, body) = tcp_call(address, &request, invalid).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = serde_json::from_str(&body).unwrap();
        let failure = &body["errors"]["email"][0];
        failure
            .as_str()
            .or_else(|| failure["message"].as_str())
            .unwrap()
            .to_owned()
    };
    let (fr, en, preview) = tokio::join!(
        check("/form", "fr-CA, en;q=0.5", ""),
        check("/form", "de", ""),
        check("/preview?locale=fr", "en", "Precognition: true\r\n"),
    );
    assert_eq!(fr, "Le champ courriel est invalide.");
    assert_eq!(en, "The email address is invalid.");
    assert_eq!(preview, fr);
    server.abort();
}

#[derive(serde::Deserialize)]
struct InvitationForm {
    contact: Option<String>,
    batch: Option<u16>,
    #[serde(skip)]
    passed: bool,
}

#[async_trait::async_trait]
impl rf_validation::FormRequest for InvitationForm {
    type Validated = String;

    fn authorize_request(parts: &axum::http::request::Parts) -> bool {
        parts
            .headers
            .get(header::AUTHORIZATION)
            .is_some_and(|value| value == "Bearer invite-fixture")
    }

    fn prepare_input(data: &mut HashMap<String, Value>) {
        if let Some(batch) = data
            .get("batch")
            .and_then(Value::as_str)
            .and_then(|value| value.parse::<u16>().ok())
        {
            data.insert("batch".into(), batch.into());
        }
        if let Some(contact) = data.get_mut("contact") {
            if let Some(value) = contact.as_str() {
                *contact = value.trim().to_owned().into();
            }
        }
    }

    fn rules(&self) -> ValidationRules {
        use rf_validation::{
            rules::{FieldRule, IntegerRule},
            SubmitOnlyRule,
        };
        HashMap::from([
            (
                "contact",
                vec![
                    Box::new(RequiredRule) as Box<dyn Rule>,
                    Box::new(EmailRule),
                    Box::new(SubmitOnlyRule(FieldRule::Confirmed {
                        confirmation: Some("confirmation".into()),
                    })),
                ],
            ),
            (
                "batch",
                vec![
                    Box::new(RequiredRule) as Box<dyn Rule>,
                    Box::new(IntegerRule),
                ],
            ),
        ])
    }

    fn messages(&self) -> rf_validation::ValidationMessages {
        HashMap::from([("contact.email", "Enter a complete invitation address")])
    }

    fn pass_validation(&mut self) {
        self.passed = true;
    }

    async fn validate(self) -> rf_validation::FormRequestResult<String> {
        assert!(self.passed);
        Ok(format!("{}:{}", self.contact.unwrap(), self.batch.unwrap()))
    }
}

#[tokio::test]
async fn typed_form_request_shares_urlencoded_preparation_authorization_and_precognition() {
    use axum::extract::DefaultBodyLimit;
    use rf_validation::{precognitive_form_request, Validated};

    let writes = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/invite",
            post(
                |State(writes): State<Arc<AtomicUsize>>,
                 Validated(result): Validated<InvitationForm>| async move {
                    writes.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::CREATED, result)
                },
            ),
        )
        .route_layer(middleware::from_fn(
            precognitive_form_request::<InvitationForm>,
        ))
        .layer(DefaultBodyLimit::max(256))
        .with_state(writes.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let send = |authorization, preview, body: String| async move {
        let request = format!(
            "POST /invite HTTP/1.1\r\nHost: localhost\r\n{authorization}{preview}Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len(),
        );
        tcp_call(address, &request, body.as_bytes()).await
    };
    let auth = "Authorization: Bearer invite-fixture\r\n";
    let preview = "Precognition: true\r\nPrecognition-Validate-Only: contact\r\n";
    let valid_contact = "contact=+invite%40example.com+".to_owned();
    assert_eq!(
        send("", preview, "malformed=payload".into()).await.0,
        StatusCode::FORBIDDEN
    );
    let invalid = send(auth, preview, "contact=invalid".into()).await;
    assert_eq!(invalid.0, StatusCode::UNPROCESSABLE_ENTITY);
    let error: Value = serde_json::from_str(&invalid.2).unwrap();
    assert_eq!(
        error["errors"]["contact"][0],
        "Enter a complete invitation address"
    );
    let success = send(auth, preview, valid_contact.clone()).await;
    assert_eq!(success.0, StatusCode::NO_CONTENT);
    assert!(success.1.contains("precognition-success: true"));
    assert_eq!(
        send(auth, "", format!("{valid_contact}&batch=3")).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        send(auth, preview, "contact=a&contact=b".into()).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send(auth, preview, format!("contact={}", "a".repeat(300)))
            .await
            .0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    let response = send(
        auth,
        "",
        format!("{valid_contact}&confirmation=invite%40example.com&batch=3"),
    )
    .await;
    assert_eq!(response.0, StatusCode::CREATED);
    assert_eq!(response.2, "invite@example.com:3");
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn tcp_typed_upload_rules_reject_spoofed_mime_and_keep_the_write_path_separate() {
    use rf_validation::{
        precognitive_uploads,
        rules::{Upload, UploadRule},
        UploadPreviewRules,
    };
    fn upload_rules() -> (ValidationRules, UploadPreviewRules) {
        (
            HashMap::new(),
            HashMap::from([(
                "avatar",
                vec![
                    UploadRule::Required,
                    UploadRule::Extensions(vec!["png".into()]),
                    UploadRule::MimeTypes(vec!["image/png".into()]),
                    UploadRule::Image { allow_svg: false },
                ],
            )]),
        )
    }

    let writes = Arc::new(AtomicUsize::new(0));
    let app =
        Router::new()
            .route(
                "/upload",
                post(
                    |State(writes): State<Arc<AtomicUsize>>,
                     mut input: axum::extract::Multipart| async move {
                        let field = input.next_field().await.unwrap().unwrap();
                        let filename = field.file_name().unwrap().to_owned();
                        let bytes = field.bytes().await.unwrap();
                        let upload = Some(Upload {
                            filename: &filename,
                            bytes: &bytes,
                        });
                        if upload_rules().1["avatar"]
                            .iter()
                            .any(|rule| rule.check(upload).is_err())
                        {
                            return StatusCode::UNPROCESSABLE_ENTITY;
                        }
                        writes.fetch_add(1, Ordering::SeqCst);
                        StatusCode::CREATED
                    },
                ),
            )
            .route_layer(middleware::from_fn(|request, next| {
                precognitive_uploads(request, next, upload_rules)
            }))
            .route_layer(middleware::from_fn(authorize_nested))
            .with_state(writes.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let send = |preview, filename, mime, contents: &'static [u8]| async move {
        let start = format!("--typed-boundary\r\nContent-Disposition: form-data; name=\"avatar\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n");
        let body = [start.as_bytes(), contents, b"\r\n--typed-boundary--\r\n"].concat();
        let request = format!(
            "POST /upload HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer fixture\r\n{preview}Content-Type: multipart/form-data; boundary=typed-boundary\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        tcp_call(address, &request, &body).await
    };
    let preview = "Precognition: true\r\nPrecognition-Validate-Only: avatar\r\n";
    let image = include_bytes!("fixtures/validation-upload.png");
    let good = send(preview, "avatar.png", "text/plain", image).await;
    assert_eq!(good.0, StatusCode::NO_CONTENT);
    let forged = send(preview, "avatar.png", "image/png", b"a plaintext payload").await;
    assert_eq!(forged.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        serde_json::from_str::<Value>(&forged.2).unwrap()["errors"]["avatar"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let extension = send(preview, "avatar.txt", "image/png", image).await;
    assert_eq!(extension.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        serde_json::from_str::<Value>(&extension.2).unwrap()["errors"]["avatar"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert_eq!(
        send("", "avatar.png", "image/png", image).await.0,
        StatusCode::CREATED
    );
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    server.abort();
}
