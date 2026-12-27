use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    time::Duration,
};

fn checked(command: &mut Command) -> Output {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?} failed ({}):\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout),
    );
    output
}

fn forge(cwd: &Path) -> Command {
    // Native Cargo runs use the embedded binary path. A cross-test runner can
    // supply the path of the same artifact after copying it to the test host.
    let executable =
        std::env::var_os("RF_FORGE_TEST_BIN").unwrap_or_else(|| env!("CARGO_BIN_EXE_forge").into());
    let mut command = Command::new(executable);
    command.current_dir(cwd).env_remove("RF_FRAMEWORK_PATH");
    command
}

fn framework_checkout() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

#[test]
fn forge_new_api_emits_a_standalone_workspace_and_real_http_tests() {
    let first = tempfile::Builder::new()
        .prefix("first forge workspace ")
        .tempdir()
        .unwrap();
    let second = tempfile::Builder::new()
        .prefix("second forge workspace ")
        .tempdir()
        .unwrap();
    checked(forge(first.path()).args(["new", "travel-api", "--template", "api", "--legacy"]));
    let app = second.path().join("travel-api");
    fs::rename(first.path().join("travel-api"), &app).unwrap();

    let manifest: toml::Value = fs::read_to_string(app.join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(manifest["package"]["name"].as_str(), Some("travel-api"));
    assert!(manifest.get("workspace").is_some());
    assert!(manifest["dependencies"]["rf"].get("git").is_some());
    assert!(manifest["dependencies"]["rf"].get("path").is_none());
    assert_eq!(
        manifest["package"]["metadata"]["rustforge"]["migration-runner"].as_integer(),
        Some(1)
    );
    assert_eq!(
        manifest["package"]["metadata"]["rustforge"]["console-runner"].as_integer(),
        Some(1)
    );
    assert!(!fs::read_to_string(app.join("src/main.rs"))
        .unwrap()
        .contains("rf::Application"));

    let tests = fs::read_to_string(app.join("tests/http.rs")).unwrap();
    assert!(tests.contains("Request::post(\"/api/posts\")"));
    assert!(tests.contains("StatusCode::CREATED"));
    let readme = fs::read_to_string(app.join("README.md")).unwrap();
    assert!(readme.contains("PATCH /api/posts/1") && readme.contains("v1.0.0-rc.2"));
    assert!(!readme.contains("@QUEUE_USAGE@"));
    assert!(manifest["package"]["metadata"]["rustforge"]
        .get("schedule-runner")
        .is_none());
    let schedule = forge(&app).arg("schedule:list").output().unwrap();
    assert!(!schedule.status.success());
    assert!(String::from_utf8_lossy(&schedule.stderr).contains("no Forge schedule runner"));

    assert!(app
        .join("src/migrations/20000101000000_create_posts_table/up.postgres.sql")
        .is_file());
    assert!(app
        .join("src/migrations/20000101000000_create_posts_table/up.sql")
        .is_file());
    assert!(app.join("src/controllers/posts.rs").is_file());

    checked(forge(&app).args(["make", "model", "BookNote", "--migration"]));
    checked(forge(&app).args(["make", "controller", "BookNoteController", "--api"]));
    checked(forge(&app).args(["make", "test", "StarterHealth"]));
    let model = fs::read_to_string(app.join("src/models/mod.rs")).unwrap();
    assert!(model.contains("pub use book_note::BookNote;"));
    let model = fs::read_to_string(app.join("src/models/book_note.rs")).unwrap();
    assert!(model.contains("pub created_at: time::OffsetDateTime"));
    assert!(model.contains("created_at: time::OffsetDateTime::UNIX_EPOCH"));
    assert!(manifest["dependencies"]["sea-orm"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .any(|feature| feature.as_str() == Some("with-time")));
    assert!(app
        .join("src/controllers/book_note_controller.rs")
        .is_file());
    assert!(fs::read_to_string(app.join("tests/starter_health.rs"))
        .unwrap()
        .contains("StatusCode::OK"));
}

#[test]
fn operational_commands_require_an_opted_in_project() {
    let scratch = tempfile::tempdir().unwrap();
    checked(forge(scratch.path()).args(["new", "legacy-app", "--legacy"]));
    let app = scratch.path().join("legacy-app");
    let manifest = app.join("Cargo.toml");
    let legacy = fs::read_to_string(&manifest)
        .unwrap()
        .replace("console-runner = 1", "console-runner = 0");
    fs::write(manifest, legacy).unwrap();
    for args in [
        ["config", "cache"],
        ["route", "list"],
        ["queue", "work"],
        ["cache", "clear"],
        ["optimize", "--clear"],
    ] {
        let result = forge(&app)
            .args(args)
            .env("CARGO", "this-must-never-be-called")
            .output()
            .unwrap();
        assert!(!result.status.success());
        let message = String::from_utf8_lossy(&result.stderr);
        assert!(
            message.contains("no Forge console runner"),
            "{args:?} {message}"
        );
    }
    assert!(!app.join("bootstrap").exists());
    assert!(!app.join("storage").exists());
}

#[test]
fn forge_new_does_not_pick_up_an_unrelated_starter_directory() {
    let scratch = tempfile::tempdir().unwrap();
    let ambient = scratch.path().join("rustforge-starter");
    fs::create_dir(&ambient).unwrap();
    fs::write(ambient.join("Cargo.toml"), "this is not a manifest").unwrap();

    checked(forge(scratch.path()).args(["new", "portable-web"]));
    let app = scratch.path().join("portable-web");
    assert!(app.join("src/main.rs").is_file());
    assert!(!app.join("src/controllers/posts.rs").exists());
    let manifest: toml::Value = fs::read_to_string(app.join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(manifest["package"]["name"].as_str(), Some("portable-web"));
    assert!(manifest["dependencies"]["rf"].get("git").is_none());
    for name in [
        "sqlx-core",
        "sqlx-postgres",
        "sqlx-mysql",
        "mongodb",
        "tiberius",
    ] {
        let location = manifest["patch"]["crates-io"][name]["path"]
            .as_str()
            .unwrap();
        assert!(Path::new(location).ends_with(Path::new("vendor").join(name)));
    }
}

#[test]
fn generators_reject_portably_reserved_source_filenames() {
    let scratch = tempfile::tempdir().unwrap();
    checked(forge(scratch.path()).args(["new", "portable"]));
    let app = scratch.path().join("portable");

    for args in [
        ["make", "model", "Con"],
        ["make", "test", "Nul"],
        ["make", "command", "Prn"],
    ] {
        let output = forge(&app).args(args).output().unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("reserved Windows filename"),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr),
        );
    }
}

struct Server(Child);

impl Server {
    fn launch(executable: &Path, app: &Path) -> (Self, String) {
        let child = Command::new(executable)
            .current_dir(app)
            .env("APP_ENV", "testing")
            .env_remove("JWT_SECRET")
            .env("HOST", "127.0.0.1")
            .env("PORT", "0")
            .env(
                "DATABASE_URL",
                "sqlite://database/new-project-test.sqlite?mode=rwc",
            )
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut server = Self(child);
        let stdout = server.0.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(address) = line.strip_prefix("Listening on http://") {
                    let _ = send.send(address.to_owned());
                    break;
                }
            }
        });
        let address = receive.recv_timeout(Duration::from_secs(10)).unwrap();
        (server, address)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn request(
    address: &str,
    method: &str,
    path: &str,
    body: &str,
    status: u16,
) -> reqwest::blocking::Response {
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .request(method.parse().unwrap(), format!("http://{address}{path}"))
        .header("content-type", "application/json")
        .body(body.to_owned())
        .send()
        .unwrap();
    assert_eq!(response.status().as_u16(), status, "{method} {path}");
    response
}

fn local_json_api_starter(scratch: &Path) -> PathBuf {
    checked(
        forge(scratch)
            .args([
                "new",
                "resource-api",
                "--template",
                "api",
                "--framework-path",
            ])
            .arg(framework_checkout()),
    );
    scratch.join("resource-api")
}

#[test]
fn json_api_generator_validates_input_and_preserves_existing_files() {
    let temp = tempfile::tempdir().unwrap();
    let app = local_json_api_starter(temp.path());
    let manifest = app.join("Cargo.toml");
    let index = app.join("src/resources/mod.rs");
    let original = fs::read(&manifest).unwrap();
    let untouched_index = fs::read(&index).unwrap();
    for name in ["../Hidden", "7Things", "Resource", "!!!"] {
        let output = forge(&app)
            .args(["make:resource", name, "--json-api"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{name}");
    }
    assert_eq!(fs::read(&manifest).unwrap(), original);
    assert_eq!(fs::read(&index).unwrap(), untouched_index);

    let resource = app.join("src/resources/reading_note_resource.rs");
    let collection = app.join("src/resources/reading_note_collection.rs");
    fs::write(&collection, "// user-owned collection\n").unwrap();
    let command = [
        "make:resource",
        "reading-note-resource",
        "--json-api",
        "--collection",
    ];
    assert!(!forge(&app).args(command).output().unwrap().status.success());
    assert_eq!(fs::read(&manifest).unwrap(), original);
    assert_eq!(fs::read(&index).unwrap(), untouched_index);
    assert!(!resource.exists());
    assert_eq!(
        fs::read_to_string(&collection).unwrap(),
        "// user-owned collection\n"
    );
    fs::remove_file(&collection).unwrap();
    let directory_resource = resource.with_extension("");
    fs::create_dir(&directory_resource).unwrap();
    let directory_module = directory_resource.join("mod.rs");
    fs::write(&directory_module, "// directory-based resource").unwrap();
    assert!(!forge(&app).args(command).output().unwrap().status.success());
    assert!(!resource.exists());
    assert_eq!(fs::read(&manifest).unwrap(), original);
    assert_eq!(
        fs::read_to_string(&directory_module).unwrap(),
        "// directory-based resource"
    );
    fs::remove_dir_all(directory_resource).unwrap();

    checked(forge(&app).args(command));
    let project_manifest = fs::read_to_string(&manifest).unwrap();
    assert!(project_manifest.as_bytes().starts_with(&original));
    let parsed: toml::Value = project_manifest.parse().unwrap();
    let configured = parsed["dependencies"]["rf-api-resources"]["path"]
        .as_str()
        .unwrap();
    assert_eq!(
        Path::new(configured).canonicalize().unwrap(),
        framework_checkout()
            .join("extensions/rf-api-resources")
            .canonicalize()
            .unwrap(),
    );
    assert!(fs::read_to_string(&index)
        .unwrap()
        .contains("pub use reading_note_resource::ReadingNoteResource;"));
    assert!(fs::read_to_string(&index)
        .unwrap()
        .contains("pub use reading_note_collection::ReadingNoteCollection;"));

    fs::write(&resource, "// application changes\n").unwrap();
    let before: Vec<_> = [&manifest, &index, &resource, &collection]
        .iter()
        .map(|path| fs::read(path).unwrap())
        .collect();
    assert!(!forge(&app).args(command).output().unwrap().status.success());
    for (path, bytes) in [&manifest, &index, &resource, &collection]
        .iter()
        .zip(before)
    {
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
    checked(forge(&app).args(["make:resource", "Author", "--json-api"]));
    assert_eq!(fs::read_to_string(&manifest).unwrap(), project_manifest);
}

#[test]
fn json_api_generator_requires_a_local_framework_or_existing_dependency() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("Cargo.toml");
    fs::create_dir(temp.path().join("src")).unwrap();
    let original = "[dependencies]\nrf = { git = \"https://example.test/rf\" }\n";
    fs::write(&path, original).unwrap();
    let rejected = forge(temp.path())
        .args(["make:resource", "ReadingNote", "--json-api"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("--framework-path"));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    assert!(!temp.path().join("src/resources").exists());

    let with_resources = format!(
        "{original}# Application-owned dependency\nrf-api-resources = {{ workspace = true }}\n"
    );
    fs::write(&path, &with_resources).unwrap();
    let flat_index = temp.path().join("src/resources.rs");
    fs::write(&flat_index, "// application-owned module").unwrap();
    checked(forge(temp.path()).args(["make:resource", "ReadingNote", "--json-api"]));
    assert_eq!(fs::read_to_string(path).unwrap(), with_resources);
    let module = fs::read_to_string(flat_index).unwrap();
    assert!(module.starts_with("// application-owned module\n"));
    assert!(module.contains("pub mod reading_note_resource;"));
    assert!(!temp.path().join("src/resources/mod.rs").exists());
}

#[test]
#[ignore = "builds a relocated starter and checks the generated JSON:API resource over loopback TCP"]
fn relocated_json_api_resource_serves_sparse_fields_and_includes() {
    let generator = tempfile::Builder::new()
        .prefix("forge resource generator ")
        .tempdir()
        .unwrap();
    let consumer = tempfile::Builder::new()
        .prefix("forge resource consumer ")
        .tempdir()
        .unwrap();
    let app = consumer.path().join("resource-api");
    fs::rename(local_json_api_starter(generator.path()), &app).unwrap();
    checked(forge(&app).args(["make:resource", "ReadingNote", "--json-api", "--collection"]));
    checked(forge(&app).args(["make:resource", "Author", "--json-api"]));
    let fixture = app.join("src/bin");
    fs::create_dir(&fixture).unwrap();
    fs::write(
        fixture.join("json-api-fixture.rs"),
        include_str!("fixtures/starter_json_api.rs.in"),
    )
    .unwrap();
    fs::copy(
        framework_checkout().join("Cargo.lock"),
        app.join("Cargo.lock"),
    )
    .unwrap();
    let build_root = std::env::var_os("RF_FORGE_TEST_APP_TARGET")
        .map(PathBuf::from)
        .unwrap_or_else(|| consumer.path().join("build output"));
    checked(
        Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .current_dir(&app)
            .env("CARGO_TARGET_DIR", &build_root)
            .args(["build", "--offline", "-j", "1", "--bin", "json-api-fixture"]),
    );
    let executable = build_root
        .join("debug")
        .join(format!("json-api-fixture{}", std::env::consts::EXE_SUFFIX));
    let (_server, address) = Server::launch(&executable, &app);
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let base = format!("http://{address}");
    let get = |path: &str, accept: &str, status: u16| {
        let response = client
            .get(format!("{base}{path}"))
            .header("Accept", accept)
            .send()
            .unwrap();
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(
            response.headers()["content-type"],
            "application/vnd.api+json"
        );
        serde_json::from_str::<serde_json::Value>(&response.text().unwrap()).unwrap()
    };
    let load_counts = || {
        let text = client
            .get(format!("{base}/fixture/loads"))
            .send()
            .unwrap()
            .text()
            .unwrap();
        serde_json::from_str::<serde_json::Value>(&text).unwrap()
    };
    let media = "application/vnd.api+json";
    let sparse_path = "/api/reading-notes/7?fields[reading-notes]=title";
    let sparse = get(sparse_path, media, 200);
    assert_eq!(sparse["data"]["type"], "reading-notes");
    assert_eq!(sparse["data"]["id"], "7");
    assert_eq!(
        sparse["data"]["attributes"],
        serde_json::json!({"title":"Fixture note"})
    );
    assert_eq!(sparse["data"]["links"]["self"], "/api/reading-notes/7");
    assert!(sparse["links"]["self"]
        .as_str()
        .unwrap()
        .ends_with("=title"));
    assert!(sparse["data"].get("relationships").is_none());
    assert!(sparse.get("included").is_none());
    assert_eq!(load_counts(), serde_json::json!({"body":0,"author":0}));

    let included = get(
        "/api/reading-notes/7?fields[reading-notes]=title,author&fields[authors]=name&include=author",
        media,
        200,
    );
    assert_eq!(
        included["data"]["attributes"],
        serde_json::json!({"title":"Fixture note"})
    );
    assert_eq!(
        included["data"]["relationships"]["author"]["data"],
        serde_json::json!({"type":"authors","id":"2"})
    );
    assert_eq!(
        included["included"],
        serde_json::json!([{"type":"authors","id":"2","attributes":{"name":"Fixture author"}}])
    );
    assert_eq!(load_counts(), serde_json::json!({"body":0,"author":1}));

    let denied = get("/api/reading-notes/7?include=unlisted", media, 400);
    assert_eq!(denied["errors"][0]["source"]["parameter"], "include");
    let media_error = get("/api/reading-notes/7", "application/json", 406);
    assert_eq!(media_error["errors"][0]["source"]["header"], "Accept");
    assert_eq!(load_counts(), serde_json::json!({"body":0,"author":1}));

    let full = get("/api/reading-notes/7", media, 200);
    assert_eq!(full["data"]["attributes"]["body"], "Long fixture note");
    assert_eq!(load_counts(), serde_json::json!({"body":1,"author":1}));
    let collection = get("/api/reading-notes", media, 200);
    assert_eq!(
        collection["data"],
        serde_json::json!([{"type":"reading-notes","id":"7","attributes":{"title":"Fixture note"}}])
    );
}
#[test]
#[ignore = "builds a standalone generated app and runs the real loopback HTTP workflow"]
fn relocated_api_runs_tests_migrations_and_http() {
    let source = tempfile::Builder::new()
        .prefix("forge generator ")
        .tempdir()
        .unwrap();
    let target = tempfile::Builder::new()
        .prefix("forge consumer ")
        .tempdir()
        .unwrap();
    let framework = framework_checkout();
    checked(
        forge(source.path())
            .args(["new", "travel-api", "--template", "api", "--framework-path"])
            .arg(&framework),
    );
    let app = target.path().join("travel-api");
    fs::rename(source.path().join("travel-api"), &app).unwrap();
    checked(forge(&app).args([
        "make",
        "model",
        "ReadingNote",
        "--migration",
        "--soft-deletes",
        "--without-timestamps",
    ]));
    checked(forge(&app).args([
        "make",
        "controller",
        "ReadingNoteController",
        "--api",
        "--routes",
    ]));
    checked(forge(&app).args(["make", "test", "StarterHealth"]));
    for args in [
        &["make:factory", "ReadingNote"][..],
        &["make:controller", "ReadingHome"],
        &["make:command", "ExportNotes"],
        &[
            "make:command",
            "TranslateNote",
            "--command",
            "notes:translate",
        ],
        &["make:request", "SaveNote"],
        &["make:policy", "ReadingNote"],
        &["make:event", "NotePublished"],
        &["make:listener", "LogNote", "--event", "NotePublished"],
        &["make:listener", "LogAll"],
        &["make:job", "BuildIndex", "--queue", "notes"],
        &["make:mail", "WelcomeNote", "--markdown"],
        &["make:notification", "NewNote"],
        &["make:resource", "ReadingNote", "--collection"],
        &["make:middleware", "TraceNote"],
        &["make:test", "StarterSettings", "--unit"],
    ] {
        checked(forge(&app).args(args));
    }
    fs::write(
        app.join("tests/components.rs"),
        include_str!("fixtures/starter_components.rs.in"),
    )
    .unwrap();
    checked(forge(&app).args(["make:seeder", "ReadingNote"]));
    // The generator registers the class. Only the application's write logic changes.
    let generated = app.join("database/seeders/reading_note_seeder.rs");
    let source = fs::read_to_string(&generated).unwrap();
    assert!(source.contains("pub struct ReadingNoteSeeder"));
    fs::write(
        generated,
        source.replace(
            r#"anyhow::bail!("Implement ReadingNoteSeeder before running it")"#,
            r#"use rf::data::sea_orm::ConnectionTrait;
        _db.execute_unprepared("INSERT INTO posts(title) VALUES('Custom seed')").await?;
        Ok(())"#,
        ),
    )
    .unwrap();
    checked(forge(&app).args(["m:s", "Unimplemented"]));
    fs::copy(framework.join("Cargo.lock"), app.join("Cargo.lock")).unwrap();
    let app_target = std::env::var_os("RF_FORGE_TEST_APP_TARGET")
        .map(PathBuf::from)
        .unwrap_or_else(|| target.path().join("build output"));
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let configure = |command: &mut Command| {
        command
            .current_dir(&app)
            .env("CARGO_TARGET_DIR", &app_target)
            .env("CARGO_NET_OFFLINE", "true")
            .env("CARGO_BUILD_JOBS", "2")
            .env("APP_ENV", "testing")
            .env(
                "DATABASE_URL",
                "sqlite://database/new-project-test.sqlite?mode=rwc",
            );
    };
    let mut tests = Command::new(&cargo);
    configure(&mut tests);
    let output = checked(tests.args(["test", "--", "--test-threads=2"]));
    // A local-only starter should not pay the build and dependency cost of
    // AWS. Verify the resolved graph, including any transitive facade edges.
    let mut tree = Command::new(&cargo);
    configure(&mut tree);
    let graph = checked(tree.args([
        "tree",
        "--locked",
        "--offline",
        "--prefix",
        "none",
        "--edges",
        "normal,build",
        "--format",
        "{p}",
    ]));
    let graph = String::from_utf8(graph.stdout).unwrap();
    assert!(graph.lines().any(|p| p.starts_with("rf-storage ")));
    assert!(!graph
        .lines()
        .any(|p| p.starts_with("aws-sdk-s3 ") || p.starts_with("aws-config ")));
    assert!(String::from_utf8_lossy(&output.stdout).contains("posts_round_trip_through_the_api"));
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains("protected_api_checks_readiness_identity_and_role_before_writing"));
    assert!(String::from_utf8_lossy(&output.stdout).contains("test_starter_health"));
    for case in [
        "creates_distinct_instances",
        "validates_the_title_before_submission",
        "facade_validation_works_without_extra_crates",
        "generated_components_use_the_framework",
        "generated_controller_writes_and_deletes_a_real_model",
    ] {
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(case),
            "{case}"
        );
    }
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains("console_invalidates_only_the_selected_cache_entries"));

    let project = |args: &[&str]| {
        let mut command = forge(&app);
        configure(&mut command);
        command.env("APP_KEY", "unrelated-secret-canary");
        checked(command.args(args))
    };
    let listing = project(&["app:list", "--json"]);
    let names: serde_json::Value = serde_json::from_slice(&listing.stdout).unwrap();
    assert_eq!(names.as_object().unwrap().len(), 2);
    for key in ["export-notes", "notes:translate"] {
        assert!(names[key].as_str().unwrap().contains("message"));
    }
    let message = "Reise nach Zürich & Genève; \"${HOME}\"";
    let exported = project(&["app:export-notes", message, "--times", "2", "--isolated"]);
    assert_eq!(
        String::from_utf8(exported.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [message, message]
    );
    let translated = project(&["app:notes:translate", "--", "--output"]);
    assert_eq!(
        String::from_utf8_lossy(&translated.stdout).trim(),
        "--output"
    );
    for args in [
        &["app:help", "export-notes"][..],
        &["app:export-notes", "--help"],
    ] {
        let help = project(args);
        let help = String::from_utf8_lossy(&help.stdout);
        assert!(
            help.contains("--times") && help.contains("--isolated"),
            "{help}"
        );
    }
    let status = |args: &[&str]| {
        let mut command = forge(&app);
        configure(&mut command);
        command.args(args).output().unwrap().status.code()
    };
    assert_eq!(
        status(&["app:export-notes", "test", "--times", "0"]),
        Some(2)
    );
    assert_eq!(status(&["app:unknown"]), Some(1));
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(app.join("storage/framework/commands/cmd-export-notes.lock"))
        .unwrap();
    lock.lock().unwrap();
    assert_eq!(
        status(&["app:export-notes", "test", "--isolated"]),
        Some(75)
    );
    drop(lock);
    assert_eq!(status(&["app:export-notes", "test", "--isolated"]), Some(0));

    // A Git checkout of a starter need not include an empty directory.
    let migrations = app.join("src/migrations");
    let parked = target.path().join("parked migrations");
    fs::rename(&migrations, &parked).unwrap();
    let empty = project(&["migrate", "status"]);
    assert!(String::from_utf8_lossy(&empty.stdout).contains("No migrations"));
    fs::rename(parked, migrations).unwrap();

    let migrated = project(&["migrate", "run"]);
    assert!(String::from_utf8_lossy(&migrated.stdout).contains("create_reading_notes_table"));
    let repeated = project(&["migrate", "run"]);
    assert!(String::from_utf8_lossy(&repeated.stdout).contains("No migrations"));
    let status = project(&["migrate", "status"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("Applied (batch 1)"));

    let executable = app_target
        .join("debug")
        .join(format!("travel-api{}", std::env::consts::EXE_SUFFIX));
    let console = |args: &[&str]| {
        let mut process = Command::new(&executable);
        configure(&mut process);
        process.arg("--forge-console").args(args);
        process
    };
    let filtered = project(&[
        "route:list",
        "--json",
        "--method",
        "post",
        "--path",
        "posts",
    ]);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&filtered.stdout).unwrap(),
        serde_json::json!([{"method":"POST", "path":"/api/posts"}])
    );
    let routes = app.join("bootstrap/cache/routes.json");
    project(&["route", "cache"]);
    let inventory: serde_json::Value = serde_json::from_slice(&fs::read(&routes).unwrap()).unwrap();
    assert_eq!(inventory.as_array().unwrap().len(), 16);
    assert!(inventory
        .as_array()
        .unwrap()
        .contains(&serde_json::json!({"method":"DELETE","path":"/api/reading_notes/{id}"})));
    let all = checked(&mut console(&["route", "list", "--json"]));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&all.stdout).unwrap(),
        inventory
    );
    checked(&mut console(&["route", "clear"]));
    assert!(!routes.exists());

    let cached = app.join("bootstrap/cache/config.json");
    let settings = app.join("config/app.json");
    let original = fs::read(&settings).unwrap();
    project(&["config", "cache"]);
    let valid = fs::read(&cached).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&valid).unwrap(),
        serde_json::json!({"host":"127.0.0.1","port":3000})
    );
    fs::write(
        &settings,
        r#"{"port":3000,"host":"localhost","unrelated-secret-canary":1}"#,
    )
    .unwrap();
    let invalid = console(&["config", "cache"]).output().unwrap();
    assert!(!invalid.status.success());
    assert!(!String::from_utf8_lossy(&invalid.stderr).contains("unrelated-secret-canary"));
    assert_eq!(fs::read(&cached).unwrap(), valid);

    // A bad configuration edit must leave the last valid cache usable.
    let (server, address) = Server::launch(&executable, &app);
    let health = request(&address, "GET", "/health", "", 200);
    assert_eq!(health.headers()["x-content-type-options"], "nosniff");
    let created = request(
        &address,
        "POST",
        "/api/posts",
        r#"{"title":"Reading at home"}"#,
        201,
    )
    .text()
    .unwrap();
    assert!(created.contains("Reading at home"));
    let listed = request(&address, "GET", "/api/posts", "", 200)
        .text()
        .unwrap();
    assert!(listed.contains("Reading at home"));
    let invalid = request(&address, "POST", "/api/posts", r#"{"title":"  "}"#, 422);
    assert!(invalid.text().unwrap().contains("title"));
    request(&address, "GET", "/api/posts?limit=0", "", 422);
    request(&address, "GET", "/api/posts?after=-1", "", 422);
    let second = request(&address, "POST", "/api/posts", r#"{"title":"Notes"}"#, 201);
    assert_eq!(second.headers()["location"], "/api/posts/2");
    let first_page = request(&address, "GET", "/api/posts?limit=1", "", 200)
        .bytes()
        .unwrap();
    let first_page: serde_json::Value = serde_json::from_slice(&first_page).unwrap();
    assert_eq!(first_page["meta"]["next_after"], 1);
    assert_eq!(first_page["data"].as_array().unwrap().len(), 1);
    let last = request(&address, "GET", "/api/posts?limit=1&after=1", "", 200)
        .bytes()
        .unwrap();
    let last: serde_json::Value = serde_json::from_slice(&last).unwrap();
    assert!(last["meta"]["next_after"].is_null());
    assert_eq!(last["data"][0]["title"], "Notes");
    for method in ["PUT", "PATCH"] {
        let data = format!(r#"{{"title":"Updated by {method}"}}"#);
        request(&address, method, "/api/posts/2", &data, 200);
        let found = request(&address, "GET", "/api/posts/2", "", 200)
            .text()
            .unwrap();
        assert!(found.contains(&format!("Updated by {method}")));
    }
    request(&address, "DELETE", "/api/posts/2", "", 204);
    request(&address, "DELETE", "/api/posts/2", "", 404);
    request(&address, "GET", "/api/posts/2", "", 404);
    request(
        &address,
        "PATCH",
        "/api/posts/2",
        r#"{"title":"Missing"}"#,
        404,
    );
    drop(server);

    for _ in 0..2 {
        checked(&mut console(&["config", "clear"]));
        assert!(!cached.exists());
    }
    let rejected = console(&["optimize"]).output().unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("Invalid config/app.json"));
    assert!(!routes.exists());
    fs::write(&settings, original).unwrap();
    checked(&mut console(&["optimize"]));
    assert_eq!(fs::read(&cached).unwrap(), valid);
    assert!(routes.is_file());
    project(&["optimize", "--clear"]);
    assert!(!routes.exists() && !cached.exists());
    project(&["cache", "forget", "daily Zürich", "--store", "file"]);
    project(&[
        "mail:test",
        "reader@example.test",
        "--subject",
        "New reports",
        "--markdown",
    ]);
    let mail = fs::read_dir(app.join("storage/mail"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(mail.len(), 1);
    let message = fs::read_to_string(&mail[0]).unwrap();
    assert!(message.contains("reader@example.test") && message.contains("New reports"));
    let rejected = console(&[
        "mail",
        "test",
        "reader@example.test",
        "--subject",
        "one\r\nBcc: extra@example.test",
    ])
    .output()
    .unwrap();
    assert!(!rejected.status.success());
    assert_eq!(fs::read_dir(app.join("storage/mail")).unwrap().count(), 1);

    project(&["queue", "install"]);
    checked(&mut console(&["queue", "install"]));
    project(&["queue", "dispatch", "42", "--queue", "reports"]);
    let empty = checked(&mut console(&["queue", "work", "--once"]));
    assert!(String::from_utf8_lossy(&empty.stdout).contains("Processed 0"));
    let reports = app.join("storage/reports");
    assert!(!reports.join("42.txt").exists());
    let work = [
        "queue",
        "work",
        "--queue",
        "reports",
        "--max-jobs",
        "1",
        "--stop-when-empty",
        "--tries",
        "1",
        "--timeout",
        "5",
    ];
    let processed = project(&work);
    assert!(String::from_utf8_lossy(&processed.stdout).contains("Processed 1"));
    assert_eq!(
        fs::read_to_string(reports.join("42.txt")).unwrap(),
        "Report 42\n"
    );

    // Force a real storage failure, then check queue scoping and redelivery.
    let parked = app.join("storage/parked");
    fs::rename(&reports, &parked).unwrap();
    fs::write(&reports, "not a directory").unwrap();
    checked(&mut console(&[
        "queue", "dispatch", "43", "--queue", "reports",
    ]));
    checked(&mut console(&work));
    let failed = checked(&mut console(&["queue", "failed", "--queue", "reports"]));
    let failed = String::from_utf8(failed.stdout).unwrap();
    assert!(
        failed.contains("\treports\t") && failed.contains("1 failed jobs"),
        "{failed}"
    );
    let id = failed.split('\t').next().unwrap();
    assert!(id.parse::<i64>().unwrap() > 0);
    let denied = console(&["queue", "flush"])
        .env("APP_ENV", "production")
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("--force"));
    let wrong = console(&["queue", "retry", id, "--queue", "other"])
        .output()
        .unwrap();
    assert!(!wrong.status.success());
    for args in [
        ["queue", "flush", "--queue", "other"],
        ["queue", "flush", "--hours", "24"],
    ] {
        let output = checked(&mut console(&args));
        assert!(String::from_utf8_lossy(&output.stdout).contains("Removed 0"));
    }
    fs::remove_file(&reports).unwrap();
    fs::rename(parked, &reports).unwrap();
    checked(&mut console(&["queue", "retry", id, "--queue", "reports"]));
    checked(&mut console(&work));
    assert_eq!(
        fs::read_to_string(reports.join("43.txt")).unwrap(),
        "Report 43\n"
    );
    let failed = checked(&mut console(&["queue", "failed"]));
    assert!(String::from_utf8_lossy(&failed.stdout).contains("0 failed jobs"));

    // The CLI and the application both enforce the production guard.
    for args in [
        &["db:seed"][..],
        &["migrate:fresh", "--seed"],
        &["migrate", "reset"],
        &["migrate:rollback"],
    ] {
        let mut command = forge(&app);
        configure(&mut command);
        let refused = command
            .env("APP_ENV", "Production")
            .args(args)
            .output()
            .unwrap();
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("--force"));
    }
    let mut direct = Command::new(&executable);
    configure(&mut direct);
    let blocked = direct
        .env("APP_ENV", "production")
        .args(["--forge-migrate", "fresh"])
        .output()
        .unwrap();
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("--force"));

    let mut seed = forge(&app);
    configure(&mut seed);
    checked(
        seed.env("APP_ENV", "production")
            .args(["db:seed", "--force"]),
    );
    project(&["db", "seed"]);
    project(&["db:seed", "--class", "ReadingNoteSeeder"]);
    let expression = project(&[
        "tinker",
        "--execute",
        "models::post::Post::list(&db).await?.len()",
    ]);
    assert_eq!(String::from_utf8(expression.stdout).unwrap().trim(), "3");
    let mut interactive = forge(&app);
    configure(&mut interactive);
    let mut child = interactive
        .arg("tinker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b".models\napp::HEALTH\n6 * 7\n.exit\n")
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let lines = String::from_utf8(result.stdout).unwrap();
    assert!(lines.contains("models::reading_note") && lines.contains("models::post"));
    assert!(lines.lines().any(|line| line == "\"ok\""), "{lines}");
    assert!(lines.lines().any(|line| line == "42"), "{lines}");
    assert_eq!(fs::read_dir(app.join("examples")).unwrap().count(), 0);
    let list_titles = || {
        let (_server, address) = Server::launch(&executable, &app);
        let body = request(&address, "GET", "/api/posts", "", 200)
            .bytes()
            .unwrap();
        let data: serde_json::Value = serde_json::from_slice(&body).unwrap();
        data["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|post| post["title"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let before = list_titles();
    assert_eq!(
        before,
        ["Reading at home", "Welcome to RustForge", "Custom seed"]
    );
    for class in ["UnimplementedSeeder", "MissingSeeder"] {
        let mut command = Command::new(&executable);
        configure(&mut command);
        let failed = command
            .args(["--forge-migrate", "fresh", class])
            .output()
            .unwrap();
        assert!(!failed.status.success());
        assert!(String::from_utf8_lossy(&failed.stderr).contains(class));
        assert_eq!(list_titles(), before, "failed fresh must restore all data");
        checked(&mut console(&["queue", "failed"]));
    }
    project(&["migrate:refresh", "--seeder", "ReadingNoteSeeder"]);
    assert_eq!(list_titles(), ["Custom seed"]);
    checked(&mut console(&["queue", "failed"]));
    project(&["migrate:fresh", "--seed"]);
    assert_eq!(list_titles(), ["Welcome to RustForge"]);
    assert!(!console(&["queue", "failed"])
        .output()
        .unwrap()
        .status
        .success());
    project(&["migrate:reset"]);
    let pending = project(&["migrate:status"]);
    assert!(String::from_utf8_lossy(&pending.stdout).contains("Pending"));
    project(&["migrate"]);
    assert!(list_titles().is_empty());

    let failed = app.join("src/migrations/20990101000000_failed_fixture");
    fs::create_dir(&failed).unwrap();
    fs::write(
        failed.join("up.sql"),
        "CREATE TABLE forge_failed_probe (id INTEGER); SELECT * FROM missing_fixture_table;",
    )
    .unwrap();
    fs::write(failed.join("down.sql"), "DROP TABLE forge_failed_probe;").unwrap();
    let mut failing_command = forge(&app);
    configure(&mut failing_command);
    let failure = failing_command.args(["migrate", "run"]).output().unwrap();
    assert!(!failure.status.success());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("missing_fixture_table"));

    // A second CREATE without IF NOT EXISTS proves the failed batch rolled back its DDL.
    fs::write(
        failed.join("up.sql"),
        "CREATE TABLE forge_failed_probe (id INTEGER);",
    )
    .unwrap();
    project(&["migrate", "run"]);
    project(&["migrate", "rollback", "--step", "2"]);
    let status = project(&["migrate", "status"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("Pending"));
}

/// Build the code users paste, including the dependency list and feature names.
#[test]
#[ignore = "builds the linked API guide as a separate application and tests its HTTP facade"]
fn readme_quickstart_serves_validated_posts() {
    let framework = framework_checkout();
    let guide = "docs/BUILD_AN_API.md";
    let index = fs::read_to_string(framework.join("README.md")).unwrap();
    assert!(index.contains(&format!("]({guide})")));
    let readme = fs::read_to_string(framework.join(guide))
        .unwrap()
        .replace("\r\n", "\n");
    let snippet = |language: &str| {
        readme
            .split_once(&format!("```{language}\n"))
            .unwrap()
            .1
            .split_once("\n```")
            .unwrap()
            .0
    };
    let temp = tempfile::Builder::new()
        .prefix("RustForge README Zürich ")
        .tempdir()
        .unwrap();
    let app = temp.path();
    let mut dependencies: toml::Value = toml::from_str(snippet("toml")).unwrap();
    let path = &mut dependencies["dependencies"]["rf"]["path"];
    assert_eq!(path.as_str(), Some("../RustForge/crates/rf"));
    *path = toml::Value::String(framework.join("crates/rf").to_str().unwrap().to_owned());
    for package in [
        "sqlx-core",
        "sqlx-mysql",
        "sqlx-postgres",
        "mongodb",
        "tiberius",
    ] {
        let path = &mut dependencies["patch"]["crates-io"][package]["path"];
        assert_eq!(
            path.as_str().unwrap(),
            format!("../RustForge/vendor/{package}")
        );
        *path = toml::Value::String(
            framework
                .join("vendor")
                .join(package)
                .to_str()
                .unwrap()
                .to_owned(),
        );
    }
    let manifest = format!(
        "[package]\nname='readme-demo'\nversion='0.1.0'\nedition='2021'\n[workspace]\n{}",
        toml::to_string(&dependencies).unwrap()
    );
    fs::write(app.join("Cargo.toml"), manifest).unwrap();
    fs::copy(framework.join("Cargo.lock"), app.join("Cargo.lock")).unwrap();
    fs::create_dir(app.join("src")).unwrap();
    fs::write(app.join("src/main.rs"), snippet("rust")).unwrap();

    let target = std::env::var_os("RF_FORGE_TEST_APP_TARGET")
        .map(PathBuf::from)
        .unwrap_or_else(|| app.join("target"));
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    checked(
        Command::new(cargo)
            .current_dir(app)
            .env("CARGO_TARGET_DIR", &target)
            .args(["build", "--offline", "-j", "1"]),
    );
    let binary = target
        .join("debug")
        .join(format!("readme-demo{}", std::env::consts::EXE_SUFFIX));
    let (_server, address) = Server::launch(&binary, app);
    request(&address, "POST", "/posts", r#"{"title":"empty"}"#, 422);
    let created = request(
        &address,
        "POST",
        "/posts",
        r#"{"title":"Zürich","body":"RustForge"}"#,
        201,
    )
    .text()
    .unwrap();
    assert!(created.contains(r#""title":"Zürich""#), "{created}");
    assert!(created.contains(r#""body":"RustForge""#), "{created}");
    assert!(created.contains(r#""id":1"#), "{created}");
}

#[test]
fn octane_requires_an_opted_in_app_and_validates_before_building() {
    let scratch = tempfile::tempdir().unwrap();
    checked(forge(scratch.path()).args(["new", "legacy-http", "--legacy"]));
    let app = scratch.path().join("legacy-http");
    let legacy = forge(&app)
        .arg("octane:start")
        .env("CARGO", "do-not-build")
        .output()
        .unwrap();
    assert!(!legacy.status.success());
    assert!(String::from_utf8_lossy(&legacy.stderr).contains("octane-runner"));
    assert!(!app.join("storage").exists());
    assert!(!fs::read_to_string(app.join("src/main.rs"))
        .unwrap()
        .contains("@OCTANE"));
    let app = local_json_api_starter(scratch.path());
    checked(forge(&app).arg("octane:install"));
    let config = app.join("config/octane.json");
    let original = fs::read(&config).unwrap();
    assert!(serde_json::from_slice::<rf_octane::Options>(&original)
        .unwrap()
        .validate()
        .is_ok());
    assert!(!forge(&app)
        .arg("octane:install")
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(fs::read(&config).unwrap(), original);
    for (args, expected) in [
        (&["octane:start", "--workers", "0"][..], "workers must"),
        (
            &[
                "octane:start",
                "--max-execution-time",
                "18446744073709551615",
            ],
            "deadline too large",
        ),
        (&["octane:start", "--watch"], "--watch is for development"),
    ] {
        let output = forge(&app)
            .args(args)
            .env("APP_ENV", "production")
            .env("CARGO", "do-not-build")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected),
            "{output:?}"
        );
    }
    fs::write(config, r#"{"workers":1,"not-an-option":true}"#).unwrap();
    let invalid = forge(&app)
        .arg("octane:start")
        .env("CARGO", "do-not-build")
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("invalid config/octane.json"));
}

#[test]
#[ignore = "compiles and launches a separate application with Cargo and live HTTP"]
fn generated_octane_serves_reloads_watches_and_drains() {
    use std::time::Instant;
    let scratch = tempfile::Builder::new()
        .prefix("forge octane ")
        .tempdir()
        .unwrap();
    let app = local_json_api_starter(scratch.path());
    fs::copy(
        framework_checkout().join("Cargo.lock"),
        app.join("Cargo.lock"),
    )
    .unwrap();
    let target = std::env::var_os("RF_FORGE_TEST_APP_TARGET")
        .map(PathBuf::from)
        .unwrap_or_else(|| scratch.path().join("target"));
    let command = || {
        let mut cmd = forge(&app);
        cmd.env("APP_ENV", "testing")
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_BUILD_JOBS", "2")
            .env("CARGO_NET_OFFLINE", "true")
            .env("DATABASE_URL", "sqlite://database/workers.sqlite?mode=rwc")
            .env_remove("JWT_SECRET");
        cmd
    };
    checked(command().arg("migrate"));
    checked(command().arg("octane:install"));
    let status = || {
        let output = checked(command().args(["octane:status", "--json"]));
        serde_json::from_slice::<Option<rf_octane::Status>>(&output.stdout).unwrap()
    };
    assert!(status().is_none());
    let stdout = scratch.path().join("compiler.log");
    let log = || fs::read_to_string(&stdout).unwrap_or_default();
    let mut server = Server(
        command()
            .args([
                "octane:start",
                "--watch",
                "--port",
                "0",
                "--workers",
                "2",
                "--max-requests",
                "2",
            ])
            .stderr(Stdio::from(fs::File::create(&stdout).unwrap()))
            .spawn()
            .unwrap(),
    );
    struct Stop(PathBuf);
    impl Drop for Stop {
        fn drop(&mut self) {
            if let Ok(ctrl) = rf_octane::Control::project(&self.0) {
                let _ = ctrl.submit(rf_octane::Action::Stop, Duration::from_secs(3));
            }
        }
    }
    let _stop = Stop(app.clone());
    let control = rf_octane::Control::project(&app).unwrap();
    let mut wait_until = |test: &dyn Fn(&rf_octane::Status) -> bool| {
        let start = Instant::now();
        loop {
            if let Some(state) = control.status().unwrap() {
                if test(&state) {
                    break state;
                }
            }
            if server.0.try_wait().unwrap().is_some() || start.elapsed() > Duration::from_secs(240)
            {
                panic!("Octane did not reach the required state. {}", log());
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    };
    let first = wait_until(&|_| true);
    assert_eq!(first.workers.len(), 2);
    assert_eq!(status().unwrap().instance, first.instance);
    let addr = first.listen.to_string();
    assert!(first.listen.ip().is_loopback());
    assert_ne!(first.listen.port(), 0);
    request(
        &addr,
        "POST",
        "/api/posts",
        r#"{"title":"durable worker state"}"#,
        201,
    );
    for _ in 0..5 {
        request(&addr, "GET", "/health/ready", "", 200);
    }
    let recycled = wait_until(&|s| s.recycled >= 2);
    assert_eq!(recycled.instance, first.instance);
    let already = command()
        .arg("octane:start")
        .env("CARGO", "do-not-build")
        .output()
        .unwrap();
    assert!(!already.status.success());
    assert!(String::from_utf8_lossy(&already.stderr).contains("already running"));
    checked(command().arg("octane:reload"));
    let refreshed = status().unwrap();
    assert_eq!(refreshed.generation, first.generation + 1);
    assert_eq!(refreshed.pid, first.pid);
    assert!(request(&addr, "GET", "/api/posts/1", "", 200)
        .text()
        .unwrap()
        .contains("durable worker state"));
    let source = app.join("src/lib.rs");
    let original = fs::read_to_string(&source).unwrap();
    fs::write(
        &source,
        format!("{original}\ncompile_error!(\"watch-test\");\n"),
    )
    .unwrap();
    wait_until(&|s| {
        s.pid == first.pid && log().contains("Keeping the previous application running")
    });
    assert_eq!(
        request(&addr, "GET", "/health", "", 200).text().unwrap(),
        r#""ok""#
    );
    fs::write(
        &source,
        original.replace("HEALTH: &str = \"ok\"", "HEALTH: &str = \"updated\""),
    )
    .unwrap();
    let next = wait_until(&|s| s.instance != first.instance);
    let addr = next.listen.to_string();
    assert_eq!(
        request(&addr, "GET", "/health", "", 200).text().unwrap(),
        r#""updated""#
    );
    assert!(request(&addr, "GET", "/api/posts/1", "", 200)
        .text()
        .unwrap()
        .contains("durable worker state"));
    checked(command().arg("octane:stop"));
    assert!(status().is_none());
    let start = Instant::now();
    loop {
        if let Some(exit) = server.0.try_wait().unwrap() {
            assert!(exit.success(), "{}", log());
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{}", log());
        std::thread::sleep(Duration::from_millis(50));
    }
    let denied = command()
        .args(["octane:start", "--port", "0", "--workers", "1"])
        .env("APP_ENV", "production")
        .output()
        .unwrap();
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("JWT_SECRET"));
    assert!(status().is_none());
}

#[test]
#[ignore = "builds a generated application and starts its scheduler subprocesses"]
fn generated_schedule_lists_runs_and_excludes_duplicate_workers() {
    let temp = tempfile::tempdir().unwrap();
    let framework = framework_checkout();
    checked(
        forge(temp.path())
            .args(["new", "schedule-fixture", "--framework-path"])
            .arg(&framework),
    );
    let app = temp.path().join("schedule-fixture");
    let target = std::env::var_os("RF_FORGE_TEST_APP_TARGET")
        .map(PathBuf::from)
        .unwrap_or_else(|| temp.path().join("target"));
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let configure = |cmd: &mut Command| {
        cmd.current_dir(&app)
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_NET_OFFLINE", "true")
            .env("CARGO_BUILD_JOBS", "1")
            .env_remove("RF_SCHEDULE_REDIS_URL")
            .env_remove("RF_SCHEDULE_REDIS_NAMESPACE");
    };
    fs::copy(framework.join("Cargo.lock"), app.join("Cargo.lock")).unwrap();
    fs::write(
        app.join("src/schedule.rs"),
        r#"
use rf_scheduler::{Scheduler, SchedulerResult, Task};
use std::{error::Error, fs::OpenOptions, io::Write};

struct Fixture { name: &'static str, record: &'static str }

#[async_trait::async_trait]
impl Task for Fixture {
    async fn run(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
        let mut file = OpenOptions::new().create(true).append(true).open(self.record)?;
        writeln!(file, "{}", self.name)?;
        if self.name == "failing fixture" {
            return Err(std::io::Error::other("scheduled fixture failure").into());
        }
        Ok(())
    }

    fn name(&self) -> &str { self.name }
}

pub async fn register(scheduler: &Scheduler) -> SchedulerResult<()> {
    #[cfg(feature = "schedule-redis")]
    if std::env::var("SCHEDULE_FIXTURE").as_deref() == Ok("redis") {
        return rf_scheduler::TaskBuilder::new()
            .with_cron("* * * * *")
            .on_one_server()
            .schedule(scheduler, Fixture {
                name: "shared fixture",
                record: "shared.log",
            })
            .await;
    }
    let (cron, name, record) = match std::env::var("SCHEDULE_FIXTURE").as_deref() {
        Ok("repeat") => ("* * * * * *", "interval fixture", "repeat.log"),
        Ok("fail") => ("* * * * *", "failing fixture", "failure.log"),
        _ => ("* * * * *", "minute fixture", "minute.log"),
    };
    scheduler.schedule(cron, Fixture { name, record }).await
}
"#,
    )
    .unwrap();

    let mut build = Command::new(&cargo);
    configure(&mut build);
    checked(build.args(["build", "--bin", "schedule-fixture"]));
    let executable = target
        .join("debug")
        .join(format!("schedule-fixture{}", std::env::consts::EXE_SUFFIX));
    let forge_command = || {
        let mut cmd = forge(&app);
        configure(&mut cmd);
        cmd
    };
    let direct = || {
        let mut cmd = Command::new(&executable);
        configure(&mut cmd);
        cmd
    };

    let list = checked(forge_command().args(["schedule:list", "--json"]));
    let rows: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(rows[0]["name"], "minute fixture");
    assert_eq!(rows[0]["expression"], "* * * * *");
    assert_eq!(rows[0]["timezone"], "UTC");
    let next = time::OffsetDateTime::parse(
        rows[0]["next_run"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    assert_eq!(next.offset(), time::UtcOffset::UTC);
    assert_eq!(next.unix_timestamp() % 60, 0);
    let text = checked(forge_command().arg("schedule:list"));
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("Timezone  Next run"));
    assert!(text.contains("+00:00  minute fixture"));

    assert!(!app.join("minute.log").exists());
    let run = checked(forge_command().arg("schedule:run"));
    assert!(String::from_utf8_lossy(&run.stdout).contains("minute fixture  completed"));
    assert_eq!(
        fs::read_to_string(app.join("minute.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    let failed = forge_command()
        .arg("schedule:run")
        .env("SCHEDULE_FIXTURE", "fail")
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stdout).contains("failing fixture  failed"));
    assert!(app.join("failure.log").exists());

    let no_feature = direct()
        .args(["--forge-console", "schedule", "list"])
        .env("RF_SCHEDULE_REDIS_URL", "rediss://localhost:16379")
        .output()
        .unwrap();
    assert!(!no_feature.status.success());
    assert!(String::from_utf8_lossy(&no_feature.stderr)
        .contains("Enable the schedule-redis Cargo feature"));

    let child = forge_command()
        .args(["schedule:work", "--max-time", "6"])
        .env("SCHEDULE_FIXTURE", "repeat")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let began = std::time::Instant::now();
    loop {
        if app.join("repeat.log").is_file() {
            break;
        }
        if began.elapsed() >= Duration::from_secs(15) {
            let output = child.wait_with_output().unwrap();
            panic!(
                "scheduler never ran: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let duplicate = direct()
        .args(["--forge-console", "schedule", "run"])
        .output()
        .unwrap();
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already running"));
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("Scheduled task completed"));
    assert!(
        fs::read_to_string(app.join("repeat.log"))
            .unwrap()
            .lines()
            .count()
            >= 2
    );
    checked(direct().args(["--forge-console", "schedule", "run"]));

    let mut build = Command::new(cargo);
    configure(&mut build);
    checked(build.args([
        "build",
        "--bin",
        "schedule-fixture",
        "--features",
        "schedule-redis",
    ]));
    let rejected = direct()
        .args(["--forge-console", "schedule", "list"])
        .env("RF_SCHEDULE_REDIS_URL", "redis://192.0.2.10:6379")
        .env("RF_SCHEDULE_REDIS_NAMESPACE", "test")
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("pure ML-KEM TLS policy"));

    if let Some(redis) = std::env::var_os("RF_FORGE_SCHEDULE_TEST_REDIS_URL") {
        let first = temp.path().join("replica-one");
        let second = temp.path().join("replica-two");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let now = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
        };
        // Both direct project processes must observe the same minute occurrence.
        let seconds = now().as_secs() % 60;
        if seconds >= 55 {
            std::thread::sleep(Duration::from_secs(61 - seconds));
        }
        let namespace = format!("forge-scheduler-e2e:{}", now().as_nanos());
        let launch = |dir: &Path| {
            direct()
                .current_dir(dir)
                .args(["--forge-console", "schedule", "run"])
                .env("RF_SCHEDULE_REDIS_URL", &redis)
                .env("RF_SCHEDULE_REDIS_NAMESPACE", &namespace)
                .env("SCHEDULE_FIXTURE", "redis")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let one = launch(&first);
        let two = launch(&second);
        let mut completed = 0;
        let mut skipped = 0;
        for child in [one, two] {
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8(output.stdout).unwrap();
            completed += usize::from(stdout.contains("shared fixture  completed"));
            skipped += usize::from(stdout.contains("shared fixture  skipped"));
        }
        assert_eq!((completed, skipped), (1, 1));
        assert_ne!(
            first.join("shared.log").is_file(),
            second.join("shared.log").is_file()
        );
    }
}

#[test]
#[ignore = "builds an application and exercises real operator and worker processes"]
fn generated_operator_controls_drain_jobs_and_interrupt_process_trees() {
    let temp = tempfile::tempdir().unwrap();
    let framework = framework_checkout();
    checked(
        forge(temp.path())
            .args(["new", "operator-fixture", "--framework-path"])
            .arg(&framework),
    );
    let app = temp.path().join("operator-fixture");
    let target = std::env::var_os("RF_FORGE_TEST_APP_TARGET")
        .map(PathBuf::from)
        .unwrap_or_else(|| temp.path().join("target"));
    let rediss = std::env::var_os("RF_FORGE_OPERATOR_TEST_REDIS_URL");
    if rediss.is_some() {
        let manifest = app.join("Cargo.toml");
        let content = fs::read_to_string(&manifest).unwrap();
        fs::write(
            manifest,
            content.replace("[features]\n", "[features]\ndefault = [\"queue-redis\"]\n"),
        )
        .unwrap();
    }
    let configure = |cmd: &mut Command| {
        cmd.current_dir(&app)
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_NET_OFFLINE", "true")
            .env("CARGO_BUILD_JOBS", "1")
            .env("APP_ENV", "testing")
            .env("DATABASE_URL", "sqlite://database/default.sqlite?mode=rwc")
            .env(
                "OPERATOR_DB_URL",
                "sqlite://database/operator.sqlite?mode=rwc",
            )
            .env_remove("RF_CONTROL_REDIS_URL")
            .env_remove("RF_CONTROL_NAMESPACE")
            .env_remove("RF_SCHEDULE_REDIS_URL")
            .env_remove("RF_SCHEDULE_REDIS_NAMESPACE");
    };
    fs::copy(framework.join("Cargo.lock"), app.join("Cargo.lock")).unwrap();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let namespace = format!("operator-{}", now.as_nanos());
    let configuration = serde_json::json!({
        "default": "database",
        "connections": {
            "isolated": { "driver": "database", "url_env": "OPERATOR_DB_URL" },
            "reports": { "driver": "redis", "url_env": "OPERATOR_REDIS_URL", "prefix": &namespace }
        }
    });
    fs::write(
        app.join("config/queues.json"),
        serde_json::to_vec(&configuration).unwrap(),
    )
    .unwrap();

    let path = app.join("src/worker.rs");
    let source = fs::read_to_string(&path).unwrap();
    let needle = "        let id = self.report_id;";
    assert!(source.contains(needle));
    fs::write(&path, source.replace(needle, r#"
        let id = self.report_id;
        if id == 901 {
            std::fs::write("job-active", "ready").map_err(|err| QueueError::WorkerError(err.to_string()))?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            while !std::path::Path::new("release-job").is_file() {
                if tokio::time::Instant::now() > deadline {
                    return Err(QueueError::WorkerError("release fixture timed out".into()));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
"#)).unwrap();
    let path = app.join("src/jobs/mod.rs");
    let source = fs::read_to_string(&path).unwrap();
    let needle = "    Ok(())";
    assert!(source.contains(needle));
    fs::write(
        &path,
        source.replace(
            needle,
            "    std::fs::write(\"queue-busy.json\", serde_json::to_vec(_event)?)?;\n    Ok(())",
        ),
    )
    .unwrap();
    let path = app.join("src/main.rs");
    let source = fs::read_to_string(&path).unwrap();
    let needle = "    run(args).await?;";
    assert!(source.contains(needle));
    fs::write(
        &path,
        source.replace(
            needle,
            r#"
    if args.first().is_some_and(|arg| arg == "--operator-child") {
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg("--operator-leaf").status()?;
        anyhow::ensure!(status.success(), "fixture leaf process failed");
        return Ok(std::process::ExitCode::SUCCESS);
    }
    if args.first().is_some_and(|arg| arg == "--operator-leaf") {
        std::fs::write("process-active", "ready")?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !std::path::Path::new("release-process").is_file() {
            anyhow::ensure!(std::time::Instant::now() < deadline, "fixture leaf release timed out");
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        std::fs::write("escaped-process", "unexpected")?;
        return Ok(std::process::ExitCode::SUCCESS);
    }
    run(args).await?;
"#,
        ),
    )
    .unwrap();
    fs::write(app.join("src/schedule.rs"), r#"
use rf_scheduler::{
    process_task::{Process, ProcessTask},
    Scheduler, SchedulerError, SchedulerResult, Task, TaskBuilder,
};

struct Maintenance;

#[async_trait::async_trait]
impl Task for Maintenance {
    fn name(&self) -> &str { "maintenance" }

    async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        std::fs::write("scheduler-ready", "ready")?;
        Ok(())
    }
}

pub async fn register(scheduler: &Scheduler) -> SchedulerResult<()> {
    TaskBuilder::new()
        .every_second()
        .even_when_paused()
        .schedule(scheduler, Maintenance)
        .await?;
    let binary = std::env::current_exe().map_err(|error| SchedulerError::TaskFailed(error.to_string()))?;
    TaskBuilder::new().every_second().schedule(scheduler, ProcessTask::new("process-tree", move || {
        Process::new(&binary).arg("--operator-child")
    })).await
}
"#).unwrap();

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut build = Command::new(&cargo);
    configure(&mut build);
    checked(build.args(["build", "--bin", "operator-fixture"]));
    let binary = target
        .join("debug")
        .join(format!("operator-fixture{}", std::env::consts::EXE_SUFFIX));
    let direct = |args: &[&str]| {
        let mut cmd = Command::new(&binary);
        configure(&mut cmd);
        cmd.arg("--forge-console").args(args);
        cmd
    };
    let outer = |args: &[&str]| {
        let mut cmd = forge(&app);
        configure(&mut cmd);
        cmd.args(args);
        cmd
    };
    struct ManagedChild(Option<Child>);
    impl ManagedChild {
        fn start(cmd: &mut Command) -> Self {
            Self(Some(
                cmd.stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap(),
            ))
        }

        fn wait_file(&mut self, path: &Path) {
            let deadline = std::time::Instant::now() + Duration::from_secs(12);
            while !path.is_file() {
                assert!(
                    self.0.as_mut().unwrap().try_wait().unwrap().is_none(),
                    "worker stopped before writing {path:?}"
                );
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {path:?}"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        }

        fn finish(mut self) -> Output {
            let deadline = std::time::Instant::now() + Duration::from_secs(12);
            let child = self.0.as_mut().unwrap();
            while child.try_wait().unwrap().is_none() {
                assert!(std::time::Instant::now() < deadline, "worker did not stop");
                std::thread::sleep(Duration::from_millis(25));
            }
            let output = self.0.take().unwrap().wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            output
        }
    }

    impl Drop for ManagedChild {
        fn drop(&mut self) {
            if let Some(child) = &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    let report = |id| app.join(format!("storage/reports/{id}.txt"));

    checked(&mut direct(&["queue", "install"]));
    checked(&mut direct(&[
        "queue",
        "install",
        "--connection",
        "isolated",
    ]));
    let unknown = direct(&["queue", "status", "--connection", "unknown"])
        .output()
        .unwrap();
    assert!(!unknown.status.success());

    checked(&mut outer(&["queue:pause", "--connection", "isolated"]));
    checked(&mut direct(&[
        "queue",
        "dispatch",
        "901",
        "--connection",
        "isolated",
    ]));
    checked(&mut direct(&[
        "queue",
        "dispatch",
        "902",
        "--connection",
        "isolated",
    ]));
    checked(&mut direct(&[
        "queue",
        "monitor",
        "--max",
        "1",
        "--connection",
        "isolated",
    ]));
    let event: serde_json::Value =
        serde_json::from_slice(&fs::read(app.join("queue-busy.json")).unwrap()).unwrap();
    assert_eq!(event["connection"], "isolated");
    assert_eq!(event["size"], 2);
    assert_eq!(event["maximum"], 1);
    let paused = checked(&mut direct(&[
        "queue",
        "work",
        "--once",
        "--connection",
        "isolated",
    ]));
    assert!(String::from_utf8_lossy(&paused.stdout).contains("connection is paused"));
    assert!(!app.join("job-active").is_file());

    checked(&mut direct(&["queue", "dispatch", "910"]));
    checked(&mut direct(&["queue", "work", "--once"]));
    assert!(report(910).is_file());

    let mut worker =
        ManagedChild::start(&mut direct(&["queue", "work", "--connection", "isolated"]));
    checked(&mut outer(&["queue:continue", "--connection", "isolated"]));
    worker.wait_file(&app.join("job-active"));
    checked(&mut outer(&["queue:restart", "--connection", "isolated"]));
    assert!(worker.0.as_mut().unwrap().try_wait().unwrap().is_none());
    fs::write(app.join("release-job"), "").unwrap();
    let stopped = worker.finish();
    assert!(String::from_utf8_lossy(&stopped.stdout).contains("restart requested"));
    assert!(report(901).is_file());
    assert!(!report(902).is_file());
    checked(&mut direct(&[
        "queue",
        "work",
        "--once",
        "--connection",
        "isolated",
    ]));
    assert!(report(902).is_file());

    checked(&mut direct(&[
        "queue",
        "dispatch",
        "911",
        "--connection",
        "isolated",
        "--queue",
        "stock.eu",
    ]));
    checked(&mut direct(&[
        "queue",
        "dispatch",
        "912",
        "--connection",
        "isolated",
        "--queue",
        "active",
    ]));
    checked(&mut outer(&[
        "queue:pause",
        "--connection",
        "isolated",
        "--queue",
        "stock.eu",
    ]));
    checked(&mut direct(&[
        "queue",
        "work",
        "--once",
        "--connection",
        "isolated",
        "--queue",
        "stock.eu",
    ]));
    assert!(!report(911).is_file());
    checked(&mut direct(&[
        "queue",
        "work",
        "--once",
        "--connection",
        "isolated",
        "--queue",
        "active",
    ]));
    assert!(report(912).is_file());

    checked(&mut outer(&["queue:pause", "--all"]));
    checked(&mut outer(&[
        "queue:continue",
        "--connection",
        "isolated",
        "--queue",
        "stock.eu",
    ]));
    let state = checked(&mut outer(&[
        "queue:status",
        "--connection",
        "isolated",
        "--queue",
        "stock.eu",
    ]));
    assert!(String::from_utf8_lossy(&state.stdout).contains("paused=true"));
    checked(&mut direct(&[
        "queue",
        "work",
        "--once",
        "--connection",
        "isolated",
        "--queue",
        "stock.eu",
    ]));
    assert!(!report(911).is_file());
    checked(&mut outer(&["queue:continue", "--all"]));
    checked(&mut direct(&[
        "queue",
        "work",
        "--once",
        "--connection",
        "isolated",
        "--queue",
        "stock.eu",
    ]));
    assert!(report(911).is_file());

    checked(&mut outer(&["schedule:pause"]));
    let mut scheduler = ManagedChild::start(&mut direct(&["schedule", "work"]));
    scheduler.wait_file(&app.join("scheduler-ready"));
    assert!(!app.join("process-active").is_file());
    checked(&mut outer(&["schedule:continue"]));
    scheduler.wait_file(&app.join("process-active"));
    checked(&mut outer(&["schedule:interrupt"]));
    let stopped = scheduler.finish();
    assert!(String::from_utf8_lossy(&stopped.stdout).contains("interrupt requested"));
    fs::write(app.join("release-process"), "").unwrap();
    std::thread::sleep(Duration::from_secs(2));
    assert!(!app.join("escaped-process").is_file());

    if let Some(url) = rediss {
        let replica = temp.path().join("replica");
        fs::create_dir_all(replica.join("config")).unwrap();
        fs::copy(
            app.join("config/queues.json"),
            replica.join("config/queues.json"),
        )
        .unwrap();
        let shared = |dir: &Path, args: &[&str]| {
            let mut cmd = direct(args);
            cmd.current_dir(dir)
                .env("OPERATOR_REDIS_URL", &url)
                .env("RF_CONTROL_REDIS_URL", &url)
                .env("RF_CONTROL_NAMESPACE", &namespace);
            cmd
        };
        checked(&mut shared(
            &app,
            &["queue", "pause", "--connection", "reports"],
        ));
        checked(&mut shared(
            &replica,
            &["queue", "dispatch", "920", "--connection", "reports"],
        ));
        let status = checked(&mut shared(
            &replica,
            &["queue", "status", "--connection", "reports"],
        ));
        assert!(String::from_utf8_lossy(&status.stdout).contains("paused=true"));
        checked(&mut shared(
            &app,
            &["queue", "continue", "--connection", "reports"],
        ));
        checked(&mut shared(
            &replica,
            &["queue", "work", "--once", "--connection", "reports"],
        ));
        assert!(replica.join("storage/reports/920.txt").is_file());

        checked(&mut shared(
            &app,
            &["queue", "dispatch", "901", "--connection", "reports"],
        ));
        checked(&mut shared(
            &app,
            &["queue", "dispatch", "922", "--connection", "reports"],
        ));
        let mut remote_worker = ManagedChild::start(&mut shared(
            &replica,
            &["queue", "work", "--connection", "reports"],
        ));
        remote_worker.wait_file(&replica.join("job-active"));
        checked(&mut shared(&app, &["queue", "restart", "--all"]));
        assert!(remote_worker
            .0
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_none());
        fs::write(replica.join("release-job"), "").unwrap();
        assert!(
            String::from_utf8_lossy(&remote_worker.finish().stdout).contains("restart requested")
        );
        assert!(replica.join("storage/reports/901.txt").is_file());
        assert!(!replica.join("storage/reports/922.txt").is_file());
        checked(&mut shared(
            &replica,
            &["queue", "work", "--once", "--connection", "reports"],
        ));
        assert!(replica.join("storage/reports/922.txt").is_file());

        checked(&mut shared(&replica, &["schedule", "pause"]));
        let status = checked(&mut shared(&app, &["schedule", "status"]));
        assert!(String::from_utf8_lossy(&status.stdout).contains("paused=true"));
        let mut remote_scheduler =
            ManagedChild::start(&mut shared(&replica, &["schedule", "work"]));
        remote_scheduler.wait_file(&replica.join("scheduler-ready"));
        assert!(!replica.join("process-active").is_file());
        checked(&mut shared(&app, &["schedule", "continue"]));
        remote_scheduler.wait_file(&replica.join("process-active"));
        checked(&mut shared(&app, &["schedule", "interrupt"]));
        assert!(String::from_utf8_lossy(&remote_scheduler.finish().stdout)
            .contains("interrupt requested"));
        fs::write(replica.join("release-process"), "").unwrap();
        let status = checked(&mut shared(&app, &["schedule", "status"]));
        assert!(String::from_utf8_lossy(&status.stdout).contains("paused=false generation=1"));
        assert!(!replica.join("escaped-process").is_file());

        let invalid_transport = shared(&replica, &["schedule", "status"])
            .env("RF_CONTROL_REDIS_URL", "redis://192.0.2.10:6379")
            .output()
            .unwrap();
        assert!(!invalid_transport.status.success());
        assert!(String::from_utf8_lossy(&invalid_transport.stderr).contains("pure ML-KEM"));
    }
}
