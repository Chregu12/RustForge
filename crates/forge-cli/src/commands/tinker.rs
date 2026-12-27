//! A local Rust console for standalone Forge applications.
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs,
    io::{self, BufRead, IsTerminal, Write},
    path::Path,
    process::{Command, Stdio},
};

use super::{ensure_forge_project, project};

/// Keep the program in a separate Cargo example. This uses the application's
/// own toolchain, dependency resolution and features, including on Windows.
/// Never replay earlier input. In particular a write is run exactly once.
struct Session(tempfile::TempDir);

impl Session {
    fn new() -> Result<Self> {
        let examples = Path::new("examples");
        match fs::create_dir(examples) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let dir = fs::symlink_metadata(examples)?;
        ensure!(
            dir.is_dir() && !dir.is_symlink(),
            "expected examples to be a real directory"
        );
        Ok(Self(
            tempfile::Builder::new()
                .prefix("forge_tinker_")
                .tempdir_in(examples)?,
        ))
    }

    fn evaluate(&self, expression: &str) -> Result<()> {
        ensure!(!expression.trim().is_empty(), "expected a Rust expression");
        let folder = self.0.path();
        let example = folder.file_name().context("missing example name")?;
        let source =
            include_str!("templates/new/tinker.rs.in").replace("/* expression */", expression);
        fs::write(folder.join("main.rs"), source)?;
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let result = Command::new(cargo)
            .args(["run", "--quiet", "--example"])
            .arg(example)
            .stdin(Stdio::null())
            .status()
            .context("starting Cargo for the Tinker expression")?;
        ensure!(result.success(), "Rust expression failed with {result}");
        Ok(())
    }
}

pub async fn run() -> Result<()> {
    run_with_expression(None)
}

pub fn run_with_expression(expression: Option<&str>) -> Result<()> {
    ensure_forge_project()?;
    ensure!(
        project::has_runner("console-runner")?,
        "Tinker requires an application with the Forge console runner"
    );
    let session = Session::new()?;
    if let Some(expression) = expression {
        return session.evaluate(expression);
    }
    let stdin = io::stdin();
    let interactive = stdin.is_terminal();
    if interactive {
        println!("Forge Tinker. Run trusted Rust only. Each input uses a fresh process.");
        println!("Use .help for commands or .exit to leave.");
    }
    let mut input = stdin.lock().lines();
    let mut failed = false;
    loop {
        if interactive {
            print!(">>> ");
            io::stdout().flush()?;
        }
        let Some(line) = input.next().transpose()? else {
            break;
        };
        let result = match line.trim() {
            "" => continue,
            ".exit" | ".quit" | "exit" | "quit" => break,
            ".help" | "help" => {
                println!("Use app, models, rf and the database connection db. Await is supported.");
                println!("For example, try app::HEALTH or models::post::Post::list(&db).await?");
                println!(
                    ".routes lists routes. .models lists model modules. .exit ends the session."
                );
                continue;
            }
            ".models" => {
                let mut entries = Vec::new();
                for entry in fs::read_dir("src/models")? {
                    let path = entry?.path();
                    if path.is_file() && path.extension().is_some_and(|s| s == "rs") {
                        if let Some(stem) = path.file_stem().filter(|s| *s != "mod") {
                            entries.push(stem.to_string_lossy().into_owned());
                        }
                    }
                }
                entries.sort();
                for module in entries {
                    println!("models::{module}");
                }
                continue;
            }
            ".routes" => project::invoke("--forge-console", ["route", "list"], false),
            expression => session.evaluate(expression),
        };
        if let Err(error) = result {
            failed = true;
            eprintln!("{error:#}");
        }
    }
    if failed && !interactive {
        bail!("one or more Tinker inputs failed");
    }
    Ok(())
}
