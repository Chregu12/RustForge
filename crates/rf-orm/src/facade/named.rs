//! Named facade connections. Registration stores reusable pools and a
//! task-local pointer selects one without changing the process default.

use super::{
    db_manager::{in_transaction, ConcurrentDB},
    DB,
};
use std::{
    cell::Cell,
    collections::HashMap,
    future::Future,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    sync::{Arc, LazyLock, RwLock, Weak},
};

struct Pools {
    writer: Arc<ConcurrentDB>,
    readers: Vec<Arc<ConcurrentDB>>,
    sticky: bool,
    fallback: ReplicaFallback,
    next_reader: AtomicUsize,
}

/// Where to route reads when every replica is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplicaFallback {
    /// Return the final replica connection acquisition error.
    Error,
    /// Try the primary after all replica pool acquisitions failed.
    Primary,
}

static CONNECTIONS: LazyLock<RwLock<HashMap<String, Arc<Pools>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

struct Scope {
    pools: Arc<Pools>,
    modified: Arc<AtomicBool>,
    first_reader: usize,
    parent: Option<Arc<Scope>>,
}

tokio::task_local! {
    static ACTIVE: Arc<Scope>;
    static PENDING_WRITE: Cell<bool>;
}

pub(super) fn current() -> Option<Arc<ConcurrentDB>> {
    ACTIVE.try_with(|scope| scope.pools.writer.clone()).ok()
}

pub(super) fn read_connections() -> Option<Vec<Arc<ConcurrentDB>>> {
    ACTIVE
        .try_with(|scope| {
            if scope.pools.readers.is_empty()
                || (scope.pools.sticky && scope.modified.load(Ordering::Relaxed))
            {
                return vec![scope.pools.writer.clone()];
            }
            let readers = &scope.pools.readers;
            let mut connections: Vec<_> = readers
                .iter()
                .cycle()
                .skip(scope.first_reader)
                .take(readers.len())
                .cloned()
                .collect();
            if scope.pools.fallback == ReplicaFallback::Primary {
                connections.push(scope.pools.writer.clone());
            }
            connections
        })
        .ok()
}

pub(super) fn record_write() {
    if PENDING_WRITE.try_with(|pending| pending.set(true)).is_err() {
        let _ = ACTIVE.try_with(|scope| scope.modified.store(true, Ordering::Relaxed));
    }
}

pub(super) async fn on_commit<T, E>(
    transaction: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    if !ACTIVE.try_with(|scope| scope.pools.sticky).unwrap_or(false) {
        return transaction.await;
    }
    let (result, modified) = PENDING_WRITE
        .scope(Cell::new(false), async move {
            (transaction.await, PENDING_WRITE.with(Cell::get))
        })
        .await;
    if result.is_ok() && modified {
        record_write();
    }
    result
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 128
        || name.eq_ignore_ascii_case("default")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err("use a non-default connection name of 1 to 128 ASCII letters, digits, dots, dashes or underscores".into());
    }
    Ok(())
}

fn resolve(name: &str) -> Result<Arc<Scope>, String> {
    validate_name(name)?;
    if in_transaction() {
        return Err("cannot switch database connections during a transaction".into());
    }
    let pools = CONNECTIONS
        .read()
        .map_err(|_| "database registry unavailable")?
        .get(name)
        .cloned()
        .ok_or_else(|| format!("unknown database connection '{name}'"))?;
    let parent = ACTIVE.try_with(Arc::clone).ok();
    let mut ancestor = parent.as_deref();
    while let Some(outer) = ancestor {
        if Arc::ptr_eq(&outer.pools, &pools) {
            return Ok(Arc::new(Scope {
                pools,
                modified: outer.modified.clone(),
                first_reader: outer.first_reader,
                parent,
            }));
        }
        ancestor = outer.parent.as_deref();
    }
    let first_reader = if pools.readers.is_empty() {
        0
    } else {
        pools.next_reader.fetch_add(1, Ordering::Relaxed) % pools.readers.len()
    };
    Ok(Arc::new(Scope {
        pools,
        modified: Arc::default(),
        first_reader,
        parent,
    }))
}

fn classify(source: &str) -> Result<(&str, &'static str), String> {
    match source {
        "sqlite::memory:" => Ok((":memory:", "sqlite")),
        s if s.starts_with("postgres://") || s.starts_with("postgresql://") => Ok((s, "pgsql")),
        s if s.starts_with("mysql://") => Ok((s, "mysql")),
        s if s.starts_with("sqlserver:") => Ok((s, "sqlserver")),
        s if s.contains("://") || s.starts_with("sqlite:") || s.trim().is_empty() => {
            Err("use a native SQLite path or a PostgreSQL or MySQL URL".into())
        }
        s => Ok((s, "sqlite")),
    }
}

fn can_configure(name: &str) -> Result<(), String> {
    validate_name(name)?;
    if in_transaction() || current().is_some() {
        return Err("configure database connections outside query and transaction scopes".into());
    }
    Ok(())
}

/// A builder must never silently execute on another application's pool.
/// Weak identity also distinguishes two registrations sharing the same name.
#[derive(Clone, Debug)]
pub(super) struct Binding(Option<Weak<ConcurrentDB>>);

impl Binding {
    pub(super) fn capture() -> Self {
        Self(
            ACTIVE
                .try_with(|scope| Arc::downgrade(&scope.pools.writer))
                .ok(),
        )
    }

    pub(super) fn verify(&self) -> Result<(), String> {
        let valid = match (&self.0, &Self::capture().0) {
            (Some(original), Some(active)) => original.ptr_eq(active),
            (None, None) => true,
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err("query builder used outside its original database connection scope".into())
        }
    }
}

impl DB {
    /// Register a pool once during startup. The source is a SQLite file
    /// path, `:memory:`, a PostgreSQL or MySQL URL, or a `sqlserver:`
    /// connection string with the `sqlserver` feature. Treat the source as a
    /// secret. The label is safe to use in diagnostics.
    pub fn register_connection(name: &str, source: &str) -> Result<(), String> {
        Self::register_pools(name, source, &[], false, ReplicaFallback::Error, false)
    }

    /// Register a primary and one read replica of the same driver. Transactions
    /// use the primary. With sticky reads enabled a successful write selects
    /// the primary for subsequent reads in this scope. A new outer scope
    /// starts on the replica. Use a read-only database account on the replica.
    pub fn register_read_write(
        name: &str,
        writer: &str,
        reader: &str,
        sticky: bool,
    ) -> Result<(), String> {
        Self::register_pools(
            name,
            writer,
            &[reader],
            sticky,
            ReplicaFallback::Error,
            false,
        )
    }

    /// Register read replicas using the same driver as the primary. Each outer
    /// scope begins with a different replica. If its pool cannot supply a
    /// connection, try the remaining replicas and the configured fallback.
    /// Transactions and sticky reads after a write route to the primary.
    pub fn register_read_replicas(
        name: &str,
        writer: &str,
        readers: &[&str],
        sticky: bool,
        fallback: ReplicaFallback,
    ) -> Result<(), String> {
        if readers.is_empty() {
            return Err("register at least one read replica".into());
        }
        Self::register_pools(name, writer, readers, sticky, fallback, true)
    }

    fn register_pools(
        name: &str,
        source: &str,
        readers: &[&str],
        sticky: bool,
        fallback: ReplicaFallback,
        lazy_readers: bool,
    ) -> Result<(), String> {
        can_configure(name)?;
        if CONNECTIONS
            .read()
            .map_err(|_| "database registry unavailable")?
            .contains_key(name)
        {
            return Err(format!("database connection '{name}' already registered"));
        }
        let (writer_url, driver) = classify(source)?;
        let reader_urls = readers
            .iter()
            .map(|source| classify(source))
            .collect::<Result<Vec<_>, _>>()?;
        if reader_urls.iter().any(|(_, replica)| *replica != driver) {
            return Err("a primary and replica must use the same database driver".into());
        }
        // Opening a pool can block. Keep registry locks out of that path.
        let writer = Arc::new(ConcurrentDB::named(name, writer_url)?);
        let readers = reader_urls
            .into_iter()
            .map(|(url, _)| ConcurrentDB::named_with_options(name, url, lazy_readers).map(Arc::new))
            .collect::<Result<_, _>>()?;
        let opened = Arc::new(Pools {
            writer,
            readers,
            sticky,
            fallback,
            next_reader: AtomicUsize::new(0),
        });
        let mut pools = CONNECTIONS
            .write()
            .map_err(|_| "database registry unavailable")?;
        if pools.contains_key(name) {
            drop(pools);
            return Err(format!("database connection '{name}' already registered"));
        }
        pools.insert(name.to_owned(), opened);
        Ok(())
    }

    /// Remove a registration. Scopes already in flight retain their pool
    /// until completion. Later scopes must resolve the name again.
    pub fn unregister_connection(name: &str) -> Result<(), String> {
        can_configure(name)?;
        let removed = CONNECTIONS
            .write()
            .map_err(|_| "database registry unavailable")?
            .remove(name);
        removed
            .map(drop)
            .ok_or_else(|| format!("unknown database connection '{name}'"))
    }

    /// Run a fallible async callback on a registered connection. Place
    /// [`DB::transaction`] inside this scope. Spawned tasks have independent
    /// contexts and must select a connection for themselves.
    pub async fn using<T, F>(name: &str, work: impl FnOnce() -> F) -> Result<T, String>
    where
        F: Future<Output = Result<T, String>>,
    {
        ACTIVE
            .scope(resolve(name)?, async move { work().await })
            .await
    }

    /// Run synchronous operations on a registered connection. Use [`DB::using`]
    /// and [`DB::transaction`] for work that must be committed together.
    pub fn using_sync<T>(
        name: &str,
        work: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        ACTIVE.sync_scope(resolve(name)?, work)
    }
}
