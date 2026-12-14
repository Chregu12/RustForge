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

use noyalib::compat::serde_yaml as yaml;
use serde::{Deserialize, Serialize};
use thiserror::Error;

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

/// Multi-stage build for a locked, standalone Rust package with sources in
/// `src/`. Copy additional workspace members or build inputs as needed.
pub struct DockerfileBuilder {
    binary: String,
    rust_version: String,
    features: Vec<String>,
    optimize_size: bool,
    port: u16,
}

impl DockerfileBuilder {
    /// Create a new Dockerfile builder
    pub fn new() -> Self {
        Self {
            binary: "app".to_string(),
            rust_version: "1.96.0-bookworm".to_string(),
            features: Vec::new(),
            optimize_size: false,
            port: 8000,
        }
    }

    /// Cargo binary target to build and install as `/app/app`.
    pub fn binary(mut self, name: impl Into<String>) -> Self {
        self.binary = name.into();
        self
    }

    /// Set Rust version
    pub fn rust_version(mut self, version: impl Into<String>) -> Self {
        self.rust_version = version.into();
        self
    }

    /// Add a feature
    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        self.features.push(feature.into());
        self
    }

    /// Optimize for binary size
    pub fn optimize_for_size(mut self) -> Self {
        self.optimize_size = true;
        self
    }

    /// Set exposed port
    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Build the Dockerfile
    pub fn build(&self) -> DeployResult<String> {
        let valid = |s: &str| {
            s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        };
        if !valid(&self.binary)
            || !valid(&self.rust_version)
            || self.features.iter().any(|feature| !feature.split('/').all(valid))
        {
            return Err(DeployError::InvalidConfig(
                "Expected a Cargo binary name, Rust image tag and individual Cargo feature names".into(),
            ));
        }
        let mut dockerfile = String::new();

        // Build stage
        dockerfile.push_str(&format!(
            "# Build stage\nFROM rust:{} AS builder\n\n",
            self.rust_version
        ));
        dockerfile.push_str("WORKDIR /app\n\n");
        dockerfile.push_str("# Copy manifests\n");
        dockerfile.push_str("COPY Cargo.toml Cargo.lock ./\n");
        dockerfile.push_str("COPY src ./src\n\n");

        dockerfile.push_str("# Build application\n");
        let mut build_cmd = format!("RUN cargo build --locked --release --bin {}", self.binary);
        if !self.features.is_empty() {
            build_cmd.push_str(&format!(" --features {}", self.features.join(",")));
        }
        dockerfile.push_str(&build_cmd);
        dockerfile.push_str("\n\n");

        if self.optimize_size {
            dockerfile.push_str("# Strip binary\n");
            dockerfile.push_str(&format!("RUN strip target/release/{}\n\n", self.binary));
        }

        // Runtime stage
        dockerfile.push_str("# Runtime stage\n");
        dockerfile.push_str("FROM debian:bookworm-slim\n\n");
        dockerfile.push_str("# Install runtime dependencies\n");
        dockerfile.push_str("RUN apt-get update && apt-get install -y \\\n");
        dockerfile.push_str("    ca-certificates \\\n");
        dockerfile.push_str("    libssl3 \\\n");
        dockerfile.push_str("    && rm -rf /var/lib/apt/lists/*\n\n");

        dockerfile.push_str("WORKDIR /app\n\n");
        dockerfile.push_str("# Copy binary from builder\n");
        dockerfile.push_str(&format!(
            "COPY --from=builder /app/target/release/{} /app/app\n\n",
            self.binary
        ));
        dockerfile.push_str("USER 65532:65532\n");

        dockerfile.push_str(&format!("EXPOSE {}\n\n", self.port));
        dockerfile.push_str("CMD [\"/app/app\"]\n");

        Ok(dockerfile)
    }
}

impl Default for DockerfileBuilder {
    fn default() -> Self {
        Self::new()
    }
}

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
}

impl DockerComposeBuilder {
    /// Create a new Docker Compose builder
    pub fn new() -> Self {
        Self {
            services: std::collections::HashMap::new(),
            app_name: "app".to_string(),
        }
    }

    /// Set application name
    pub fn app_name(mut self, name: impl Into<String>) -> Self {
        self.app_name = name.into();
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
        let service = ComposeService {
            build: Some(".".to_string()),
            image: None,
            ports: vec![format!("{}:{}", port, port)],
            environment: vec!["RUST_LOG=info".to_string(), format!("PORT={}", port)],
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
                "POSTGRES_USER=postgres".to_string(),
                "POSTGRES_PASSWORD=${POSTGRES_PASSWORD:?Set POSTGRES_PASSWORD}".to_string(),
                "POSTGRES_DB=app".to_string(),
            ],
            depends_on: Vec::new(),
            volumes: Some(vec!["postgres_data:/var/lib/postgresql/data".to_string()]),
            command: None,
        };

        self.services.insert("postgres".to_string(), service);

        // Add postgres as dependency to app
        if let Some(app) = self.services.get_mut(&self.app_name) {
            app.depends_on.push("postgres".to_string());
            app.environment
                .push("DATABASE_URL=postgres://postgres:${POSTGRES_PASSWORD:?Set POSTGRES_PASSWORD}@postgres:5432/app".to_string());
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

        // Add redis as dependency to app
        if let Some(app) = self.services.get_mut(&self.app_name) {
            app.depends_on.push("redis".to_string());
            app.environment
                .push("REDIS_URL=redis://redis:6379".to_string());
        }

        self
    }

    /// Build the Docker Compose configuration
    pub fn build(&self) -> DeployResult<String> {
        let compose = DockerCompose {
            version: String::new(),
            services: self.services.clone(),
        };

        let mut yaml = yaml::to_string(&compose)
            .map_err(|e| DeployError::SerializationError(e.to_string()))?;

        // Add volumes section if needed
        let has_postgres = self.services.contains_key("postgres");
        let has_redis = self.services.contains_key("redis");

        if has_postgres || has_redis {
            yaml.push_str("\nvolumes:\n");
            if has_postgres {
                yaml.push_str("  postgres_data:\n");
            }
            if has_redis {
                yaml.push_str("  redis_data:\n");
            }
        }

        Ok(yaml)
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
        }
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

    /// Build the Kubernetes deployment manifest
    pub fn build_deployment(&self) -> DeployResult<String> {
        let mut yaml = String::new();

        yaml.push_str("apiVersion: apps/v1\n");
        yaml.push_str("kind: Deployment\n");
        yaml.push_str("metadata:\n");
        yaml.push_str(&format!("  name: {}\n", self.app_name));
        yaml.push_str(&format!("  namespace: {}\n", self.namespace));
        yaml.push_str("spec:\n");
        yaml.push_str(&format!("  replicas: {}\n", self.replicas));
        yaml.push_str("  selector:\n");
        yaml.push_str("    matchLabels:\n");
        yaml.push_str(&format!("      app: {}\n", self.app_name));
        yaml.push_str("  template:\n");
        yaml.push_str("    metadata:\n");
        yaml.push_str("      labels:\n");
        yaml.push_str(&format!("        app: {}\n", self.app_name));
        yaml.push_str("    spec:\n");
        yaml.push_str("      containers:\n");
        yaml.push_str(&format!("      - name: {}\n", self.app_name));
        yaml.push_str(&format!("        image: {}\n", self.image));
        yaml.push_str("        ports:\n");
        yaml.push_str(&format!("        - containerPort: {}\n", self.port));
        yaml.push_str("        env:\n");
        yaml.push_str("        - name: RUST_LOG\n");
        yaml.push_str("          value: \"info\"\n");
        yaml.push_str("        livenessProbe:\n");
        yaml.push_str("          httpGet:\n");
        yaml.push_str(&format!("            path: {}\n", self.liveness_path));
        yaml.push_str(&format!("            port: {}\n", self.port));
        yaml.push_str("          initialDelaySeconds: 30\n");
        yaml.push_str("          periodSeconds: 10\n");
        yaml.push_str("        readinessProbe:\n");
        yaml.push_str("          httpGet:\n");
        yaml.push_str(&format!("            path: {}\n", self.readiness_path));
        yaml.push_str(&format!("            port: {}\n", self.port));
        yaml.push_str("          initialDelaySeconds: 5\n");
        yaml.push_str("          periodSeconds: 5\n");

        Ok(yaml)
    }

    /// Build the Kubernetes service manifest
    pub fn build_service(&self) -> DeployResult<String> {
        let mut yaml = String::new();

        yaml.push_str("apiVersion: v1\n");
        yaml.push_str("kind: Service\n");
        yaml.push_str("metadata:\n");
        yaml.push_str(&format!("  name: {}\n", self.app_name));
        yaml.push_str(&format!("  namespace: {}\n", self.namespace));
        yaml.push_str("spec:\n");
        yaml.push_str("  selector:\n");
        yaml.push_str(&format!("    app: {}\n", self.app_name));
        yaml.push_str("  ports:\n");
        yaml.push_str("  - protocol: TCP\n");
        yaml.push_str(&format!("    port: {}\n", self.port));
        yaml.push_str(&format!("    targetPort: {}\n", self.port));
        yaml.push_str("  type: LoadBalancer\n");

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
        assert_eq!(app["ports"][0].as_str(), Some("3000:3000"));
        assert!(document["services"]["postgres"].get("ports").is_none());
        assert!(document["services"]["redis"].get("ports").is_none());
        assert_eq!(compose.matches("${POSTGRES_PASSWORD:?Set POSTGRES_PASSWORD}").count(), 2);
        assert_eq!(app["depends_on"][0].as_str(), Some("postgres"));
        assert_eq!(app["depends_on"][1].as_str(), Some("redis"));
        assert!(document["volumes"].get("postgres_data").unwrap().is_null());
        assert!(document["volumes"].get("redis_data").unwrap().is_null());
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
        assert!(dockerfile.contains("USER 65532:65532"));
    }

    #[test]
    fn dockerfile_uses_the_selected_binary_for_every_stage() {
        let dockerfile = DockerfileBuilder::new()
            .binary("blog-server")
            .optimize_for_size()
            .build()
            .unwrap();
        assert!(dockerfile.contains("cargo build --locked --release --bin blog-server"));
        assert!(dockerfile.contains("strip target/release/blog-server"));
        assert!(dockerfile.contains("COPY --from=builder /app/target/release/blog-server /app/app"));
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

        assert!(!compose.contains("null"), "YAML must not contain any null values; got:\n{compose}");
        assert!(!compose.contains("build: ~"), "YAML must not contain null build field");
        assert!(compose.contains("image: postgres:15"), "postgres image must be present");
    }

    /// A service with only `build` set must NOT emit `image: null` in the YAML.
    #[test]
    fn test_build_only_service_no_null_fields() {
        let compose = DockerComposeBuilder::new()
            .app_service("web", 3000)
            .build()
            .unwrap();

        assert!(!compose.contains("null"), "YAML must not contain any null values; got:\n{compose}");
        assert!(!compose.contains("image: ~"), "YAML must not contain null image field");
        assert!(compose.contains("build:"), "build field must be present for app service");
    }

    /// K8s health paths can be overridden from the defaults.
    #[test]
    fn test_kubernetes_custom_health_paths() {
        let k8s = KubernetesBuilder::new("my-app", "my-app:latest")
            .liveness_path("/healthz")
            .readiness_path("/readyz");

        let deployment = k8s.build_deployment().unwrap();

        assert!(deployment.contains("/healthz"), "custom liveness path must appear");
        assert!(deployment.contains("/readyz"), "custom readiness path must appear");
        assert!(!deployment.contains("/health/live"), "default liveness path must not appear");
        assert!(!deployment.contains("/health/ready"), "default readiness path must not appear");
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
        assert!(compose.contains("depends_on") || compose.contains("- postgres"),
            "web service must depend on postgres; got:\n{compose}");
    }
}
