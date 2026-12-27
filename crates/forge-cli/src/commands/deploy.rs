//! Generate local deployment files for a standalone Cargo application.
use anyhow::{ensure, Context, Result};
use clap::Args;
use rf_deploy::{DockerComposeBuilder, DockerfileBuilder, KubernetesBuilder};
use std::{fs, io, io::Write, path::Path};
use tempfile::NamedTempFile;

#[derive(Args)]
pub struct Generate {
    /// Application service name. Defaults to the package name with hyphens.
    #[arg(value_name = "SERVICE", conflicts_with = "name")]
    service: Option<String>,
    /// Application service name (alternative to the positional argument).
    #[arg(long)]
    name: Option<String>,
    /// TCP port for the application.
    #[arg(short, long, default_value_t = 8000)]
    port: u16,
    /// Include PostgreSQL in Compose and use an external database on Kubernetes.
    #[arg(long, visible_alias = "with-postgres", value_name = "VERSION")]
    postgres: Option<String>,
    /// Add a private Redis service to Compose.
    #[arg(long, visible_alias = "with-redis")]
    redis: bool,
    /// Write the Kubernetes manifests under k8s/.
    #[arg(long)]
    kubernetes: bool,
    /// Image reference for Kubernetes. Prefer an immutable digest.
    #[arg(long, requires = "kubernetes")]
    image: Option<String>,
    #[arg(long, default_value = "/health/live")]
    liveness_path: String,
    #[arg(long, default_value = "/health/ready")]
    readiness_path: String,
}

const IGNORE: &str = "\
**
!Cargo.toml
!Cargo.lock
!src/
!src/**
!database/
!database/seeders/
!database/seeders/**
!config/
!config/app.json
**/.env
**/.env.*
**/*.key
**/*.pem
**/*.sqlite*
**/*.db
**/target/
";

impl Generate {
    pub fn run(self) -> Result<()> {
        super::ensure_forge_project()?;
        let source = fs::read_to_string("Cargo.toml")?;
        let manifest = source
            .parse::<toml::Value>()
            .context("reading Cargo.toml")?;
        let package = manifest
            .get("package")
            .context("run inside a single Cargo package")?;
        let binary = package
            .get("default-run")
            .or_else(|| package.get("name"))
            .and_then(toml::Value::as_str)
            .context("Cargo.toml needs a package name")?;
        let name = self
            .name
            .or(self.service)
            .unwrap_or_else(|| binary.replace('_', "-").to_ascii_lowercase());
        let metadata = package.get("metadata").and_then(|m| m.get("rustforge"));
        let starter = metadata
            .and_then(|m| m.get("console-runner"))
            .and_then(toml::Value::as_integer)
            == Some(1);
        let api = metadata
            .and_then(|m| m.get("api"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false)
            || Path::new("src/controllers/posts.rs").is_file();
        let local = manifest
            .get("dependencies")
            .and_then(|d| d.get("rf"))
            .and_then(|rf| rf.get("path"))
            .is_some();
        if local {
            ensure!(
                starter,
                "Local RustForge builds require a current Forge starter"
            );
            let scheduler = manifest.get("dependencies").and_then(|dependencies| {
                dependencies
                    .get("rf-scheduler")
                    .and_then(|value| value.get("path"))
            });
            for dep in ["rf", "rf-cache"]
                .into_iter()
                .chain(scheduler.map(|_| "rf-scheduler"))
            {
                let prefix = format!("{dep} = {{ path = ");
                ensure!(source.lines().any(|line| line.starts_with(&prefix) && line.contains(", features = ")),
                    "Keep the generated {dep} dependency on one line with path first and features second");
            }
        }
        let mut image = DockerfileBuilder::new()
            .binary(binary)
            .port(self.port)
            .readiness_path(&self.readiness_path);
        let mut compose = DockerComposeBuilder::new().app_service(&name, self.port);
        if starter {
            ensure!(
                Path::new("config/app.json").is_file()
                    && Path::new("database/seeders/mod.rs").is_file(),
                "Missing Forge settings or database seeders"
            );
            image = image.forge_starter(local);
            compose = compose
                .forge_starter(api, local)
                .readiness_path(&self.readiness_path);
        }
        if let Some(version) = &self.postgres {
            compose = compose.postgres_service(version);
        }
        if self.redis {
            compose = compose.redis_service();
        }
        let mut files = vec![
            ("Dockerfile", image.build()?),
            ("Dockerfile.dockerignore", IGNORE.to_owned()),
            ("docker-compose.yml", compose.build()?),
        ];
        let separate_job = self.kubernetes && starter && self.postgres.is_some();
        if self.kubernetes {
            let image_name = self.image.unwrap_or_else(|| format!("{name}:latest"));
            let mut kube = KubernetesBuilder::new(&name, image_name)
                .port(self.port)
                .liveness_path(&self.liveness_path)
                .readiness_path(&self.readiness_path);
            if starter {
                kube = kube.forge_starter(api, self.postgres.is_some());
            }
            files.push(("k8s/deployment.yaml", kube.build_deployment()?));
            files.push(("k8s/service.yaml", kube.build_service()?));
            if separate_job {
                files.push(("k8s/migrate.yaml", kube.build_migration_job()?));
            }
        }
        save(&files, self.kubernetes)?;
        for (file, _) in files {
            println!("Created {file}");
        }
        if !Path::new("Cargo.lock").is_file() {
            println!("Run cargo check and commit Cargo.lock before building the image.");
        }
        if local {
            println!("Set RUSTFORGE_PATH to the matching checkout before using Docker Compose.");
        }
        if starter && api {
            println!("Supply JWT_SECRET from a secret manager (32 random bytes in hex).");
        }
        if let Some(version) = &self.postgres {
            println!("Supply POSTGRES_PASSWORD as a random URL-safe secret for Compose.");
            if version == "18-trixie" {
                println!("Compose generates a private PostgreSQL TLS key and mounts its CA for database clients.");
            } else {
                println!("Compose connects to bundled PostgreSQL through an authenticated local Unix socket.");
            }
        }
        if separate_job {
            println!("Run k8s/migrate.yaml to completion before the Kubernetes deployment.");
        }
        Ok(())
    }
}

fn metadata(path: &str) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Validate the entire set first, then install completed files without replacing
/// an existing file or following a symlink at the destination.
fn save(files: &[(&str, String)], kubernetes: bool) -> Result<()> {
    let mut create_directory = false;
    if kubernetes {
        if let Some(meta) = metadata("k8s")? {
            ensure!(
                meta.is_dir() && !meta.is_symlink(),
                "k8s must be a real directory"
            );
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                ensure!(
                    meta.file_attributes() & 0x400 == 0,
                    "k8s may not be a reparse point"
                );
            }
        } else {
            create_directory = true;
        }
    }
    for (file, _) in files {
        ensure!(metadata(file)?.is_none(), "Refusing to overwrite {file}");
    }
    if create_directory {
        fs::create_dir("k8s")?;
    }
    let mut saved = Vec::new();
    let result = (|| -> Result<()> {
        let mut staged = Vec::new();
        for (file, data) in files {
            let directory = if file.starts_with("k8s/") { "k8s" } else { "." };
            let mut temp = NamedTempFile::new_in(directory)?;
            temp.write_all(data.as_bytes())?;
            temp.as_file().sync_all()?;
            staged.push((file, temp));
        }
        for (file, temp) in staged {
            temp.persist_noclobber(file)
                .with_context(|| format!("creating {file}"))?;
            saved.push(file);
        }
        Ok(())
    })();
    if result.is_err() {
        for file in saved {
            let _ = fs::remove_file(file);
        }
        if create_directory {
            let _ = fs::remove_dir("k8s");
        }
    }
    result
}
