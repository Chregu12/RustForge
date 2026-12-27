use anyhow::Result;
use colored::*;
use handlebars::Handlebars;
use inflector::Inflector;
use serde_json::json;
use std::fs;
use std::path::Path;

use super::{ensure_forge_project, is_windows_device_name};
use crate::interactive;

mod json_api;
pub use json_api::resource as json_api_resource;

pub(crate) fn validate_name(name: &str) -> Result<()> {
    anyhow::ensure!(
        name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && name
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-'))
            && name.to_pascal_case() != "Self",
        "Use a letter followed by letters, digits, hyphens or underscores"
    );
    Ok(())
}

fn write_new(path: &str, contents: impl AsRef<[u8]>) -> Result<()> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    file.write_all(contents.as_ref())?;
    Ok(())
}

fn generated_source_path(directory: &str, stem: &str) -> Result<String> {
    anyhow::ensure!(
        !is_windows_device_name(stem),
        "{stem} is a reserved Windows filename"
    );
    validate_name(stem)?;
    anyhow::ensure!(
        !matches!(
            stem,
            "as" | "break"
                | "const"
                | "continue"
                | "crate"
                | "else"
                | "enum"
                | "extern"
                | "false"
                | "fn"
                | "for"
                | "if"
                | "impl"
                | "in"
                | "let"
                | "loop"
                | "match"
                | "mod"
                | "move"
                | "mut"
                | "pub"
                | "ref"
                | "return"
                | "self"
                | "static"
                | "struct"
                | "super"
                | "trait"
                | "true"
                | "type"
                | "unsafe"
                | "use"
                | "where"
                | "while"
                | "async"
                | "await"
                | "dyn"
                | "abstract"
                | "become"
                | "box"
                | "do"
                | "final"
                | "macro"
                | "override"
                | "priv"
                | "typeof"
                | "unsized"
                | "virtual"
                | "yield"
                | "try"
                | "gen"
        ),
        "{stem} is a reserved Rust module name"
    );
    Ok(format!("{directory}/{stem}.rs"))
}

pub async fn model(
    name: &str,
    with_migration: bool,
    timestamps: bool,
    soft_deletes: bool,
) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!("{}", format!("Generating model: {}", name).green().bold());

    let model_name = name.to_pascal_case();
    let table_name = name.to_snake_case().to_plural();

    // Create model file
    let model_path = generated_source_path("src/models", &name.to_snake_case())?;

    if Path::new(&model_path).exists() {
        anyhow::bail!("Model already exists: {}", model_path);
    }

    let model_content = render_model(&model_name, &table_name, timestamps, soft_deletes)?;

    // Ensure models directory exists
    fs::create_dir_all("src/models")?;
    write_new(&model_path, model_content)?;

    println!("  {} Created: {}", "✓".green(), model_path);

    // Update src/models/mod.rs
    register_module("src/models", &name.to_snake_case(), Some(&model_name))?;

    // Create migration if requested
    if with_migration {
        let migration_name = format!("create_{}_table", table_name);
        write_configured_migration(&migration_name, true, timestamps, soft_deletes).await?;
    }

    println!();
    println!("{}", "Model generated successfully!".green().bold());

    Ok(())
}

pub async fn controller(
    name: &str,
    api: bool,
    register: Option<bool>,
    invokable: bool,
) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!(
        "{}",
        format!("Generating controller: {}", name).green().bold()
    );

    let controller_name = if name.ends_with("Controller") {
        name.to_pascal_case()
    } else {
        format!("{}Controller", name.to_pascal_case())
    };

    let controller_path =
        generated_source_path("src/controllers", &controller_name.to_snake_case())?;

    if Path::new(&controller_path).exists() {
        anyhow::bail!("Controller already exists: {}", controller_path);
    }

    let mut controller_content = if api {
        generate_api_controller_content(&controller_name)?
    } else if invokable {
        format!("pub struct {controller_name};\n\nimpl {controller_name} {{\n    pub async fn invoke() -> &'static str {{\n        \"OK\"\n    }}\n}}\n")
    } else {
        generate_web_controller_content(&controller_name)?
    };
    if let Some(resource) = register {
        anyhow::ensure!(api, "Route registration requires an API controller");
        let lib = fs::read_to_string("src/lib.rs")?;
        anyhow::ensure!(lib.contains("inventory::collect!(ControllerRoutes);"),
              "This starter predates controller discovery. Generate the controller without --routes and merge its routes explicitly.");
        let table = controller_name
            .strip_suffix("Controller")
            .unwrap_or(&controller_name)
            .to_snake_case()
            .to_plural();
        let manifest = fs::read_to_string("Cargo.toml")?;
        anyhow::ensure!(
            !(table == "posts" && manifest.lines().any(|line| line.trim() == "api = true")),
            "The API starter already registers /api/posts"
        );
        let methods = if resource {
            format!("{controller_name}::routes")
        } else {
            format!("|| {controller_name}::routes().into_iter().take(1).collect()")
        };
        controller_content.push_str(&format!("\ninventory::submit! {{\n    crate::ControllerRoutes(\"{controller_name}\", {methods})\n}}\n"));
    }

    // Ensure controllers directory exists
    fs::create_dir_all("src/controllers")?;
    write_new(&controller_path, controller_content)?;

    println!("  {} Created: {}", "✓".green(), controller_path);

    // Update src/controllers/mod.rs
    register_module("src/controllers", &controller_name.to_snake_case(), None)?;

    println!();
    println!("{}", "Controller generated successfully!".green().bold());

    Ok(())
}

pub async fn migration(name: &str) -> Result<()> {
    write_configured_migration(name, false, true, false).await
}

async fn write_configured_migration(
    name: &str,
    model: bool,
    timestamps: bool,
    soft_deletes: bool,
) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!(
        "{}",
        format!("Generating migration: {}", name).green().bold()
    );

    // Generate timestamp
    let timestamp = jiff::Timestamp::now().strftime("%Y%m%d%H%M%S");
    let migration_name = name.to_snake_case();

    // Canonical convention: a timestamped directory with up.sql + down.sql.
    // All three generators (forge-cli, rf-scaffold, foundry-cli) emit this format.
    // The application runner applies these files using forge migrate run.
    let migration_dir = format!("src/migrations/{}_{}", timestamp, migration_name);
    let up_file = format!("{migration_dir}/up.sql");
    let down_file = format!("{migration_dir}/down.sql");

    if Path::new(&migration_dir).exists() {
        anyhow::bail!("Migration already exists: {}", migration_dir);
    }

    let (up_content, down_content) = if timestamps && !soft_deletes {
        generate_migration_sql(&migration_name, model)
    } else {
        migration_sql(&migration_name, model, timestamps, soft_deletes)
    };

    // Create migration directory and write up.sql / down.sql
    fs::create_dir_all("src/migrations")?;
    fs::create_dir(&migration_dir)?;
    write_new(&up_file, &up_content)?;
    write_new(&down_file, down_content)?;
    if migration_name.starts_with("create_") && migration_name.ends_with("_table") {
        // Only adapt the boilerplate generated above. The runner never
        // rewrites application-provided SQL.
        let postgres = up_content
            .replace(
                "INTEGER PRIMARY KEY AUTOINCREMENT",
                "BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY",
            )
            .replace(" TIMESTAMP NOT NULL", " TIMESTAMPTZ NOT NULL")
            .replace(" TIMESTAMP NULL", " TIMESTAMPTZ NULL");
        let path = format!("{migration_dir}/up.postgres.sql");
        write_new(&path, postgres)?;
        println!("  {} Created: {}", "✓".green(), path);
    }

    println!("  {} Created: {}", "✓".green(), up_file);
    println!("  {} Created: {}", "✓".green(), down_file);
    println!();
    println!("{}", "Migration generated successfully!".green().bold());
    println!("Run {} to apply migrations", "forge migrate run".cyan());

    Ok(())
}

pub async fn command(name: &str) -> Result<()> {
    command_with_signature(name, None)
}

pub fn command_with_signature(name: &str, signature: Option<&str>) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!("{}", format!("Generating command: {}", name).green().bold());

    let command_name = name.to_pascal_case();
    let command_path = generated_source_path("src/commands", &name.to_snake_case())?;

    if Path::new(&command_path).exists() {
        anyhow::bail!("Command already exists: {}", command_path);
    }

    anyhow::ensure!(
        super::project::has_runner("command-runner")?,
        "This starter needs the command-runner support from a current Forge template"
    );
    let default = name.to_snake_case().replace('_', "-");
    let signature = signature.unwrap_or(&default);
    anyhow::ensure!(
        signature.len() <= 96
            && !matches!(signature, "list" | "help")
            && signature
                .split(':')
                .all(|part| part.starts_with(|c: char| c.is_ascii_lowercase())
                    && part.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b == b'-'
                        || b == b'_')),
        "Use a lowercase command name, e.g. notes:export. list and help are reserved."
    );
    let command_content = include_str!("templates/make/command.rs.in")
        .replace("@CLASS@", &command_name)
        .replace("@SIGNATURE@", signature);

    // Ensure commands directory exists
    fs::create_dir_all("src/commands")?;
    write_new(&command_path, command_content)?;
    register_module("src/commands", &name.to_snake_case(), None)?;

    println!("  {} Created: {}", "✓".green(), command_path);
    println!();
    println!("  forge app:{signature} --help");

    Ok(())
}

// Helper functions for content generation

pub(super) fn render_record(model: &str, table: &str, timestamps: bool) -> Result<String> {
    render_model(model, table, timestamps, false)
}

fn render_model(model: &str, table: &str, timestamps: bool, soft_deletes: bool) -> Result<String> {
    validate_name(model)?;
    anyhow::ensure!(
        table
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
            && table
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_'),
        "invalid table name"
    );
    let timestamps = if timestamps {
        ("    #[serde(with = \"time::serde::rfc3339\")]\n    pub created_at: time::OffsetDateTime,\n    #[serde(with = \"time::serde::rfc3339\")]\n    pub updated_at: time::OffsetDateTime,\n",
         ", created_at, updated_at", ", updated_at = CURRENT_TIMESTAMP")
    } else {
        ("", "", "")
    };
    let mut columns = timestamps.0.to_owned();
    let mut fields = timestamps.1.to_owned();
    let mut defaults = String::new();
    if !columns.is_empty() {
        defaults.push_str("            created_at: time::OffsetDateTime::UNIX_EPOCH,\n            updated_at: time::OffsetDateTime::UNIX_EPOCH,\n");
    }
    let mut active = "";
    let mut restore = "";
    let mut delete = "DELETE FROM \"@TABLE@\"";
    if soft_deletes {
        columns.push_str("    #[serde(default, with = \"time::serde::rfc3339::option\")]\n    pub deleted_at: Option<time::OffsetDateTime>,\n");
        defaults.push_str("            deleted_at: None,\n");
        fields.push_str(", deleted_at");
        active = " AND deleted_at IS NULL";
        restore = include_str!("templates/make/soft_deletes.rs.in");
        delete = "UPDATE \"@TABLE@\" SET deleted_at = CURRENT_TIMESTAMP@SET_UPDATED@";
    }
    Ok(include_str!("templates/new/post.rs.in")
        .replace("@RESTORE@", restore)
        .replace("@DELETE@", delete)
        .replace("@ACTIVE@", active)
        .replace("@MODEL@", model)
        .replace("@TABLE@", table)
        .replace("@TIMESTAMPS@", &columns)
        .replace("@DEFAULT_TIMESTAMPS@", &defaults)
        .replace("@FIELDS@", &fields)
        .replace("@SET_UPDATED@", timestamps.2))
}

pub(super) fn render_api_controller(controller: &str, table: &str, source: &str) -> String {
    include_str!("templates/new/posts.rs.in")
        .replace("@CONTROLLER@", controller)
        .replace("@SOURCE@", source)
        .replace("@BASE@", &format!("/api/{table}"))
}

fn generate_api_controller_content(controller_name: &str) -> Result<String> {
    let model = controller_name
        .strip_suffix("Controller")
        .unwrap_or(controller_name);
    validate_name(model)?;
    let module = model.to_snake_case();
    let table = module.to_plural();
    let model_source = generated_source_path("src/models", &module)?;
    let source = if Path::new(&model_source).is_file() {
        format!("use crate::models::{module}::{{{model} as Record, Create{model} as Input}};")
    } else {
        // A controller can be generated before a matching model exists.
        // Keep that contract local until the user chooses a model.
        let record = render_record("Record", &table, false)?;
        let record = record
            .lines()
            .map(|line| {
                if line.is_empty() {
                    String::new()
                } else {
                    format!("    {line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!("pub mod records {{\n{record}\n}}\nuse records::{{CreateRecord as Input, Record}};")
    };
    Ok(render_api_controller(controller_name, &table, &source))
}

fn generate_web_controller_content(controller_name: &str) -> Result<String> {
    let template = r#"use axum::{
    extract::Path,
    response::Html,
};

pub struct {{controller_name}};

impl {{controller_name}} {
    pub async fn index() -> Html<String> {
        Html("<h1>Index</h1>".to_string())
    }

    pub async fn show(Path(id): Path<i32>) -> Html<String> {
        Html(format!("<h1>Show {}</h1>", id))
    }
}
"#;

    let mut handlebars = Handlebars::new();
    handlebars.register_template_string("controller", template)?;

    let data = json!({
        "controller_name": controller_name,
    });

    Ok(handlebars.render("controller", &data)?)
}

/// Generate canonical plain-SQL migration content (up.sql, down.sql).
///
/// All three generators (forge-cli, rf-scaffold, foundry-cli) now emit this same
/// convention: plain SQLite DDL files in a timestamped directory.
///
/// Starter applications apply these files with `forge migrate run`.
///
/// Returns `(up_sql, down_sql)`.
fn generate_migration_sql(name: &str, model: bool) -> (String, String) {
    migration_sql(name, model, true, false)
}

fn migration_sql(
    name: &str,
    model: bool,
    timestamps: bool,
    soft_deletes: bool,
) -> (String, String) {
    let is_create = name.starts_with("create_") && name.ends_with("_table");

    if is_create {
        let table_name = name
            .strip_prefix("create_")
            .and_then(|s| s.strip_suffix("_table"))
            .unwrap_or(name);

        let mut columns = vec!["id INTEGER PRIMARY KEY AUTOINCREMENT"];
        if model {
            columns.push("title TEXT NOT NULL");
        }
        if timestamps {
            columns.extend([
                "created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP",
                "updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP",
            ]);
        }
        if soft_deletes {
            columns.push("deleted_at TIMESTAMP NULL");
        }
        let columns = columns.join(",\n    ");
        let up = format!(
            "-- Up migration: {name}\n\
             -- Canonical RustForge plain-SQL migration.\n\
             -- Apply with forge migrate run.\n\n\
             CREATE TABLE \"{table_name}\" (\n    {columns}\n);\n"
        );
        let down = format!(
            "-- Down migration: {name}\n\
             DROP TABLE IF EXISTS \"{table_name}\";\n"
        );
        (up, down)
    } else {
        let up = format!(
            "-- Up migration: {name}\n\
             -- Canonical RustForge plain-SQL migration.\n\
             -- Apply with forge migrate run.\n\
             --\n\
             -- TODO: Write your migration SQL here.\n"
        );
        let down = format!(
            "-- Down migration: {name}\n\
             -- TODO: Reverse the up migration.\n"
        );
        (up, down)
    }
}

fn register_module(directory: &str, file: &str, export: Option<&str>) -> Result<()> {
    use std::io::Write;
    let path = Path::new(directory).join("mod.rs");
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let lines = module_declarations(&content, file, export);
    if !lines.is_empty() {
        let mut module = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)?;
        if !content.is_empty() && !content.ends_with('\n') {
            writeln!(module)?;
        }
        writeln!(module, "{}", lines.join("\n"))?;
    }
    Ok(())
}

fn module_declarations(content: &str, file: &str, export: Option<&str>) -> Vec<String> {
    let mut lines = vec![format!("pub mod {file};")];
    if let Some(symbol) = export {
        lines.push(format!("pub use {file}::{symbol};"));
    }
    lines.retain(|line| !content.lines().any(|old| old.trim() == line));
    lines
}

pub async fn factory(name: &str, model_name: Option<&str>) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!("{}", format!("Generating factory: {}", name).green().bold());

    let factory_name = if name.ends_with("Factory") {
        name.to_pascal_case()
    } else {
        format!("{}Factory", name.to_pascal_case())
    };

    if let Some(model) = model_name {
        validate_name(model)?;
    }
    let model = model_name.map(|m| m.to_pascal_case()).unwrap_or_else(|| {
        factory_name
            .strip_suffix("Factory")
            .unwrap_or(&factory_name)
            .to_string()
    });

    let factory_path = generated_source_path("tests/factories", &factory_name.to_snake_case())?;

    if Path::new(&factory_path).exists() {
        anyhow::bail!("Factory already exists: {}", factory_path);
    }

    let factory_content = generate_factory_content(&factory_name, &model)?;

    // Ensure factories directory exists
    fs::create_dir_all("tests/factories")?;
    write_new(&factory_path, factory_content)?;

    println!("  {} Created: {}", "✓".green(), factory_path);

    // Update tests/factories/mod.rs
    register_module("tests/factories", &factory_name.to_snake_case(), None)?;
    if super::project::has_runner("console-runner")?
        && !Path::new("tests/factory_examples.rs").exists()
    {
        write_new("tests/factory_examples.rs", "mod factories;\n")?;
    }

    println!();
    println!("{}", "Factory generated successfully!".green().bold());
    println!();
    println!("Next steps:");
    println!("  1. Customize the make() method with test data");
    println!("  2. Add custom state methods if needed");
    println!("  3. Use {}::make_many(5) in tests", factory_name);

    Ok(())
}

pub async fn seed(class: Option<&str>, force: bool) -> Result<()> {
    super::migrate::seed(class, force)
}

pub async fn seeder(name: &str) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!("{}", format!("Generating seeder: {}", name).green().bold());

    let seeder_name = if name.ends_with("Seeder") {
        name.to_pascal_case()
    } else {
        format!("{}Seeder", name.to_pascal_case())
    };

    let seeder_path = generated_source_path("database/seeders", &seeder_name.to_snake_case())?;

    if Path::new(&seeder_path).exists() {
        anyhow::bail!("Seeder already exists: {}", seeder_path);
    }

    let seeder_content = generate_seeder_content(&seeder_name)?;

    // Ensure seeders directory exists
    fs::create_dir_all("database/seeders")?;
    write_new(&seeder_path, seeder_content)?;

    println!("  {} Created: {}", "✓".green(), seeder_path);

    // Update database/seeders/mod.rs
    update_seeders_mod(&seeder_name.to_snake_case(), &seeder_name)?;

    println!();
    println!("{}", "Seeder generated successfully!".green().bold());
    println!();
    println!("Next steps:");
    println!("  1. Implement the run() method");
    println!("  2. Call this seeder in DatabaseSeeder if needed");
    println!("  3. Run with: forge db:seed --class={}", seeder_name);

    Ok(())
}

fn generate_factory_content(factory_name: &str, model_name: &str) -> Result<String> {
    validate_name(model_name)?;
    Ok(include_str!("templates/make/factory.rs.in")
        .replace("@TYPE@", factory_name)
        .replace("@MODEL@", model_name))
}

fn generate_seeder_content(seeder_name: &str) -> Result<String> {
    Ok(include_str!("templates/new/seeder.rs.in").replace("@SEEDER@", seeder_name))
}

fn update_seeders_mod(file_name: &str, seeder_name: &str) -> Result<()> {
    let mod_file = "database/seeders/mod.rs";

    let mut content = if Path::new(mod_file).exists() {
        fs::read_to_string(mod_file)?
    } else {
        String::new()
    };

    // Add module declaration
    let mod_line = format!("pub mod {};\n", file_name);
    if !content.contains(&mod_line) {
        content.push_str(&mod_line);
    }

    // Add pub use
    let use_line = format!("pub use {file_name}::{seeder_name};\n");
    if !content.contains(&use_line) {
        content.push_str(&use_line);
    }

    const MARKER: &str = "// Forge seeder registrations";
    if content.contains(MARKER) {
        let registration = format!("\"{seeder_name}\" => {seeder_name}::run(db).await,");
        if !content.contains(&registration) {
            content = content.replacen(MARKER, &format!("{registration}\n        {MARKER}"), 1);
        }
    }
    fs::write(mod_file, content)?;
    println!("  {} Updated: {}", "✓".green(), mod_file);

    Ok(())
}

// New make commands

pub async fn request(name: &str) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!("{}", format!("Generating request: {}", name).green().bold());

    let request_name = if name.ends_with("Request") {
        name.to_pascal_case()
    } else {
        format!("{}Request", name.to_pascal_case())
    };

    let request_path = generated_source_path("src/requests", &request_name.to_snake_case())?;

    if Path::new(&request_path).exists() {
        anyhow::bail!("Request already exists: {}", request_path);
    }

    let request_content = generate_request_content(&request_name)?;

    fs::create_dir_all("src/requests")?;
    write_new(&request_path, request_content)?;

    println!("  {} Created: {}", "✓".green(), request_path);

    register_module("src/requests", &request_name.to_snake_case(), None)?;

    println!();
    println!("{}", "Request generated successfully!".green().bold());
    println!();
    println!("Next steps:");
    println!("  1. Add validation rules in the validate() method");
    println!("  2. Customize authorization logic in authorize()");
    println!("  3. Add custom error messages if needed");

    Ok(())
}

pub async fn policy(name: &str, model_name: Option<&str>) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!("{}", format!("Generating policy: {}", name).green().bold());

    let policy_name = if name.ends_with("Policy") {
        name.to_pascal_case()
    } else {
        format!("{}Policy", name.to_pascal_case())
    };

    if let Some(model) = model_name {
        validate_name(model)?;
    }
    let model = model_name.map(|m| m.to_pascal_case()).unwrap_or_else(|| {
        policy_name
            .strip_suffix("Policy")
            .unwrap_or(&policy_name)
            .to_string()
    });

    let policy_path = generated_source_path("src/policies", &policy_name.to_snake_case())?;

    if Path::new(&policy_path).exists() {
        anyhow::bail!("Policy already exists: {}", policy_path);
    }

    let policy_content = generate_policy_content(&policy_name, &model)?;

    fs::create_dir_all("src/policies")?;
    write_new(&policy_path, policy_content)?;

    println!("  {} Created: {}", "✓".green(), policy_path);

    register_module("src/policies", &policy_name.to_snake_case(), None)?;

    println!();
    println!("{}", "Policy generated successfully!".green().bold());

    Ok(())
}

pub async fn event(name: &str) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!("{}", format!("Generating event: {}", name).green().bold());

    let event_name = name.to_pascal_case();
    let event_path = generated_source_path("src/events", &event_name.to_snake_case())?;

    if Path::new(&event_path).exists() {
        anyhow::bail!("Event already exists: {}", event_path);
    }

    let event_content = generate_event_content(&event_name)?;

    fs::create_dir_all("src/events")?;
    write_new(&event_path, event_content)?;

    println!("  {} Created: {}", "✓".green(), event_path);

    register_module("src/events", &event_name.to_snake_case(), Some(&event_name))?;

    println!();
    println!("{}", "Event generated successfully!".green().bold());

    Ok(())
}

pub async fn listener(name: &str, event_name: Option<&str>) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!(
        "{}",
        format!("Generating listener: {}", name).green().bold()
    );

    let listener_name = name.to_pascal_case();
    if let Some(event) = event_name {
        validate_name(event)?;
    }
    let event = event_name.map(|e| e.to_pascal_case());

    let listener_path = generated_source_path("src/listeners", &listener_name.to_snake_case())?;

    if Path::new(&listener_path).exists() {
        anyhow::bail!("Listener already exists: {}", listener_path);
    }

    let listener_content = generate_listener_content(&listener_name, event.as_deref())?;

    fs::create_dir_all("src/listeners")?;
    write_new(&listener_path, listener_content)?;

    println!("  {} Created: {}", "✓".green(), listener_path);

    register_module("src/listeners", &listener_name.to_snake_case(), None)?;

    println!();
    println!("{}", "Listener generated successfully!".green().bold());

    Ok(())
}

pub async fn job(name: &str, queue_name: Option<&str>) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!("{}", format!("Generating job: {}", name).green().bold());

    let job_name = name.to_pascal_case();
    let job_path = generated_source_path("src/jobs", &job_name.to_snake_case())?;

    if Path::new(&job_path).exists() {
        anyhow::bail!("Job already exists: {}", job_path);
    }

    let job_content = generate_job_content(&job_name, queue_name)?;

    fs::create_dir_all("src/jobs")?;
    write_new(&job_path, job_content)?;

    println!("  {} Created: {}", "✓".green(), job_path);

    let module = job_name.to_snake_case();
    register_module("src/jobs", &module, None)?;
    const MARKER: &str = "// Forge job registrations";
    let path = "src/jobs/mod.rs";
    let mut index = fs::read_to_string(path)?;
    if index.contains(MARKER) {
        let handler = format!("let worker = worker.register::<{module}::{job_name}>();");
        if !index.contains(&handler) {
            index = index.replacen(MARKER, &format!("{handler}\n    {MARKER}"), 1);
            fs::write(path, index)?;
        }
    }

    println!();
    println!("{}", "Job generated successfully!".green().bold());

    Ok(())
}

pub async fn mail(name: &str) -> Result<()> {
    mail_with_format(name, false).await
}

pub async fn mail_with_format(name: &str, markdown: bool) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!(
        "{}",
        format!("Generating mailable: {}", name).green().bold()
    );

    let mail_name = name.to_pascal_case();
    let mail_path = generated_source_path("src/mail", &mail_name.to_snake_case())?;

    if Path::new(&mail_path).exists() {
        anyhow::bail!("Mailable already exists: {}", mail_path);
    }

    let mail_content = generate_mail_content(&mail_name, markdown);

    fs::create_dir_all("src/mail")?;
    write_new(&mail_path, mail_content)?;

    println!("  {} Created: {}", "✓".green(), mail_path);

    register_module("src/mail", &mail_name.to_snake_case(), None)?;

    println!();
    println!("{}", "Mailable generated successfully!".green().bold());

    Ok(())
}

pub async fn notification(name: &str) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!(
        "{}",
        format!("Generating notification: {}", name).green().bold()
    );

    let notification_name = name.to_pascal_case();
    let notification_path =
        generated_source_path("src/notifications", &notification_name.to_snake_case())?;

    if Path::new(&notification_path).exists() {
        anyhow::bail!("Notification already exists: {}", notification_path);
    }

    let notification_content = generate_notification_content(&notification_name)?;

    fs::create_dir_all("src/notifications")?;
    write_new(&notification_path, notification_content)?;

    println!("  {} Created: {}", "✓".green(), notification_path);

    register_module(
        "src/notifications",
        &notification_name.to_snake_case(),
        None,
    )?;

    println!();
    println!("{}", "Notification generated successfully!".green().bold());

    Ok(())
}

pub async fn resource(name: &str, with_collection: bool) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!(
        "{}",
        format!("Generating resource: {}", name).green().bold()
    );

    let resource_name = if name.ends_with("Resource") {
        name.to_pascal_case()
    } else {
        format!("{}Resource", name.to_pascal_case())
    };

    let resource_path = generated_source_path("src/resources", &resource_name.to_snake_case())?;

    if Path::new(&resource_path).exists() {
        anyhow::bail!("Resource already exists: {}", resource_path);
    }

    let resource_content = generate_resource_content(&resource_name)?;

    fs::create_dir_all("src/resources")?;
    write_new(&resource_path, resource_content)?;

    println!("  {} Created: {}", "✓".green(), resource_path);

    if with_collection {
        let collection_name = format!(
            "{}Collection",
            resource_name
                .strip_suffix("Resource")
                .unwrap_or(&resource_name)
        );
        let collection_path =
            generated_source_path("src/resources", &collection_name.to_snake_case())?;
        let collection_content =
            generate_resource_collection_content(&collection_name, &resource_name)?;
        write_new(&collection_path, collection_content)?;
        register_module(
            "src/resources",
            &collection_name.to_snake_case(),
            Some(&collection_name),
        )?;
        println!("  {} Created: {}", "✓".green(), collection_path);
    }

    register_module(
        "src/resources",
        &resource_name.to_snake_case(),
        Some(&resource_name),
    )?;

    println!();
    println!("{}", "Resource generated successfully!".green().bold());

    Ok(())
}

pub async fn test(name: &str, unit: bool) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!("{}", format!("Generating test: {}", name).green().bold());

    let test_name = name.to_snake_case();
    anyhow::ensure!(
        test_name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_lowercase)
            && test_name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
        "test name must produce a valid identifier"
    );
    let test_path = generated_source_path("tests", &test_name)?;
    if Path::new(&test_path).exists() {
        anyhow::bail!("Test already exists: {test_path}");
    }
    let test_content =
        generate_test_content(&test_name, unit, super::migrate::uses_starter_runner()?);
    fs::create_dir_all("tests")?;
    write_new(&test_path, test_content)?;

    println!("  {} Created: {}", "✓".green(), test_path);

    println!();
    println!("{}", "Test generated successfully!".green().bold());
    println!("Run with: cargo test --test {test_name}");

    Ok(())
}

pub async fn middleware(name: &str) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;

    println!(
        "{}",
        format!("Generating middleware: {}", name).green().bold()
    );

    let middleware_name = if name.ends_with("Middleware") {
        name.to_pascal_case()
    } else {
        format!("{}Middleware", name.to_pascal_case())
    };

    let middleware_path =
        generated_source_path("src/middleware", &middleware_name.to_snake_case())?;

    if Path::new(&middleware_path).exists() {
        anyhow::bail!("Middleware already exists: {}", middleware_path);
    }

    let middleware_content = generate_middleware_content(&middleware_name)?;

    fs::create_dir_all("src/middleware")?;
    write_new(&middleware_path, middleware_content)?;

    println!("  {} Created: {}", "✓".green(), middleware_path);

    register_module("src/middleware", &middleware_name.to_snake_case(), None)?;

    println!();
    println!("{}", "Middleware generated successfully!".green().bold());

    Ok(())
}

// Content generators for new make commands

fn generate_request_content(request_name: &str) -> Result<String> {
    Ok(include_str!("templates/make/request.rs.in").replace("@TYPE@", request_name))
}

fn generate_policy_content(policy_name: &str, model_name: &str) -> Result<String> {
    let template = r#"use crate::models::{{model_name}};

pub struct {{policy_name}};

impl {{policy_name}} {
    /// Determine if the user can view any models
    pub fn view_any(_user_id: i32) -> bool {
        false
    }

    /// Determine if the user can view the model
    pub fn view(_user_id: i32, _model: &{{model_name}}) -> bool {
        false
    }

    /// Determine if the user can create models
    pub fn create(_user_id: i32) -> bool {
        false
    }

    /// Determine if the user can update the model
    pub fn update(_user_id: i32, _model: &{{model_name}}) -> bool {
        false
    }

    /// Determine if the user can delete the model
    pub fn delete(_user_id: i32, _model: &{{model_name}}) -> bool {
        false
    }

    /// Determine if the user can restore the model
    pub fn restore(_user_id: i32, _model: &{{model_name}}) -> bool {
        false
    }

    /// Determine if the user can permanently delete the model
    pub fn force_delete(_user_id: i32, _model: &{{model_name}}) -> bool {
        false
    }
}
"#;

    let mut handlebars = Handlebars::new();
    handlebars.register_template_string("policy", template)?;

    let data = json!({
        "policy_name": policy_name,
        "model_name": model_name,
    });

    Ok(handlebars.render("policy", &data)?)
}

fn generate_event_content(event_name: &str) -> Result<String> {
    let template = r#"use serde::{Deserialize, Serialize};
use jiff::Timestamp;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct {{event_name}} {
    pub timestamp: Timestamp,
    // Add your event data fields here
}

impl {{event_name}} {
    pub fn new() -> Self {
        Self {
            timestamp: Timestamp::now(),
            // Initialize fields
        }
    }
}

impl rf::background::events::Event for {{event_name}} {}

impl Default for {{event_name}} {
    fn default() -> Self {
        Self::new()
    }
}
"#;

    let mut handlebars = Handlebars::new();
    handlebars.register_template_string("event", template)?;

    let data = json!({
        "event_name": event_name,
    });

    Ok(handlebars.render("event", &data)?)
}

fn generate_listener_content(listener_name: &str, event_name: Option<&str>) -> Result<String> {
    let (parameter, event) = match event_name {
        Some(name) => ("", format!("crate::events::{name}")),
        None => ("<E: rf::background::events::Event>", "E".to_owned()),
    };
    Ok(include_str!("templates/make/listener.rs.in")
        .replace("@TYPE@", listener_name)
        .replace("@GENERIC@", parameter)
        .replace("@EVENT@", &event))
}

fn generate_job_content(job_name: &str, queue_name: Option<&str>) -> Result<String> {
    let queue = queue_name.unwrap_or("default");
    anyhow::ensure!(
        !queue.trim().is_empty() && !queue.chars().any(char::is_control),
        "invalid queue name"
    );
    Ok(include_str!("templates/make/job.rs.in")
        .replace("@TYPE@", job_name)
        .replace("@QUEUE@", &format!("{queue:?}")))
}

fn generate_mail_content(mail_name: &str, markdown: bool) -> String {
    include_str!("templates/make/mail.rs.in")
        .replace("@TYPE@", mail_name)
        .replace("@FORMAT@", if markdown { "markdown" } else { "text" })
}

fn generate_notification_content(notification_name: &str) -> Result<String> {
    Ok(include_str!("templates/make/notification.rs.in").replace("@TYPE@", notification_name))
}

fn generate_resource_content(resource_name: &str) -> Result<String> {
    let template = r#"use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct {{resource_name}} {
    pub id: i32,
    // Add resource fields here
}

impl {{resource_name}} {
    pub fn new(id: i32) -> Self {
        Self {
            id,
            // Initialize fields
        }
    }

    /// Transform the resource into an array
    pub fn to_array(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            // Add transformed fields
        })
    }
}
"#;

    let mut handlebars = Handlebars::new();
    handlebars.register_template_string("resource", template)?;

    let data = json!({
        "resource_name": resource_name,
    });

    Ok(handlebars.render("resource", &data)?)
}

fn generate_resource_collection_content(
    collection_name: &str,
    resource_name: &str,
) -> Result<String> {
    let template = r#"use serde::{Deserialize, Serialize};
use super::{{resource_name}};

#[derive(Debug, Serialize, Deserialize)]
pub struct {{collection_name}} {
    pub data: Vec<{{resource_name}}>,
}

impl {{collection_name}} {
    pub fn new(data: Vec<{{resource_name}}>) -> Self {
        Self { data }
    }

    /// Transform the collection into an array
    pub fn to_array(&self) -> serde_json::Value {
        serde_json::json!({
            "data": self.data.iter().map(|item| item.to_array()).collect::<Vec<_>>(),
        })
    }
}
"#;

    let mut handlebars = Handlebars::new();
    handlebars.register_template_string("collection", template)?;

    let data = json!({
        "collection_name": collection_name,
        "resource_name": resource_name,
    });

    Ok(handlebars.render("collection", &data)?)
}

fn generate_test_content(test_name: &str, is_unit: bool, starter: bool) -> String {
    let template = if !starter {
        r#"#[test]
#[ignore = "wire this test into the existing application before enabling it"]
fn test_@TEST_NAME@() {
    todo!("add the application-specific assertion");
}
"#
    } else if is_unit {
        r#"#[test]
fn test_@TEST_NAME@() {
    assert!(app::DEFAULT_DATABASE_URL.starts_with("sqlite:"));
}
"#
    } else {
        include_str!("templates/new/http.rs.in")
    };
    template
        .replace("@TEST_NAME@", test_name)
        .replace("health_endpoint_is_live", &format!("test_{test_name}"))
        .replace("@API_TEST@", "")
}

fn generate_middleware_content(middleware_name: &str) -> Result<String> {
    let template = r#"use axum::{
    extract::Request,
    http::StatusCode,
    middleware::Next,
    response::Response,
};

pub struct {{middleware_name}};

impl {{middleware_name}} {
    pub async fn handle(request: Request, next: Next) -> Result<Response, StatusCode> {
        // TODO: Implement middleware logic (before request)

        // Process the request
        let response = next.run(request).await;

        // TODO: Implement middleware logic (after request)

        Ok(response)
    }
}
"#;

    let mut handlebars = Handlebars::new();
    handlebars.register_template_string("middleware", template)?;

    let data = json!({
        "middleware_name": middleware_name,
    });

    Ok(handlebars.render("middleware", &data)?)
}

pub async fn model_interactive(migration: bool) -> Result<()> {
    ensure_forge_project()?;
    let config = interactive::prompt_model_config()?;
    model(
        &config.name,
        migration || config.create_migration,
        config.add_timestamps,
        config.add_soft_deletes,
    )
    .await?;
    if config.create_factory {
        factory(&config.name, None).await?;
    }
    if config.create_seeder {
        seeder(&config.name).await?;
    }
    Ok(())
}

pub async fn controller_interactive(api: bool) -> Result<()> {
    ensure_forge_project()?;
    let config = interactive::prompt_controller_config()?;
    let generated_api = api
        || matches!(
            config.controller_type,
            interactive::ControllerType::Api | interactive::ControllerType::Resource
        );
    controller(
        &config.name,
        generated_api,
        config
            .create_routes
            .then_some(config.add_to_resource_routes),
        config.controller_type == interactive::ControllerType::Invokable,
    )
    .await?;
    if config.create_routes {
        interactive::print_info("Use forge route:list to inspect registered routes.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::generate_migration_sql;

    #[test]
    fn migration_sql_create_table_emits_plain_sql() {
        let (up, down) = generate_migration_sql("create_posts_table", false);
        // up.sql must be canonical plain-SQL (no sqlx/sea-orm Rust code)
        assert!(
            up.contains("CREATE TABLE \"posts\"") && !up.contains("IF NOT EXISTS"),
            "up.sql must CREATE TABLE posts; got:\n{up}"
        );
        assert!(
            up.contains("id INTEGER PRIMARY KEY AUTOINCREMENT"),
            "up.sql must include id column; got:\n{up}"
        );
        assert!(
            up.contains("forge migrate run"),
            "up.sql must reference the Forge runner; got:\n{up}"
        );
        // No Rust code in the SQL file
        assert!(
            !up.contains("use sqlx"),
            "up.sql must not contain sqlx Rust code"
        );
        assert!(
            !up.contains("SqlitePool"),
            "up.sql must not contain sqlx Rust code"
        );

        assert!(
            down.contains("DROP TABLE IF EXISTS \"posts\""),
            "down.sql must DROP TABLE posts; got:\n{down}"
        );
    }

    #[test]
    fn migration_sql_generic_emits_todo_skeleton() {
        let (up, down) = generate_migration_sql("add_email_column", false);
        assert!(
            up.contains("-- Up migration:"),
            "up.sql must be a comment skeleton"
        );
        assert!(up.contains("TODO"), "up.sql skeleton must contain a TODO");
        assert!(
            down.contains("-- Down migration:"),
            "down.sql must be a comment skeleton"
        );
        assert!(
            !up.contains("SqlitePool"),
            "skeleton must not contain sqlx code"
        );
    }
}
