//! Built-in adapters to the framework's shared service backends.

use crate::create_facade;
use rf_cache::{facade::Cache, CacheResult};
use rf_config::Config;
use rf_logging::{Log, Severity};
use rf_orm::DB;
use serde_json::Value;
use std::{io, sync::RwLock};

pub use rf_orm::facade::QueryBuilder;

#[derive(Default)]
pub struct DatabaseFacade;

impl DatabaseFacade {
    pub fn table(&self, name: &str) -> QueryBuilder {
        DB::table(name)
    }

    pub fn query(&self, sql: &str) -> RawQuery {
        RawQuery {
            sql: sql.to_owned(),
            bindings: Vec::new(),
        }
    }

    /// Current database driver identifier, such as `sqlite` or `pgsql`.
    pub fn connection(&self) -> &str {
        DB::driver_name()
    }

    pub fn connect(&self, source: &str) -> Result<(), String> {
        DB::connection(source)
    }

    pub fn statement(&self, sql: &str) -> Result<bool, String> {
        DB::statement(sql)
    }
}

pub struct RawQuery {
    sql: String,
    bindings: Vec<Value>,
}

impl RawQuery {
    pub fn bind(mut self, value: impl Into<Value>) -> Self {
        self.bindings.push(value.into());
        self
    }

    pub async fn get(&self) -> Result<Vec<Value>, String> {
        DB::select(&self.sql, &self.bindings)
    }

    pub async fn first(&self) -> Result<Option<Value>, String> {
        self.get().await.map(|rows| rows.into_iter().next())
    }
}

#[derive(Default)]
pub struct CacheFacade;

impl CacheFacade {
    pub async fn get(&self, key: &str) -> CacheResult<Option<String>> {
        Cache::get(key)
    }

    pub async fn put(&self, key: &str, value: String, ttl: u64) -> CacheResult<()> {
        Cache::put(key, value, ttl)
    }

    pub async fn forget(&self, key: &str) -> CacheResult<()> {
        Cache::forget(key)
    }

    /// The shared default cache uses keys as supplied.
    pub fn prefix(&self) -> &str {
        ""
    }
}

pub struct LogFacade {
    threshold: RwLock<Severity>,
}

impl Default for LogFacade {
    fn default() -> Self {
        Self {
            threshold: RwLock::new(Severity::Debug),
        }
    }
}

impl LogFacade {
    /// Set the minimum severity accepted by this adapter. Application log
    /// channels and subscribers may apply their own thresholds afterward.
    pub fn set_level(&self, level: Severity) {
        *self.threshold.write().expect("log level lock poisoned") = level;
    }

    pub fn write(&self, severity: Severity, message: &str) -> io::Result<()> {
        if severity >= *self.threshold.read().expect("log level lock poisoned") {
            Log::log(severity, message)?;
        }
        Ok(())
    }

    pub fn info(&self, message: &str) -> io::Result<()> {
        self.write(Severity::Info, message)
    }

    pub fn error(&self, message: &str) -> io::Result<()> {
        self.write(Severity::Error, message)
    }

    pub fn debug(&self, message: &str) -> io::Result<()> {
        self.write(Severity::Debug, message)
    }

    pub fn warning(&self, message: &str) -> io::Result<()> {
        self.write(Severity::Warning, message)
    }

    pub fn level(&self) -> &str {
        match *self.threshold.read().expect("log level lock poisoned") {
            Severity::Debug => "debug",
            Severity::Info => "info",
            Severity::Notice => "notice",
            Severity::Warning => "warning",
            Severity::Error => "error",
            Severity::Critical => "critical",
            Severity::Alert => "alert",
            Severity::Emergency => "emergency",
        }
    }
}

#[derive(Default)]
pub struct ConfigFacade;

impl ConfigFacade {
    pub fn get(&self, key: &str) -> Option<String> {
        Config::get(key)
    }

    pub fn set(&self, key: &str, value: String) {
        Config::set(key, value);
    }

    pub fn env(&self) -> String {
        Config::get("app.env")
            .or_else(|| std::env::var("APP_ENV").ok())
            .unwrap_or_else(|| "development".into())
    }
}

create_facade!(
    /// Access the database facade
    db => DatabaseFacade
);

create_facade!(
    /// Access the cache facade
    cache => CacheFacade
);

create_facade!(
    /// Access the log facade
    log => LogFacade
);

create_facade!(
    /// Access the config facade
    config => ConfigFacade
);
