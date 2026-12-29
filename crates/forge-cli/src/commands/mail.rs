//! Mail generator and local delivery through the project's console.

use super::{ensure_forge_project, make, project};
use anyhow::{ensure, Result};

pub async fn make_mail(name: &str, markdown: bool) -> Result<()> {
    make::mail_with_format(name, markdown).await
}

pub async fn test_mail(to: &str, subject: Option<&str>, markdown: bool) -> Result<()> {
    ensure_forge_project()?;
    ensure!(
        project::has_runner("console-runner")?,
        "This project has no Forge console runner."
    );
    let mut args = vec!["mail", "test", to];
    if let Some(subject) = subject {
        args.extend(["--subject", subject]);
    }
    if markdown {
        args.push("--markdown");
    }
    project::invoke("--forge-console", args, false)
}
