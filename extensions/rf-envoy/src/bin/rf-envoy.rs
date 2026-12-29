use clap::{Parser, Subcommand};
use rf_envoy::Envoy;
use std::{path::PathBuf, process::ExitCode};

#[derive(Parser)]
struct Cli {
    #[arg(long, default_value = "Envoy.toml")]
    file: PathBuf,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    List,
    /// Run a private mTLS agent with a pinned client and explicit task list.
    Serve {
        #[arg(long, default_value = "127.0.0.1:9443")]
        bind: std::net::SocketAddr,
        #[arg(long)]
        ca: PathBuf,
        #[arg(long)]
        certificate: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        client_certificate: PathBuf,
        #[arg(long, required = true)]
        allow: Vec<String>,
    },
    Run {
        #[arg(long)]
        yes: bool,
        /// Opt in to external OpenSSH without a pure ML-KEM guarantee.
        #[arg(long)]
        allow_external_ssh: bool,
        #[arg(long)]
        known_hosts: Option<PathBuf>,
        task: String,
        #[arg(last = true)]
        arguments: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let envoy = Envoy::from_file(cli.file)?;
    match cli.action {
        Action::List => {
            let mut names = envoy.list_tasks();
            names.extend(envoy.list_stories());
            names.sort_unstable();
            names.dedup();
            for name in names {
                println!("{name}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Action::Serve {
            bind,
            ca,
            certificate,
            key,
            client_certificate,
            allow,
        } => {
            let identity = rf_envoy::agent::Identity {
                ca,
                certificate,
                key,
                client_certificate,
            };
            let agent = rf_envoy::agent::Agent::new(&envoy, identity, &allow)?;
            agent.bind(bind).await?;
            Ok(ExitCode::SUCCESS)
        }
        Action::Run {
            allow_external_ssh,
            yes,
            known_hosts,
            task,
            arguments,
        } => {
            let envoy = if allow_external_ssh {
                eprintln!("Explicit external SSH enabled. Its key exchange is outside RustForge's pure ML-KEM policy.");
                envoy.allow_external_ssh()
            } else {
                envoy
            };
            let results = envoy
                .options(arguments, known_hosts, yes)
                .run(&task)
                .await?;
            for result in &results {
                print!("{}", result.stdout);
                eprint!("{}", result.stderr);
                if !result.success {
                    eprintln!(
                        "{} on {} exited with {}",
                        result.task, result.server, result.exit_code
                    );
                }
            }
            Ok(if results.iter().all(|result| result.success) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
    }
}
