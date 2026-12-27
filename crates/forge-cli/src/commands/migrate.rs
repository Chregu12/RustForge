//! Run migrations and seeders in the application using its database configuration.
use anyhow::{ensure, Result};

use super::{ensure_forge_project, project};
use clap::Subcommand;

#[derive(Subcommand)]
pub enum MigrateCommands {
    /// Run pending migrations
    Run,

    /// Rollback the last batch of migrations
    Rollback {
        /// Number of batches to rollback (defaults to 1)
        #[arg(long)]
        step: Option<usize>,
    },

    /// Rollback a specific batch
    RollbackBatch {
        /// Batch number to rollback
        batch: usize,
    },

    /// Drop all tables and re-run all migrations
    Fresh {
        /// Also seed the database after migrating
        #[arg(long)]
        seed: bool,
        /// Run a specific seeder in the same transaction
        #[arg(long)]
        seeder: Option<String>,
    },

    /// Roll back all migration batches
    Reset,

    /// Roll back and re-apply all migrations
    Refresh {
        /// Also seed the database after migrating
        #[arg(long)]
        seed: bool,
        /// Run a specific seeder in the same transaction
        #[arg(long)]
        seeder: Option<String>,
    },

    /// Show the status of each migration
    Status,
}

pub fn execute(command: MigrateCommands, force: bool) -> Result<()> {
    let mut args = Vec::<String>::new();
    match command {
        MigrateCommands::Run => args.push("run".into()),
        MigrateCommands::Status => args.push("status".into()),
        MigrateCommands::Rollback { step } => {
            args.extend(["rollback".into(), step.unwrap_or(1).to_string()]);
        }
        MigrateCommands::RollbackBatch { batch } => {
            args.extend(["rollback-batch".into(), batch.to_string()]);
        }
        MigrateCommands::Reset => args.push("reset".into()),
        MigrateCommands::Fresh { seed, seeder } => {
            args = rebuild_args("fresh", seed, seeder);
        }
        MigrateCommands::Refresh { seed, seeder } => {
            args = rebuild_args("refresh", seed, seeder);
        }
    }
    invoke(args, force)
}

fn rebuild_args(mode: &str, seed: bool, seeder: Option<String>) -> Vec<String> {
    let mut args = vec![mode.into()];
    if seed || seeder.is_some() {
        args.push(seeder.unwrap_or_else(|| "DatabaseSeeder".into()));
    }
    args
}

pub fn seed(class: Option<&str>, force: bool) -> Result<()> {
    invoke(
        vec!["seed".into(), class.unwrap_or("DatabaseSeeder").into()],
        force,
    )
}

pub(super) fn uses_starter_runner() -> Result<bool> {
    project::has_runner("migration-runner")
}

fn invoke(mut args: Vec<String>, force: bool) -> Result<()> {
    ensure_forge_project()?;
    ensure!(
        uses_starter_runner()?,
        "This project has no configured Forge migration runner. Apply its migrations with the application's migration tool."
    );
    if args[0] != "status" {
        let production =
            std::env::var("APP_ENV").is_ok_and(|env| env.trim().eq_ignore_ascii_case("production"));
        ensure!(
            force || !production,
            "data changes in production require --force"
        );
        if force && project::has_runner("console-runner")? {
            args.push("--force".into());
        }
    }
    project::invoke("--forge-migrate", args, false)
}

pub async fn run() -> Result<()> {
    execute(MigrateCommands::Run, false)
}

pub async fn status() -> Result<()> {
    execute(MigrateCommands::Status, false)
}

pub async fn rollback(step: Option<usize>) -> Result<()> {
    execute(MigrateCommands::Rollback { step }, false)
}

pub async fn rollback_batch(batch: usize) -> Result<()> {
    execute(MigrateCommands::RollbackBatch { batch }, false)
}

pub async fn fresh(seed: bool) -> Result<()> {
    execute(MigrateCommands::Fresh { seed, seeder: None }, false)
}

pub async fn reset() -> Result<()> {
    execute(MigrateCommands::Reset, false)
}
