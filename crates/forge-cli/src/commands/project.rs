//! Run operational commands in the application's own binary. A project opts in
//! explicitly, just as it does for migrations. Never simulate a worker or cache.
use std::{ffi::OsStr, fs, process::Command};

use anyhow::{ensure, Context, Result};

#[path = "project_commands.rs"]
mod arguments;
pub use arguments::ConsoleCommand;

fn project_metadata() -> Result<toml::Value> {
    let manifest: toml::Value = fs::read_to_string("Cargo.toml")?
        .parse()
        .context("reading the project's Cargo.toml")?;
    Ok(manifest
        .get("package")
        .and_then(|table| table.get("metadata"))
        .and_then(|table| table.get("rustforge"))
        .cloned()
        .unwrap_or_else(|| toml::Value::Table(Default::default())))
}

pub(super) fn has_runner(key: &str) -> Result<bool> {
    Ok(project_metadata()?
        .get(key)
        .and_then(toml::Value::as_integer)
        == Some(1))
}

pub(super) fn invoke(
    mode: &str,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    release: bool,
) -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command.args(["run", "--quiet"]);
    if release {
        command.arg("--release");
    }
    let runner = if mode == "--forge-migrate" {
        "migration"
    } else {
        "console"
    };
    let status = command
        .args(["--", mode])
        .args(args)
        .status()
        .with_context(|| format!("starting the project's {runner} runner"))?;
    ensure!(
        status.success(),
        "project {runner} runner exited with {status}"
    );
    Ok(())
}

/// Hand off to a project which explicitly implements the application command
/// protocol. Returning the program's own status keeps the CLI scriptable.
pub fn application(args: &[String]) -> Result<std::process::ExitCode> {
    super::ensure_forge_project()?;
    ensure!(
        has_runner("command-runner")?,
        "This project has no application command runner"
    );
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(["run", "--quiet", "--", "--forge-command"])
        .args(args)
        .status()
        .context("starting the project's application command runner")?;
    let code = status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(1);
    Ok(code.into())
}

pub fn run(command: &ConsoleCommand, arguments: &[std::ffi::OsString]) -> Result<()> {
    super::ensure_forge_project()?;
    let metadata = project_metadata()?;
    ensure!(
        metadata.get("console-runner").and_then(toml::Value::as_integer) == Some(1),
        "This project has no Forge console runner. Use a current Forge starter or implement its --forge-console entry point before enabling console-runner = 1."
    );
    if matches!(command, ConsoleCommand::Schedule(_)) {
        ensure!(
            metadata.get("schedule-runner").and_then(toml::Value::as_integer) == Some(1),
            "This project has no Forge schedule runner. Use a current Forge starter or implement scheduling before enabling schedule-runner = 1."
        );
    }
    let optimize = matches!(command, ConsoleCommand::Optimize { clear: false });
    if optimize {
        if let Some(setting) = metadata.get("discover-providers") {
            if setting
                .as_bool()
                .context("discover-providers must be a boolean")?
            {
                super::package::discover(&Default::default())?;
            }
        }
    }
    // The same clap definitions are compiled into both binaries. Forward
    // validated arguments separately to preserve Unicode and quoting.
    invoke("--forge-console", arguments, optimize)
}
