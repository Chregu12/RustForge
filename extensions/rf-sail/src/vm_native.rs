//! A project-scoped operator for a separately supplied native QEMU guest.

use crate::{SailError, SailResult};
use clap::Subcommand;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Subcommand)]
pub enum NativeAction {
    /// Snapshot explicitly selected project files and prepare a private VM disk.
    Prepare {
        #[arg(long)]
        settings: PathBuf,
        #[arg(long)]
        include: Vec<PathBuf>,
        #[arg(long)]
        allow_project_import: bool,
    },
    /// Boot the prepared VM and verify the requested service.
    Start,
    /// Inspect the guest and check service readiness.
    Status,
    /// Gracefully shut down the guest while retaining its disk.
    Stop,
}

pub(super) async fn execute(file: &Path, state: &Path, action: NativeAction) -> SailResult<()> {
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        return Err(SailError::ConfigError(
            "Native VM requires macOS or Linux".into(),
        ));
    }
    let mut command = tokio::process::Command::new("python3");
    command
        .arg("-I")
        .arg("-c")
        .arg(include_str!("vm_native.py"))
        .arg(state)
        .arg(file)
        .arg(std::env::current_exe()?)
        .arg(include_str!("vm_native_guest.sh"));
    match action {
        NativeAction::Prepare {
            settings,
            include,
            allow_project_import,
        } => {
            if !allow_project_import {
                return Err(SailError::ConfigError(
                    "pass --allow-project-import to copy the selected project files into the guest"
                        .into(),
                ));
            }
            command.arg("prepare").arg(settings).args(include);
        }
        NativeAction::Start => {
            command.arg("start");
        }
        NativeAction::Status => {
            command.arg("status");
        }
        NativeAction::Stop => {
            command.arg("stop");
        }
    }
    let status = command.status().await?;
    if status.success() {
        Ok(())
    } else {
        Err(SailError::CommandError(format!(
            "native VM operation exited with {status}"
        )))
    }
}

/// Check a forwarded service through the same strict TLS policy as framework clients.
#[doc(hidden)]
pub async fn probe_forwarded_tls(port: u16, name: String, ca: &Path) -> SailResult<()> {
    use rf_tls::rustls::{client::Resumption, pki_types::ServerName};
    use std::{net::Ipv4Addr, sync::Arc, time::Duration};

    let error = |detail| SailError::CommandError(format!("forwarded guest TLS: {detail}"));
    let roots = rf_tls::roots_from_pem(&std::fs::read(ca)?).map_err(|e| error(e.to_string()))?;
    let mut tls = rf_tls::client_config_builder(Default::default())
        .map_err(|e| error(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.resumption = Resumption::disabled();
    let name = ServerName::try_from(name).map_err(|e| error(e.to_string()))?;
    tokio::time::timeout(Duration::from_secs(2), async {
        let socket = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        tokio_rustls::TlsConnector::from(Arc::new(tls))
            .connect(name, socket)
            .await
    })
    .await
    .map_err(|e| error(e.to_string()))?
    .map_err(|e| error(e.to_string()))?;
    Ok(())
}
