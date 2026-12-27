use std::process::Command;

fn app(env: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_reference-app"));
    command
        .env("APP_ENV", env)
        .env("HOST", "127.0.0.1")
        .env("PORT", "0")
        .env("RUST_LOG", "info")
        .env_remove("SMTP_HOST")
        .env_remove("SMTP_PORT")
        .env_remove("SMTP_USER")
        .env_remove("SMTP_PASS")
        .env_remove("MAIL_FROM")
        .env_remove("SMTP_CA_FILE")
        .env_remove("SMTP_PASS_FILE")
        .env_remove("SMTP_ENCRYPTION")
        .env_remove("JWT_SECRET_FILE")
        .env_remove("DATABASE_URL_FILE")
        .env_remove("RF_TLS_KEY_FILE")
        .env_remove("RF_TLS_CERT_FILE")
        .env_remove("RF_STORAGE_DISK")
        .env_remove("RF_STORAGE_ROOT")
        .env_remove("S3_ENDPOINT")
        .env_remove("S3_PATH_STYLE")
        .env_remove("S3_REGION")
        .env_remove("S3_BUCKET")
        .env_remove("S3_ACCESS_KEY_ID")
        .env_remove("S3_SECRET_ACCESS_KEY")
        .env_remove("RF_QUEUE_WORKER")
        .env_remove("RF_POSTS_REDIS_URL")
        .env_remove("JWT_SECRET")
        .env_remove("DATABASE_URL");
    command
}

#[test]
fn invalid_storage_configuration_never_falls_back_to_local_files() {
    for (key, value, expected) in [
        ("RF_STORAGE_DISK", "unknown", "RF_STORAGE_DISK must be"),
        #[cfg(not(feature = "s3"))]
        ("RF_STORAGE_DISK", "s3", "requires the s3 feature"),
        #[cfg(all(feature = "s3", feature = "sqlite"))]
        ("S3_BUCKET", "", "set S3_BUCKET"),
        #[cfg(all(feature = "s3", feature = "sqlite"))]
        ("S3_PATH_STYLE", "on", "S3_PATH_STYLE must be"),
        #[cfg(all(feature = "s3", feature = "sqlite"))]
        ("S3_ENDPOINT", "invalid", "invalid S3 storage configuration"),
    ] {
        let output = app("development")
            .env("RF_STORAGE_DISK", "s3")
            .env("S3_BUCKET", "disposable")
            .env("S3_REGION", "us-east-1")
            .env("S3_ACCESS_KEY_ID", "fixture-access")
            .env("S3_SECRET_ACCESS_KEY", "fixture-credential")
            .env(key, value)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !output.status.success() && stderr.contains(expected),
            "{stderr}"
        );
        for credential in ["fixture-access", "fixture-credential"] {
            assert!(!stderr.contains(credential) && !stdout.contains(credential));
        }
    }
}

#[test]
fn invalid_postgres_configuration_stops_startup_without_exposing_credentials() {
    for scheme in ["postgres", "postgresql"] {
        let password = "reference-app-secret-canary";
        let output = app("development")
            .env(
                "DATABASE_URL",
                format!("{scheme}://user:{password}@localhost:not-a-port/database"),
            )
            .output()
            .expect("start the reference app");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(
            stderr.contains("Could not connect to DATABASE_URL"),
            "{scheme} startup error: {stderr}"
        );
        assert!(!stdout.contains(password) && !stderr.contains(password));
    }
}

#[test]
fn production_requires_its_own_jwt_secret() {
    for secret in [
        None,
        Some(""),
        Some("short"),
        Some("short                              "),
        Some("rustforge-reference-app-jwt-secret-key-32ch!!"),
        Some("REPLACE_WITH_RANDOM_32_CHAR_HEX_SECRET"),
    ] {
        let mut command = app("production");
        command.env("DATABASE_URL", "postgres://localhost/db");
        if let Some(secret) = secret {
            command.env("JWT_SECRET", secret);
        }
        let output = command.output().expect("start the reference app");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(
            stderr.contains(if secret == Some("") {
                "JWT_SECRET must not be empty"
            } else {
                "production requires JWT_SECRET generated"
            }),
            "{stderr}"
        );
    }
}

#[cfg(feature = "sqlite")]
#[test]
fn production_requires_persistent_storage() {
    for database in [
        None,
        Some(""),
        Some("default"),
        Some(":memory:"),
        Some("file::memory:?cache=shared"),
        Some("file:example?mode=memory&cache=shared"),
    ] {
        let mut command = app("production");
        command.env("JWT_SECRET", "test-value-for-reference-app-only-123");
        if let Some(database) = database {
            command.env("DATABASE_URL", database);
        }
        let output = command.output().expect("start the reference app");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(
            stderr.contains(if database == Some("") {
                "DATABASE_URL must not be empty"
            } else {
                "production requires a PostgreSQL DATABASE_URL"
            }),
            "{database:?}: {stderr}"
        );
    }
}

#[cfg(not(feature = "sqlite"))]
#[test]
fn postgres_only_build_refuses_implicit_and_explicit_sqlite() {
    for value in [
        None,
        Some(""),
        Some("default"),
        Some(":memory:"),
        Some("file::memory:"),
    ] {
        let mut command = app("development");
        if let Some(url) = value {
            command.env("DATABASE_URL", url);
        }
        let output = command.output().unwrap();
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(
            message.contains(if value == Some("") {
                "DATABASE_URL must not be empty"
            } else {
                "requires a PostgreSQL DATABASE_URL"
            }),
            "{message}"
        );
    }
}

#[cfg(feature = "sqlite")]
#[test]
fn invalid_worker_and_mail_options_stop_startup() {
    for (name, value, expected) in [
        ("RF_QUEUE_WORKER", "no", "RF_QUEUE_WORKER must be"),
        ("RF_QUEUE_WORKER", "false", "persistent database"),
        ("SMTP_PORT", "0", "SMTP_PORT must be"),
        ("SMTP_PORT", "not-a-port", "Invalid SMTP_PORT"),
        ("SMTP_HOST", "", "SMTP_HOST must not be empty"),
        ("SMTP_USER", "only-username", "SMTP_HOST requires SMTP_PASS"),
        ("SMTP_PASS", "only-password", "SMTP_HOST requires SMTP_USER"),
        ("MAIL_FROM", "bad-sender", "Invalid MAIL_FROM mailbox"),
        ("SMTP_CA_FILE", "", "SMTP_CA_FILE must not be empty"),
    ] {
        let mut command = app("development");
        if name == "MAIL_FROM" {
            command
                .env("SMTP_USER", "tester")
                .env("SMTP_PASS", "example");
        }
        let output = command
            .env("SMTP_HOST", "localhost")
            .env(name, value)
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && error.contains(expected),
            "{error}"
        );
    }
}
