use clap::{Parser, Subcommand};
use rf_sail::{Sail, SailConfig};
use std::{ffi::OsString, path::PathBuf};

#[derive(Parser)]
struct Cli {
    #[arg(long, default_value = "Sail.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    Generate,
    Up {
        #[arg(long)]
        build: bool,
    },
    Down {
        #[arg(long)]
        volumes: bool,
    },
    Ps,
    Build,
    Pull,
    Restart,
    Shell,
    DbShell,
    RedisCli,
    Logs {
        service: Option<String>,
        #[arg(long)]
        follow: bool,
    },
    Exec {
        service: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    Vm {
        #[arg(long, default_value = "Sail.vm.toml")]
        file: PathBuf,
        /// Explicitly permit Vagrant's external transports.
        #[arg(long, global = true)]
        allow_external_transport: bool,
        #[command(subcommand)]
        action: rf_sail::vm::Action,
    },
    #[command(hide = true, name = "__probe-native-vm-tls")]
    ProbeNativeVmTls {
        port: u16,
        name: String,
        ca: PathBuf,
    },
    Route {
        #[arg(long, default_value = "Sail.routes.toml")]
        file: PathBuf,
        #[command(subcommand)]
        action: Option<rf_sail::router::Action>,
    },
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = Cli::parse();
    match options.command {
        Action::Vm {
            file,
            action,
            allow_external_transport,
        } => {
            rf_sail::vm::execute_with_external_transport(&file, action, allow_external_transport)
                .await?
        }
        Action::ProbeNativeVmTls { port, name, ca } => {
            rf_sail::vm::probe_forwarded_tls(port, name, &ca).await?;
        }
        Action::Route { file, action } => {
            rf_sail::router::execute(&file, action.unwrap_or(rf_sail::router::Action::Serve))
                .await?
        }
        action => {
            let sail = Sail::new(SailConfig::from_file(options.config)?);
            match action {
                Action::Generate => sail.create_compose()?,
                Action::Up { build: true } => sail.up_build().await?,
                Action::Up { build: false } => sail.up().await?,
                Action::Down { volumes: true } => sail.down_volumes().await?,
                Action::Down { volumes: false } => sail.down().await?,
                Action::Ps => print!("{}", sail.ps().await?),
                Action::Build => sail.build().await?,
                Action::Pull => sail.pull().await?,
                Action::Restart => sail.restart().await?,
                Action::Shell => sail.shell().await?,
                Action::DbShell => sail.db_shell().await?,
                Action::RedisCli => sail.redis_cli().await?,
                Action::Logs { service, follow } => sail.logs(service.as_deref(), follow).await?,
                Action::Exec { service, command } => sail.exec_args(&service, &command).await?,
                _ => unreachable!(),
            }
        }
    }
    Ok(())
}
