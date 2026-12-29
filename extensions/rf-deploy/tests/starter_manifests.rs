use noyalib::compat::serde_yaml::{self, Value};
use rf_deploy::{DockerComposeBuilder, KubernetesBuilder};

fn yaml(source: &str) -> Value {
    serde_yaml::from_str(source).expect("generated YAML is valid")
}

fn compose() -> DockerComposeBuilder {
    DockerComposeBuilder::new().app_service("forge-web", 8080)
}

#[test]
fn compose_starter_shares_sqlite_volume_and_waits_for_migrations() {
    let manifest = yaml(&compose().forge_starter(false, false).build().unwrap());
    let services = &manifest["services"];
    let app = &services["forge-web"];
    let migrate = &services["forge-web-migrate"];
    for service in [app, migrate] {
        assert_eq!(
            service["environment"]["DATABASE_URL"].as_str(),
            Some("sqlite://database/app.sqlite?mode=rwc")
        );
        assert_eq!(
            service["environment"]["APP_ENV"].as_str(),
            Some("production")
        );
        assert_eq!(service["environment"]["HOST"].as_str(), Some("0.0.0.0"));
        assert!(service["environment"].get("JWT_SECRET").is_none());
        assert_eq!(
            service["volumes"][0].as_str(),
            Some("app_database:/app/database")
        );
        assert_eq!(
            service["volumes"][1].as_str(),
            Some("app_storage:/app/storage")
        );
        assert!(service["build"].get("additional_contexts").is_none());
    }
    assert_eq!(app["ports"][0].as_str(), Some("127.0.0.1:8080:8080"));
    assert_eq!(
        app["healthcheck"]["test"][5].as_str(),
        Some("http://127.0.0.1:8080/health/ready")
    );
    assert_eq!(migrate["command"][0].as_str(), Some("--forge-migrate"));
    assert_eq!(migrate["command"][1].as_str(), Some("run"));
    assert_eq!(migrate["command"][2].as_str(), Some("--force"));
    assert_eq!(
        app["depends_on"]["forge-web-migrate"]["condition"].as_str(),
        Some("service_completed_successfully")
    );
    assert!(migrate.get("ports").is_none());
    assert!(manifest["volumes"].get("app_database").is_some());
    assert!(manifest["volumes"].get("app_storage").is_some());
}

#[test]
fn compose_starter_older_postgres_and_redis_are_socket_only() {
    let manifest = yaml(
        &compose()
            .forge_starter(true, true)
            .postgres_service("16-alpine")
            .redis_service()
            .build()
            .unwrap(),
    );
    let services = &manifest["services"];
    let app = &services["forge-web"];
    let migrate = &services["forge-web-migrate"];
    let postgres = &services["postgres"];
    for service in [app, migrate] {
        assert!(service["environment"]["DATABASE_URL"]
            .as_str()
            .unwrap()
            .ends_with("?host=/run/forge-postgres&sslmode=disable"));
        assert_eq!(
            service["depends_on"]["postgres"]["condition"].as_str(),
            Some("service_healthy")
        );
        assert!(service["build"]["additional_contexts"]["rustforge"]
            .as_str()
            .unwrap()
            .starts_with("${RUSTFORGE_PATH:?"));
    }
    assert!(app["environment"]["JWT_SECRET"]
        .as_str()
        .unwrap()
        .starts_with("${JWT_SECRET:?"));
    assert!(migrate["environment"].get("JWT_SECRET").is_none());
    assert_eq!(postgres["image"].as_str(), Some("postgres:16-alpine"));
    assert!(postgres["environment"]["POSTGRES_PASSWORD"]
        .as_str()
        .unwrap()
        .starts_with("${POSTGRES_PASSWORD:?"));
    assert!(postgres["healthcheck"]["test"][1]
        .as_str()
        .unwrap()
        .contains("psql -h /var/run/postgresql"));
    assert!(postgres["healthcheck"]["test"][1]
        .as_str()
        .unwrap()
        .contains("$$POSTGRES_PASSWORD"));
    assert!(postgres.get("ports").is_none());
    assert!(services["redis"].get("ports").is_none());
    assert_eq!(postgres["network_mode"].as_str(), Some("none"));
    assert_eq!(services["redis"]["network_mode"].as_str(), Some("none"));
    assert!(postgres.get("networks").is_none());
    assert!(services["redis"].get("networks").is_none());
    assert!(manifest.get("networks").is_none());
    assert_eq!(
        app["environment"]["REDIS_URL"].as_str(),
        Some("redis+unix:///run/forge-redis/redis.sock")
    );
    assert_eq!(
        app["volumes"][2].as_str(),
        Some("postgres_socket:/run/forge-postgres:ro")
    );
    assert_eq!(migrate["volumes"][2].as_str(), app["volumes"][2].as_str());
    assert_eq!(
        app["volumes"][3].as_str(),
        Some("redis_socket:/run/forge-redis:ro")
    );
}

#[test]
fn compose_starter_postgres_18_only_exposes_the_public_ca_to_consumers() {
    let manifest = yaml(
        &compose()
            .forge_starter(false, false)
            .postgres_service("18-trixie")
            .build()
            .unwrap(),
    );
    let services = &manifest["services"];
    let postgres = &services["postgres"];
    let init = &services["postgres-cert"];
    assert!(postgres["image"]
        .as_str()
        .unwrap()
        .starts_with("postgres:18-trixie@sha256:6ffe8a1"));
    assert_eq!(init["image"].as_str(), postgres["image"].as_str());
    assert_eq!(init["network_mode"].as_str(), Some("none"));
    assert_eq!(init["environment"]["TMPDIR"].as_str(), Some("/dev/shm"));
    let init_script = init["entrypoint"][2].as_str().unwrap();
    assert!(init_script.contains("ML-DSA-65"));
    assert!(init_script.contains("hostssl all all all scram-sha-256"));
    assert!(init_script.contains("verify_hostname postgres"));
    assert_eq!(
        postgres["depends_on"]["postgres-cert"]["condition"].as_str(),
        Some("service_completed_successfully")
    );
    let command = postgres["command"].as_sequence().unwrap();
    for setting in [
        "ssl=on",
        "ssl_groups=MLKEM768",
        "ssl_min_protocol_version=TLSv1.3",
        "hba_file=/private/pg_hba.conf",
    ] {
        assert!(command.iter().any(|item| item.as_str() == Some(setting)));
    }
    for name in ["forge-web", "forge-web-migrate"] {
        let service = &services[name];
        assert!(service["environment"]["DATABASE_URL"]
            .as_str()
            .unwrap()
            .ends_with(
                "@postgres:5432/app?sslmode=verify-full&sslrootcert=/run/forge-postgres-ca/ca.pem"
            ));
        let mounts = service["volumes"].as_sequence().unwrap();
        assert!(mounts
            .iter()
            .any(|mount| mount.as_str() == Some("postgres_ca:/run/forge-postgres-ca:ro")));
        assert!(!mounts
            .iter()
            .any(|mount| mount.as_str().unwrap().contains("postgres_private")));
    }
    assert_eq!(
        manifest["networks"]["data"]["internal"].as_bool(),
        Some(true)
    );
    assert!(postgres.get("ports").is_none());
}

fn env<'a>(container: &'a Value, var: &str) -> &'a Value {
    container["env"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|entry| entry["name"].as_str() == Some(var))
        .unwrap()
}

#[test]
fn kubernetes_sqlite_has_one_replica_recreate_migration_and_persistent_volume() {
    let k8s = KubernetesBuilder::new("forge-web", "local/forge-web:2026.12")
        .forge_starter(false, false)
        .port(8080)
        .replicas(7);
    let manifest = k8s.build_deployment().unwrap();
    let (deployment, pvc) = manifest.split_once("\n---\n").unwrap();
    let deployment = yaml(deployment);
    let pvc = yaml(pvc);
    assert_eq!(deployment["spec"]["replicas"].as_u64(), Some(1));
    assert_eq!(
        deployment["spec"]["strategy"]["type"].as_str(),
        Some("Recreate")
    );
    assert_eq!(pvc["kind"].as_str(), Some("PersistentVolumeClaim"));
    assert_eq!(
        pvc["spec"]["accessModes"][0].as_str(),
        Some("ReadWriteOnce")
    );
    let pod = &deployment["spec"]["template"]["spec"];
    assert_eq!(pod["securityContext"]["runAsNonRoot"].as_bool(), Some(true));
    assert_eq!(pod["securityContext"]["fsGroup"].as_u64(), Some(10001));
    assert_eq!(
        pod["volumes"][0]["persistentVolumeClaim"]["claimName"],
        pvc["metadata"]["name"]
    );
    let app = &pod["containers"][0];
    let migrate = &pod["initContainers"][0];
    assert_eq!(migrate["args"][0].as_str(), Some("--forge-migrate"));
    assert_eq!(migrate["args"][2].as_str(), Some("--force"));
    for container in [app, migrate] {
        assert_eq!(
            container["volumeMounts"][0]["mountPath"].as_str(),
            Some("/app/database")
        );
        assert_eq!(
            env(container, "DATABASE_URL")["value"].as_str(),
            Some("sqlite://database/app.sqlite?mode=rwc")
        );
        assert_eq!(env(container, "PORT")["value"].as_str(), Some("8080"));
    }
    assert_eq!(
        app["startupProbe"]["httpGet"]["path"].as_str(),
        Some("/health/live")
    );
    assert_eq!(
        app["readinessProbe"]["httpGet"]["path"].as_str(),
        Some("/health/ready")
    );
    let service = yaml(&k8s.build_service().unwrap());
    assert_eq!(service["spec"]["type"].as_str(), Some("ClusterIP"));
    assert!(k8s.build_migration_job().is_err());
}

#[test]
fn kubernetes_postgres_uses_external_secret_and_separate_job() {
    let k8s = KubernetesBuilder::new("forge-web", "registry.example.test:5000/forge-web:2026.12")
        .namespace("production")
        .forge_starter(true, true)
        .replicas(4);
    let deploy = yaml(&k8s.build_deployment().unwrap());
    let job = yaml(&k8s.build_migration_job().unwrap());
    assert_eq!(deploy["spec"]["replicas"].as_u64(), Some(4));
    let pod = &deploy["spec"]["template"]["spec"];
    let job_pod = &job["spec"]["template"]["spec"];
    assert!(pod.get("initContainers").is_none());
    assert_eq!(job["kind"].as_str(), Some("Job"));
    assert_eq!(job["metadata"]["name"].as_str(), Some("forge-web-migrate"));
    assert_eq!(job["metadata"]["namespace"].as_str(), Some("production"));
    assert_eq!(job_pod["restartPolicy"].as_str(), Some("Never"));
    for (spec, keys) in [
        (pod, &["DATABASE_URL", "JWT_SECRET"][..]),
        (job_pod, &["DATABASE_URL"][..]),
    ] {
        assert_eq!(spec["securityContext"]["runAsUser"].as_u64(), Some(10001));
        let volumes = spec["volumes"].as_sequence().unwrap();
        assert_eq!(volumes.len(), 1);
        let volume = &volumes[0];
        assert_eq!(volume["name"].as_str(), Some("postgres-ca"));
        let projection = &volume["secret"];
        assert_eq!(projection["secretName"].as_str(), Some("forge-web-secrets"));
        assert_eq!(projection["optional"].as_bool(), Some(true));
        let items = projection["items"].as_sequence().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["key"].as_str(), Some("POSTGRES_CA_PEM"));
        assert_eq!(items[0]["path"].as_str(), Some("ca.pem"));

        let container = &spec["containers"][0];
        let mounts = container["volumeMounts"].as_sequence().unwrap();
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0]["name"], volume["name"]);
        assert_eq!(
            mounts[0]["mountPath"].as_str(),
            Some("/run/forge-postgres-ca")
        );
        assert_eq!(mounts[0]["readOnly"].as_bool(), Some(true));
        assert!(container.get("envFrom").is_none());
        let secret_keys: Vec<_> = container["env"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(|entry| {
                entry
                    .get("valueFrom")?
                    .get("secretKeyRef")?
                    .get("key")?
                    .as_str()
            })
            .collect();
        assert_eq!(secret_keys, keys);

        for &key in keys {
            let secret = &env(container, key)["valueFrom"]["secretKeyRef"];
            assert_eq!(secret["name"].as_str(), Some("forge-web-secrets"));
            assert_eq!(secret["key"].as_str(), Some(key));
        }
    }
    assert!(!k8s.build_migration_job().unwrap().contains("JWT_SECRET"));
}

#[test]
fn builders_reject_invalid_ports_names_tags_images_and_probe_paths() {
    for name in [
        "",
        "forge\n  injected",
        "-forge",
        "forge:$PORT",
        "postgres",
        "redis",
    ] {
        assert!(DockerComposeBuilder::new()
            .app_service(name, 8080)
            .forge_starter(false, false)
            .build()
            .is_err());
    }
    assert!(DockerComposeBuilder::new()
        .forge_starter(false, false)
        .build()
        .is_err());
    assert!(DockerComposeBuilder::new()
        .app_service("forge", 0)
        .build()
        .is_err());
    for tag in ["", "${SECRET}", "16\n  image: other", "../path", "16:other"] {
        assert!(compose()
            .postgres_service(tag)
            .forge_starter(false, false)
            .build()
            .is_err());
    }
    for name in ["", "web\n---", "upperCase", "1web", "web/name"] {
        assert!(KubernetesBuilder::new(name, "test:1")
            .forge_starter(false, false)
            .build_deployment()
            .is_err());
    }
    assert!(KubernetesBuilder::new("web", "test:1")
        .namespace("a: b")
        .build_service()
        .is_err());
    assert!(KubernetesBuilder::new("web", "test:1")
        .port(0)
        .build_service()
        .is_err());
    assert!(KubernetesBuilder::new("web", "test\nkind: Secret")
        .build_deployment()
        .is_err());
    assert!(KubernetesBuilder::new("web", "test:1")
        .readiness_path("/ready\n  user: root")
        .build_deployment()
        .is_err());
}

#[test]
fn legacy_kubernetes_quotes_scalar_like_names_and_probe_paths() {
    let builder = KubernetesBuilder::new("true", "test:1")
        .namespace("01")
        .liveness_path("/health:");
    let deployment = yaml(&builder.build_deployment().unwrap());
    assert_eq!(deployment["metadata"]["name"].as_str(), Some("true"));
    assert_eq!(deployment["metadata"]["namespace"].as_str(), Some("01"));
    assert_eq!(
        deployment["spec"]["template"]["spec"]["containers"][0]["livenessProbe"]["httpGet"]["path"]
            .as_str(),
        Some("/health:")
    );
    let service = yaml(&builder.build_service().unwrap());
    assert_eq!(service["spec"]["type"].as_str(), Some("LoadBalancer"));
}

#[test]
#[ignore = "set RF_DEPLOY_COMPOSE_BIN to a standalone Docker Compose v2+ executable"]
fn docker_compose_config_validates_starters_offline_required() {
    use std::{
        fs,
        path::PathBuf,
        process::Command,
        time::{SystemTime, UNIX_EPOCH},
    };

    let bin = PathBuf::from(
        std::env::var_os("RF_DEPLOY_COMPOSE_BIN").expect("set RF_DEPLOY_COMPOSE_BIN"),
    );
    assert!(bin.is_absolute());
    let path = std::env::temp_dir().join(format!(
        "rf deploy {} {}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&path).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(path.clone());
    let context = path.join("RustForge Übersicht checkout");
    fs::create_dir(&context).unwrap();
    fs::write(path.join("empty.env"), "").unwrap();

    let command = || {
        let mut cmd = Command::new(&bin);
        cmd.env_clear()
            .env("HOME", &path)
            .env("DOCKER_CONFIG", path.join("docker-config"))
            .env(
                "DOCKER_HOST",
                format!("unix://{}/unavailable.sock", path.display()),
            )
            .current_dir(&path)
            .args([
                "--env-file",
                "empty.env",
                "-p",
                "rf-deploy-test",
                "-f",
                "compose.yaml",
                "config",
            ]);
        cmd
    };

    fs::write(
        path.join("compose.yaml"),
        compose().forge_starter(false, false).build().unwrap(),
    )
    .unwrap();
    let output = command().arg("--quiet").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    fs::write(
        path.join("compose.yaml"),
        compose()
            .forge_starter(true, true)
            .postgres_service("16-alpine")
            .redis_service()
            .build()
            .unwrap(),
    )
    .unwrap();
    let missing = command()
        .env("POSTGRES_PASSWORD", "synthetic")
        .env(
            "DATABASE_URL",
            "postgres://forge:synthetic@postgres:5432/app",
        )
        .env("RUSTFORGE_PATH", &context)
        .arg("--quiet")
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("JWT_SECRET"));

    let database_url =
        "postgres://forge:fixture-only@localhost/app?host=/run/forge-postgres&sslmode=disable";
    let output = command()
        .env("POSTGRES_PASSWORD", "fixture-only")
        .env("DATABASE_URL", "stale-external-url")
        .env("RUSTFORGE_PATH", &context)
        .env("JWT_SECRET", hex::encode(rand::random::<[u8; 32]>()))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let resolved = yaml(std::str::from_utf8(&output.stdout).unwrap());
    let app = &resolved["services"]["forge-web"];
    let migrate = &resolved["services"]["forge-web-migrate"];
    assert_eq!(
        app["environment"]["DATABASE_URL"].as_str(),
        Some(database_url)
    );
    assert_eq!(
        app["environment"]["DATABASE_URL"],
        migrate["environment"]["DATABASE_URL"]
    );
    assert_eq!(
        app["build"]["additional_contexts"]["rustforge"].as_str(),
        context.to_str()
    );
    assert_eq!(app["ports"][0]["host_ip"].as_str(), Some("127.0.0.1"));
    assert!(resolved["services"]["postgres"].get("ports").is_none());

    fs::write(
        path.join("compose.yaml"),
        compose()
            .forge_starter(true, true)
            .postgres_service("18-trixie")
            .redis_service()
            .build()
            .unwrap(),
    )
    .unwrap();
    let output = command()
        .env("POSTGRES_PASSWORD", "fixture-only")
        .env("RUSTFORGE_PATH", &context)
        .env("JWT_SECRET", hex::encode(rand::random::<[u8; 32]>()))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let resolved = yaml(std::str::from_utf8(&output.stdout).unwrap());
    let services = &resolved["services"];
    assert_eq!(
        services["postgres-cert"]["network_mode"].as_str(),
        Some("none")
    );
    assert_eq!(
        services["forge-web"]["environment"]["DATABASE_URL"].as_str(),
        Some("postgres://forge:fixture-only@postgres:5432/app?sslmode=verify-full&sslrootcert=/run/forge-postgres-ca/ca.pem")
    );
    assert_eq!(services["redis"]["network_mode"].as_str(), Some("none"));

    for version in ["16-alpine", "18-trixie"] {
        fs::write(
            path.join("compose.yaml"),
            compose()
                .postgres_service(version)
                .redis_service()
                .build()
                .unwrap(),
        )
        .unwrap();
        let output = command()
            .env("POSTGRES_PASSWORD", "fixture-only")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let resolved = yaml(std::str::from_utf8(&output.stdout).unwrap());
        let services = &resolved["services"];
        assert!(services.get("forge-web-migrate").is_none());
        let env = &services["forge-web"]["environment"];
        assert_eq!(
            env["REDIS_URL"].as_str(),
            Some("redis+unix:///run/forge-redis/redis.sock")
        );
        let db = env["DATABASE_URL"].as_str().unwrap();
        assert!(db.starts_with("postgres://forge:fixture-only@"));
        assert!(db.contains(if version == "18-trixie" {
            "sslmode=verify-full"
        } else {
            "host=/run/forge-postgres&sslmode=disable"
        }));
    }
}

#[test]
fn generic_compose_uses_scoped_unix_sockets_for_legacy_postgres_and_redis() {
    let manifest = yaml(
        &compose()
            .postgres_service("16-alpine")
            .redis_service()
            .app_service("unrelated", 8081)
            .build()
            .unwrap(),
    );
    let services = &manifest["services"];
    let app = &services["forge-web"];
    assert!(app.get("command").is_none());
    assert!(app.get("entrypoint").is_none());
    assert!(app["environment"].get("APP_ENV").is_none());
    assert!(services.get("forge-web-migrate").is_none());
    assert!(app["environment"]["DATABASE_URL"]
        .as_str()
        .unwrap()
        .ends_with("?host=/run/forge-postgres&sslmode=disable"));
    assert_eq!(
        app["environment"]["REDIS_URL"].as_str(),
        Some("redis+unix:///run/forge-redis/redis.sock")
    );
    assert_eq!(
        app["volumes"][0].as_str(),
        Some("postgres_socket:/run/forge-postgres:ro")
    );
    assert_eq!(
        app["volumes"][1].as_str(),
        Some("redis_socket:/run/forge-redis:ro")
    );
    assert_eq!(services["postgres"]["network_mode"].as_str(), Some("none"));
    assert_eq!(
        services["postgres"]["command"][2].as_str(),
        Some("listen_addresses=")
    );
    assert_eq!(services["redis"]["network_mode"].as_str(), Some("none"));
    assert!(services["redis"]["entrypoint"][2]
        .as_str()
        .unwrap()
        .contains("--port 0"));
    let unrelated = &services["unrelated"];
    assert!(unrelated["environment"].get("DATABASE_URL").is_none());
    assert!(unrelated["environment"].get("REDIS_URL").is_none());
    assert!(unrelated.get("volumes").is_none());
    assert!(unrelated.get("depends_on").is_none());
}

#[test]
fn generic_compose_uses_authenticated_pure_mlkem_for_postgres_18() {
    let manifest = yaml(&compose().postgres_service("18-trixie").build().unwrap());
    let services = &manifest["services"];
    let app = &services["forge-web"];
    assert!(app["environment"]["DATABASE_URL"]
        .as_str()
        .unwrap()
        .ends_with("?sslmode=verify-full&sslrootcert=/run/forge-postgres-ca/ca.pem"));
    assert_eq!(
        app["volumes"][0].as_str(),
        Some("postgres_ca:/run/forge-postgres-ca:ro")
    );
    assert!(app.get("command").is_none());
    assert!(services.get("forge-web-migrate").is_none());
    let postgres = &services["postgres"];
    assert!(postgres.get("ports").is_none());
    assert_eq!(postgres["networks"][0].as_str(), Some("data"));
    assert_eq!(
        manifest["networks"]["data"]["internal"].as_bool(),
        Some(true)
    );
    let command = postgres["command"].as_sequence().unwrap();
    for argument in [
        "ssl=on",
        "ssl_groups=MLKEM768",
        "ssl_min_protocol_version=TLSv1.3",
    ] {
        assert!(command.iter().any(|value| value.as_str() == Some(argument)));
    }
    assert_eq!(
        services["postgres-cert"]["network_mode"].as_str(),
        Some("none")
    );
}
