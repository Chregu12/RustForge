use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::ValueEnum;

use super::is_windows_device_name;

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub enum Template {
    #[default]
    Web,
    Api,
}

const SQLITE_SETUP: &str = r#"    DB::connection(":memory:")?;
    DB::statement(
        "CREATE TABLE IF NOT EXISTS posts (id INTEGER PRIMARY KEY, title TEXT, body TEXT)",
    )?;"#;

const POSTGRES_SETUP: &str = r#"    let url = std::env::var("DATABASE_URL").map_err(|_| "Set DATABASE_URL to a PostgreSQL URL")?;
    if !url.starts_with("postgres://") && !url.starts_with("postgresql://") {
        return Err("DATABASE_URL must be a PostgreSQL URL".into());
    }
    DB::connection(&url).map_err(|_| "Cannot connect to PostgreSQL using DATABASE_URL")?;
    DB::statement(
        "CREATE TABLE IF NOT EXISTS posts (id BIGSERIAL PRIMARY KEY, title TEXT, body TEXT)",
    )
    .map_err(|_| "Cannot create the posts table in PostgreSQL")?;"#;

/// Generate the facade blog API with a local framework dependency.
pub fn minimal(destination: &Path, framework: Option<&Path>, postgres: bool) -> Result<()> {
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .context("Expected a new directory with a valid Cargo package name")?;
    anyhow::ensure!(
        valid_project_name(name)
            && !matches!(name, "test" | "build" | "deps" | "examples" | "incremental"),
        "Use a portable Cargo package name starting with a lowercase letter. Digits, hyphens and underscores are allowed."
    );

    let default_checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let environment = std::env::var_os("RF_FRAMEWORK_PATH").map(PathBuf::from);
    let package = resolve_framework(
        framework
            .or(environment.as_deref())
            .unwrap_or(&default_checkout),
    )?;
    let checkout = package
        .parent()
        .and_then(Path::parent)
        .context("Expected /crates/rf under the workspace")?;
    let source = fs::read_to_string(checkout.join("examples/blog-slice/src/main.rs"))
        .context("Missing blog-slice application in the RustForge checkout")?
        .replace("\r\n", "\n");
    let (_, source) = source
        .split_once("use rf::prelude::*;")
        .context("Missing RF prelude in the blog-slice example")?;
    let (shared, _) = source
        .split_once("\n#[tokio::main]")
        .or_else(|| source.split_once("\nfn main()"))
        .context("Missing blog-slice entry point")?;
    let shared = shared
        .replace("axum::response::IntoResponse", "IntoResponse")
        .replace(
            "/// Wire the routes and return the served router (registers on the global router).",
            "/// Register the blog routes.",
        )
        .replace("fn build_app() -> Application {", "fn routes() {")
        .replace("    Application::from_routes(rf::global_router())\n", "");
    anyhow::ensure!(
        shared.contains("fn routes() {"),
        "Missing route registration in the blog-slice example"
    );

    let (database_setup, features) = if postgres {
        (POSTGRES_SETUP, "")
    } else {
        (SQLITE_SETUP, ", features = [\"sqlite\"]")
    };
    let application = format!(
        r#"use rf::prelude::*;{}

fn main() -> Result<(), Box<dyn std::error::Error>> {{
{database_setup}
    let port = std::env::var("PORT").map_or(Ok(3000), |port| port.parse::<u16>())?;
    routes();
    rf::run(("127.0.0.1", port))?;
    Ok(())
}}
"#,
        shared.trim_end()
    );
    let toolchain = fs::read(checkout.join("rust-toolchain.toml"))?;
    // Cargo prunes the workspace lock and adds the generated application on its first build.
    let lockfile = fs::read(checkout.join("Cargo.lock"))?;
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()
        .context("Parent directory must exist")?;
    let project = parent.join(name);
    let dependency_path = starter_dependency(&package, &project)?;
    if dependency_path
        .as_str()
        .is_some_and(|value| Path::new(value).is_absolute())
    {
        eprintln!(
            "RustForge and the app are on different volumes. Cargo.toml will use absolute paths."
        );
    }
    let patches = transport_patches_from(&package, Some(&project))?;
    let manifest = format!(
        r#"[package]
name = "{name}"
version = "0.1.0"
edition = "2021"
publish = false

[dependencies]
rf = {{ path = {dependency_path}, default-features = false{features} }}

# Keep the build-time SQLx macros loadable when stripping the application.
[profile.dev.package.sqlx-macros]
strip = "none"

[profile.release.package.sqlx-macros]
strip = "none"

[workspace]
{patches}"#
    );

    fs::create_dir(&project)
        .with_context(|| format!("Cannot create new directory {}", destination.display()))?;
    fs::create_dir(project.join("src"))?;
    fs::write(project.join("src/main.rs"), application)?;
    fs::write(project.join("Cargo.toml"), manifest)?;
    fs::write(project.join("Cargo.lock"), lockfile)?;
    fs::write(project.join("rust-toolchain.toml"), toolchain)?;
    fs::write(project.join(".gitignore"), "/target/\n.env\n")?;
    if postgres {
        println!("Created {} with PostgreSQL.", destination.display());
        println!(
            "Set DATABASE_URL to a dedicated PostgreSQL database. Startup creates the posts table."
        );
    } else {
        println!("Created {} with in-memory SQLite.", destination.display());
    }
    println!("Run cargo run from that directory, then open http://127.0.0.1:3000/posts");
    Ok(())
}

fn starter_dependency(path: &Path, project: &Path) -> Result<toml::Value> {
    use std::path::Component;
    // Relative paths cannot cross Windows drive letters or UNC shares.
    // Both inputs are based on canonical directories at this point.
    if let (Some(Component::Prefix(dependency)), Some(Component::Prefix(app))) =
        (path.components().next(), project.components().next())
    {
        if dependency != app {
            return Ok(toml::Value::String(
                path.to_str().context("Expected a UTF-8 path")?.to_owned(),
            ));
        }
    }
    let path = pathdiff::diff_paths(path, project)
        .filter(|path| path.is_relative())
        .context("Cannot make the RustForge dependency path relative")?;
    Ok(toml::Value::String(
        path.to_str().context("Expected a UTF-8 path")?.to_owned(),
    ))
}

#[cfg(all(test, windows))]
#[test]
fn manifest_paths_cross_windows_volumes_without_losing_the_drive() {
    let project = Path::new(r"C:\work\my app");
    for package in [
        r"D:\framework\crates\rf",
        r"\\server\share\vendor\sqlx-core",
    ] {
        let literal = starter_dependency(Path::new(package), project).unwrap();
        let manifest: toml::Value = toml::from_str(&format!("path = {literal}")).unwrap();
        assert_eq!(manifest["path"].as_str(), Some(package));
    }
    let sibling = starter_dependency(Path::new(r"C:\work\framework\crates\rf"), project).unwrap();
    assert_eq!(sibling.as_str(), Some(r"..\framework\crates\rf"));
}

pub fn run_with_template(
    name: &str,
    framework: Option<&Path>,
    template: Template,
    legacy: bool,
) -> Result<()> {
    anyhow::ensure!(
        valid_project_name(name),
        "Use a lowercase letter first, followed by lowercase letters, numbers, hyphens or underscores. Choose a portable directory name."
    );
    let environment = std::env::var_os("RF_FRAMEWORK_PATH").map(PathBuf::from);
    let framework = if legacy {
        anyhow::ensure!(
            framework.is_none(),
            "Choose either the checkout or the legacy tag"
        );
        None
    } else {
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        Some(resolve_framework(
            framework.or(environment.as_deref()).unwrap_or(&checkout),
        )?)
    };
    let project = Path::new(name);
    fs::create_dir(project)
        .with_context(|| format!("could not create project directory {name}"))?;

    scaffold(project, name, framework.as_deref(), template)?;

    if !std::process::Command::new("git")
        .args(["init", "--", name])
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("Git initialization skipped. The application files are ready.");
    }

    println!("Created {name}");
    if framework.is_none() {
        eprintln!("  Legacy tag v1.0.0-rc.2 has no RustForge ML-KEM policy. Use only for legacy compatibility tests.");
    }
    println!("  cd {name}");
    if matches!(template, Template::Api) {
        println!("  forge migrate run");
    }
    println!("  forge serve --host 127.0.0.1");
    println!("  cargo test");
    Ok(())
}

fn valid_project_name(name: &str) -> bool {
    name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte))
        && !is_windows_device_name(name)
}

pub(super) fn resolve_framework(checkout: &Path) -> Result<PathBuf> {
    let package = checkout.canonicalize()?.join("crates/rf");
    anyhow::ensure!(
        package.join("Cargo.toml").is_file(),
        "RustForge checkout missing. Set RF_FRAMEWORK_PATH or pass --framework-path"
    );
    let _ = transport_patches(&package)?;
    Ok(package)
}

/// Cargo ignores `[patch]` in dependency manifests. Repeat the exact pins in
/// the new application, even when the only selected database is SQLite.
pub fn transport_patches(package: &Path) -> Result<String> {
    transport_patches_from(package, None)
}

fn transport_patches_from(package: &Path, project: Option<&Path>) -> Result<String> {
    use std::fmt::Write;
    let vendor = package
        .parent()
        .and_then(Path::parent)
        .context("Expected /crates/rf under the workspace")?
        .join("vendor");
    let mut section = String::from("\n[patch.crates-io]\n");
    for name in [
        "sqlx-core",
        "sqlx-postgres",
        "sqlx-mysql",
        "mongodb",
        "tiberius",
    ] {
        let path = vendor.join(name);
        anyhow::ensure!(path.join("Cargo.toml").is_file(),
            "Missing ML-KEM transport in {}. Point --framework-path at a complete RustForge checkout.", path.display());
        let path = match project {
            Some(project) => starter_dependency(&path, project)?.to_string(),
            None => serde_json::to_string(&path)?,
        };
        writeln!(section, "{name} = {{ path = {path} }}")?;
    }
    Ok(section)
}

fn scaffold(
    project: &Path,
    name: &str,
    framework: Option<&Path>,
    template: Template,
) -> Result<()> {
    let dependency = |package: &str| -> Result<String> {
        Ok(match framework {
            Some(path) => format!(
                "path = {}",
                toml::Value::String(
                    path.with_file_name(package)
                        .to_str()
                        .context("RustForge path must be UTF-8")?
                        .to_owned()
                )
            ),
            None => {
                r#"git = "https://github.com/Chregu12/RustForge", tag = "v1.0.0-rc.2""#.to_owned()
            }
        })
    };
    let scheduler_dependencies = match framework {
        Some(path) => {
            let scheduler = path
                .parent()
                .and_then(Path::parent)
                .context("Expected /crates/rf under the workspace")?
                .join("extensions/rf-scheduler");
            format!(
                "rf-scheduler = {{ path = {}, features = [\"process-tasks\"] }}\nasync-trait = \"0.1\"\nsha2 = \"0.10\"\ntracing-subscriber = \"0.3\"\n",
                toml::Value::String(scheduler.to_str().context("Scheduler path must be UTF-8")?.to_owned()),
            )
        }
        None => String::new(),
    };
    let api = matches!(template, Template::Api);
    for directory in [
        "config",
        "src/models",
        "src/controllers",
        "src/migrations",
        "database/seeders",
        "tests",
    ] {
        fs::create_dir_all(project.join(directory))?;
    }
    // Link every generator to the application. A bad generated module must be
    // caught by cargo test even before its first route is added.
    for module in [
        "commands",
        "events",
        "listeners",
        "mail",
        "middleware",
        "notifications",
        "policies",
        "requests",
        "resources",
    ] {
        let directory = project.join("src").join(module);
        fs::create_dir(&directory)?;
        fs::write(directory.join("mod.rs"), "")?;
    }
    fs::write(
        project.join("src/commands/mod.rs"),
        include_str!("templates/new/commands.rs.in"),
    )?;
    fs::create_dir(project.join("src/jobs"))?;
    fs::write(
        project.join("src/jobs/mod.rs"),
        include_str!("templates/new/register_jobs.rs.in").replace(
            "@QUEUE_BUSY_HOOK@",
            if framework.is_some() {
                "/// Handle a depth threshold breach emitted by the queue monitor.\npub async fn queue_busy(_event: &rf::background::queue::QueueBusy) -> anyhow::Result<()> {\n    Ok(())\n}\n"
            } else {
                ""
            },
        ),
    )?;
    fs::write(
        project.join("Cargo.toml"),
        include_str!("templates/new/Cargo.toml.in")
            .replace("@NAME@", name)
            .replace(
                "@TRANSPORT_PATCHES@",
                &framework
                    .map(transport_patches)
                    .transpose()?
                    .unwrap_or_default(),
            )
            .replace("@API@", if api { "true" } else { "false" })
            .replace(
                "@OCTANE_RUNNER@",
                if framework.is_some() {
                    "octane-runner = 1\n"
                } else {
                    ""
                },
            )
            .replace(
                "@SCHEDULE_RUNNER@",
                if framework.is_some() {
                    "schedule-runner = 1\n"
                } else {
                    ""
                },
            )
            .replace("@DEPENDENCY@", &dependency("rf")?)
            .replace("@CACHE_DEPENDENCY@", &dependency("rf-cache")?)
            .replace("@SCHEDULER_DEPENDENCIES@", &scheduler_dependencies)
            .replace(
                "@LEGACY_TIME_DEPENDENCY@",
                if framework.is_none() {
                    "sea-orm = { version = \"1.1\", default-features = false, features = [\"with-time\"] }\n"
                } else {
                    ""
                },
            )
            .replace(
                "@SCHEDULER_FEATURES@",
                if framework.is_some() {
                    "[features]\nschedule-redis = [\"rf-scheduler/redis-locks\"]\nqueue-redis = [\"rf/queue-redis\"]\n\n"
                } else {
                    ""
                },
            )
            .replace(
                "@LOCAL_FEATURES@",
                if framework.is_some() {
                    r#", features = ["queue-database", "octane", "sqlite"], default-features = false"#
                } else {
                    ""
                },
            ),
    )?;
    fs::write(
        project.join("config/app.json"),
        "{\n  \"host\": \"127.0.0.1\",\n  \"port\": 3000\n}\n",
    )?;
    fs::write(
        project.join("src/project_commands.rs"),
        include_str!("project_commands.rs"),
    )?;
    fs::write(
        project.join("src/console.rs"),
        include_str!("templates/new/console.rs.in"),
    )?;
    fs::write(
        project.join("src/settings.rs"),
        include_str!("templates/new/settings.rs.in"),
    )?;
    // The published Git tag predates the database worker's lease support.
    // Never start a consumer using an incompatible reservation protocol.
    fs::write(
        project.join("src/worker.rs"),
        if framework.is_some() {
            include_str!("templates/new/jobs.rs.in")
        } else {
            include_str!("templates/new/jobs_legacy.rs.in")
        },
    )?;
    if framework.is_some() {
        fs::write(
            project.join("src/control.rs"),
            include_str!("templates/new/control.rs.in"),
        )?;
        fs::write(
            project.join("src/schedule.rs"),
            include_str!("templates/new/register_schedule.rs.in"),
        )?;
    }
    fs::write(
        project.join("src/schedule_runner.rs"),
        if framework.is_some() {
            include_str!("templates/new/schedule_runner.rs.in")
        } else {
            include_str!("templates/new/schedule_legacy.rs.in")
        },
    )?;
    let main = include_str!("templates/new/main.rs.in");
    // The pre-release Git tag also predates rf::Application.
    let server = if framework.is_some() {
        "rf::Application::from_router(router).serve_configured(listener, tls)"
    } else {
        "axum::serve(listener, router)"
    };
    fs::write(
        project.join("src/main.rs"),
        main.replace("@SERVE@", server)
            .replace(
                "@CONTROL_MODULE@",
                if framework.is_some() {
                    "mod control;\n"
                } else {
                    ""
                },
            )
            .replace(
                "@TRANSPORT@",
                if framework.is_some() {
                    r#"    let tls = rf::tls::Https::from_env()?;
    let scheme = if tls.is_some() { "https" } else { "http" };
"#
                } else {
                    "    let scheme = \"http\";\n"
                },
            )
            .replace(
                "@OCTANE@",
                if framework.is_some() {
                    concat!("    ", include_str!("templates/new/octane.rs.in"))
                } else {
                    ""
                },
            ),
    )?;
    fs::write(
        project.join("src/migrations.rs"),
        include_str!("templates/new/migrations.rs.in"),
    )?;
    fs::write(
        project.join("database/seeders/mod.rs"),
        include_str!("templates/new/seeders.rs.in"),
    )?;
    let default_seeder = if api {
        include_str!("templates/new/database_seeder.rs.in").to_owned()
    } else {
        include_str!("templates/new/seeder.rs.in").replace("@SEEDER@", "DatabaseSeeder")
    };
    fs::write(
        project.join("database/seeders/database_seeder.rs"),
        default_seeder,
    )?;
    let api_route = if api {
        "routes.into_iter().chain(controllers::posts::PostController::routes()).collect()"
    } else {
        "routes"
    };
    fs::write(
        project.join("src/lib.rs"),
        include_str!("templates/new/lib.rs.in")
            .replace("@NAME@", name)
            .replace(
                "@READY_SQL@",
                if api {
                    "SELECT id, title FROM posts WHERE 1 = 0"
                } else {
                    "SELECT 1"
                },
            )
            .replace("@API_ROUTE@", api_route)
            .replace(
                "@SCHEDULE_MODULE@",
                if framework.is_some() {
                    "pub mod schedule;\n"
                } else {
                    ""
                },
            ),
    )?;
    fs::write(
        project.join("src/models/mod.rs"),
        if api {
            "pub mod post;\npub use post::Post;\n"
        } else {
            ""
        },
    )?;
    fs::write(
        project.join("src/controllers/mod.rs"),
        if api { "pub mod posts;\n" } else { "" },
    )?;
    fs::write(
        project.join("tests/http.rs"),
        include_str!("templates/new/http.rs.in").replace(
            "@API_TEST@",
            if api {
                include_str!("templates/new/api_test.rs.in")
            } else {
                ""
            },
        ),
    )?;
    fs::write(
        project.join("tests/file_cache.rs"),
        include_str!("templates/new/file_cache.rs.in").replace("@NAME@", name),
    )?;
    if api {
        fs::write(
            project.join("src/models/post.rs"),
            super::make::render_record("Post", "posts", false)?,
        )?;
        fs::write(
            project.join("src/controllers/posts.rs"),
            super::make::render_api_controller(
                "PostController",
                "posts",
                "use crate::models::post::{CreatePost as Input, Post as Record};",
            ),
        )?;
        let migration = project.join("src/migrations/20000101000000_create_posts_table");
        fs::create_dir(&migration)?;
        fs::write(
            migration.join("up.sql"),
            "CREATE TABLE posts (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL);\n",
        )?;
        fs::write(
            migration.join("up.postgres.sql"),
            "CREATE TABLE posts (id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, title TEXT NOT NULL);\n",
        )?;
        fs::write(migration.join("down.sql"), "DROP TABLE posts;\n")?;
    }

    fs::write(
        project.join(".gitignore"),
        "/target\n.env\n/database/*.sqlite*\n/bootstrap/cache/\n/storage/\n",
    )?;
    fs::write(
        project.join(".env.example"),
        "# Export these variables before starting the application.\nAPP_ENV=local\nHOST=127.0.0.1\nPORT=3000\nDATABASE_URL=sqlite://database/app.sqlite?mode=rwc\n# For the API in production, supply JWT_SECRET from a secret manager.\n",
    )?;
    fs::write(
        project.join("README.md"),
        include_str!("templates/new/README.md.in")
            .replace("@NAME@", name)
            .replace(
                "@OCTANE_USAGE@", if framework.is_some() {
                    "## Persistent HTTP workers\n\nRun `forge octane:install` once for `config/octane.json`. Start the server with `forge octane:start --workers 2` and check its address using `forge octane:status --json`. Each slot owns an independent database pool. Budget for the replacement pools when using `forge octane:reload`. For development, add `--watch` to rebuild when source files change. Use `forge octane:stop` to drain connections.\n\n"
                } else { "" },
            )
            .replace(
                "@STORAGE_USAGE@",
                if framework.is_some() {
                    "The default file storage uses no AWS SDK. Add `storage-s3` to the `rf` feature list in `Cargo.toml` for S3 support. Rebuild and commit the updated lockfile before deploying."
                } else {
                    ""
                },
            )
            .replace(
                "@API_USAGE@",
                if api {
                    include_str!("templates/new/api_usage.md.in")
                } else {
                    ""
                },
            )
            .replace(
                "@SCHEDULE_USAGE@",
                if framework.is_some() {
                    include_str!("templates/new/schedule_usage.md.in")
                } else {
                    ""
                },
            )
            .replace(
                "@QUEUE_USAGE@",
                if framework.is_some() {
                    include_str!("templates/new/queue_usage.md.in")
                } else {
                    "This project uses the published Git tag `v1.0.0-rc.2`. It serves HTTP via Axum directly and cannot run the database queue commands. To use the newer server middleware and worker, create a project with `forge new ... --framework-path /path/to/RustForge`."
                },
            ),
    )?;
    Ok(())
}
