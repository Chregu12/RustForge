use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn forge(dir: &Path) -> Command {
    let exe =
        std::env::var_os("RF_FORGE_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_forge").into());
    let mut cmd = Command::new(exe);
    cmd.current_dir(dir);
    cmd
}

fn success(out: Output) {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn project(base: &Path, local: bool) -> PathBuf {
    let mut cmd = forge(base);
    cmd.args(["new", "demo_site"]);
    if local {
        let framework = base.join("Framework Zürich");
        fs::create_dir_all(framework.join("crates/rf")).unwrap();
        fs::write(framework.join("crates/rf/Cargo.toml"), "[package]\n").unwrap();
        for name in [
            "sqlx-core",
            "sqlx-postgres",
            "sqlx-mysql",
            "mongodb",
            "tiberius",
        ] {
            let package = framework.join("vendor").join(name);
            fs::create_dir_all(&package).unwrap();
            fs::write(package.join("Cargo.toml"), "[package]\n").unwrap();
        }
        cmd.args(["--template", "api", "--framework-path"])
            .arg(framework);
    } else {
        cmd.arg("--legacy");
    }
    success(cmd.output().unwrap());
    base.join("demo_site")
}

fn generate(dir: &Path, args: &[&str]) -> Output {
    forge(dir)
        .args(["deploy", "generate"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn deploy_uses_the_real_binary_and_an_independent_service_name() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = project(tmp.path(), true);
    let manifest = fs::read(dir.join("Cargo.toml")).unwrap();
    success(generate(
        &dir,
        &[
            "public-api",
            "--port",
            "8088",
            "--with-postgres",
            "18-trixie",
            "--with-redis",
            "--kubernetes",
            "--image",
            "example.test/demo:v1",
            "--readiness-path",
            "/ready",
        ],
    ));
    let read = |file: &str| fs::read_to_string(dir.join(file)).unwrap();
    let image = read("Dockerfile");
    let compose = read("docker-compose.yml");
    let deployment = read("k8s/deployment.yaml");
    let job = read("k8s/migrate.yaml");
    assert_eq!(fs::read(dir.join("Cargo.toml")).unwrap(), manifest);
    assert!(image.contains("--bin demo_site"));
    assert!(image.contains("/build/target/release/demo_site "));
    assert!(image.contains("USER 10001:10001"));
    assert!(image.contains("EXPOSE 8088"));
    assert!(image.contains("FROM scratch AS rustforge"));
    assert!(!image.contains("Framework Zürich"));
    assert!(image.contains("/opt/rustforge/extensions/rf-scheduler"));
    let manifest: toml::Value = toml::from_str(std::str::from_utf8(&manifest).unwrap()).unwrap();
    assert!(manifest["dependencies"]["rf"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .any(|feature| feature.as_str() == Some("sqlite")));
    let scheduler = manifest["dependencies"]["rf-scheduler"]["path"]
        .as_str()
        .unwrap();
    assert!(Path::new(scheduler).ends_with(Path::new("extensions").join("rf-scheduler")));
    assert!(read("Dockerfile.dockerignore").starts_with("**\n!Cargo.toml\n"));
    for needle in [
        "public-api-migrate",
        "JWT_SECRET",
        "RUSTFORGE_PATH",
        "POSTGRES_PASSWORD",
        "postgres-cert",
        "sslmode=verify-full",
        "ssl_groups=MLKEM768",
        "redis+unix:///run/forge-redis/redis.sock",
        "redis:7",
        "127.0.0.1:8088:8088",
        "127.0.0.1:8088/ready",
    ] {
        assert!(compose.contains(needle), "missing {needle} in {compose}");
    }
    assert!(!compose.contains("postgres:postgres"));
    assert!(deployment.contains("public-api-secrets") && deployment.contains("JWT_SECRET"));
    assert!(deployment.contains("example.test/demo:v1"));
    assert!(deployment.contains("/ready"));
    assert!(job.contains("--forge-migrate") && job.contains("DATABASE_URL"));
    assert!(!job.contains("JWT_SECRET"));
    assert!(read("k8s/service.yaml").contains("ClusterIP"));
    assert!(!generate(&dir, &[]).status.success());
    assert_eq!(read("Dockerfile"), image);
}

#[cfg(unix)]
#[test]
fn generated_dockerfile_relocates_every_transport_patch() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = project(tmp.path(), true);
    success(generate(&dir, &[]));
    let dockerfile = fs::read_to_string(dir.join("Dockerfile")).unwrap();
    let (_, rewrite) = dockerfile.split_once("\nRUN sed -E ").unwrap();
    let (rewrite, _) = rewrite.split_once("\nARG CARGO_BUILD_JOBS=").unwrap();

    let image = tempfile::tempdir().unwrap();
    fs::copy(dir.join("Cargo.toml"), image.path().join("Cargo.toml")).unwrap();
    success(
        Command::new("sh")
            .current_dir(image.path())
            .args(["-ec", &format!("sed -E {rewrite}")])
            .output()
            .unwrap(),
    );
    let manifest = fs::read_to_string(image.path().join("Cargo.toml"))
        .unwrap()
        .parse::<toml::Value>()
        .unwrap();
    let patches = manifest["patch"]["crates-io"].as_table().unwrap();
    assert_eq!(patches.len(), 5);
    for name in [
        "sqlx-core",
        "sqlx-postgres",
        "sqlx-mysql",
        "mongodb",
        "tiberius",
    ] {
        assert_eq!(
            patches[name]["path"].as_str().unwrap(),
            format!("/opt/rustforge/vendor/{name}")
        );
    }
}

#[test]
fn default_starter_needs_no_external_source_or_api_secret() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = project(tmp.path(), false);
    success(generate(&dir, &["--kubernetes"]));
    let compose = fs::read_to_string(dir.join("docker-compose.yml")).unwrap();
    assert!(compose.contains("demo-site-migrate") && compose.contains("sqlite:"));
    assert!(!compose.contains("RUSTFORGE_PATH") && !compose.contains("JWT_SECRET"));
    let deployment = fs::read_to_string(dir.join("k8s/deployment.yaml")).unwrap();
    assert!(deployment.contains("PersistentVolumeClaim") && deployment.contains("initContainers"));
    assert!(!dir.join("k8s/migrate.yaml").exists());
    assert!(!fs::read_to_string(dir.join("Dockerfile"))
        .unwrap()
        .contains("FROM scratch"));
}

#[test]
fn existing_destinations_and_bad_arguments_leave_no_partial_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = project(tmp.path(), true);
    for args in [
        &["--port", "0"][..],
        &["--postgres", "16\nextra"][..],
        &["--name", "bad\nenv"][..],
        &["another", "--name", "other"][..],
        &["--readiness-path", "/ready\nRUN echo bad"][..],
        &["--kubernetes", "--image", "bad name"][..],
    ] {
        assert!(!generate(&dir, args).status.success(), "{args:?}");
        assert!(!dir.join("Dockerfile").exists());
        assert!(!dir.join("k8s").exists());
    }
    fs::create_dir(dir.join("k8s")).unwrap();
    fs::write(dir.join("k8s/service.yaml"), "custom").unwrap();
    assert!(!generate(&dir, &["--kubernetes"]).status.success());
    assert!(!dir.join("Dockerfile").exists());
    assert!(!dir.join("docker-compose.yml").exists());
    assert!(!dir.join("k8s/deployment.yaml").exists());
    assert_eq!(
        fs::read_to_string(dir.join("k8s/service.yaml")).unwrap(),
        "custom"
    );
    success(generate(
        &dir,
        &["--name", "demo", "--postgres", "16", "--redis"],
    ));
}

#[cfg(unix)]
#[test]
fn deployment_rejects_a_linked_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = project(tmp.path(), false);
    std::os::unix::fs::symlink(tmp.path(), dir.join("k8s")).unwrap();
    assert!(!generate(&dir, &["--kubernetes"]).status.success());
    assert!(!tmp.path().join("deployment.yaml").exists());
    assert!(!dir.join("Dockerfile").exists());
}

#[test]
fn generic_project_receives_secure_compose_database_configuration() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"generic_project\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let output = generate(
        dir.path(),
        &["--with-postgres", "18-trixie", "--with-redis"],
    );
    let message = String::from_utf8(output.stdout.clone()).unwrap();
    success(output);
    assert!(message.contains("Supply POSTGRES_PASSWORD as a random URL-safe secret"));
    assert!(!message.contains("matching DATABASE_URL"));
    let compose = fs::read_to_string(dir.path().join("docker-compose.yml")).unwrap();
    assert!(compose.contains("ssl_groups=MLKEM768"));
    assert!(compose.contains("sslmode=verify-full"));
    assert!(compose.contains("redis+unix:///run/forge-redis/redis.sock"));
    assert!(!compose.contains("--forge-migrate"));
}
