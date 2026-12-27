use anyhow::{bail, Context};
use std::{env, net::SocketAddr, path::PathBuf};

pub const DEVELOPMENT_SECRET: &str = "rustforge-reference-app-jwt-secret-key-32ch!!";

pub struct Config {
    pub production: bool,
    pub address: SocketAddr,
    pub database_url: String,
    pub jwt_secret: String,
    pub storage_root: Option<PathBuf>,
}

impl Config {
    pub fn load() -> anyhow::Result<Self> {
        let production = match optional_env("APP_ENV")?.as_deref() {
            None | Some("development") => false,
            Some("production") => true,
            Some(_) => bail!("APP_ENV must be development or production"),
        };
        let database_url = secret("DATABASE_URL")?.unwrap_or_else(|| ":memory:".into());
        if (production || !cfg!(feature = "sqlite"))
            && !(database_url.starts_with("postgres://")
                || database_url.starts_with("postgresql://"))
        {
            if production {
                bail!("APP_ENV=production requires a PostgreSQL DATABASE_URL");
            }
            bail!("This build requires a PostgreSQL DATABASE_URL");
        }

        let jwt_secret = secret("JWT_SECRET")?.unwrap_or_else(|| DEVELOPMENT_SECRET.into());
        if production
            && (jwt_secret.len() != 64
                || !jwt_secret.bytes().all(|byte| byte.is_ascii_hexdigit())
                || jwt_secret
                    .bytes()
                    .all(|byte| byte == jwt_secret.as_bytes()[0]))
        {
            bail!("APP_ENV=production requires JWT_SECRET generated with openssl rand -hex 32");
        }

        let host = optional_env("HOST")?.unwrap_or_else(|| "127.0.0.1".into());
        let host = host
            .parse::<std::net::IpAddr>()
            .context("HOST must be an IP address")?;
        let port = env_port("PORT", 3000)?;
        if jwt_secret == DEVELOPMENT_SECRET && !host.is_loopback() {
            bail!("Binding outside loopback requires a custom JWT_SECRET");
        }

        let storage_root = optional_env("RF_STORAGE_ROOT")?.map(PathBuf::from);
        if production && !storage_root.as_ref().is_some_and(|path| path.is_absolute()) {
            bail!("APP_ENV=production requires RF_STORAGE_ROOT to be an absolute path");
        }

        Ok(Self {
            production,
            address: SocketAddr::new(host, port),
            database_url,
            jwt_secret,
            storage_root,
        })
    }
}

/// Accept one value or one mounted Docker / Kubernetes secret. Configuration
/// errors must never include either the file contents or the database URL.
pub fn secret(key: &str) -> anyhow::Result<Option<String>> {
    use std::io::Read;

    let value = optional_env(key)?;
    let Some(path) = optional_env(&format!("{key}_FILE"))? else {
        return Ok(value);
    };
    if value.is_some() {
        bail!("Set only one of {key} and {key}_FILE");
    }
    let file = std::fs::File::open(path).with_context(|| format!("Cannot open {key}_FILE"))?;
    if !file.metadata()?.is_file() {
        bail!("{key}_FILE must point to a regular file");
    }
    let mut content = String::new();
    file.take(16_385)
        .read_to_string(&mut content)
        .with_context(|| format!("Cannot read {key}_FILE"))?;
    let value = content.strip_suffix('\n').unwrap_or(&content);
    let value = value.strip_suffix('\r').unwrap_or(value);
    if content.len() > 16_384 || value.trim().is_empty() || value.contains(['\r', '\n', '\0']) {
        bail!("{key}_FILE must contain one non-empty line of at most 16 KiB");
    }
    Ok(Some(value.to_owned()))
}

pub fn optional_env(key: &str) -> anyhow::Result<Option<String>> {
    match env::var(key) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Ok(_) => bail!("{key} must not be empty"),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => bail!("{key} must contain valid UTF-8"),
    }
}

pub fn env_port(key: &str, default: u16) -> anyhow::Result<u16> {
    optional_env(key)?
        .map(|port| {
            port.parse::<u16>()
                .with_context(|| format!("Invalid {key}"))
        })
        .transpose()
        .map(|port| port.unwrap_or(default))
}
