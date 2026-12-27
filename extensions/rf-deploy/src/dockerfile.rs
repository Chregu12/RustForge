//! Container image generation for a single Cargo binary.
use crate::{kubernetes_starter::probe_path, DeployError, DeployResult};
use std::fmt::Write;

/// Multi-stage Dockerfile for a standalone project with a committed Cargo.lock.
pub struct DockerfileBuilder {
    rust_version: String,
    features: Vec<String>,
    binary: String,
    optimize_size: bool,
    port: u16,
    starter: bool,
    local_framework: bool,
    readiness_path: String,
}

impl Default for DockerfileBuilder {
    fn default() -> Self {
        Self {
            rust_version: "1.96.0-bookworm".into(),
            features: Vec::new(),
            binary: "app".into(),
            optimize_size: false,
            port: 8000,
            starter: false,
            local_framework: false,
            readiness_path: "/health/ready".into(),
        }
    }
}

impl DockerfileBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Tag on the official Rust builder image.
    pub fn rust_version(mut self, version: impl Into<String>) -> Self {
        self.rust_version = version.into();
        self
    }

    /// Name of the Cargo binary target. It can differ from the service name.
    pub fn binary(mut self, name: impl Into<String>) -> Self {
        self.binary = name.into();
        self
    }

    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        self.features.push(feature.into());
        self
    }

    pub fn optimize_for_size(mut self) -> Self {
        self.optimize_size = true;
        self
    }

    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Include the generated seeders, configuration, migrations and health check.
    /// A checkout dependency requires the named BuildKit context "rustforge".
    pub fn forge_starter(mut self, local_framework: bool) -> Self {
        self.starter = true;
        self.local_framework = local_framework;
        self
    }

    pub fn readiness_path(mut self, path: impl Into<String>) -> Self {
        self.readiness_path = path.into();
        self
    }

    pub fn build(&self) -> DeployResult<String> {
        let identifier = |name: &str| {
            name.as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        };
        if !identifier(&self.binary) || self.port == 0 || !probe_path(&self.readiness_path) {
            return Err(DeployError::InvalidConfig(
                "Invalid binary name, port or readiness path".into(),
            ));
        }
        if self.rust_version.len() > 128
            || !self
                .rust_version
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !self
                .rust_version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return Err(DeployError::InvalidConfig("Invalid Rust image tag".into()));
        }
        if self
            .features
            .iter()
            .any(|feature| !feature.split('/').all(identifier))
        {
            return Err(DeployError::InvalidConfig("Invalid Cargo feature".into()));
        }

        let mut out = String::new();
        if self.local_framework {
            // BuildKit overrides this empty stage when the caller supplies
            // the named context. A missing context must not resolve an image.
            out.push_str("# Pass --build-context rustforge=/path/to/RustForge or use Compose.\nFROM scratch AS rustforge\n\n");
        }
        writeln!(out, "FROM rust:{} AS builder", self.rust_version).unwrap();
        out.push_str("WORKDIR /build\nCOPY Cargo.toml Cargo.lock ./\nCOPY src ./src\n");
        if self.starter {
            out.push_str("COPY database/seeders ./database/seeders\nRUN mkdir -p src/migrations\n");
        }
        if self.local_framework {
            // Rewrite the generated application, cache, scheduler and transport paths only.
            // Both Windows and Unix path forms (including spaces) are accepted.
            out.push_str(r#"COPY --from=rustforge /Cargo.toml /opt/rustforge/Cargo.toml
COPY --from=rustforge /crates /opt/rustforge/crates
COPY --from=rustforge /vendor /opt/rustforge/vendor
COPY --from=rustforge /extensions /opt/rustforge/extensions
RUN sed -E 's@^(rf(-cache)?) = \{ path = .*, features = @\1 = { path = "/opt/rustforge/crates/\1", features = @;s@^rf-scheduler = \{ path = .*, features = @rf-scheduler = { path = "/opt/rustforge/extensions/rf-scheduler", features = @;s@^(sqlx-(core|postgres|mysql)|mongodb|tiberius) = \{ path = .* \}$@\1 = { path = "/opt/rustforge/vendor/\1" }@' Cargo.toml > Cargo.linux \
    && mv Cargo.linux Cargo.toml \
    && grep -Fq 'rf = { path = "/opt/rustforge/crates/rf",' Cargo.toml \
    && test "$(grep -Ec '^(sqlx-(core|postgres|mysql)|mongodb|tiberius) = .*"/opt/rustforge/vendor/' Cargo.toml)" = 5 \
    && grep -Fq 'rf-cache = { path = "/opt/rustforge/crates/rf-cache",' Cargo.toml \
    && { ! grep -q '^rf-scheduler .* path = ' Cargo.toml || grep -Fq 'rf-scheduler = { path = "/opt/rustforge/extensions/rf-scheduler",' Cargo.toml; }
"#);
        }
        out.push_str("ARG CARGO_BUILD_JOBS=2\n");
        write!(
            out,
            "RUN cargo build --release --locked --bin {}",
            self.binary
        )
        .unwrap();
        if !self.features.is_empty() {
            write!(out, " --features {}", self.features.join(",")).unwrap();
        }
        if self.optimize_size {
            write!(out, " && strip target/release/{}", self.binary).unwrap();
        }
        out.push_str("\n\nFROM buildpack-deps:bookworm-curl\nWORKDIR /app\n");
        if self.starter {
            out.push_str(
                r#"COPY config/app.json ./config/app.json
COPY --from=builder /build/src/migrations ./src/migrations
RUN install -d -m 0700 -o 10001 -g 10001 /app/database /app/storage /app/bootstrap/cache
"#,
            );
        }
        writeln!(
            out,
            "COPY --from=builder /build/target/release/{} /usr/local/bin/forge-app",
            self.binary
        )
        .unwrap();
        writeln!(
            out,
            "ENV APP_ENV=production HOST=0.0.0.0 PORT={}",
            self.port
        )
        .unwrap();
        writeln!(
            out,
            "USER 10001:10001\nEXPOSE {}\nSTOPSIGNAL SIGTERM",
            self.port
        )
        .unwrap();
        if self.starter {
            writeln!(out, "HEALTHCHECK --interval=10s --timeout=3s --start-period=15s --retries=3 CMD curl --fail --silent --max-time 2 \"http://127.0.0.1:$PORT{}\" >/dev/null", self.readiness_path).unwrap();
        }
        out.push_str("ENTRYPOINT [\"/usr/local/bin/forge-app\"]\n");
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_cli_inputs_cannot_change_the_generated_instructions() {
        for bad in ["", "a b", "-p", "../x", "$(id)", "foo\nRUN true", "a;b"] {
            assert!(DockerfileBuilder::new().binary(bad).build().is_err());
            assert!(DockerfileBuilder::new().with_feature(bad).build().is_err());
            assert!(DockerfileBuilder::new().rust_version(bad).build().is_err());
        }
        assert!(DockerfileBuilder::new().port(0).build().is_err());
        assert!(DockerfileBuilder::new()
            .readiness_path("/ok\"")
            .build()
            .is_err());
    }

    #[test]
    fn runtime_contains_the_named_binary_and_application_files_only() {
        for local in [true, false] {
            let file = DockerfileBuilder::new()
                .forge_starter(local)
                .binary("travel-api")
                .build()
                .unwrap();
            assert!(file.contains("COPY src ./src"));
            assert!(file.contains("cargo build --release --locked --bin travel-api"));
            assert_eq!(file.contains("FROM scratch AS rustforge"), local);
            assert_eq!(file.contains("/opt/rustforge/crates"), local);
            assert!(!file.contains("COPY . "));
            let runtime = file
                .split_once("FROM buildpack-deps:bookworm-curl")
                .unwrap()
                .1;
            for needle in [
                "USER 10001:10001",
                "config/app.json",
                "src/migrations",
                "/build/target/release/travel-api /usr/local/bin/forge-app",
                "ENTRYPOINT [\"/usr/local/bin/forge-app\"]",
                "/health/ready",
            ] {
                assert!(runtime.contains(needle), "missing {needle}");
            }
            for needle in [
                "Cargo.toml",
                "database/seeders",
                ".env",
                "JWT_SECRET",
                "COPY src ",
            ] {
                assert!(!runtime.contains(needle));
            }
        }
    }
}
