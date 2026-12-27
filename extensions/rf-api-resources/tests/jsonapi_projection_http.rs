use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use rf_api_resources::{
    JsonApiBody, JsonApiDocument, JsonApiError, JsonApiErrors, JsonApiFields, JsonApiProjection,
    JsonApiRequest, Relationship, ResourceIdentifier, JSON_API_MEDIA_TYPE,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

#[derive(Default)]
struct Loads {
    articles: AtomicUsize,
    metadata_validations: AtomicUsize,
    comments: AtomicUsize,
    authors: AtomicUsize,
    organizations: AtomicUsize,
    editors: AtomicUsize,
    managers: AtomicUsize,
    article_body: AtomicUsize,
    notes_checks: AtomicUsize,
    private_field: AtomicUsize,
    editor_checks: AtomicUsize,
    editor_linkage: AtomicUsize,
}

struct Article<'a> {
    id: &'static str,
    title: &'a str,
    admin: bool,
    comments: &'a [Comment],
    editor: Option<&'a Person>,
    can_view_editor: bool,
    loads: &'a Loads,
}

impl JsonApiProjection for Article<'_> {
    fn identifier(&self) -> ResourceIdentifier {
        ResourceIdentifier::new("articles", self.id)
    }

    fn self_link(&self) -> Option<String> {
        Some(format!("/articles/{}", self.id))
    }

    fn fields(&self, fields: &mut JsonApiFields<'_>) -> Result<(), JsonApiError> {
        fields.attribute("title", || self.title)?;
        fields.attribute("body", || {
            self.loads.article_body.fetch_add(1, Ordering::Relaxed);
            "Long article body"
        })?;
        fields.optional_attribute("notes", || {
            self.loads.notes_checks.fetch_add(1, Ordering::Relaxed);
            self.admin.then(|| {
                self.loads.private_field.fetch_add(1, Ordering::Relaxed);
                "Internal editorial notes"
            })
        })?;
        fields.optional_relationship("editor", || {
            self.loads.editor_checks.fetch_add(1, Ordering::Relaxed);
            self.can_view_editor.then(|| {
                self.loads.editor_linkage.fetch_add(1, Ordering::Relaxed);
                Relationship::to_one(self.editor.map(JsonApiProjection::identifier))
            })
        })?;
        fields.relationship("comments", || {
            Relationship::to_many(
                self.comments
                    .iter()
                    .map(JsonApiProjection::identifier)
                    .collect(),
            )
        })
    }
}

struct Comment {
    author: Option<ResourceIdentifier>,
}

impl JsonApiProjection for Comment {
    fn identifier(&self) -> ResourceIdentifier {
        ResourceIdentifier::new("comments", "1")
    }

    fn fields(&self, fields: &mut JsonApiFields<'_>) -> Result<(), JsonApiError> {
        fields.attribute("text", || "First comment")?;
        fields.relationship("author", || Relationship::to_one(self.author.clone()))
    }
}

struct Person {
    id: &'static str,
    organization: Option<ResourceIdentifier>,
    manager: Option<ResourceIdentifier>,
}

impl Person {
    fn editor() -> Self {
        Self {
            id: "2",
            organization: None,
            manager: None,
        }
    }
}

impl JsonApiProjection for Person {
    fn identifier(&self) -> ResourceIdentifier {
        ResourceIdentifier::new("people", self.id)
    }

    fn fields(&self, fields: &mut JsonApiFields<'_>) -> Result<(), JsonApiError> {
        fields.attribute("name", || format!("Person {}", self.id))?;
        fields.relationship("organization", || {
            Relationship::to_one(self.organization.clone())
        })?;
        fields.relationship("manager", || Relationship::to_one(self.manager.clone()))
    }
}

struct Organization;

impl JsonApiProjection for Organization {
    fn identifier(&self) -> ResourceIdentifier {
        ResourceIdentifier::new("organizations", "1")
    }

    fn fields(&self, fields: &mut JsonApiFields<'_>) -> Result<(), JsonApiError> {
        fields.attribute("name", || "RustForge Contributors")
    }
}

#[derive(Deserialize)]
struct ArticleFilters {
    #[serde(rename = "filter[q]")]
    query: Option<String>,
}

async fn list_articles(
    State(loads): State<Arc<Loads>>,
    headers: HeaderMap,
    request: JsonApiRequest,
    Query(filters): Query<ArticleFilters>,
) -> Result<Response, JsonApiError> {
    let admin = headers
        .get("x-test-viewer")
        .is_some_and(|viewer| viewer == "admin");
    let mut allowed = vec![
        "comments",
        "comments.author",
        "comments.author.organization",
    ];
    if admin {
        allowed.extend(["editor", "editor.manager"]);
    }
    let arguments = request.numbered_page(2, 100)?;
    let selected = request.select(&allowed)?;
    loads.articles.fetch_add(1, Ordering::Relaxed);
    let all: &[&str] = if filters
        .query
        .as_deref()
        .is_none_or(|term| term == "Rust Forge")
    {
        &["8", "9", "10", "11", "12"]
    } else {
        &[]
    };
    let page = arguments.metadata(all.len() as u64);
    let ids = all
        .iter()
        .copied()
        .skip(usize::try_from(arguments.offset()).unwrap_or(usize::MAX))
        .take(arguments.size() as usize)
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return selected.respond_paginated(JsonApiDocument::collection(Vec::new()), &page);
    }

    let has_comments = !headers.contains_key("x-test-hide-comments");
    let mut comments = selected
        .load_include("comments", || {
            load(
                &loads.comments,
                has_comments.then_some(Comment { author: None }),
            )
        })
        .await?
        .flatten()
        .into_iter()
        .collect::<Vec<_>>();
    let mut author = if comments.is_empty() {
        None
    } else {
        selected
            .load_include("comments.author", || load(&loads.authors, Person::editor()))
            .await?
    };
    let organization = if let Some(author) = &mut author {
        let organization = selected
            .load_include("comments.author.organization", || {
                load(&loads.organizations, Organization)
            })
            .await?;
        author.organization = organization.as_ref().map(JsonApiProjection::identifier);
        for comment in &mut comments {
            comment.author = Some(author.identifier());
        }
        organization
    } else {
        None
    };
    let can_view_editor = admin && !headers.contains_key("x-test-hide-editor");
    let editor_exists = !headers.contains_key("x-test-empty-editor");
    let mut editor = if can_view_editor {
        selected
            .load_include("editor", || {
                load(&loads.editors, editor_exists.then(Person::editor))
            })
            .await?
            .flatten()
    } else {
        None
    };
    let manager = if let Some(editor) = &mut editor {
        let manager = selected
            .load_include("editor.manager", || {
                load(
                    &loads.managers,
                    Person {
                        id: "3",
                        organization: None,
                        manager: None,
                    },
                )
            })
            .await?;
        editor.manager = manager.as_ref().map(JsonApiProjection::identifier);
        manager
    } else {
        None
    };

    let articles = ids
        .into_iter()
        .map(|id| {
            selected.resource(&Article {
                id,
                title: "RustForge",
                admin,
                comments: &comments,
                editor: editor.as_ref(),
                can_view_editor,
                loads: &loads,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut included = Vec::new();
    for comment in &comments {
        included.extend(selected.included("comments", comment)?);
    }
    if let Some(author) = &author {
        included.extend(selected.included("comments.author", author)?);
    }
    if let Some(editor) = &editor {
        included.extend(selected.included("editor", editor)?);
    }
    if let Some(organization) = organization {
        included.extend(selected.included("comments.author.organization", &organization)?);
    }
    if let Some(manager) = manager {
        included.extend(selected.included("editor.manager", &manager)?);
    }
    selected.respond_paginated(
        JsonApiDocument::collection(articles)
            .with_included(included)
            .with_meta(json!({ "scope": "articles" }))
            .with_link("describedby", "/article-schema"),
        &page,
    )
}

async fn load<T>(counter: &AtomicUsize, value: T) -> Result<T, JsonApiError> {
    counter.fetch_add(1, Ordering::Relaxed);
    tokio::task::yield_now().await;
    Ok(value)
}

#[derive(Deserialize)]
struct ArticleInput {
    data: InputData,
}

#[derive(Deserialize)]
struct InputData {
    #[serde(rename = "type")]
    resource_type: String,
    attributes: InputAttributes,
}

#[derive(Deserialize)]
struct InputAttributes {
    title: String,
}

async fn create_article(
    State(loads): State<Arc<Loads>>,
    request: JsonApiRequest,
    JsonApiBody(input): JsonApiBody<ArticleInput>,
) -> Result<Response, JsonApiError> {
    if input.data.resource_type != "articles" {
        return Err(
            JsonApiError::new(StatusCode::CONFLICT, "Unexpected resource type")
                .at_pointer("/data/type"),
        );
    }
    if input.data.attributes.title.trim().is_empty() {
        return Err(
            JsonApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "Title is required")
                .with_code("title_required")
                .at_pointer("/data/attributes/title"),
        );
    }
    let selected = request.select(&[])?;
    let resource = selected.resource(&Article {
        id: "12",
        title: &input.data.attributes.title,
        admin: false,
        comments: &[],
        editor: None,
        can_view_editor: false,
        loads: &loads,
    })?;
    let mut response =
        selected.respond_with_status(StatusCode::CREATED, JsonApiDocument::single(resource));
    response
        .headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static("/articles/12"));
    Ok(response)
}

async fn unpaginated(request: JsonApiRequest) -> Result<Response, JsonApiError> {
    Ok(request
        .select(&[])?
        .respond(JsonApiDocument::collection(Vec::new())))
}

#[derive(Deserialize)]
struct MetadataInput {
    data: MetadataData,
}

#[derive(Deserialize)]
struct MetadataData {
    attributes: MetadataAttributes,
}

#[derive(Deserialize)]
struct MetadataAttributes {
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct Label {
    #[serde(rename = "note~text")]
    note: String,
    #[serde(rename = "doc/lang")]
    language: String,
}

async fn validate_metadata(
    State(loads): State<Arc<Loads>>,
    JsonApiBody(input): JsonApiBody<MetadataInput>,
) -> Response {
    loads.metadata_validations.fetch_add(1, Ordering::Relaxed);
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    let mut errors = Vec::new();
    for (index, label) in input.data.attributes.labels.iter().enumerate() {
        let index = index.to_string();
        if label.note.is_empty() {
            errors.push(
                JsonApiError::new(status, "Provide a note")
                    .with_code("label_note")
                    .at_body_path(["data", "attributes", "labels", &index, "note~text"]),
            );
        }
        if label.language.is_empty() {
            errors.push(
                JsonApiError::new(status, "Provide a language")
                    .with_code("label_language")
                    .at_body_path(["data", "attributes", "labels", &index, "doc/lang"]),
            );
        }
    }
    let mut errors = errors.into_iter();
    if let Some(first) = errors.next() {
        errors
            .fold(JsonApiErrors::new(status, first), JsonApiErrors::with_error)
            .into_response()
    } else {
        JsonApiRequest::default()
            .select(&[])
            .unwrap()
            .respond(JsonApiDocument::collection(Vec::new()))
    }
}

struct HttpFixture {
    addr: SocketAddr,
    task: JoinHandle<()>,
    loads: Arc<Loads>,
}

impl HttpFixture {
    async fn start() -> Self {
        let loads = Arc::new(Loads::default());
        let routes = Router::new()
            .route("/articles", get(list_articles).post(create_article))
            .route("/unpaginated", get(unpaginated))
            .route("/metadata", post(validate_metadata));
        let app = Router::new()
            .nest("/v1", routes.clone())
            .merge(routes)
            .with_state(Arc::clone(&loads));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { addr, task, loads }
    }

    async fn request(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, Value) {
        let mut request = format!(
            "{method} {target} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            self.addr,
            body.len()
        );
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        request.push_str(body);

        let wire = tokio::time::timeout(Duration::from_secs(5), async {
            let mut client = TcpStream::connect(self.addr).await.unwrap();
            client.write_all(request.as_bytes()).await.unwrap();
            let mut wire = String::new();
            client.read_to_string(&mut wire).await.unwrap();
            wire
        })
        .await
        .expect("server answered the HTTP request");
        let (head, body) = wire.split_once("\r\n\r\n").unwrap();
        let head = head.to_ascii_lowercase();
        assert!(head.contains(&format!("\r\ncontent-type: {JSON_API_MEDIA_TYPE}")));
        assert!(head.contains("\r\nvary: accept"));
        (
            head.split_whitespace().nth(1).unwrap().parse().unwrap(),
            serde_json::from_str(body).expect("valid JSON response body"),
        )
    }

    async fn get(&self, target: &str, admin: bool) -> (u16, Value) {
        let mut headers = vec![("Accept", JSON_API_MEDIA_TYPE)];
        if admin {
            headers.push(("X-Test-Viewer", "admin"));
        }
        self.request("GET", target, &headers, "").await
    }
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn count(counter: &AtomicUsize) -> usize {
    counter.load(Ordering::Relaxed)
}

#[tokio::test]
async fn authorization_and_fieldsets_precede_lazy_evaluation_and_io() {
    let app = HttpFixture::start().await;
    let (status, error) = app
        .get("/articles?include=comments,editor.manager", false)
        .await;
    assert_eq!(status, 400);
    assert_eq!(
        error["errors"][0]["source"],
        json!({ "parameter": "include" })
    );
    assert_eq!(count(&app.loads.articles), 0);
    assert_eq!(count(&app.loads.comments), 0);
    assert_eq!(count(&app.loads.managers), 0);
    assert_eq!(count(&app.loads.notes_checks), 0);
    assert_eq!(count(&app.loads.editor_checks), 0);
    assert_eq!(count(&app.loads.editor_linkage), 0);

    let (status, body) = app
        .get("/articles?fields%5Barticles%5D=title,notes", false)
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        body["data"][0]["attributes"],
        json!({ "title": "RustForge" })
    );
    assert!(body["data"][0].get("relationships").is_none());
    assert!(body.get("included").is_none());
    assert_eq!(count(&app.loads.article_body), 0);
    assert_eq!(count(&app.loads.private_field), 0);
    assert_eq!(count(&app.loads.comments), 0);
    assert_eq!(count(&app.loads.authors), 0);
    assert_eq!(count(&app.loads.editors), 0);
    assert_eq!(count(&app.loads.notes_checks), 2);

    let (_, body) = app
        .get("/articles?include=&fields%5Barticles%5D=", true)
        .await;
    assert_eq!(body["included"], json!([]));
    assert!(body["data"][0].get("attributes").is_none());
    assert_eq!(count(&app.loads.private_field), 0);
    assert_eq!(count(&app.loads.article_body), 0);
    let parsed: JsonApiDocument = serde_json::from_value(body).unwrap();
    assert!(parsed.included.is_empty());
    assert_eq!(count(&app.loads.notes_checks), 2);

    let (status, body) = app.get("/articles?fields%5Barticles%5D=notes", true).await;
    assert_eq!(status, 200);
    assert_eq!(
        body["data"][0]["attributes"],
        json!({ "notes": "Internal editorial notes" })
    );
    assert_eq!(count(&app.loads.notes_checks), 4);
    assert_eq!(count(&app.loads.private_field), 2);
    assert_eq!(count(&app.loads.article_body), 0);
}

#[tokio::test]
async fn optional_linkage_omits_hidden_relationships_and_skips_unrequested_factories() {
    let app = HttpFixture::start().await;
    let (status, body) = app.get("/articles?fields%5Barticles%5D=editor", true).await;
    assert_eq!(status, 200);
    assert!(body["data"][0].get("relationships").is_none());
    assert_eq!(count(&app.loads.editor_checks), 0);
    assert_eq!(count(&app.loads.editors), 0);

    let (status, body) = app
        .request(
            "GET",
            "/articles?include=editor.manager&fields%5Barticles%5D=editor",
            &[("X-Test-Viewer", "admin"), ("X-Test-Hide-Editor", "1")],
            "",
        )
        .await;
    assert_eq!(status, 200);
    for article in body["data"].as_array().unwrap() {
        assert!(article.get("relationships").is_none());
    }
    assert_eq!(body["included"], json!([]));
    assert_eq!(count(&app.loads.editor_checks), 2);
    assert_eq!(count(&app.loads.editor_linkage), 0);
    assert_eq!(count(&app.loads.editors), 0);
    assert_eq!(count(&app.loads.managers), 0);
}

#[tokio::test]
async fn optional_linkage_preserves_an_authorized_empty_relationship() {
    let app = HttpFixture::start().await;
    let (status, body) = app
        .request(
            "GET",
            "/articles?include=editor&fields%5Barticles%5D=editor",
            &[("X-Test-Viewer", "admin"), ("X-Test-Empty-Editor", "1")],
            "",
        )
        .await;
    assert_eq!(status, 200);
    for article in body["data"].as_array().unwrap() {
        assert_eq!(
            article["relationships"],
            json!({ "editor": { "data": null } })
        );
    }
    assert_eq!(body["included"], json!([]));
    assert_eq!(count(&app.loads.editor_checks), 2);
    assert_eq!(count(&app.loads.editor_linkage), 2);
    assert_eq!(count(&app.loads.editors), 1);
}

#[tokio::test]
async fn nested_include_loads_once_and_keeps_linkage_across_paths() {
    let app = HttpFixture::start().await;
    let (status, body) = app
        .get("/articles?include=comments.author.organization,editor.manager&fields%5Barticles%5D=title&fields%5Bcomments%5D=text", true)
        .await;
    assert_eq!(status, 200);
    assert!(body["data"][0].get("relationships").is_none());
    let included = body["included"].as_array().unwrap();
    assert_eq!(included.len(), 4);
    assert!(included[0].get("relationships").is_none());
    assert_eq!(included[1]["type"], "people");
    assert_eq!(included[1]["id"], "2");
    assert_eq!(
        included[1]["relationships"]["organization"]["data"]["id"],
        "1"
    );
    assert_eq!(included[1]["relationships"]["manager"]["data"]["id"], "3");
    assert_eq!(included[2]["type"], "organizations");
    assert_eq!(included[3]["id"], "3");

    assert_eq!(count(&app.loads.comments), 1);
    assert_eq!(count(&app.loads.authors), 1);
    assert_eq!(count(&app.loads.organizations), 1);
    assert_eq!(count(&app.loads.editors), 1);
    assert_eq!(count(&app.loads.managers), 1);
    assert_eq!(count(&app.loads.editor_checks), 2);
    assert_eq!(count(&app.loads.editor_linkage), 2);
    assert_eq!(count(&app.loads.private_field), 0);
    assert_eq!(count(&app.loads.article_body), 0);
}

#[tokio::test]
async fn an_empty_authorized_parent_skips_descendant_loads() {
    let app = HttpFixture::start().await;
    let (status, body) = app
        .request(
            "GET",
            "/articles?include=comments.author.organization",
            &[("X-Test-Hide-Comments", "1")],
            "",
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["included"], json!([]));
    assert_eq!(
        body["data"][0]["relationships"]["comments"]["data"],
        json!([])
    );
    assert_eq!(count(&app.loads.comments), 1);
    assert_eq!(count(&app.loads.authors), 0);
    assert_eq!(count(&app.loads.organizations), 0);
}

#[tokio::test]
async fn pagination_links_preserve_selection_and_related_linkage() {
    let app = HttpFixture::start().await;
    let current = "/articles?filter%5Bq%5D=Rust+Forge&include=comments&fields%5Barticles%5D=title,comments&page%5Bnumber%5D=2&page%5Bsize%5D=2";
    let (status, body) = app.get(current, false).await;
    assert_eq!(status, 200);
    assert_eq!(body["links"]["self"], current);
    assert_eq!(body["links"]["describedby"], "/article-schema");
    assert_eq!(body["meta"]["scope"], "articles");
    assert_eq!(body["meta"]["page"]["current_page"], 2);
    assert_eq!(body["meta"]["page"]["total"], 5);
    for (relation, expected) in [("first", "1"), ("prev", "1"), ("next", "3"), ("last", "3")] {
        let href = body["links"][relation].as_str().unwrap();
        let uri: Uri = href.parse().unwrap();
        assert_eq!(uri.path(), "/articles");
        let query = serde_urlencoded::from_str::<std::collections::BTreeMap<String, String>>(
            uri.query().unwrap(),
        )
        .unwrap();
        assert_eq!(query["page[number]"], expected);
        assert_eq!(query["page[size]"], "2");
        assert_eq!(query["include"], "comments");
        assert_eq!(query["fields[articles]"], "title,comments");
        assert_eq!(query["filter[q]"], "Rust Forge");
    }
    assert_eq!(body["data"][0]["links"]["self"], "/articles/10");
    assert_eq!(
        body["data"][0]["relationships"]["comments"]["data"][0]["id"],
        "1"
    );
    assert_eq!(count(&app.loads.comments), 1);
    assert_eq!(count(&app.loads.authors), 0);
    assert_eq!(count(&app.loads.organizations), 0);
}

#[tokio::test]
async fn typed_http_bodies_and_errors_use_json_api_media_type() {
    let app = HttpFixture::start().await;
    let data = r#"{"data":{"type":"articles","attributes":{"title":"RustForge"}}}"#;
    for content_type in [
        None,
        Some("application/json"),
        Some("application/vnd.api+json;charset=utf-8"),
        Some("application/vnd.api+json;ext=\"https://example.test/ext\""),
    ] {
        let headers: Vec<_> = content_type
            .into_iter()
            .map(|value| ("Content-Type", value))
            .collect();
        let (status, body) = app.request("POST", "/articles", &headers, data).await;
        assert_eq!(status, 415);
        assert_eq!(body["errors"][0]["source"]["header"], "Content-Type");
    }
    let headers = [
        ("Accept", JSON_API_MEDIA_TYPE),
        (
            "Content-Type",
            "application/vnd.api+json;profile=\"https://example.test/unknown\"",
        ),
    ];
    let (status, body) = app.request("POST", "/articles", &headers, data).await;
    assert_eq!(status, 201);
    assert_eq!(body["data"]["type"], "articles");
    assert_eq!(body["data"]["links"]["self"], "/articles/12");
    assert_eq!(body["data"]["attributes"]["title"], "RustForge");

    let (status, body) = app.request("POST", "/articles", &headers, "{").await;
    assert_eq!(status, 400);
    assert_eq!(
        body["errors"][0]["title"],
        "Malformed JSON:API request body"
    );
    let (status, body) = app.request("POST", "/articles", &headers, "{}").await;
    assert_eq!(status, 422);
    assert_eq!(body["errors"][0]["title"], "Invalid JSON:API request data");

    let empty_title = r#"{"data":{"type":"articles","attributes":{"title":" "}}}"#;
    let (status, body) = app
        .request("POST", "/articles", &headers, empty_title)
        .await;
    assert_eq!(status, 422);
    assert!(body.get("data").is_none());
    assert_eq!(
        body["errors"][0],
        json!({
            "status": "422",
            "title": "Title is required",
            "code": "title_required",
            "source": { "pointer": "/data/attributes/title" }
        })
    );
}

#[tokio::test]
async fn follows_nested_pagination_links_with_filters_and_authorized_includes() {
    let app = HttpFixture::start().await;
    let target = "/v1/articles?filter%5Bq%5D=Rust%20Forge&filter%5Btag%5D=a&filter%5Btag%5D=b&include=comments.author&fields%5Barticles%5D=title,comments&page%5Bnumber%5D=2";
    let (status, body) = app
        .request(
            "GET",
            target,
            &[
                ("Accept", JSON_API_MEDIA_TYPE),
                ("X-Forwarded-Host", "untrusted.example"),
            ],
            "",
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["links"]["self"], target);
    assert_eq!(body["data"][0]["id"], "10");
    assert_eq!(body["included"][1]["type"], "people");
    assert_eq!(body["included"][1]["id"], "2");
    assert!(body["data"][0]["relationships"].get("editor").is_none());
    let next = body["links"]["next"].as_str().unwrap();
    let uri: Uri = next.parse().unwrap();
    assert_eq!(uri.path(), "/v1/articles");
    assert!(uri.authority().is_none());
    let query = serde_urlencoded::from_str::<Vec<(String, String)>>(uri.query().unwrap()).unwrap();
    let tags = query
        .iter()
        .filter(|(name, _)| name == "filter[tag]")
        .map(|(_, value)| value.as_str())
        .collect::<Vec<_>>();
    assert_eq!(tags, ["a", "b"]);
    assert!(query.contains(&("filter[q]".into(), "Rust Forge".into())));
    assert!(query.contains(&("include".into(), "comments.author".into())));

    let (status, last) = app.get(next, false).await;
    assert_eq!(status, 200);
    assert_eq!(last["meta"]["page"]["current_page"], 3);
    assert_eq!(last["data"].as_array().unwrap().len(), 1);
    assert_eq!(last["data"][0]["id"], "12");
    assert_eq!(last["included"][1]["id"], "2");
    assert!(last["links"].get("next").is_none());
    assert_eq!(count(&app.loads.editors), 0);
}

#[tokio::test]
async fn invalid_numbered_queries_stop_before_load_and_large_pages_stay_bounded() {
    let app = HttpFixture::start().await;
    for (query, parameter) in [
        ("page[number]=0", "page[number]"),
        ("page[number]=4294967296", "page[number]"),
        ("page[number]=%2B1", "page[number]"),
        ("page[number]=1&page%5Bnumber%5D=2", "page[number]"),
        ("page[size]=101", "page[size]"),
        ("page[size]=", "page[size]"),
        ("page[cursor]=next", "page[cursor]"),
    ] {
        let (status, body) = app.get(&format!("/articles?{query}"), false).await;
        assert_eq!(status, 400, "{query}");
        assert_eq!(body["errors"][0]["source"]["parameter"], parameter);
    }
    assert_eq!(count(&app.loads.articles), 0);
    assert_eq!(count(&app.loads.comments), 0);

    let (status, body) = app
        .get(
            "/articles?page[number]=4294967295&page[size]=100&include=comments",
            false,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["data"], json!([]));
    assert_eq!(body["meta"]["page"]["current_page"], u32::MAX);
    assert!(body["meta"]["page"]["from"].is_null());
    assert!(body["meta"]["page"]["to"].is_null());
    assert!(body["links"].get("next").is_none());
    assert_eq!(count(&app.loads.comments), 0);
}

#[tokio::test]
async fn ordinary_get_adds_the_original_path_and_query_to_self() {
    let app = HttpFixture::start().await;
    let target = "/v1/unpaginated?filter%5Bq%5D=Rust%20Forge";
    let (status, body) = app.get(target, false).await;
    assert_eq!(status, 200);
    assert_eq!(body["links"]["self"], target);
}

#[tokio::test]
async fn standalone_body_negotiates_before_validation_and_returns_all_field_errors() {
    let app = HttpFixture::start().await;
    let data = r#"{"data":{"attributes":{"labels":[{"note~text":"","doc/lang":""}]}}}"#;
    for accept in [
        "application/json",
        "application/vnd.api+json;q=1e-1",
        "application/vnd.api+json;q=0.0001",
    ] {
        let (status, body) = app
            .request(
                "POST",
                "/metadata",
                &[("Content-Type", JSON_API_MEDIA_TYPE), ("Accept", accept)],
                data,
            )
            .await;
        assert_eq!(status, 406, "{accept}");
        assert_eq!(body["errors"][0]["source"]["header"], "Accept");
    }
    let (status, body) = app
        .request(
            "POST",
            "/metadata",
            &[
                ("Content-Type", JSON_API_MEDIA_TYPE),
                ("Content-Type", JSON_API_MEDIA_TYPE),
            ],
            data,
        )
        .await;
    assert_eq!(status, 415);
    assert_eq!(body["errors"][0]["source"]["header"], "Content-Type");
    assert_eq!(count(&app.loads.metadata_validations), 0);

    let (status, body) = app
        .request(
            "POST",
            "/metadata",
            &[
                ("Accept", "application/vnd.api+json;q=0.100"),
                ("Content-Type", JSON_API_MEDIA_TYPE),
            ],
            data,
        )
        .await;
    assert_eq!(status, 422);
    assert!(body.get("data").is_none());
    let errors = body["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2);
    assert_eq!(errors[0]["code"], "label_note");
    assert_eq!(
        errors[0]["source"]["pointer"],
        "/data/attributes/labels/0/note~0text"
    );
    assert_eq!(errors[1]["code"], "label_language");
    assert_eq!(
        errors[1]["source"]["pointer"],
        "/data/attributes/labels/0/doc~1lang"
    );
    let input: Value = serde_json::from_str(data).unwrap();
    for error in errors {
        let pointer = error["source"]["pointer"].as_str().unwrap();
        assert_eq!(input.pointer(pointer), Some(&json!("")));
    }
    assert_eq!(count(&app.loads.metadata_validations), 1);
}
