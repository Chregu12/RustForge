use async_trait::async_trait;
use rf_domain::{CommandDescriptor, CommandKind};
use rf_plugins::{CommandContext, CommandError, CommandResult, CommandStatus, FoundryCommand};
use sea_orm::sqlx::{
    self,
    mysql::{MySqlConnectOptions, MySqlSslMode},
    postgres::PgConnectOptions,
    sqlite::SqliteConnectOptions,
    ConnectOptions,
};
use serde_json::json;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;
use tempfile::NamedTempFile;

const _: () = sqlx::mysql::RUSTFORGE_MLKEM_POLICY;
const _: () = sqlx::postgres::RUSTFORGE_MLKEM_POLICY;

const CONNECTION_TIMEOUT: Duration = Duration::from_secs(8);
const MYSQL_SETUP_TIMEOUT: Duration = Duration::from_secs(15);

pub struct DatabaseCreateCommand {
    descriptor: CommandDescriptor,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Driver {
    Mysql,
    Postgres,
    Sqlite,
}

impl Driver {
    fn name(self) -> &'static str {
        match self {
            Self::Mysql => "mysql",
            Self::Postgres => "postgres",
            Self::Sqlite => "sqlite",
        }
    }

    fn scheme(self) -> &'static str {
        match self {
            Self::Postgres => "postgresql",
            _ => self.name(),
        }
    }

    fn from_url(input: &str) -> Result<Self, CommandError> {
        let driver = match input.split_once(':').map(|(scheme, _)| scheme) {
            Some("mysql") if input.starts_with("mysql://") => Self::Mysql,
            Some("postgres" | "postgresql") if input.starts_with("postgres://") || input.starts_with("postgresql://") => Self::Postgres,
            Some("sqlite") => Self::Sqlite,
            _ => return Err(error("Invalid DATABASE_URL format. Supported: mysql://, postgresql://, postgres://, sqlite:")),
        };
        if input.chars().any(char::is_control) || input.trim() != input {
            return Err(error("Invalid DATABASE_URL format"));
        }
        Ok(driver)
    }
}

struct Login {
    user: String,
    password: String,
}

struct NetworkDatabase {
    host: String,
    port: u16,
    name: String,
    login: Login,
    tls: NetworkTls,
}

enum NetworkTls {
    Verified { ca: Option<String> },
    LocalPlaintext,
}

impl NetworkDatabase {
    fn collect(args: &[String], driver: Driver) -> Result<Self, CommandError> {
        let host = DatabaseCreateCommand::get_flag_value(args, "host");
        let interactive = host.is_none();
        let default_port = if driver == Driver::Mysql {
            "3306"
        } else {
            "5432"
        };
        let host = input(host, true, "Host", "localhost")?;
        let port = input(
            DatabaseCreateCommand::get_flag_value(args, "port"),
            interactive,
            "Port",
            default_port,
        )?
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| error("Invalid database port"))?;
        let name = input(
            DatabaseCreateCommand::get_flag_value(args, "db-name"),
            interactive,
            "Database Name",
            "foundry_db",
        )?;
        let user = input(
            DatabaseCreateCommand::get_flag_value(args, "db-user"),
            interactive,
            "Database User",
            "foundry",
        )?;
        let password = password_input(args, "db-password", interactive, "Database Password: ")?;
        if name.is_empty() || user.is_empty() {
            return Err(error("Database name and user are required"));
        }
        let ca = DatabaseCreateCommand::get_flag_value(args, "ssl-ca");
        let tls = if DatabaseCreateCommand::has_flag(args, "local-plaintext") {
            if ca.is_some() {
                return Err(error("--ssl-ca requires TLS"));
            }
            NetworkTls::LocalPlaintext
        } else {
            if ca.as_deref().is_some_and(str::is_empty) {
                return Err(error("--ssl-ca requires a CA certificate path"));
            }
            NetworkTls::Verified { ca }
        };
        Ok(Self {
            host,
            port,
            name,
            login: Login { user, password },
            tls,
        })
    }

    fn url(&self, driver: Driver) -> Result<String, CommandError> {
        let host = network_host(&self.host)?;
        let (mut query, ca) = match (&self.tls, driver) {
            (NetworkTls::Verified { ca }, Driver::Mysql) => (
                "ssl-mode=verify_identity".to_owned(),
                ca.as_deref().map(|path| ("ssl-ca", path)),
            ),
            (NetworkTls::Verified { ca }, Driver::Postgres) => (
                "sslmode=verify-full".to_owned(),
                ca.as_deref().map(|path| ("sslrootcert", path)),
            ),
            (NetworkTls::LocalPlaintext, Driver::Mysql | Driver::Postgres) => {
                let ip = host.trim_matches(['[', ']']);
                if !ip.eq_ignore_ascii_case("localhost")
                    && !ip
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|address| address.is_loopback())
                {
                    return Err(error("--local-plaintext requires a loopback database host"));
                }
                let mode = if driver == Driver::Mysql {
                    "ssl-mode=disabled"
                } else {
                    "sslmode=disable"
                };
                (mode.to_owned(), None)
            }
            (_, Driver::Sqlite) => unreachable!("SQLite does not use network database settings"),
        };
        if let Some((key, path)) = ca {
            query.push_str(&format!("&{key}={}", url_component(path)));
        }
        Ok(format!(
            "{}://{}:{}@{}:{}/{}?{}",
            driver.scheme(),
            url_component(&self.login.user),
            url_component(&self.login.password),
            host,
            self.port,
            url_component(&self.name),
            query,
        ))
    }
}

impl Default for DatabaseCreateCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseCreateCommand {
    pub fn new() -> Self {
        let descriptor = CommandDescriptor::builder("core.database_create", "database:create")
            .summary("Erstelle eine neue Datenbank")
            .description(
                "Interactive setup wizard or use an existing database from .env.\n\
                 \nInteractive Mode:\n\
                 - foundry database:create\n\
                 - foundry database:create --driver=mysql\n\
                 \nUse Existing Database from .env:\n\
                 - foundry database:create --existing\n\
                 - foundry database:create --validate-only\n\
                 \nNon-Interactive Mode:\n\
                 - foundry database:create --driver=sqlite --db-path=database.sqlite\n\
                 - foundry database:create --driver=postgres --host=localhost --db-name=myapp --db-user=appuser\n\
                 \nPostgreSQL setup expects an existing database and account. MySQL and MariaDB setup require an application password. Network connections use verified ML-KEM-768 TLS. Use --ssl-ca=path for a private CA or --local-plaintext for a loopback fixture. The interactive wizard reads passwords without echoing them.",
            )
            .category(CommandKind::Database)
            .build();

        Self { descriptor }
    }

    fn get_flag_value(args: &[String], flag: &str) -> Option<String> {
        let key = format!("--{flag}");
        args.iter().enumerate().find_map(|(index, arg)| {
            if arg == &key {
                args.get(index + 1)
                    .filter(|value| !value.starts_with("--"))
                    .cloned()
            } else {
                arg.split_once('=')
                    .filter(|(name, _)| *name == key)
                    .map(|(_, value)| value.to_owned())
            }
        })
    }

    fn has_flag(args: &[String], flag: &str) -> bool {
        args.iter().any(|arg| arg == &format!("--{flag}"))
    }

    fn select_driver(args: &[String]) -> Result<Driver, CommandError> {
        if let Some(driver) = Self::get_flag_value(args, "driver") {
            return match driver.as_str() {
                "mysql" | "mariadb" => Ok(Driver::Mysql),
                "postgres" | "postgresql" => Ok(Driver::Postgres),
                "sqlite" => Ok(Driver::Sqlite),
                _ => Err(error("Unknown database driver")),
            };
        }
        dialoguer::Select::new()
            .with_prompt("Wähle eine Datenbank")
            .items(&["MySQL / MariaDB", "PostgreSQL", "SQLite"])
            .interact()
            .map(|index| [Driver::Mysql, Driver::Postgres, Driver::Sqlite][index])
            .map_err(|_| error("Could not select a database driver"))
    }

    async fn execute_at(
        args: &[String],
        env_path: &Path,
        dry_run: bool,
    ) -> Result<CommandResult, CommandError> {
        if dry_run {
            return Ok(CommandResult {
                status: CommandStatus::Skipped,
                message: Some("Dry run skipped database operations and .env writes".to_owned()),
                data: None,
                error: None,
            });
        }
        let use_existing = Self::has_flag(args, "existing");
        if use_existing || Self::has_flag(args, "validate-only") {
            let url = read_database_url(env_path)?;
            let driver = Driver::from_url(&url)?;
            validate_connection(&url, driver, false).await?;
            return Ok(if use_existing {
                CommandResult::success("Using existing database").with_data(json!({
                    "driver": driver.name(),
                    "status": "Database configured from .env",
                    "next_step": "foundry migrate"
                }))
            } else {
                CommandResult::success("Database connection valid").with_data(json!({
                    "driver": driver.name(),
                    "status": "Connection validated",
                    "url": format!("{}:[redacted]", driver.scheme())
                }))
            });
        }

        let driver = Self::select_driver(args)?;
        let (url, mysql_database) = if driver == Driver::Sqlite {
            let path = input(
                Self::get_flag_value(args, "db-path"),
                true,
                "Database Path",
                "./database.sqlite",
            )?;
            if path.is_empty() {
                return Err(error("SQLite database path is empty"));
            }
            (sqlite_url(&path), None)
        } else {
            let database = NetworkDatabase::collect(args, driver)?;
            let url = database.url(driver)?;
            (url, (driver == Driver::Mysql).then_some(database))
        };

        let staged = stage_env_file(env_path, &url)?;
        if let Some(database) = mysql_database {
            setup_mysql(args, &database).await?;
        }
        validate_connection(&url, driver, driver == Driver::Sqlite).await?;
        staged.persist(env_path)?;

        Ok(
            CommandResult::success("Database setup completed").with_data(json!({
                "driver": driver.name(),
                "database_url": driver.scheme(),
                "status": "Database configured successfully",
                "next_step": "foundry migrate"
            })),
        )
    }
}

#[async_trait]
impl FoundryCommand for DatabaseCreateCommand {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: CommandContext) -> Result<CommandResult, CommandError> {
        Self::execute_at(&ctx.args, Path::new(".env"), ctx.options.dry_run).await
    }
}

fn error(message: &str) -> CommandError {
    CommandError::Message(message.to_owned())
}

fn input(
    value: Option<String>,
    interactive: bool,
    prompt: &str,
    default: &str,
) -> Result<String, CommandError> {
    match value {
        Some(value) => Ok(value),
        None if !interactive => Ok(default.to_owned()),
        None => dialoguer::Input::new()
            .with_prompt(prompt)
            .default(default.to_owned())
            .interact_text()
            .map_err(|_| error("Could not read database setup input")),
    }
}

fn password_input(
    args: &[String],
    field: &str,
    interactive: bool,
    prompt: &str,
) -> Result<String, CommandError> {
    match DatabaseCreateCommand::get_flag_value(args, field) {
        Some(password) => Ok(password),
        None if !interactive => Ok(String::new()),
        None => rpassword::prompt_password(prompt)
            .map_err(|_| error("Could not read database password")),
    }
}

fn network_host(host: &str) -> Result<String, CommandError> {
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    if unbracketed.parse::<std::net::Ipv6Addr>().is_ok() {
        return Ok(format!("[{unbracketed}]"));
    }
    if !host.is_empty()
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
    {
        return Ok(host.to_owned());
    }
    Err(error("Invalid database host"))
}

fn url_component(input: &str) -> String {
    encode_url(input, b"")
}

fn sqlite_url(path: &str) -> String {
    // SeaORM validates a URL before SQLx decodes the filename. An unescaped
    // Windows drive colon in the URL authority is parsed as a port.
    format!("sqlite://{}?mode=rwc", encode_url(path, b"/"))
}

fn encode_url(input: &str, extra: &[u8]) -> String {
    let mut encoded = String::with_capacity(input.len());
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) || extra.contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    encoded
}

async fn validate_connection(
    url: &str,
    driver: Driver,
    create_sqlite: bool,
) -> Result<(), CommandError> {
    // SQLx exposes URL parsing via the driver's public URL type. Use a fixed
    // base only to parse absolute URLs without inheriting ambient PG defaults.
    let base = PgConnectOptions::new_without_pgpass()
        .username("setup")
        .host("localhost")
        .port(5432)
        .to_url_lossy();
    tokio::time::timeout(CONNECTION_TIMEOUT, async {
        match driver {
            Driver::Sqlite => {
                let options = url
                    .parse::<SqliteConnectOptions>()
                    .map_err(|_| error("Invalid SQLite URL"))?
                    .create_if_missing(create_sqlite)
                    .read_only(!create_sqlite)
                    .disable_statement_logging();
                if options.get_filename().as_os_str().is_empty() {
                    return Err(error("SQLite URL needs a database path"));
                }
                let mut connection = options
                    .connect()
                    .await
                    .map_err(|_| error("Could not open the SQLite database"))?;
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sqlite_schema")
                    .fetch_one(&mut connection)
                    .await
                    .map_err(|_| error("SQLite database probe failed"))?;
            }
            Driver::Postgres => {
                let url = base
                    .join(url)
                    .map_err(|_| error("Invalid PostgreSQL URL"))?;
                // The SQLx parser logs values of unknown URL parameters. Reject
                // those before passing it any connection data.
                if url.host_str().is_none()
                    || url.fragment().is_some()
                    || url.query_pairs().any(|(key, _)| {
                        !(matches!(
                            key.as_ref(),
                            "sslmode"
                                | "ssl-mode"
                                | "sslrootcert"
                                | "ssl-root-cert"
                                | "ssl-ca"
                                | "sslcert"
                                | "ssl-cert"
                                | "sslkey"
                                | "ssl-key"
                                | "statement-cache-capacity"
                                | "host"
                                | "hostaddr"
                                | "port"
                                | "dbname"
                                | "user"
                                | "password"
                                | "application_name"
                                | "options"
                        ) || (key.starts_with("options[") && key.ends_with(']')))
                    })
                {
                    return Err(error("Unsupported PostgreSQL URL options"));
                }
                let options = PgConnectOptions::from_url(&url)
                    .map_err(|_| error("Invalid PostgreSQL URL"))?
                    .disable_statement_logging();
                let mut connection = options
                    .connect()
                    .await
                    .map_err(|_| error("Could not connect to PostgreSQL"))?;
                sqlx::query_scalar::<_, i32>("SELECT 1")
                    .fetch_one(&mut connection)
                    .await
                    .map_err(|_| error("PostgreSQL database probe failed"))?;
            }
            Driver::Mysql => {
                let url = base.join(url).map_err(|_| error("Invalid MySQL URL"))?;
                if url.host_str().is_none()
                    || url.fragment().is_some()
                    || url.query_pairs().any(|(key, _)| {
                        !matches!(
                            key.as_ref(),
                            "sslmode"
                                | "ssl-mode"
                                | "sslca"
                                | "ssl-ca"
                                | "sslcert"
                                | "ssl-cert"
                                | "sslkey"
                                | "ssl-key"
                                | "tls-sni-servername"
                                | "charset"
                                | "collation"
                                | "socket"
                                | "statement-cache-capacity"
                        )
                    })
                {
                    return Err(error("Unsupported MySQL URL options"));
                }
                let options = MySqlConnectOptions::from_url(&url)
                    .map_err(|_| error("Invalid MySQL URL"))?
                    .disable_statement_logging();
                if options.get_username().is_empty()
                    || options.get_database().is_none_or(str::is_empty)
                {
                    return Err(error("MySQL URL needs a user and a database"));
                }
                let mut connection = options
                    .connect()
                    .await
                    .map_err(|_| error("Could not connect to MySQL"))?;
                sqlx::query_scalar::<_, i32>("SELECT 1")
                    .fetch_one(&mut connection)
                    .await
                    .map_err(|_| error("MySQL database probe failed"))?;
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| error("Database connection check timed out"))?
}

async fn setup_mysql(args: &[String], database: &NetworkDatabase) -> Result<(), CommandError> {
    let interactive = DatabaseCreateCommand::get_flag_value(args, "host").is_none();
    let root = Login {
        user: input(
            DatabaseCreateCommand::get_flag_value(args, "root-user"),
            interactive,
            "Root Username",
            "root",
        )?,
        password: password_input(args, "root-password", interactive, "Root Password: ")?,
    };
    let statement = mysql_setup_sql(&database.name, &database.login)?;
    let mut options = MySqlConnectOptions::new()
        .host(database.host.trim_matches(['[', ']']))
        .port(database.port)
        .username(&root.user)
        .password(&root.password)
        .disable_statement_logging();
    match &database.tls {
        NetworkTls::Verified { ca } => {
            options = options.ssl_mode(MySqlSslMode::VerifyIdentity);
            if let Some(ca) = ca {
                options = options.ssl_ca(ca);
            }
        }
        NetworkTls::LocalPlaintext => options = options.ssl_mode(MySqlSslMode::Disabled),
    }
    tokio::time::timeout(MYSQL_SETUP_TIMEOUT, async {
        let mut connection = options
            .connect()
            .await
            .map_err(|_| error("Could not connect to MySQL with the provisioning account"))?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement.as_str()))
            .execute(&mut connection)
            .await
            .map_err(|_| error("MySQL database provisioning failed"))?;
        Ok(())
    })
    .await
    .map_err(|_| error("MySQL database provisioning timed out"))?
}

fn mysql_setup_sql(database: &str, login: &Login) -> Result<String, CommandError> {
    if [database, login.user.as_str()].iter().any(|value| {
        value.is_empty()
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    }) {
        return Err(error(
            "MySQL setup requires alphanumeric database and user names, with underscores allowed",
        ));
    }
    if login.password.is_empty() || login.password.chars().any(char::is_control) {
        return Err(error(
            "MySQL provisioning requires a nonempty application password without control characters",
        ));
    }
    let quote = char::from(96);
    let grant_name = database.replace('_', "\\_");
    let escaped_password = login.password.replace('\\', "\\\\").replace('\'', "''");
    // Fix the session's literal escaping before parsing the password and
    // escape underscores in the database-level grant.
    Ok(format!(
        "SET SESSION sql_mode = '';\n\
         CREATE DATABASE IF NOT EXISTS {quote}{database}{quote};\n\
         CREATE USER IF NOT EXISTS '{}'@'%' IDENTIFIED BY '{}';\n\
         GRANT ALL PRIVILEGES ON {quote}{grant_name}{quote}.* TO '{}'@'%';\n",
        login.user, escaped_password, login.user
    ))
}

fn read_database_url(path: &Path) -> Result<String, CommandError> {
    let entries = dotenvy::from_path_iter(path).map_err(|_| error("Could not read .env file"))?;
    for entry in entries {
        let (key, value) = entry.map_err(|_| error("Could not parse .env file"))?;
        if key == "DATABASE_URL" {
            return Ok(value);
        }
    }
    Err(error("DATABASE_URL not found in .env file"))
}

struct StagedEnv {
    file: NamedTempFile,
    original: Option<String>,
}

impl StagedEnv {
    fn persist(self, path: &Path) -> Result<(), CommandError> {
        if read_regular_env(path)? != self.original {
            return Err(error(".env changed during the database check"));
        }
        self.file
            .persist(path)
            .map_err(|_| error("Could not replace .env file"))?;
        Ok(())
    }
}

fn read_regular_env(path: &Path) -> Result<Option<String>, CommandError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => fs::read_to_string(path)
            .map(Some)
            .map_err(|_| error("Could not read .env file")),
        Ok(_) => Err(error("The .env path must be a regular file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(error("Could not inspect .env file")),
    }
}

fn stage_env_file(path: &Path, url: &str) -> Result<StagedEnv, CommandError> {
    let original = read_regular_env(path)?;
    let replacement = replace_database_url(original.as_deref().unwrap_or(ENV_TEMPLATE), url)?;
    let directory = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file =
        NamedTempFile::new_in(directory).map_err(|_| error("Could not stage .env file"))?;
    file.write_all(replacement.as_bytes())
        .and_then(|_| file.as_file().sync_all())
        .map_err(|_| error("Could not write .env file"))?;
    Ok(StagedEnv { file, original })
}

fn replace_database_url(content: &str, url: &str) -> Result<String, CommandError> {
    fn entries(content: &str) -> Result<Vec<(String, String)>, CommandError> {
        dotenvy::from_read_iter(content.as_bytes())
            .collect::<Result<_, _>>()
            .map_err(|_| error("Could not parse .env file"))
    }
    let original = entries(content)?;
    let mut result = String::new();
    let newline = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut written = false;
    for line in content.split_inclusive('\n') {
        let candidate = line.trim_start();
        let candidate = candidate
            .strip_prefix("export")
            .filter(|rest| rest.starts_with(char::is_whitespace))
            .map(str::trim_start)
            .unwrap_or(candidate);
        let assignment = line.split_once('=');
        let database_url = candidate
            .split_once('=')
            .is_some_and(|(key, _)| key.trim_end() == "DATABASE_URL");
        if let Some((prefix, _)) = assignment.filter(|_| database_url) {
            if !written {
                result.push_str(&format!("{prefix}={url}{newline}"));
                written = true;
            }
        } else {
            result.push_str(line);
        }
    }
    if !written {
        if !result.is_empty() && !result.ends_with('\n') {
            result.push_str(newline);
        }
        result.push_str(&format!("DATABASE_URL={url}{newline}"));
    }
    let updated = entries(&result)?;
    // A standalone-looking line may belong to a multiline quoted variable.
    // Refuse a rewrite that would change any other parsed value.
    let ordinary = |(key, _): &&(String, String)| key != "DATABASE_URL";
    if !original
        .iter()
        .filter(ordinary)
        .eq(updated.iter().filter(ordinary))
        || !updated
            .iter()
            .filter(|(key, _)| key == "DATABASE_URL")
            .map(|(_, value)| value.as_str())
            .eq([url])
    {
        return Err(error(
            "Could not update DATABASE_URL without changing other .env values",
        ));
    }
    Ok(result)
}

const ENV_TEMPLATE: &str = "\
APP_NAME=Foundry\n\
APP_ENV=local\n\
APP_DEBUG=true\n\
APP_URL=http://localhost:8000\n\
LOG_LEVEL=debug\n\
\n\
# Database\n\
DATABASE_POOL_SIZE=10\n\
DATABASE_POOL_MIN_IDLE=3\n\
\n\
# Redis\n\
REDIS_URL=redis://127.0.0.1:6379\n\
REDIS_DB=0\n\
\n\
# Cache\n\
CACHE_DRIVER=redis\n\
CACHE_TTL=3600\n\
\n\
# Queue\n\
QUEUE_DRIVER=redis\n";

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn descriptor_flags_and_encoded_credentials_remain_usable() {
        let cmd = DatabaseCreateCommand::new();
        let descriptor = cmd.descriptor();
        assert_eq!(descriptor.name, "database:create");
        assert_eq!(descriptor.category, CommandKind::Database);
        assert!(descriptor.summary.contains("Datenbank"));
        let description = descriptor.description.as_ref().unwrap();
        assert!(description.contains("--existing"));
        assert!(description.contains("--validate-only"));
        let flags = args(&[
            "--host=localhost",
            "--driver",
            "mariadb",
            "--db-password=one=two",
        ]);
        assert!(matches!(
            DatabaseCreateCommand::select_driver(&flags),
            Ok(Driver::Mysql)
        ));
        assert_eq!(
            DatabaseCreateCommand::get_flag_value(&flags, "db-password").as_deref(),
            Some("one=two")
        );
        assert!(!DatabaseCreateCommand::has_flag(&flags, "existing"));
        assert!(DatabaseCreateCommand::get_flag_value(&flags, "missing").is_none());
        assert!(matches!(
            Driver::from_url("postgres://user@localhost/database"),
            Ok(Driver::Postgres)
        ));
        assert!(matches!(
            Driver::from_url("postgresql://user@localhost/database"),
            Ok(Driver::Postgres)
        ));
        assert!(matches!(
            Driver::from_url("sqlite:///./app.sqlite"),
            Ok(Driver::Sqlite)
        ));
        assert!(Driver::from_url("postgres:bogus://placeholder").is_err());
        assert!(Driver::from_url("mongodb://someone@localhost/database").is_err());

        let database = NetworkDatabase {
            host: "::1".into(),
            port: 5432,
            name: "test /?#".into(),
            login: Login {
                user: "a@b".into(),
                password: "p=ä#%:'\\ $".into(),
            },
            tls: NetworkTls::Verified {
                ca: Some("/path with spaces/ca.pem".into()),
            },
        };
        assert_eq!(
            database.url(Driver::Postgres).unwrap(),
            "postgresql://a%40b:p%3D%C3%A4%23%25%3A%27%5C%20%24@[::1]:5432/test%20%2F%3F%23?sslmode=verify-full&sslrootcert=%2Fpath%20with%20spaces%2Fca.pem"
        );
        assert!(network_host("localhost/path").is_err());
        let filename = r"C:\folder\Zürich %FF\db.sqlite";
        let url = sqlite_url(filename);
        assert_eq!(
            url,
            "sqlite://C%3A%5Cfolder%5CZ%C3%BCrich%20%25FF%5Cdb.sqlite?mode=rwc"
        );
        let base = PgConnectOptions::new_without_pgpass().to_url_lossy();
        base.join(&url)
            .expect("SQLite URL must parse without a port");
        let options = url.parse::<SqliteConnectOptions>().unwrap();
        assert_eq!(options.get_filename(), Path::new(filename));
        assert!(mysql_setup_sql(
            "database",
            &Login {
                user: "app".into(),
                password: String::new()
            }
        )
        .is_err());
    }

    #[tokio::test]
    async fn sqlite_creation_and_read_only_probe_use_real_throwaway_files() {
        let directory = tempfile::tempdir().unwrap();
        let env = directory.path().join(".env");
        let filename = if cfg!(windows) {
            "Test Zürich # %.sqlite"
        } else {
            "Test Zürich ?# %.sqlite"
        };
        let database = directory.path().join(filename);
        fs::write(
            &env,
            "# preserve\r\nexport APP_ENV=local\r\n  export DATABASE_URL = 'sqlite://old'\r\n",
        )
        .unwrap();
        let setup = DatabaseCreateCommand::execute_at(
            &args(&["--db-path", database.to_str().unwrap(), "--driver=sqlite"]),
            &env,
            false,
        )
        .await
        .unwrap();
        assert_eq!(setup.status, CommandStatus::Success);
        assert_eq!(setup.data.unwrap()["database_url"], "sqlite");
        assert!(database.is_file());
        let contents = fs::read_to_string(&env).unwrap();
        assert!(
            contents.starts_with("# preserve\r\nexport APP_ENV=local\r\n  export DATABASE_URL =")
        );
        assert!(contents.contains(&format!("{}?mode=rwc", url_component(filename))));
        let url = read_database_url(&env).unwrap();
        assert!(url.ends_with("?mode=rwc"));
        let db = sea_orm::Database::connect(&url).await.unwrap();
        sea_orm::ConnectionTrait::execute_unprepared(&db, "CREATE TABLE roundtrip (id INTEGER)")
            .await
            .unwrap();
        db.close().await.unwrap();
        let mut direct = SqliteConnectOptions::new()
            .filename(&database)
            .read_only(true)
            .connect()
            .await
            .unwrap();
        let count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM roundtrip")
            .fetch_one(&mut direct)
            .await
            .unwrap();
        assert_eq!(count, 0);
        drop(direct);

        for mode in ["--existing", "--validate-only"] {
            let result = DatabaseCreateCommand::execute_at(&args(&[mode]), &env, false)
                .await
                .unwrap();
            assert_eq!(result.status, CommandStatus::Success);
            let output = serde_json::to_string(&result).unwrap();
            assert!(!output.contains(&url));
            assert!(!output.contains("Z%C3%BCrich"));
            assert_eq!(fs::read_to_string(&env).unwrap(), contents);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&env).unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[tokio::test]
    async fn missing_or_corrupt_sqlite_never_reports_success_or_rewrites_env() {
        let directory = tempfile::tempdir().unwrap();
        let env = directory.path().join(".env");
        let database = directory.path().join("fixture.sqlite");
        let filename = database.to_str().unwrap();
        let before = format!("DATABASE_URL=\"{}\"\nOTHER=keep\n", sqlite_url(filename));
        fs::write(&env, &before).unwrap();
        let read = args(&["--validate-only"]);
        let failure = DatabaseCreateCommand::execute_at(&read, &env, false)
            .await
            .unwrap_err();
        assert_eq!(failure.to_string(), "Could not open the SQLite database");
        assert!(
            !database.exists(),
            "validation must not create a SQLite file"
        );
        assert_eq!(fs::read_to_string(&env).unwrap(), before);

        fs::write(&database, "not a SQLite database".repeat(100)).unwrap();
        let setup = args(&["--driver=sqlite", "--db-path", filename]);
        assert!(DatabaseCreateCommand::execute_at(&setup, &env, false)
            .await
            .is_err());
        assert_eq!(fs::read_to_string(&env).unwrap(), before);
    }

    #[tokio::test]
    async fn dry_run_does_not_read_configuration_or_create_files() {
        let directory = tempfile::tempdir().unwrap();
        let env = directory.path().join(".env");
        let database = directory.path().join("fixture.sqlite");
        let result = DatabaseCreateCommand::execute_at(
            &args(&["--driver=sqlite", "--db-path", database.to_str().unwrap()]),
            &env,
            true,
        )
        .await
        .unwrap();
        assert_eq!(result.status, CommandStatus::Skipped);
        assert!(!env.exists());
        assert!(!database.exists());
    }

    #[test]
    fn multiline_env_values_are_never_silently_rewritten() {
        let original =
            "LABEL=\"several lines\nDATABASE_URL=fake\nend\"\nDATABASE_URL=sqlite://old\n";
        assert!(replace_database_url(original, "sqlite://new").is_err());
        let malformed = "DATABASE_URL=\"postgres://user:mock-env-secret@localhost/database\n";
        let failure = replace_database_url(malformed, "sqlite://new").unwrap_err();
        assert!(!failure.to_string().contains("mock-env-secret"));
    }

    #[test]
    fn environment_update_preserves_intervening_writes() {
        let directory = tempfile::tempdir().unwrap();
        let env = directory.path().join(".env");
        fs::write(&env, "OTHER=original\n").unwrap();
        let staged = stage_env_file(&env, "sqlite://next").unwrap();
        fs::write(&env, "OTHER=changed\n").unwrap();
        assert!(staged.persist(&env).is_err());
        assert_eq!(fs::read_to_string(&env).unwrap(), "OTHER=changed\n");
    }

    #[tokio::test]
    async fn remote_plaintext_setup_does_not_write_configuration_or_expose_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let env = directory.path().join(".env");
        fs::write(&env, "OTHER=keep\n").unwrap();
        for driver in ["mysql", "postgres"] {
            let flags = args(&[
                "--host=192.0.2.1",
                "--db-name=test_db",
                "--db-user=app",
                "--db-password=mock-app-secret=2",
                "--driver",
                driver,
                "--local-plaintext",
            ]);
            let failure = DatabaseCreateCommand::execute_at(&flags, &env, false)
                .await
                .unwrap_err();
            assert_eq!(
                failure.to_string(),
                "--local-plaintext requires a loopback database host"
            );
            assert_eq!(fs::read_to_string(&env).unwrap(), "OTHER=keep\n");
        }
    }

    #[tokio::test]
    #[ignore = "run via scripts/test-database-setup-mysql.sh with a disposable MySQL server"]
    async fn mysql_setup_provisions_and_verifies_a_disposable_database() {
        let port = std::env::var("RF_DATABASE_SETUP_MYSQL_PORT")
            .expect("missing mapped MySQL loopback port");
        let admin = std::env::var("RF_DATABASE_SETUP_MYSQL_PASSWORD").unwrap();
        let ca = std::env::var("RF_DATABASE_SETUP_MYSQL_CA").ok();
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join(".env");
        let password = r#"Fixture=2+3#4@5'6\7"8%9"#;
        let mut flags = args(&[
            if ca.is_some() {
                "--host=localhost"
            } else {
                "--host=127.0.0.1"
            },
            "--port",
            &port,
            "--root-user=root",
            "--driver=mysql",
            "--db-name=rf_live",
            "--db-user=rf_app",
            "--root-password",
            &admin,
            "--db-password",
            password,
        ]);
        flags.push(match &ca {
            Some(path) => format!("--ssl-ca={path}"),
            None => "--local-plaintext".to_owned(),
        });
        let configured = DatabaseCreateCommand::execute_at(&flags, &env, false)
            .await
            .unwrap();
        assert_eq!(configured.status, CommandStatus::Success);
        let data = serde_json::to_string(&configured).unwrap();
        assert!(!data.contains("Fixture"));
        assert!(!data.contains(&admin));
        let url = read_database_url(&env).unwrap();
        assert!(url.contains(&url_component(password)));
        assert!(!url.contains(&url_component(&admin)));
        if let Some(path) = ca {
            assert!(url.ends_with(&format!(
                "?ssl-mode=verify_identity&ssl-ca={}",
                url_component(&path)
            )));
        } else {
            assert!(url.ends_with("?ssl-mode=disabled"));
        }
        let probe = args(&["--validate-only"]);
        let checked = DatabaseCreateCommand::execute_at(&probe, &env, false)
            .await
            .unwrap();
        assert_eq!(checked.data.unwrap()["url"], "mysql:[redacted]");

        for invalid in [
            url.replace(&url_component(password), "wrong-password"),
            url.replace("/rf_live", "/missing_database"),
        ] {
            fs::write(&env, format!("DATABASE_URL='{invalid}'\n")).unwrap();
            let failure = DatabaseCreateCommand::execute_at(&probe, &env, false)
                .await
                .unwrap_err();
            assert!(!failure.to_string().contains("Fixture"));
            assert!(!failure.to_string().contains("wrong-password"));
            assert_eq!(read_database_url(&env).unwrap(), invalid);
        }
    }

    #[tokio::test]
    #[ignore = "requires a fresh local PostgreSQL fixture"]
    async fn explicit_postgres_fixture_verifies_actual_queries_and_errors() {
        let url = std::env::var("RF_DATABASE_SETUP_PG_FIXTURE_URL").unwrap();
        assert!(url.split('@').nth(1).unwrap().starts_with("127.0.0.1:"));
        let directory = tempfile::tempdir().unwrap();
        let env = directory.path().join(".env");
        fs::write(&env, format!("export DATABASE_URL = '{url}'\n")).unwrap();
        let probe = args(&["--validate-only"]);
        let result = DatabaseCreateCommand::execute_at(&probe, &env, false)
            .await
            .unwrap();
        assert_eq!(result.data.unwrap()["url"], "postgresql:[redacted]");

        let options = url.parse::<PgConnectOptions>().unwrap();
        let password = std::env::var("RF_DATABASE_SETUP_PG_FIXTURE_PASSWORD").unwrap();
        let port = options.get_port().to_string();
        let setup = args(&[
            "--driver=postgres",
            "--host",
            "127.0.0.1",
            "--local-plaintext",
            "--port",
            &port,
            "--db-user",
            options.get_username(),
            "--db-password",
            &password,
            "--db-name",
            options.get_database().unwrap(),
        ]);
        let created = DatabaseCreateCommand::execute_at(&setup, &env, false)
            .await
            .unwrap();
        assert_eq!(created.data.as_ref().unwrap()["database_url"], "postgresql");
        assert!(!serde_json::to_string(&created).unwrap().contains(&password));

        let wrong = url.replace(&url_component(&password), "wrong-fixture-password");
        assert_ne!(wrong, url);
        let malformed = format!("DATABASE_URL='{wrong}'\n");
        fs::write(&env, &malformed).unwrap();
        let failure = DatabaseCreateCommand::execute_at(&probe, &env, false)
            .await
            .unwrap_err();
        assert_eq!(failure.to_string(), "Could not connect to PostgreSQL");
        assert_eq!(fs::read_to_string(&env).unwrap(), malformed);

        let (address, query) = url.split_once('?').unwrap_or((&url, ""));
        let (authority, _) = address.rsplit_once('/').unwrap();
        let original = format!("DATABASE_URL='{authority}/missing-fixture-database?{query}'\n");
        fs::write(&env, &original).unwrap();
        let failure = DatabaseCreateCommand::execute_at(&probe, &env, false)
            .await
            .unwrap_err();
        assert_eq!(failure.to_string(), "Could not connect to PostgreSQL");
        assert_eq!(fs::read_to_string(&env).unwrap(), original);
    }
}
