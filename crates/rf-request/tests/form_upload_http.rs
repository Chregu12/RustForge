use axum::{
    extract::{DefaultBodyLimit, Request as AxumRequest, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use rf_request::Request;
use rf_validation::{precognitive_json, rules::RequiredRule, Rule, ValidationRules, Validator};
use serde_json::json;
use std::{
    collections::HashMap,
    fs, io,
    net::SocketAddr,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const MULTIPART: &str = "multipart/form-data; boundary=fixture";
const PREVIEW: &str = "Precognition: true\r\n";

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("rf-upload-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn rules() -> ValidationRules {
    HashMap::from([("title", vec![Box::new(RequiredRule) as Box<dyn Rule>])])
}

async fn authorize(request: AxumRequest, next: Next) -> Response {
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

async fn store(State(directory): State<PathBuf>, form: Request) -> Response {
    if let Err(errors) = Validator::quick_validate(form.all().clone(), rules()).await {
        return (StatusCode::UNPROCESSABLE_ENTITY, Json(errors)).into_response();
    }

    let Some(upload) = form.file("attachment") else {
        return invalid_attachment("An attachment is required");
    };
    if upload.size() > 32
        || std::str::from_utf8(upload.bytes()).map_or(true, |text| text.trim().is_empty())
    {
        return invalid_attachment("Use a non-empty UTF-8 attachment of at most 32 bytes");
    }

    match upload.store_as(&directory, "saved.txt") {
        Ok(_) => StatusCode::CREATED.into_response(),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            StatusCode::CONFLICT.into_response()
        }
        Err(error) => panic!("unexpected storage failure: {error}"),
    }
}

fn invalid_attachment(message: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "errors": { "attachment": [message] } })),
    )
        .into_response()
}

fn multipart(title: &str, attachment: Option<&[u8]>) -> Vec<u8> {
    let mut body =
        format!("--fixture\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\n{title}\r\n",)
            .into_bytes();
    if let Some(attachment) = attachment {
        body.extend_from_slice(
            b"--fixture\r\nContent-Disposition: form-data; name=\"attachment\"; filename=\"client.txt\"\r\nContent-Type: text/plain\r\n\r\n",
        );
        body.extend_from_slice(attachment);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"--fixture--\r\n");
    body
}

async fn post_http(
    address: SocketAddr,
    authorized: bool,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) -> String {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let auth = if authorized { "Authorization: Bearer fixture\r\n" } else { "" };
        let headers = format!(
            "POST /reports HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{auth}{extra_headers}\r\n",
            body.len(),
        );
        stream.write_all(headers.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    })
    .await
    .unwrap()
}

fn assert_status(response: &str, status: u16) {
    assert!(
        response.starts_with(&format!("HTTP/1.1 {status} ")),
        "{response}"
    );
}

#[tokio::test]
async fn precognition_and_multipart_submission_validate_before_writing() {
    let directory = TestDirectory::new();
    let app = Router::new()
        .route("/reports", post(store))
        .route_layer(middleware::from_fn(|request, next| {
            precognitive_json(request, next, rules)
        }))
        .route_layer(middleware::from_fn(authorize))
        .layer(DefaultBodyLimit::max(512))
        .with_state(directory.0.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let draft = br#"{"title":"A report"}"#;
    let denied = post_http(address, false, "application/json", PREVIEW, draft).await;
    assert_status(&denied, 401);

    let invalid = post_http(
        address,
        true,
        "application/json",
        PREVIEW,
        br#"{"title":""}"#,
    )
    .await;
    assert_status(&invalid, 422);
    assert!(invalid.contains("\"title\""));

    let ready = post_http(address, true, "application/json", PREVIEW, draft).await;
    assert_status(&ready, 204);
    assert!(ready.to_lowercase().contains("precognition-success: true"));

    let valid_upload = multipart("A report", Some(b"example report\n"));
    let unexpected_upload = post_http(address, true, MULTIPART, PREVIEW, &valid_upload).await;
    assert_status(&unexpected_upload, 415);

    let missing = post_http(address, true, MULTIPART, "", &multipart("A report", None)).await;
    assert_status(&missing, 422);
    assert!(missing.contains("\"attachment\""));

    let untrusted_bytes = multipart("A report", Some(&[0xff, 0xfe]));
    let invalid_file = post_http(address, true, MULTIPART, "", &untrusted_bytes).await;
    assert_status(&invalid_file, 422);

    let mut oversize = valid_upload.clone();
    oversize.resize(513, b' ');
    let rejected = post_http(address, true, MULTIPART, "", &oversize).await;
    assert_status(&rejected, 413);
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 0);

    let created = post_http(address, true, MULTIPART, "", &valid_upload).await;
    assert_status(&created, 201);
    assert_eq!(
        fs::read(directory.0.join("saved.txt")).unwrap(),
        b"example report\n"
    );

    let replacement = multipart("Updated", Some(b"replacement"));
    let collision = post_http(address, true, MULTIPART, "", &replacement).await;
    assert_status(&collision, 409);
    assert_eq!(
        fs::read(directory.0.join("saved.txt")).unwrap(),
        b"example report\n"
    );
    server.abort();
}

#[test]
fn upload_names_are_portable_and_existing_files_are_preserved() {
    let directory = TestDirectory::new();
    let upload = rf_request::UploadedFile::new("file", None, None, "report".into());
    for name in [
        "",
        ".",
        "..",
        "con.txt",
        "aux",
        "lPt³.report",
        "COM1",
        "nul .log",
        "a. ",
        "file.",
        "read:stream",
        "bad\nname",
        "a/b",
        "a\\b",
    ] {
        assert_eq!(
            upload.store_as(&directory.0, name).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    let saved = upload.store_as(&directory.0, "Zürich.report").unwrap();
    assert_eq!(
        upload
            .store_as(&directory.0, "Zürich.report")
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(saved).unwrap(), b"report");
}

#[test]
#[cfg(unix)]
fn upload_storage_rejects_unsafe_names_and_preserves_symlinks() {
    use rf_request::UploadedFile;
    use std::os::unix::fs::symlink;

    let directory = TestDirectory::new();
    let existing = directory.0.join("existing.txt");
    fs::write(&existing, b"existing content").unwrap();
    symlink(&existing, directory.0.join("link.txt")).unwrap();
    let upload = UploadedFile::new("document", Some("link.txt".into()), None, "new".into());
    assert_eq!(
        upload.store(&directory.0).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&existing).unwrap(), b"existing content");
    let traversal = UploadedFile::new("../..", None, None, "new".into());
    assert_eq!(
        traversal.store(&directory.0).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        upload
            .store_as(&directory.0, "foreign/new.txt")
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 2);
}
