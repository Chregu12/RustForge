use anyhow::Result;
use colored::*;
use std::process::Command;

use super::ensure_forge_project;

pub async fn run(host: &str, port: u16) -> Result<()> {
    ensure_forge_project()?;
    let scheme = match (
        std::env::var_os("RF_TLS_CERT_FILE"),
        std::env::var_os("RF_TLS_KEY_FILE"),
    ) {
        (None, None) => "http",
        (Some(cert), Some(key)) if !cert.is_empty() && !key.is_empty() => "https",
        _ => anyhow::bail!("Set both RF_TLS_CERT_FILE and RF_TLS_KEY_FILE to serve HTTPS."),
    };
    let address = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };

    println!("{}", "Starting development server...".green().bold());
    println!();
    println!("  {} Host: {}", "•".cyan(), host);
    println!("  {} Port: {}", "•".cyan(), port);
    println!();
    println!(
        "{}",
        format!("🚀 Server will start at {scheme}://{address}:{port}")
            .bright_cyan()
            .bold()
    );
    println!();
    println!("{}", "Press Ctrl+C to stop".yellow());
    println!();

    // Run cargo run with environment variables
    let status = Command::new("cargo")
        .arg("run")
        .env("HOST", host)
        .env("PORT", port.to_string())
        .status()?;

    if !status.success() {
        anyhow::bail!("Server failed to start");
    }

    Ok(())
}
