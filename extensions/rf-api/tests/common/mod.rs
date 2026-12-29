use async_trait::async_trait;
use axum::Router;
use rf_api::http::HttpServer;
use rf_api::invocation::FoundryInvoker;
use rf_application::{FoundryApp, StorageConfig};
use rf_plugins::{ArtifactPort, CommandError, MigrationPort, MigrationRun, SeedPort, SeedRun};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};
use tempfile::TempDir;

// HTTP tests that touch storage or validation must not invoke the CLI.
struct NoCli;

pub const MANAGEMENT_TOKEN: &str = "dedicated-test-only-token-0123456789abcdef";

impl ArtifactPort for NoCli {
    fn write_file(&self, _: &str, _: &str, _: bool) -> Result<(), CommandError> {
        panic!("unexpected artifact write")
    }
}

#[async_trait]
impl MigrationPort for NoCli {
    async fn apply(&self, _: &Value, _: bool) -> Result<MigrationRun, CommandError> {
        panic!("unexpected migration")
    }
    async fn rollback(&self, _: &Value, _: bool) -> Result<MigrationRun, CommandError> {
        panic!("unexpected rollback")
    }
}

#[async_trait]
impl SeedPort for NoCli {
    async fn run(&self, _: &Value, _: bool) -> Result<SeedRun, CommandError> {
        panic!("unexpected seeder")
    }
}

pub struct HttpTestApp {
    router: Router,
    temp: TempDir,
}

impl HttpTestApp {
    pub fn new() -> Self {
        Self::with_server(|server| server.with_management_token(MANAGEMENT_TOKEN).unwrap())
    }

    pub fn with_server(builder: impl FnOnce(HttpServer) -> HttpServer) -> Self {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("public")).unwrap();
        let app = FoundryApp::builder(
            serde_json::json!({}),
            Arc::new(NoCli),
            Arc::new(NoCli),
            Arc::new(NoCli),
        )
        .with_storage_config(StorageConfig {
            default_disk: "local".into(),
            base_path: temp.path().into(),
        })
        .build()
        .unwrap();
        let router = builder(HttpServer::new(FoundryInvoker::new(app))).into_router();
        Self { router, temp }
    }

    pub fn router(&self) -> Router {
        self.router.clone()
    }

    pub fn public_storage_path(&self) -> PathBuf {
        self.temp.path().join("public")
    }
}
