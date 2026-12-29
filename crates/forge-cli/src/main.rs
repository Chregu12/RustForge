use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use forge_cli::{
    aliases, commands, commands::migrate::MigrateCommands, completion, config, errors, help,
    interactive,
};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "forge")]
#[command(about = "RustForge CLI - Laravel-inspired development tool", long_about = None)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Format project sources or check them without writing
    #[command(visible_alias = "fmt")]
    Pint(commands::format::FormatOptions),
    /// Run and manage a long-lived HTTP worker pool
    #[command(subcommand)]
    Octane(commands::octane::OctaneCommands),
    /// Create a new RustForge project
    New {
        /// Project name, or a destination path for --minimal
        name: String,
        /// Use a local RustForge checkout
        #[arg(long, visible_alias = "framework")]
        framework_path: Option<PathBuf>,
        /// Generate an old rc.2 project without the ML-KEM policy for compatibility testing only
        #[arg(long, conflicts_with = "framework_path")]
        legacy: bool,
        /// Starter template
        #[arg(long, value_enum, default_value = "web")]
        template: commands::new::Template,
        /// Generate a small blog API using the facade
        #[arg(long, conflicts_with_all = ["legacy", "template"])]
        minimal: bool,
        /// Use PostgreSQL in the minimal application
        #[arg(long, requires = "minimal")]
        postgres: bool,
    },

    /// Install or check pure ML-KEM database overrides at the Cargo workspace root
    #[command(subcommand)]
    Tls(commands::tls::TlsCommands),

    /// Generate code scaffolding
    #[command(subcommand)]
    Make(MakeCommands),

    /// Discover service providers exported by Cargo dependencies
    #[command(subcommand)]
    Package(commands::package::PackageCommands),

    /// Copy declared assets from installed packages into this application
    #[command(subcommand)]
    Vendor(commands::package::Vendor),

    /// Run database migrations
    Migrate {
        #[command(subcommand)]
        command: MigrateCommands,
        /// Confirm data-changing operations in production
        #[arg(long, global = true)]
        force: bool,
    },

    /// Database operations
    #[command(subcommand)]
    Db(DbCommands),

    #[command(flatten)]
    Console(commands::project::ConsoleCommand),

    /// List or run application commands, for example forge app:list or forge app:reports:send
    #[command(disable_help_flag = true)]
    App {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<String>,
    },

    /// Start the development server
    Serve {
        /// Port to listen on
        #[arg(short, long, default_value = "8000")]
        port: u16,

        /// Host to bind to
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
    },

    /// Run trusted Rust expressions with the application's dependencies
    Tinker {
        /// Execute one Rust expression or block in a fresh process
        #[arg(long)]
        execute: Option<String>,
    },

    /// Display an inspiring quote
    Inspire,

    /// Show RustForge version and info
    About,

    /// Print the RustForge CLI version
    Version,

    /// Generate shell completion scripts
    Completion {
        /// Shell to generate completions for (bash, zsh, fish, powershell)
        shell: String,
    },

    /// Generate deployment artifacts (Dockerfile, docker-compose.yml, K8s manifests)
    #[command(subcommand)]
    Deploy(DeployCommands),

    /// Show command aliases
    Aliases,

    /// Show enhanced documentation for a command
    #[command(name = "docs")]
    Docs {
        #[command(subcommand)]
        command: Option<DocsCommands>,
    },
}

#[derive(Subcommand)]
enum DocsCommands {
    /// Show help for make:model
    MakeModel,
    /// Show help for make:controller
    MakeController,
    /// Show help for migrate
    Migrate,
}

#[derive(Subcommand)]
enum MakeCommands {
    /// Generate a new model
    Model {
        /// Name of the model (e.g., User, Post)
        name: Option<String>,
        /// Omit created_at and updated_at in the record and migration
        #[arg(long, requires = "name")]
        without_timestamps: bool,
        /// Hide deleted records and generate restore and force_delete methods
        #[arg(long, requires = "name")]
        soft_deletes: bool,

        /// Also create a migration
        #[arg(short, long)]
        migration: bool,
    },

    /// Generate a new controller
    Controller {
        /// Name of the controller (e.g., UserController)
        name: Option<String>,
        /// Add the controller's REST endpoints to this starter's route inventory
        #[arg(long, requires_all=["api","name"])]
        routes: bool,

        /// Generate an API controller
        #[arg(long)]
        api: bool,
    },

    /// Generate a new migration
    Migration {
        /// Name of the migration (e.g., create_users_table)
        name: Option<String>,
    },

    /// Generate a new command
    Command {
        /// Name of the command (e.g., SendEmails)
        name: String,
        /// Override the CLI name, e.g. mail:send
        #[arg(long)]
        command: Option<String>,
    },

    /// Generate a new factory
    Factory {
        /// Name of the factory (e.g., UserFactory)
        name: String,

        /// Model name (if different from factory name)
        #[arg(short, long)]
        model: Option<String>,
    },

    /// Generate a new seeder
    Seeder {
        /// Name of the seeder (e.g., UserSeeder)
        name: String,
    },

    /// Generate a new form request
    Request {
        /// Name of the request (e.g., StorePostRequest)
        name: String,
    },

    /// Generate a new policy
    Policy {
        /// Name of the policy (e.g., PostPolicy)
        name: String,

        /// Model name
        #[arg(short, long)]
        model: Option<String>,
    },

    /// Generate a new event
    Event {
        /// Name of the event (e.g., PostCreated)
        name: String,
    },

    /// Generate a new event listener
    Listener {
        /// Name of the listener (e.g., SendPostNotification)
        name: String,

        /// Event to listen to
        #[arg(short, long)]
        event: Option<String>,
    },

    /// Generate a new job
    Job {
        /// Name of the job (e.g., ProcessPost)
        name: String,

        /// Queue name
        #[arg(short, long)]
        queue: Option<String>,
    },

    /// Generate a new mailable
    Mail {
        /// Name of the mailable (e.g., PostPublished)
        name: String,
        /// Render the message body as Markdown
        #[arg(long)]
        markdown: bool,
    },

    /// Generate a new notification
    Notification {
        /// Name of the notification (e.g., PostPublished)
        name: String,
    },

    /// Generate a new API resource
    Resource {
        /// Name of the resource (e.g., PostResource)
        name: String,

        /// Also generate a resource collection
        #[arg(short, long)]
        collection: bool,

        /// Generate a JSON:API resource projection
        #[arg(short = 'j', long)]
        json_api: bool,
    },

    /// Generate a new test
    Test {
        /// Name of the test (e.g., PostTest)
        name: String,

        /// Generate unit test instead of integration test
        #[arg(short, long)]
        unit: bool,
    },

    /// Generate a new middleware
    Middleware {
        /// Name of the middleware (e.g., AuthMiddleware)
        name: String,
    },
}

#[derive(Subcommand)]
enum DbCommands {
    /// Seed the database with records
    Seed {
        /// Run a specific seeder
        #[arg(long)]
        class: Option<String>,

        /// Force seed in production
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum DeployCommands {
    /// Write Dockerfile, Compose and optional Kubernetes files for this project.
    Generate(commands::deploy::Generate),
}

#[tokio::main]
async fn main() -> Result<std::process::ExitCode> {
    // Load configuration
    let config = config::ForgeConfig::load().unwrap_or_default();

    let args = aliases::normalize(
        std::env::args_os().collect(),
        &config.aliases,
        &Cli::command(),
    );
    let cli = Cli::parse_from(&args);

    match cli.command {
        Commands::Pint(options) => {
            if let Err(error) = commands::format::run(options) {
                let code = if error.is::<commands::format::FormatChanges>() {
                    1
                } else {
                    2
                };
                eprintln!("{error:#}");
                return Ok(std::process::ExitCode::from(code));
            }
        }
        Commands::New {
            name,
            framework_path,
            template,
            legacy,
            minimal,
            postgres,
        } => {
            if minimal {
                commands::new::minimal(Path::new(&name), framework_path.as_deref(), postgres)?;
            } else {
                commands::new::run_with_template(
                    &name,
                    framework_path.as_deref(),
                    template,
                    legacy,
                )?;
            }
        }
        Commands::Tls(commands::tls::TlsCommands::Install(options)) => commands::tls::run(options)?,
        Commands::Octane(command) => commands::octane::run(command).await?,
        Commands::Package(command) => commands::package::run(command)?,
        Commands::Vendor(command) => commands::package::vendor(command)?,
        Commands::Make(make_cmd) => match make_cmd {
            MakeCommands::Model {
                name,
                migration,
                without_timestamps,
                soft_deletes,
            } => {
                if let Some(name) = name {
                    commands::make::model(&name, migration, !without_timestamps, soft_deletes)
                        .await?;
                } else {
                    anyhow::ensure!(
                        config.cli.interactive,
                        "Model name required in non-interactive mode"
                    );
                    commands::make::model_interactive(migration).await?;
                }
            }
            MakeCommands::Controller { name, api, routes } => {
                if let Some(name) = name {
                    commands::make::controller(&name, api, routes.then_some(true), false).await?;
                } else {
                    anyhow::ensure!(
                        config.cli.interactive,
                        "Controller name required in non-interactive mode"
                    );
                    commands::make::controller_interactive(api).await?;
                }
            }
            MakeCommands::Migration { name } => {
                let name = match name {
                    Some(name) => name,
                    None => {
                        anyhow::ensure!(
                            config.cli.interactive,
                            "Migration name required in non-interactive mode"
                        );
                        interactive::prompt_migration_config()?.name
                    }
                };
                commands::make::migration(&name).await?;
            }
            MakeCommands::Command { name, command } => {
                commands::make::command_with_signature(&name, command.as_deref())?;
            }
            MakeCommands::Factory { name, model } => {
                commands::make::factory(&name, model.as_deref()).await?;
            }
            MakeCommands::Seeder { name } => {
                commands::make::seeder(&name).await?;
            }
            MakeCommands::Request { name } => {
                commands::make::request(&name).await?;
            }
            MakeCommands::Policy { name, model } => {
                commands::make::policy(&name, model.as_deref()).await?;
            }
            MakeCommands::Event { name } => {
                commands::make::event(&name).await?;
            }
            MakeCommands::Listener { name, event } => {
                commands::make::listener(&name, event.as_deref()).await?;
            }
            MakeCommands::Job { name, queue } => {
                commands::make::job(&name, queue.as_deref()).await?;
            }
            MakeCommands::Mail { name, markdown } => {
                commands::mail::make_mail(&name, markdown).await?;
            }
            MakeCommands::Notification { name } => {
                commands::make::notification(&name).await?;
            }
            MakeCommands::Resource {
                name,
                collection,
                json_api,
            } => {
                if json_api {
                    commands::make::json_api_resource(&name, collection)?;
                } else {
                    commands::make::resource(&name, collection).await?;
                }
            }
            MakeCommands::Test { name, unit } => {
                commands::make::test(&name, unit).await?;
            }
            MakeCommands::Middleware { name } => {
                commands::make::middleware(&name).await?;
            }
        },
        Commands::Migrate { command, force } => commands::migrate::execute(command, force)?,
        Commands::Db(db_cmd) => match db_cmd {
            DbCommands::Seed { class, force } => {
                commands::migrate::seed(class.as_deref(), force)?;
            }
        },
        Commands::App { args } => return commands::project::application(&args),
        Commands::Console(command) => commands::project::run(&command, &args[1..])?,
        Commands::Deploy(deploy_cmd) => match deploy_cmd {
            DeployCommands::Generate(options) => options.run()?,
        },
        Commands::Serve { port, host } => {
            commands::serve::run(&host, port).await?;
        }
        Commands::Tinker { execute } => {
            commands::tinker::run_with_expression(execute.as_deref())?;
        }
        Commands::Inspire => {
            commands::inspire::run();
        }
        Commands::About => {
            commands::about::run();
        }
        Commands::Version => println!("forge {}", env!("CARGO_PKG_VERSION")),
        Commands::Completion { shell } => {
            if let Some(shell) = completion::parse_shell(&shell) {
                let mut cmd = Cli::command();
                completion::generate_for_shell(shell, &mut cmd);
                println!();
                completion::print_install_instructions(shell);
            } else {
                errors::print_error(&format!(
                    "Unknown shell: {}. Supported shells: bash, zsh, fish, powershell",
                    shell
                ));
                std::process::exit(1);
            }
        }
        Commands::Aliases => {
            aliases::display_aliases(&config.aliases);
        }
        Commands::Docs { command } => match command {
            Some(DocsCommands::MakeModel) => {
                help::make_model_help().display();
            }
            Some(DocsCommands::MakeController) => {
                help::make_controller_help().display();
            }
            Some(DocsCommands::Migrate) => {
                help::migrate_help().display();
            }
            None => {
                help::display_main_help();
            }
        },
    }

    Ok(std::process::ExitCode::SUCCESS)
}
