//! Deployment Helpers for RustForge
//!
//! This crate provides **code generators** for deployment configuration files.
//! It is a **library-only artifact generator** — the builders produce YAML/Dockerfile
//! strings that you write to disk from your own code (e.g. a `build.rs`, a helper
//! binary, or the `forge deploy generate` CLI command).
//!
//! ## Health-check paths
//!
//! [`KubernetesBuilder`] emits liveness/readiness probes that default to
//! `GET /health/live` and `GET /health/ready`.  Your application **must** expose
//! those routes (e.g. via `rf-health`).  Use
//! [`KubernetesBuilder::liveness_path`] / [`KubernetesBuilder::readiness_path`]
//! to customise the paths if your app uses different endpoints.

use serde::{Deserialize, Serialize};
use thiserror::Error;

mod compose_starter;
mod kubernetes_starter;

/// Deployment errors
#[derive(Debug, Error)]
pub enum DeployError {
    #[error("Generation error: {0}")]
    GenerationError(String),

    #[error("Serialization error: {0}")]
    SerializationError(String),

    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),
}

pub type DeployResult<T> = Result<T, DeployError>;

mod dockerfile;
pub use dockerfile::DockerfileBuilder;

/// Docker Compose service
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComposeService {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub environment: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volumes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// Docker Compose configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DockerCompose {
    /// Legacy Compose version, omitted for the current Compose specification.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    pub services: std::collections::HashMap<String, ComposeService>,
}

/// Docker Compose builder
pub struct DockerComposeBuilder {
    services: std::collections::HashMap<String, ComposeService>,
    app_name: String,
    app_port: Option<u16>,
    readiness_path: String,
    starter: Option<compose_starter::Starter>,
}

impl DockerComposeBuilder {
    /// Create a new Docker Compose builder
    pub fn new() -> Self {
        Self {
            services: std::collections::HashMap::new(),
            app_name: "app".to_string(),
            app_port: None,
            readiness_path: "/health/ready".to_owned(),
            starter: None,
        }
    }

    /// Set application name
    pub fn app_name(mut self, name: impl Into<String>) -> Self {
        self.app_name = name.into();
        self
    }

    /// Configure production-style services for a Forge-generated application.
    ///
    /// Use with [`Self::app_service`]. Local framework builds require the
    /// checkout root in `RUSTFORGE_PATH` as the additional `rustforge` context.
    pub fn forge_starter(mut self, api: bool, local_framework: bool) -> Self {
        self.starter = Some(compose_starter::Starter {
            api,
            local_framework,
        });
        self
    }

    /// Set the path used by the Forge starter's Compose health check.
    pub fn readiness_path(mut self, path: impl Into<String>) -> Self {
        self.readiness_path = path.into();
        self
    }

    /// Add application service.
    ///
    /// This also sets the *internal* app-name used by [`Self::postgres_service`]
    /// and [`Self::redis_service`] to wire up dependencies, so the call order
    /// `app_service` → `postgres_service` / `redis_service` always works
    /// regardless of what name you give the service.
    pub fn app_service(mut self, name: impl Into<String>, port: u16) -> Self {
        let name = name.into();
        // Keep app_name in sync so postgres_service / redis_service can find us.
        self.app_name = name.clone();
        self.app_port = Some(port);
        let service = ComposeService {
            build: Some(".".to_string()),
            image: None,
            ports: vec![format!("127.0.0.1:{port}:{port}")],
            environment: vec![
                "RUST_LOG=info".to_string(),
                "HOST=0.0.0.0".to_string(),
                format!("PORT={}", port),
            ],
            depends_on: Vec::new(),
            volumes: None,
            command: None,
        };

        self.services.insert(name, service);
        self
    }

    /// Add PostgreSQL service
    pub fn postgres_service(mut self, version: impl Into<String>) -> Self {
        let service = ComposeService {
            image: Some(format!("postgres:{}", version.into())),
            build: None,
            ports: Vec::new(),
            environment: vec![
                "POSTGRES_USER=forge".to_string(),
                "POSTGRES_PASSWORD=${POSTGRES_PASSWORD:?Supply a database password}".to_string(),
                "POSTGRES_DB=app".to_string(),
                "PGDATA=/var/lib/postgresql/forge-data".to_string(),
            ],
            depends_on: Vec::new(),
            volumes: Some(vec![
                "postgres_data:/var/lib/postgresql/forge-data".to_string()
            ]),
            command: None,
        };

        self.services.insert("postgres".to_string(), service);
        if let Some(app) = self.services.get_mut(&self.app_name) {
            app.depends_on.push("postgres".to_string());
        }
        self
    }

    /// Add Redis service
    pub fn redis_service(mut self) -> Self {
        let service = ComposeService {
            image: Some("redis:7-alpine".to_string()),
            build: None,
            ports: Vec::new(),
            environment: Vec::new(),
            depends_on: Vec::new(),
            volumes: Some(vec!["redis_data:/data".to_string()]),
            command: None,
        };

        self.services.insert("redis".to_string(), service);
        if let Some(app) = self.services.get_mut(&self.app_name) {
            app.depends_on.push("redis".to_string());
        }
        self
    }

    /// Build the Docker Compose configuration
    pub fn build(&self) -> DeployResult<String> {
        compose_starter::validate(self)?;
        if self.starter.is_some()
            || self.services.contains_key("postgres")
            || self.services.contains_key("redis")
        {
            return compose_starter::build(self, self.starter);
        }
        let compose = DockerCompose {
            version: String::new(),
            services: self.services.clone(),
        };
        noyalib::compat::serde_yaml::to_string(&compose)
            .map_err(|e| DeployError::SerializationError(e.to_string()))
    }
}

impl Default for DockerComposeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Kubernetes deployment configuration
///
/// The generated liveness/readiness probes default to `GET /health/live` and
/// `GET /health/ready`.  Customise them with [`Self::liveness_path`] and
/// [`Self::readiness_path`] if your application uses different endpoints.
pub struct KubernetesBuilder {
    app_name: String,
    namespace: String,
    replicas: u32,
    image: String,
    port: u16,
    liveness_path: String,
    readiness_path: String,
    starter: Option<kubernetes_starter::Starter>,
}

impl KubernetesBuilder {
    /// Create a new Kubernetes builder.
    ///
    /// Health-check paths default to `/health/live` and `/health/ready`.
    /// Your application must expose these routes (e.g. via `rf-health`).
    pub fn new(app_name: impl Into<String>, image: impl Into<String>) -> Self {
        Self {
            app_name: app_name.into(),
            namespace: "default".to_string(),
            replicas: 3,
            image: image.into(),
            port: 8000,
            liveness_path: "/health/live".to_string(),
            readiness_path: "/health/ready".to_string(),
            starter: None,
        }
    }

    /// Configure a Forge-generated application for Kubernetes.
    ///
    /// SQLite uses one replica with a persistent volume and a migration init
    /// container. PostgreSQL uses an external database and a separate Job.
    pub fn forge_starter(mut self, api: bool, postgres: bool) -> Self {
        self.starter = Some(kubernetes_starter::Starter { api, postgres });
        self
    }

    /// Override the liveness probe HTTP path (default: `/health/live`).
    pub fn liveness_path(mut self, path: impl Into<String>) -> Self {
        self.liveness_path = path.into();
        self
    }

    /// Override the readiness probe HTTP path (default: `/health/ready`).
    pub fn readiness_path(mut self, path: impl Into<String>) -> Self {
        self.readiness_path = path.into();
        self
    }

    /// Set namespace
    pub fn namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    /// Set number of replicas
    pub fn replicas(mut self, replicas: u32) -> Self {
        self.replicas = replicas;
        self
    }

    /// Set port
    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Build the Kubernetes Job for migrations against an external PostgreSQL
    /// database. Run the Job to completion before rolling out the Deployment.
    pub fn build_migration_job(&self) -> DeployResult<String> {
        kubernetes_starter::validate(self)?;
        match self.starter {
            Some(starter) if starter.postgres => Ok(kubernetes_starter::job(self, starter)),
            _ => Err(DeployError::InvalidConfig(
                "A separate migration Job requires a Forge starter with PostgreSQL".into(),
            )),
        }
    }

    /// Build the Kubernetes deployment manifest.
    ///
    /// For a Forge SQLite starter, the manifest also includes its PVC.
    pub fn build_deployment(&self) -> DeployResult<String> {
        kubernetes_starter::validate(self)?;
        if let Some(starter) = self.starter {
            return Ok(kubernetes_starter::deployment(self, starter));
        }
        let app_name = kubernetes_starter::legacy_scalar(&self.app_name);
        let namespace = kubernetes_starter::legacy_scalar(&self.namespace);
        let image = kubernetes_starter::legacy_scalar(&self.image);
        let liveness = kubernetes_starter::legacy_scalar(&self.liveness_path);
        let readiness = kubernetes_starter::legacy_scalar(&self.readiness_path);
        let mut yaml = String::new();

        yaml.push_str("apiVersion: apps/v1\n");
        yaml.push_str("kind: Deployment\n");
        yaml.push_str("metadata:\n");
        yaml.push_str(&format!("  name: {}\n", app_name));
        yaml.push_str(&format!("  namespace: {}\n", namespace));
        yaml.push_str("spec:\n");
        yaml.push_str(&format!("  replicas: {}\n", self.replicas));
        yaml.push_str("  selector:\n");
        yaml.push_str("    matchLabels:\n");
        yaml.push_str(&format!("      app: {}\n", app_name));
        yaml.push_str("  template:\n");
        yaml.push_str("    metadata:\n");
        yaml.push_str("      labels:\n");
        yaml.push_str(&format!("        app: {}\n", app_name));
        yaml.push_str("    spec:\n");
        yaml.push_str("      containers:\n");
        yaml.push_str(&format!("      - name: {}\n", app_name));
        yaml.push_str(&format!("        image: {}\n", image));
        yaml.push_str("        ports:\n");
        yaml.push_str(&format!("        - containerPort: {}\n", self.port));
        yaml.push_str("        env:\n");
        yaml.push_str("        - name: RUST_LOG\n");
        yaml.push_str("          value: \"info\"\n");
        yaml.push_str("        livenessProbe:\n");
        yaml.push_str("          httpGet:\n");
        yaml.push_str(&format!("            path: {liveness}\n"));
        yaml.push_str(&format!("            port: {}\n", self.port));
        yaml.push_str("          initialDelaySeconds: 30\n");
        yaml.push_str("          periodSeconds: 10\n");
        yaml.push_str("        readinessProbe:\n");
        yaml.push_str("          httpGet:\n");
        yaml.push_str(&format!("            path: {readiness}\n"));
        yaml.push_str(&format!("            port: {}\n", self.port));
        yaml.push_str("          initialDelaySeconds: 5\n");
        yaml.push_str("          periodSeconds: 5\n");

        Ok(yaml)
    }

    /// Build the Kubernetes service manifest
    pub fn build_service(&self) -> DeployResult<String> {
        kubernetes_starter::validate_service(self)?;
        let app_name = kubernetes_starter::legacy_scalar(&self.app_name);
        let namespace = kubernetes_starter::legacy_scalar(&self.namespace);
        let service_type = if self.starter.is_some() {
            "ClusterIP"
        } else {
            "LoadBalancer"
        };
        let mut yaml = String::new();

        yaml.push_str("apiVersion: v1\n");
        yaml.push_str("kind: Service\n");
        yaml.push_str("metadata:\n");
        yaml.push_str(&format!("  name: {}\n", app_name));
        yaml.push_str(&format!("  namespace: {}\n", namespace));
        yaml.push_str("spec:\n");
        yaml.push_str("  selector:\n");
        yaml.push_str(&format!("    app: {}\n", app_name));
        yaml.push_str("  ports:\n");
        yaml.push_str("  - protocol: TCP\n");
        yaml.push_str(&format!("    port: {}\n", self.port));
        yaml.push_str(&format!("    targetPort: {}\n", self.port));
        yaml.push_str(&format!("  type: {service_type}\n"));

        Ok(yaml)
    }
}

/// Environment file generator
pub struct EnvFileBuilder {
    vars: std::collections::HashMap<String, String>,
}

impl EnvFileBuilder {
    /// Create a new environment file builder
    pub fn new() -> Self {
        Self {
            vars: std::collections::HashMap::new(),
        }
    }

    /// Add a variable
    pub fn var(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.vars.insert(key.into(), value.into());
        self
    }

    /// Add database URL
    pub fn database(mut self, url: impl Into<String>) -> Self {
        self.vars.insert("DATABASE_URL".to_string(), url.into());
        self
    }

    /// Add Redis URL
    pub fn redis(mut self, url: impl Into<String>) -> Self {
        self.vars.insert("REDIS_URL".to_string(), url.into());
        self
    }

    /// Build the .env file
    pub fn build(&self) -> DeployResult<String> {
        let mut env = String::new();

        let mut keys: Vec<_> = self.vars.keys().collect();
        keys.sort();

        for key in keys {
            if let Some(value) = self.vars.get(key) {
                env.push_str(&format!("{}={}\n", key, value));
            }
        }

        Ok(env)
    }
}

impl Default for EnvFileBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noyalib::compat::serde_yaml as yaml;

    #[test]
    fn test_dockerfile_builder() {
        let dockerfile = DockerfileBuilder::new()
            .rust_version("1.75")
            .with_feature("postgres")
            .optimize_for_size()
            .port(3000)
            .build()
            .unwrap();

        assert!(dockerfile.contains("FROM rust:1.75 AS builder"));
        assert!(dockerfile.contains("--features postgres"));
        assert!(dockerfile.contains("strip target/release/app"));
        assert!(dockerfile.contains("EXPOSE 3000"));
    }

    #[test]
    fn test_docker_compose_builder() {
        let compose = DockerComposeBuilder::new()
            .app_name("my-app")
            .app_service("my-app", 3000)
            .postgres_service("15")
            .redis_service()
            .build()
            .unwrap();

        assert!(!compose.contains("version:"));
        assert!(compose.contains("my-app:"));
        assert!(compose.contains("postgres:"));
        assert!(compose.contains("redis:"));
        assert!(compose.contains("postgres_data:"));
        assert!(compose.contains("redis_data:"));

        let document: yaml::Value = yaml::from_str(&compose).unwrap();
        assert!(document.get("version").is_none());
        let app = &document["services"]["my-app"];
        assert_eq!(app["ports"][0].as_str(), Some("127.0.0.1:3000:3000"));
        assert!(document["services"]["postgres"].get("ports").is_none());
        assert!(document["services"]["redis"].get("ports").is_none());
        assert!(compose.contains("${POSTGRES_PASSWORD:?Set POSTGRES_PASSWORD}"));
        for backend in ["postgres", "redis"] {
            assert_eq!(
                app["depends_on"][backend]["condition"].as_str(),
                Some("service_healthy")
            );
            assert_eq!(
                document["services"][backend]["network_mode"].as_str(),
                Some("none")
            );
            assert!(document["volumes"].get(format!("{backend}_data")).is_some());
        }
    }

    #[test]
    fn test_kubernetes_deployment() {
        let k8s = KubernetesBuilder::new("my-app", "my-app:latest")
            .namespace("production")
            .replicas(5)
            .port(8000);

        let deployment = k8s.build_deployment().unwrap();

        assert!(deployment.contains("kind: Deployment"));
        assert!(deployment.contains("name: my-app"));
        assert!(deployment.contains("namespace: production"));
        assert!(deployment.contains("replicas: 5"));
        assert!(deployment.contains("image: my-app:latest"));
        assert!(deployment.contains("containerPort: 8000"));
        assert!(deployment.contains("/health/live"));
        assert!(deployment.contains("/health/ready"));
    }

    #[test]
    fn test_kubernetes_service() {
        let k8s = KubernetesBuilder::new("my-app", "my-app:latest").port(8000);

        let service = k8s.build_service().unwrap();

        assert!(service.contains("kind: Service"));
        assert!(service.contains("name: my-app"));
        assert!(service.contains("port: 8000"));
        assert!(service.contains("type: LoadBalancer"));
    }

    #[test]
    fn test_env_file_builder() {
        let env = EnvFileBuilder::new()
            .var("APP_NAME", "my-app")
            .var("PORT", "8000")
            .database("postgres://localhost/db")
            .redis("redis://localhost:6379")
            .build()
            .unwrap();

        assert!(env.contains("APP_NAME=my-app"));
        assert!(env.contains("PORT=8000"));
        assert!(env.contains("DATABASE_URL=postgres://localhost/db"));
        assert!(env.contains("REDIS_URL=redis://localhost:6379"));
    }

    #[test]
    fn test_dockerfile_without_optimization() {
        let dockerfile = DockerfileBuilder::new().build().unwrap();
        assert!(!dockerfile.contains("strip"));
        assert!(dockerfile.contains("FROM rust:1.96.0-bookworm"));
        assert!(dockerfile.contains("COPY src ./src"));
        assert!(dockerfile.contains("USER 10001:10001"));
    }

    #[test]
    fn dockerfile_uses_the_selected_binary_for_every_stage() {
        let dockerfile = DockerfileBuilder::new()
            .binary("blog-server")
            .optimize_for_size()
            .build()
            .unwrap();
        assert!(dockerfile.contains("cargo build --release --locked --bin blog-server"));
        assert!(dockerfile.contains("strip target/release/blog-server"));
        assert!(dockerfile.contains(
            "COPY --from=builder /build/target/release/blog-server /usr/local/bin/forge-app"
        ));
        for name in ["", "..", "two words", "server\nRUN something", "--version"] {
            assert!(DockerfileBuilder::new().binary(name).build().is_err());
        }
    }

    #[test]
    fn test_docker_compose_without_databases() {
        let compose = DockerComposeBuilder::new()
            .app_service("my-app", 3000)
            .build()
            .unwrap();

        assert!(compose.contains("my-app:"));
        assert!(!compose.contains("postgres:"));
        assert!(!compose.contains("redis:"));
    }

    /// A service with only `image` set must NOT emit `build: null` in the YAML.
    /// docker-compose rejects null fields.
    #[test]
    fn test_image_only_service_no_null_fields() {
        // postgres_service has image but no build — previously emitted `build: null`
        let compose = DockerComposeBuilder::new()
            .app_service("web", 3000)
            .postgres_service("15")
            .build()
            .unwrap();

        assert!(
            !compose.contains("null"),
            "YAML must not contain any null values; got:\n{compose}"
        );
        assert!(
            !compose.contains("build: ~"),
            "YAML must not contain null build field"
        );
        assert!(
            compose.contains("image: postgres:15"),
            "postgres image must be present"
        );
    }

    /// A service with only `build` set must NOT emit `image: null` in the YAML.
    #[test]
    fn test_build_only_service_no_null_fields() {
        let compose = DockerComposeBuilder::new()
            .app_service("web", 3000)
            .build()
            .unwrap();

        assert!(
            !compose.contains("null"),
            "YAML must not contain any null values; got:\n{compose}"
        );
        assert!(
            !compose.contains("image: ~"),
            "YAML must not contain null image field"
        );
        assert!(
            compose.contains("build:"),
            "build field must be present for app service"
        );
    }

    /// K8s health paths can be overridden from the defaults.
    #[test]
    fn test_kubernetes_custom_health_paths() {
        let k8s = KubernetesBuilder::new("my-app", "my-app:latest")
            .liveness_path("/healthz")
            .readiness_path("/readyz");

        let deployment = k8s.build_deployment().unwrap();

        assert!(
            deployment.contains("/healthz"),
            "custom liveness path must appear"
        );
        assert!(
            deployment.contains("/readyz"),
            "custom readiness path must appear"
        );
        assert!(
            !deployment.contains("/health/live"),
            "default liveness path must not appear"
        );
        assert!(
            !deployment.contains("/health/ready"),
            "default readiness path must not appear"
        );
    }

    /// Calling app_service with a non-default name then postgres_service must
    /// wire the postgres dependency onto the app (no silent name-mismatch).
    #[test]
    fn test_postgres_depends_on_custom_app_name() {
        let compose = DockerComposeBuilder::new()
            .app_service("web", 3000) // non-default name
            .postgres_service("15")
            .build()
            .unwrap();

        // The `web` service must declare a dependency on postgres
        assert!(
            compose.contains("depends_on") || compose.contains("- postgres"),
            "web service must depend on postgres; got:\n{compose}"
        );
    }
}
