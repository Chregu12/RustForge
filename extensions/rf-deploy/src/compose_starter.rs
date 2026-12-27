use crate::{DeployError, DeployResult, DockerComposeBuilder};
use serde::Serialize;
use std::collections::BTreeMap;

const PQ_POSTGRES_IMAGE: &str =
    "postgres:18-trixie@sha256:6ffe8a1f493d046f17c6ba72238347d9b9c63bf90d1dd385ecee394942eaf8bc";
const POSTGRES_CERTIFICATE: &str = include_str!("postgres_certificate.sh");
const POSTGRES_PASSWORD: &str =
    "${POSTGRES_PASSWORD:?Set a URL-safe POSTGRES_PASSWORD for the bundled PostgreSQL}";
const PQ_DATABASE_URL: &str = "postgres://forge:${POSTGRES_PASSWORD:?Set POSTGRES_PASSWORD}@postgres:5432/app?sslmode=verify-full&sslrootcert=/run/forge-postgres-ca/ca.pem";
const SOCKET_DATABASE_URL: &str = "postgres://forge:${POSTGRES_PASSWORD:?Set POSTGRES_PASSWORD}@localhost/app?host=/run/forge-postgres&sslmode=disable";
const POSTGRES_ENTRYPOINT: &str = r#"
case "$$POSTGRES_PASSWORD" in
    *[!a-zA-Z0-9._~-]*) echo 'Use a PostgreSQL password containing only URL-unreserved characters' >&2; exit 1 ;;
esac
exec docker-entrypoint.sh "$$@"
"#;

pub(super) const SQLITE_URL: &str = "sqlite://database/app.sqlite?mode=rwc";

#[derive(Clone, Copy)]
pub(super) struct Starter {
    pub api: bool,
    pub local_framework: bool,
}

#[derive(Serialize)]
struct Compose {
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'static str>,
    services: BTreeMap<String, Service>,
    volumes: BTreeMap<&'static str, EmptyMap>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    networks: BTreeMap<&'static str, Network>,
}

type EmptyMap = BTreeMap<&'static str, &'static str>;

#[derive(Serialize)]
struct Network {
    internal: bool,
}

#[derive(Default, Serialize)]
struct Service {
    #[serde(skip_serializing_if = "Option::is_none")]
    build: Option<Build>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ports: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    environment: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    depends_on: BTreeMap<String, Dependency>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    volumes: Vec<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    networks: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    network_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    entrypoint: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    command: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restart: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    healthcheck: Option<Healthcheck>,
}

#[derive(Clone, Serialize)]
struct Build {
    context: &'static str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    additional_contexts: BTreeMap<&'static str, &'static str>,
}

#[derive(Serialize, Clone)]
struct Dependency {
    condition: &'static str,
}

#[derive(Serialize)]
struct Healthcheck {
    test: Vec<String>,
    interval: &'static str,
    timeout: &'static str,
    retries: u8,
    start_period: &'static str,
}

pub(super) fn validate(builder: &DockerComposeBuilder) -> DeployResult<()> {
    if !crate::kubernetes_starter::probe_path(&builder.readiness_path) {
        return Err(DeployError::InvalidConfig(
            "Invalid HTTP readiness path".into(),
        ));
    }
    if !service_name(&builder.app_name) || builder.services.keys().any(|name| !service_name(name)) {
        return Err(DeployError::InvalidConfig(
            "Invalid Compose service name".into(),
        ));
    }
    if builder.app_port == Some(0) {
        return Err(DeployError::InvalidConfig(
            "Application port must be positive".into(),
        ));
    }
    if let Some(image) = builder
        .services
        .get("postgres")
        .and_then(|service| service.image.as_deref())
    {
        let version = image.strip_prefix("postgres:").unwrap_or("");
        if version.len() > 128
            || !version
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
        {
            return Err(DeployError::InvalidConfig(
                "Invalid PostgreSQL image tag".into(),
            ));
        }
    }
    Ok(())
}

fn service_name(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub(super) fn build(
    builder: &DockerComposeBuilder,
    starter: Option<Starter>,
) -> DeployResult<String> {
    let name = &builder.app_name;
    if starter.is_some()
        && (matches!(name.as_str(), "postgres" | "postgres-cert" | "redis")
            || builder
                .services
                .get(name)
                .is_none_or(|service| service.build.is_none())
            || builder
                .services
                .values()
                .filter(|service| service.build.is_some())
                .count()
                != 1)
    {
        return Err(DeployError::InvalidConfig(
            "Forge Compose requires one application service with a non-reserved name (postgres, postgres-cert, redis)".into(),
        ));
    }
    if builder.services.iter().any(|(name, service)| {
        service.build.is_some() && matches!(name.as_str(), "postgres" | "postgres-cert" | "redis")
    }) {
        return Err(DeployError::InvalidConfig(
            "Reserved Compose application name".into(),
        ));
    }

    let migrate_name = format!("{name}-migrate");
    let postgres = builder.services.get("postgres");
    let redis = builder.services.contains_key("redis");
    let pq_postgres =
        postgres.is_some_and(|service| service.image.as_deref() == Some("postgres:18-trixie"));
    let database_url = match (postgres.is_some(), pq_postgres) {
        (_, true) => PQ_DATABASE_URL,
        (true, false) => SOCKET_DATABASE_URL,
        (false, false) => SQLITE_URL,
    };
    let mut environment = BTreeMap::new();
    if starter.is_some() || postgres.is_some() {
        environment.insert("DATABASE_URL".into(), database_url.into());
    }
    if starter.is_some() {
        environment.insert("APP_ENV".into(), "production".into());
    }

    let build = Build {
        context: ".",
        additional_contexts: if starter.is_some_and(|starter| starter.local_framework) {
            BTreeMap::from([(
                "rustforge",
                "${RUSTFORGE_PATH:?Set RUSTFORGE_PATH to the local framework checkout}",
            )])
        } else {
            BTreeMap::new()
        },
    };
    let mut compose = Compose {
        version: starter.is_none().then_some("3.8"),
        services: BTreeMap::new(),
        volumes: BTreeMap::new(),
        networks: BTreeMap::new(),
    };
    let mut dependencies = BTreeMap::new();
    let mut app_mounts = Vec::new();
    let mut postgres_app_mount = None;
    if starter.is_some() {
        compose.volumes.insert("app_database", EmptyMap::new());
        compose.volumes.insert("app_storage", EmptyMap::new());
        app_mounts.extend(["app_database:/app/database", "app_storage:/app/storage"]);
    }
    let mut app_networks = Vec::new();

    if pq_postgres {
        compose.networks.insert("data", Network { internal: true });
        app_networks.extend(["default", "data"]);
    }
    if let Some(postgres) = postgres {
        compose.volumes.insert("postgres_data", EmptyMap::new());
        let mut postgres_mounts = vec!["postgres_data:/var/lib/postgresql/forge-data"];
        let mut postgres_dependencies = BTreeMap::new();
        let command = if pq_postgres {
            compose.volumes.insert("postgres_ca", EmptyMap::new());
            compose.volumes.insert("postgres_private", EmptyMap::new());
            compose.services.insert(
                "postgres-cert".into(),
                Service {
                    image: Some(PQ_POSTGRES_IMAGE.into()),
                    network_mode: Some("none"),
                    environment: BTreeMap::from([("TMPDIR".into(), "/dev/shm".into())]),
                    entrypoint: vec![
                        "sh".into(),
                        "-ec".into(),
                        POSTGRES_CERTIFICATE.replace('$', "$$"),
                    ],
                    volumes: vec!["postgres_ca:/ca", "postgres_private:/private"],
                    restart: Some("no"),
                    ..Default::default()
                },
            );
            postgres_dependencies.insert(
                "postgres-cert".into(),
                Dependency {
                    condition: "service_completed_successfully",
                },
            );
            postgres_app_mount = Some("postgres_ca:/run/forge-postgres-ca:ro");
            postgres_mounts.push("postgres_private:/private:ro");
            vec![
                "postgres",
                "-c",
                "ssl=on",
                "-c",
                "ssl_groups=MLKEM768",
                "-c",
                "ssl_min_protocol_version=TLSv1.3",
                "-c",
                "ssl_cert_file=/private/server.crt",
                "-c",
                "ssl_key_file=/private/server.key",
                "-c",
                "hba_file=/private/pg_hba.conf",
            ]
        } else {
            compose.volumes.insert("postgres_socket", EmptyMap::new());
            postgres_app_mount = Some("postgres_socket:/run/forge-postgres:ro");
            postgres_mounts.push("postgres_socket:/var/run/postgresql");
            vec!["postgres", "-c", "listen_addresses="]
        };
        compose.services.insert("postgres".into(), Service {
            image: if pq_postgres { Some(PQ_POSTGRES_IMAGE.into()) } else { postgres.image.clone() },
            environment: BTreeMap::from([
                ("POSTGRES_USER".into(), "forge".into()),
                ("POSTGRES_PASSWORD".into(), POSTGRES_PASSWORD.into()),
                ("POSTGRES_DB".into(), "app".into()),
                ("POSTGRES_INITDB_ARGS".into(), "--auth-local=scram-sha-256 --auth-host=scram-sha-256".into()),
                ("PGDATA".into(), "/var/lib/postgresql/forge-data".into()),
            ]),
            healthcheck: Some(Healthcheck {
                test: vec![
                    "CMD-SHELL".into(),
                    r#"test "$$(cat /proc/1/comm)" = postgres && PGPASSWORD="$$POSTGRES_PASSWORD" psql -h /var/run/postgresql -U "$$POSTGRES_USER" -d "$$POSTGRES_DB" -v ON_ERROR_STOP=1 -Atqc 'SELECT 1'"#.into(),
                ],
                interval: "5s",
                timeout: "3s",
                retries: 24,
                start_period: "10s",
            }),
            restart: Some("unless-stopped"),
            networks: if pq_postgres { vec!["data"] } else { Vec::new() },
            network_mode: (!pq_postgres).then_some("none"),
            volumes: postgres_mounts,
            entrypoint: vec!["sh".into(), "-ec".into(), POSTGRES_ENTRYPOINT.into(), "forge-postgres".into()],
            command,
            depends_on: postgres_dependencies,
            ..Default::default()
        });
        dependencies.insert(
            "postgres".into(),
            Dependency {
                condition: "service_healthy",
            },
        );
    }
    if let Some(starter) = starter {
        app_mounts.extend(postgres_app_mount);
        let port = builder.app_port.expect("app_service supplies a port");
        environment.extend([
            ("HOST".into(), "0.0.0.0".into()),
            ("PORT".into(), port.to_string()),
            ("RUST_LOG".into(), "info".into()),
        ]);
        let migrate = Service {
            build: Some(build.clone()),
            environment: environment.clone(),
            depends_on: dependencies.clone(),
            networks: if pq_postgres {
                vec!["data"]
            } else {
                Vec::new()
            },
            volumes: app_mounts.clone(),
            command: vec!["--forge-migrate", "run", "--force"],
            restart: Some("no"),
            ..Default::default()
        };
        compose.services.insert(migrate_name.clone(), migrate);
        if starter.api {
            environment.insert(
                "JWT_SECRET".into(),
                "${JWT_SECRET:?Set JWT_SECRET to 64 random hexadecimal digits}".into(),
            );
        }
        dependencies.insert(
            migrate_name,
            Dependency {
                condition: "service_completed_successfully",
            },
        );
    }
    if redis {
        compose.volumes.insert("redis_data", EmptyMap::new());
        compose.volumes.insert("redis_socket", EmptyMap::new());
        compose.services.insert(
            "redis".into(),
            Service {
                image: Some("redis:7-alpine".into()),
                network_mode: Some("none"),
                volumes: vec!["redis_data:/data", "redis_socket:/run/forge-redis"],
                entrypoint: vec![
                    "sh".into(), "-ec".into(),
                    "chown redis:redis /run/forge-redis; exec docker-entrypoint.sh redis-server --appendonly yes --port 0 --unixsocket /run/forge-redis/redis.sock --unixsocketperm 777".into(),
                ],
                healthcheck: Some(Healthcheck {
                    test: vec!["CMD".into(), "redis-cli".into(), "-s".into(), "/run/forge-redis/redis.sock".into(), "PING".into()],
                    interval: "2s", timeout: "2s", retries: 20, start_period: "2s",
                }),
                restart: Some("unless-stopped"),
                ..Default::default()
            },
        );
        environment.insert(
            "REDIS_URL".into(),
            "redis+unix:///run/forge-redis/redis.sock".into(),
        );
        dependencies.insert(
            "redis".into(),
            Dependency {
                condition: "service_healthy",
            },
        );
    }
    for (name, application) in &builder.services {
        if application.build.is_none() {
            continue;
        }
        let uses = |driver: &str| {
            starter.is_some() || application.depends_on.iter().any(|name| name == driver)
        };
        let mut environment = environment.clone();
        let mut volumes = app_mounts.clone();
        let mut application_dependencies = dependencies.clone();
        if starter.is_none() && uses("postgres") {
            volumes.extend(postgres_app_mount);
        } else if !uses("postgres") {
            environment.remove("DATABASE_URL");
            application_dependencies.remove("postgres");
        }
        if uses("redis") && redis {
            volumes.push("redis_socket:/run/forge-redis:ro");
        } else {
            environment.remove("REDIS_URL");
            application_dependencies.remove("redis");
        }
        for assignment in &application.environment {
            if let Some((key, value)) = assignment.split_once('=') {
                environment.insert(key.to_owned(), value.to_owned());
            }
        }
        let healthcheck = starter.map(|_| Healthcheck {
            test: vec![
                "CMD".into(),
                "curl".into(),
                "--fail".into(),
                "--silent".into(),
                "--show-error".into(),
                format!(
                    "http://127.0.0.1:{}{}",
                    builder.app_port.expect("app_service supplies a port"),
                    builder.readiness_path
                ),
            ],
            interval: "10s",
            timeout: "3s",
            retries: 6,
            start_period: "10s",
        });
        compose.services.insert(
            name.clone(),
            Service {
                build: Some(build.clone()),
                ports: application.ports.clone(),
                environment,
                depends_on: application_dependencies,
                volumes,
                networks: if uses("postgres") {
                    app_networks.clone()
                } else {
                    Vec::new()
                },
                restart: starter.map(|_| "unless-stopped"),
                healthcheck,
                ..Default::default()
            },
        );
    }
    noyalib::compat::serde_yaml::to_string(&compose)
        .map_err(|error| DeployError::SerializationError(error.to_string()))
}
