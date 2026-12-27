#![cfg(feature = "orm")]

use axum::{
    extract::{Path, State},
    response::Response,
    routing::get,
    Router,
};
use rf_api_resources::{
    jsonapi::orm::{OrmResource, OrmResourceError},
    JsonApiRequest,
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, Database, DatabaseConnection, EntityTrait, QueryFilter,
    QueryOrder,
};
use serde_json::Value;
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
};

mod article {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "articles")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub tenant: i32,
        pub title: String,
        pub private_notes: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(has_many = "super::comment::Entity")]
        Comments,
    }

    impl Related<super::comment::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Comments.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

mod comment {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "comments")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub article_id: i32,
        pub author_id: i32,
        pub published: bool,
        pub body: String,
        pub attachment: Vec<u8>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::article::Entity",
            from = "Column::ArticleId",
            to = "super::article::Column::Id"
        )]
        Article,
        #[sea_orm(
            belongs_to = "super::person::Entity",
            from = "Column::AuthorId",
            to = "super::person::Column::Id"
        )]
        Author,
    }

    impl Related<super::article::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Article.def()
        }
    }

    impl Related<super::person::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Author.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

mod person {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "people")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub tenant: i32,
        pub name: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

#[derive(Default)]
struct Evaluated {
    comments: AtomicUsize,
    authors: AtomicUsize,
    computed: AtomicUsize,
}

#[derive(Clone)]
struct App {
    db: DatabaseConnection,
    resource: Arc<OrmResource<article::Entity, DatabaseConnection>>,
}

fn scoped_articles() -> sea_orm::Select<article::Entity> {
    article::Entity::find()
        .filter(article::Column::Tenant.eq(5))
        .order_by_asc(article::Column::Id)
}

async fn list(
    State(app): State<App>,
    request: JsonApiRequest,
) -> Result<Response, OrmResourceError> {
    app.resource
        .paginate(&app.db, request, scoped_articles(), 2, 50)
        .await
}

async fn show(
    State(app): State<App>,
    Path(id): Path<i32>,
    request: JsonApiRequest,
) -> Result<Response, OrmResourceError> {
    app.resource
        .find(
            &app.db,
            request,
            scoped_articles().filter(article::Column::Id.eq(id)),
        )
        .await
}

async fn fixture() -> (App, Arc<Evaluated>) {
    fixture_on(Database::connect("sqlite::memory:").await.unwrap()).await
}

struct ArticleSchema;

#[async_trait::async_trait]
impl rf_orm::Migration for ArticleSchema {
    fn name(&self) -> &str {
        "test_articles_and_comments"
    }

    async fn up(&self, schema: &rf_orm::SchemaContext) -> rf_orm::MigrationResult<()> {
        let connection = schema.connection();
        let sql = "CREATE TABLE articles (
            id INTEGER PRIMARY KEY, tenant INTEGER NOT NULL,
            title TEXT NOT NULL, private_notes TEXT NOT NULL
         );
         CREATE TABLE people (id INTEGER PRIMARY KEY, tenant INTEGER, name TEXT);
         CREATE TABLE comments (
            id INTEGER PRIMARY KEY,
            article_id INTEGER REFERENCES articles(id),
            author_id INTEGER REFERENCES people(id),
            published BOOLEAN NOT NULL, body TEXT NOT NULL, attachment BLOB NOT NULL
         );
         INSERT INTO articles VALUES
            (1, 5, 'Zürich', 'internal'),
            (2, 5, 'Basel', 'internal'),
            (3, 9, 'Hidden', 'internal'),
            (4, 5, 'Bern', 'internal');
         INSERT INTO people VALUES (7, 5, 'Ana'), (8, 9, 'Private');
         INSERT INTO comments VALUES
            (12, 1, 7, true, 'first', X'ff80'),
            (13, 1, 8, false, 'private', X'00'),
            (14, 2, 8, true, 'second', X'00'),
            (15, 3, 8, true, 'cross-tenant', X'00'),
            (16, 2, 7, true, 'third', X'01');";
        if connection.get_database_backend() == sea_orm::DbBackend::Postgres {
            let sql = sql
                .replace("attachment BLOB", "attachment BYTEA")
                .replace("X'ff80'", "decode('ff80', 'hex')")
                .replace("X'00'", "decode('00', 'hex')")
                .replace("X'01'", "decode('01', 'hex')");
            connection.execute_unprepared(&sql).await?;
        } else {
            connection.execute_unprepared(sql).await?;
        }
        Ok(())
    }

    async fn down(&self, schema: &rf_orm::SchemaContext) -> rf_orm::MigrationResult<()> {
        schema
            .connection()
            .execute_unprepared("DROP TABLE comments; DROP TABLE people; DROP TABLE articles")
            .await?;
        Ok(())
    }
}

async fn fixture_on(db: DatabaseConnection) -> (App, Arc<Evaluated>) {
    let mut migrator = rf_orm::Migrator::new(db.clone());
    migrator.add_migration(Box::new(ArticleSchema));
    let result = migrator.run().await.unwrap();
    assert_eq!(result.successful, ["test_articles_and_comments"]);
    let evaluated = Arc::new(Evaluated::default());
    let people = Arc::new(OrmResource::<person::Entity, _>::new().column(person::Column::Name));
    let authors = evaluated.clone();
    let comments = Arc::new(
        OrmResource::<comment::Entity, _>::new()
            .column(comment::Column::Body)
            .column(comment::Column::Attachment)
            .to_one("author", people, move || {
                authors.authors.fetch_add(1, Ordering::SeqCst);
                person::Entity::find().filter(person::Column::Tenant.eq(5))
            }),
    );
    let comments_loaded = evaluated.clone();
    let computed = evaluated.clone();
    let resource = Arc::new(
        OrmResource::<article::Entity, _>::new()
            .column(article::Column::Title)
            .attribute("computed", move |article| {
                computed.computed.fetch_add(1, Ordering::SeqCst);
                article.title.to_uppercase()
            })
            .self_link(|article| format!("/articles/{}", article.id))
            .to_many("comments", comments, move || {
                comments_loaded.comments.fetch_add(1, Ordering::SeqCst);
                comment::Entity::find()
                    .filter(comment::Column::Published.eq(true))
                    .order_by_asc(comment::Column::Id)
            }),
    );
    (App { db, resource }, evaluated)
}

async fn request(addr: SocketAddr, path: &str) -> (String, Value) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/vnd.api+json\r\nConnection: close\r\n\r\n"
        ).as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        client.read_to_end(&mut bytes).await.unwrap();
        let response = String::from_utf8(bytes).unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(headers.contains("content-type: application/vnd.api+json"));
        (headers.to_owned(), serde_json::from_str(body).unwrap())
    }).await.expect("HTTP response")
}

#[tokio::test]
async fn typed_resources_load_nested_scoped_relationships_from_a_live_sql_database() {
    let (app, evaluated) = fixture().await;
    let router = Router::new()
        .route("/articles", get(list))
        .route("/articles/{id}", get(show))
        .with_state(app);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (headers, plain) = request(addr, "/articles?fields%5Barticles%5D=title").await;
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert_eq!(plain["data"][0]["type"], "articles");
    assert_eq!(plain["data"][0]["id"], "1");
    assert_eq!(plain["data"][0]["attributes"]["title"], "Zürich");
    assert!(plain["data"][0]["attributes"]
        .get("private_notes")
        .is_none());
    assert!(plain.get("included").is_none());
    assert_eq!(evaluated.comments.load(Ordering::SeqCst), 0);
    assert_eq!(evaluated.computed.load(Ordering::SeqCst), 0);

    let (headers, nested) = request(
        addr,
        "/articles?include=comments.author&fields%5Barticles%5D=title,comments&page%5Bsize%5D=2",
    )
    .await;
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert_eq!(nested["meta"]["page"]["total"], 3);
    assert!(nested["links"]["next"]
        .as_str()
        .unwrap()
        .contains("include=comments.author"));
    assert_eq!(
        nested["data"][0]["relationships"]["comments"]["data"][0]["id"],
        "12"
    );
    assert_eq!(
        nested["data"][1]["relationships"]["comments"]["data"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let included = nested["included"].as_array().unwrap();
    assert_eq!(included.len(), 4);
    let find = |id| included.iter().find(|item| item["id"] == id).unwrap();
    assert_eq!(
        find("12")["attributes"]["attachment"],
        serde_json::json!([255, 128])
    );
    assert_eq!(find("14")["relationships"]["author"]["data"], Value::Null);
    assert_eq!(find("7")["attributes"]["name"], "Ana");
    assert!(!included
        .iter()
        .any(|item| item["id"] == "8" || item["id"] == "13"));
    assert_eq!(evaluated.comments.load(Ordering::SeqCst), 1);
    assert_eq!(evaluated.authors.load(Ordering::SeqCst), 1);
    assert_eq!(evaluated.computed.load(Ordering::SeqCst), 0);

    let (headers, error) = request(addr, "/articles?include=comments.author.organization").await;
    assert!(headers.starts_with("HTTP/1.1 400"));
    assert_eq!(error["errors"][0]["source"]["parameter"], "include");
    assert_eq!(evaluated.comments.load(Ordering::SeqCst), 1);

    let (headers, missing) = request(addr, "/articles/3").await;
    assert!(headers.starts_with("HTTP/1.1 404"));
    assert_eq!(missing["errors"][0]["status"], "404");

    let (headers, single) = request(addr, "/articles/1?include=comments").await;
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert_eq!(single["data"]["links"]["self"], "/articles/1");
    assert_eq!(single["data"]["attributes"]["computed"], "ZÜRICH");
    assert_eq!(evaluated.authors.load(Ordering::SeqCst), 1);
    server.abort();
}

async fn cursor_list(
    State(app): State<App>,
    request: JsonApiRequest,
) -> Result<Response, OrmResourceError> {
    app.resource
        .paginate_cursor(
            &app.db,
            request,
            scoped_articles(),
            rf_api_resources::jsonapi::orm::KeysetOrder::Ascending,
            2,
            10,
        )
        .await
}

#[tokio::test]
async fn follows_cursor_links_with_authorized_includes_and_preserved_query() {
    exercise_cursor_links(fixture().await).await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL server in RF_ORM_TEST_PG_URL"]
async fn postgres_migrations_and_jsonapi_cursor_preserve_authorized_includes() {
    use sea_orm::ConnectOptions;
    use std::time::{SystemTime, UNIX_EPOCH};

    let url = std::env::var("RF_ORM_TEST_PG_URL").expect("set RF_ORM_TEST_PG_URL");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = format!("rf_json_api_{}_{stamp}", std::process::id());
    let admin = Database::connect(&url).await.unwrap();
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let mut options = ConnectOptions::new(url);
    options.set_schema_search_path(schema.clone());
    exercise_cursor_links(fixture_on(Database::connect(options).await.unwrap()).await).await;
    admin
        .execute_unprepared(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

async fn exercise_cursor_links((app, evaluated): (App, Arc<Evaluated>)) {
    let router = Router::new()
        .route("/articles", get(cursor_list))
        .with_state(app);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let (headers, first) = request(
        addr,
        "/articles?include=comments.author&fields%5Barticles%5D=title,comments&page%5Bsize%5D=1",
    )
    .await;
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert_eq!(first["data"][0]["id"], "1");
    assert_eq!(first["meta"]["page"]["size"], 1);
    assert!(first["meta"]["page"].get("total").is_none());
    assert!(first["links"].get("prev").is_none());
    let next_url = first["links"]["next"].as_str().unwrap();
    assert!(next_url.contains("include=comments.author"));
    assert!(next_url.contains("fields%5Barticles%5D=title%2Ccomments"));
    let (_, next) = request(addr, next_url).await;
    assert_eq!(next["data"][0]["id"], "2");
    assert!(next["data"][0]["attributes"].get("computed").is_none());
    let included = next["included"].as_array().unwrap();
    assert!(included.iter().any(|item| item["id"] == "7"));
    assert!(!included.iter().any(|item| item["id"] == "8"));
    let (_, last) = request(addr, next["links"]["next"].as_str().unwrap()).await;
    assert_eq!(last["data"][0]["id"], "4");
    assert!(last["links"].get("next").is_none());
    assert_eq!(last["included"], serde_json::json!([]));
    let (_, previous) = request(addr, last["links"]["prev"].as_str().unwrap()).await;
    assert_eq!(previous["data"][0]["id"], "2");
    let (status, error) = request(
        addr,
        "/articles?include=comments&page%5Bcursor%5D=%21invalid",
    )
    .await;
    assert!(status.starts_with("HTTP/1.1 400"));
    assert_eq!(error["errors"][0]["source"]["parameter"], "page[cursor]");
    assert_eq!(evaluated.computed.load(Ordering::SeqCst), 0);
    server.abort();
    let _ = server.await;
}

#[derive(serde::Serialize)]
pub struct ArticleSummary {
    id: i32,
    title: String,
}

impl rf_api_resources::Resource for ArticleSummary {}

impl rf_api_resources::ResourceEntity for article::Entity {
    type Resource = ArticleSummary;

    fn to_resource(model: article::Model) -> ArticleSummary {
        ArticleSummary {
            id: model.id,
            title: model.title,
        }
    }
}

#[tokio::test]
async fn finds_default_resource_for_seaorm_models_and_collections() {
    use rf_api_resources::{
        PaginatedCollection, PaginationMeta, Resource, ToResource, ToResourceCollection,
    };
    let db = Database::connect("sqlite::memory:").await.unwrap();
    fixture_on(db.clone()).await;
    let models = article::Entity::find()
        .order_by_asc(article::Column::Id)
        .all(&db)
        .await
        .unwrap();
    let single = models[0].clone().to_resource().to_json().unwrap();
    let page = PaginatedCollection::new(
        vec![models[0].clone()],
        PaginationMeta::new(1, 1, models.len() as u64),
    )
    .map(ToResource::to_resource);
    let page = serde_json::to_value(page).unwrap();
    assert_eq!(page["data"][0], single);
    assert_eq!(page["meta"]["total"], models.len());
    let collection = serde_json::to_value(models.to_resource_collection()).unwrap();
    assert_eq!(collection["data"][0], single);
    assert!(single["id"].is_number());
    assert!(single["title"].is_string());
    assert!(single.get("private_notes").is_none());
    assert!(collection["data"][0].get("tenant").is_none());

    use sea_orm::PaginatorTrait;
    let visible_count = comment::Entity::find()
        .filter(comment::Column::ArticleId.eq(1))
        .filter(comment::Column::Published.eq(true))
        .count(&db)
        .await
        .unwrap();
    assert_eq!(visible_count, 1);
    let counts = rf_api_resources::ResourceBuilder::new()
        .when_present("visible_comments_count", Some(visible_count))
        .unwrap()
        .when_present::<u64>("all_comments_count", None)
        .unwrap()
        .build();
    assert_eq!(
        counts,
        serde_json::json!({"visible_comments_count": visible_count})
    );
}
