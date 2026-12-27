use async_trait::async_trait;
use rf_application::{FoundryApp, StorageConfig};
use rf_plugins::{ArtifactPort, CommandError, MigrationPort, MigrationRun, SeedPort, SeedRun};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

struct FixturePorts(PathBuf);

impl ArtifactPort for FixturePorts {
    fn write_file(&self, path: &str, contents: &str, force: bool) -> Result<(), CommandError> {
        let path = Path::new(path);
        assert!(path.starts_with(&self.0), "artifact escaped the fixture");
        if path.is_file() && !force {
            return Err(CommandError::Message(
                "fixture artifact already exists".into(),
            ));
        }
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
        Ok(())
    }
}

#[async_trait]
impl MigrationPort for FixturePorts {
    async fn apply(&self, _: &Value, _: bool) -> Result<MigrationRun, CommandError> {
        Err(CommandError::Message(
            "migrations are outside this fixture".into(),
        ))
    }

    async fn rollback(&self, _: &Value, _: bool) -> Result<MigrationRun, CommandError> {
        Err(CommandError::Message(
            "migration rollback is outside this fixture".into(),
        ))
    }
}

#[async_trait]
impl SeedPort for FixturePorts {
    async fn run(&self, _: &Value, _: bool) -> Result<SeedRun, CommandError> {
        Err(CommandError::Message(
            "seeding is outside this fixture".into(),
        ))
    }
}

pub fn scaffold_app(root: &Path, config: Value) -> FoundryApp {
    let ports = Arc::new(FixturePorts(root.to_path_buf()));
    FoundryApp::builder(config, ports.clone(), ports.clone(), ports)
        .with_storage_config(StorageConfig {
            default_disk: "local".into(),
            base_path: root.join("storage"),
        })
        .build()
        .unwrap()
}
