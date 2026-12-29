use super::{BatchResult, MigrationError, MigrationResult, Migrator, SchemaContext};
use sea_orm::{ConnectionTrait, DbBackend, Statement, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

/// A caller-confirmed destructive target. Use a dedicated application
/// database or schema and obtain confirmation before constructing this value.
#[derive(Debug, Clone, Copy)]
pub enum WipeTarget<'a> {
    /// SQLite's main connection is in memory.
    SqliteMemory,
    /// The path of SQLite's main database. The file must already exist.
    SqliteFile(&'a Path),
    /// The active schema of this PostgreSQL connection.
    PostgresSchema(&'a str),
    /// The active database of this MySQL connection.
    MySqlDatabase(&'a str),
}

/// Additional schema objects to remove from the confirmed target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WipeOptions {
    /// Remove views and PostgreSQL materialized views in the target schema.
    pub drop_views: bool,
}

impl Migrator {
    /// Drop every user table in the confirmed target and recreate the ledger
    /// and registered migrations. Does not call the migrations' down methods.
    ///
    /// PostgreSQL and SQLite roll back on migration or seeder errors. MySQL
    /// commits DDL independently. Keep other migrators and writers off the
    /// MySQL target for the duration and reconcile any partial failure.
    pub async fn wipe_and_migrate(&self, target: WipeTarget<'_>) -> MigrationResult<BatchResult> {
        self.wipe_migrate_and_seed(target, async |_| Ok(())).await
    }

    /// Wipe, migrate, and then seed on the same migration connection.
    pub async fn wipe_migrate_and_seed(
        &self,
        target: WipeTarget<'_>,
        seed: impl AsyncFnOnce(&SchemaContext) -> MigrationResult<()>,
    ) -> MigrationResult<BatchResult> {
        self.wipe_migrate_and_seed_with(target, WipeOptions::default(), seed)
            .await
    }

    /// Wipe the confirmed scope with the selected schema options, then seed.
    pub async fn wipe_migrate_and_seed_with(
        &self,
        target: WipeTarget<'_>,
        options: WipeOptions,
        seed: impl AsyncFnOnce(&SchemaContext) -> MigrationResult<()>,
    ) -> MigrationResult<BatchResult> {
        self.with_migration_connection(async |db| {
            wipe(db, target, options).await?;
            Self::ensure_migrations_table(db).await?;
            let mut result = self.run_pending(db, &[]).await?;
            if let Some((migration, error)) = result.failed.pop() {
                return Err(MigrationError::ExecutionFailed { migration, error });
            }
            let context = db.migration().await?;
            let seeded = seed(&context).await;
            context.connection.finish(seeded).await?;
            Ok(result)
        })
        .await
    }
}

async fn wipe(
    db: &impl ConnectionTrait,
    target: WipeTarget<'_>,
    options: WipeOptions,
) -> MigrationResult<()> {
    match (db.get_database_backend(), target) {
        (DbBackend::Sqlite, WipeTarget::SqliteMemory | WipeTarget::SqliteFile(_)) => {
            wipe_sqlite(db, target, options).await
        }
        (DbBackend::Postgres, WipeTarget::PostgresSchema(schema)) => {
            wipe_postgres(db, schema, options).await
        }
        (DbBackend::MySql, WipeTarget::MySqlDatabase(database)) => {
            wipe_mysql(db, database, options).await
        }
        _ => Err(target_mismatch()),
    }
}

async fn wipe_sqlite(
    db: &impl ConnectionTrait,
    target: WipeTarget<'_>,
    options: WipeOptions,
) -> MigrationResult<()> {
    let path = names(
        db,
        "SELECT file AS name FROM pragma_database_list WHERE name = 'main'",
        [],
    )
    .await?
    .pop()
    .ok_or_else(target_mismatch)?;
    match target {
        WipeTarget::SqliteMemory if path.is_empty() => {}
        WipeTarget::SqliteFile(expected) if !path.is_empty() => {
            let matches = std::fs::canonicalize(expected)
                .and_then(|expected| std::fs::canonicalize(path).map(|actual| expected == actual))
                .unwrap_or(false);
            if !matches {
                return Err(target_mismatch());
            }
        }
        _ => return Err(target_mismatch()),
    }

    if options.drop_views {
        let views = names(
            db,
            "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type = 'view'",
            [],
        )
        .await?;
        for view in views {
            let view = qualified(DbBackend::Sqlite, "main", &view);
            db.execute_unprepared(&format!("DROP VIEW {view}")).await?;
        }
    }

    let tables = names(
        db,
        "SELECT name FROM pragma_table_list WHERE schema = 'main'
         AND type IN ('table', 'virtual') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
         ORDER BY (type = 'virtual') DESC, name",
        [],
    )
    .await?;
    let normalized: HashMap<_, _> = tables
        .iter()
        .map(|table| (table.to_ascii_lowercase(), table))
        .collect();
    let mut references = Vec::new();
    for table in &tables {
        let parents = names(
            db,
            r#"SELECT "table" AS name FROM pragma_foreign_key_list(?, 'main')"#,
            [table.as_str().into()],
        )
        .await?;
        for parent in parents {
            if let Some(parent) = normalized.get(&parent.to_ascii_lowercase()) {
                references.push((table.clone(), (*parent).clone()));
            }
        }
    }
    let ordered = drop_order(&tables, &references);
    if ordered.len() < tables.len() {
        // Only used inside the migrator's transaction. The pragma resets at
        // commit/rollback. All tables in a cycle are removed in this transaction.
        db.execute_unprepared("PRAGMA defer_foreign_keys = ON")
            .await?;
    }
    let cycle = tables.iter().filter(|table| !ordered.contains(table));
    for table in ordered.iter().chain(cycle) {
        drop_table(db, "main", table).await?;
    }
    Ok(())
}

async fn wipe_postgres(
    db: &impl ConnectionTrait,
    schema: &str,
    options: WipeOptions,
) -> MigrationResult<()> {
    if schema.is_empty() || schema.starts_with("pg_") || schema == "information_schema" {
        return Err(target_mismatch());
    }
    let active = names(db, "SELECT current_schema()::text AS name", []).await?;
    if active.first().map(String::as_str) != Some(schema) {
        return Err(target_mismatch());
    }
    let crossing = names(
        db,
        "SELECT child.relname::text AS name FROM pg_inherits i
         JOIN pg_class parent ON parent.oid = i.inhparent
         JOIN pg_class child ON child.oid = i.inhrelid
         JOIN pg_namespace pn ON pn.oid = parent.relnamespace
         JOIN pg_namespace cn ON cn.oid = child.relnamespace
         WHERE pn.nspname = $1 AND cn.nspname <> $1 LIMIT 1",
        [schema.into()],
    )
    .await?;
    if !crossing.is_empty() {
        return Err(MigrationError::InvalidState(
            "A table in the target has an inherited table or partition outside its schema".into(),
        ));
    }
    if options.drop_views {
        drop_postgres_views(db, schema).await?;
    }
    let tables = names(
        db,
        "SELECT c.relname::text AS name FROM pg_class c
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = $1 AND c.relkind IN ('r', 'p') ORDER BY c.relname",
        [schema.into()],
    )
    .await?;
    if !tables.is_empty() {
        let tables = tables
            .iter()
            .map(|table| qualified(DbBackend::Postgres, schema, table))
            .collect::<Vec<_>>()
            .join(", ");
        // One command handles dependencies among the target tables. RESTRICT
        // prevents cascading into another schema or removing dependent views.
        db.execute_unprepared(&format!("DROP TABLE {tables} RESTRICT"))
            .await?;
    }
    // Pin lookup to the confirmed schema even if the original connection
    // contained fallback namespaces.
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "SELECT set_config('search_path', quote_ident($1), true)",
        [schema.into()],
    ))
    .await?;
    Ok(())
}

async fn drop_postgres_views(db: &impl ConnectionTrait, schema: &str) -> MigrationResult<()> {
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT c.relname::text AS name, c.relkind::text AS kind
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = $1 AND c.relkind IN ('v', 'm')",
            [schema.into()],
        ))
        .await?;
    let views = rows
        .into_iter()
        .map(|row| {
            Ok((
                row.try_get::<String>("", "name")?,
                row.try_get::<String>("", "kind")?,
            ))
        })
        .collect::<MigrationResult<HashMap<_, _>>>()?;
    let links = db
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT child.relname::text AS child, parent.relname::text AS parent
         FROM pg_rewrite rw
         JOIN pg_class child ON child.oid = rw.ev_class
         JOIN pg_namespace child_schema ON child_schema.oid = child.relnamespace
         JOIN pg_depend dep ON dep.classid = 'pg_rewrite'::regclass AND dep.objid = rw.oid
            AND dep.refclassid = 'pg_class'::regclass
         JOIN pg_class parent ON parent.oid = dep.refobjid
         JOIN pg_namespace parent_schema ON parent_schema.oid = parent.relnamespace
         WHERE child_schema.nspname = $1 AND parent_schema.nspname = $1
            AND child.relkind IN ('v', 'm') AND parent.relkind IN ('v', 'm')",
            [schema.into()],
        ))
        .await?;
    let links = links
        .into_iter()
        .map(|row| Ok((row.try_get("", "child")?, row.try_get("", "parent")?)))
        .collect::<MigrationResult<Vec<_>>>()?;
    let names: Vec<_> = views.keys().cloned().collect();
    let ordered = drop_order(&names, &links);
    if ordered.len() != views.len() {
        return Err(MigrationError::InvalidState(
            "Unable to order dependent PostgreSQL views".into(),
        ));
    }
    for name in ordered {
        let kind = if views[&name] == "m" {
            "MATERIALIZED VIEW"
        } else {
            "VIEW"
        };
        let view = qualified(DbBackend::Postgres, schema, &name);
        db.execute_unprepared(&format!("DROP {kind} {view} RESTRICT"))
            .await?;
    }
    Ok(())
}

async fn wipe_mysql(
    db: &impl ConnectionTrait,
    database: &str,
    options: WipeOptions,
) -> MigrationResult<()> {
    if database.is_empty()
        || ["mysql", "information_schema", "performance_schema", "sys"]
            .iter()
            .any(|name| database.eq_ignore_ascii_case(name))
    {
        return Err(target_mismatch());
    }
    let active = names(db, "SELECT DATABASE() AS name", []).await?;
    if active.first().map(String::as_str) != Some(database) {
        return Err(target_mismatch());
    }
    let tables = names(
        db,
        "SELECT TABLE_NAME AS name FROM information_schema.TABLES
         WHERE CAST(TABLE_SCHEMA AS BINARY) = CAST(? AS BINARY)
         AND TABLE_TYPE = 'BASE TABLE' ORDER BY TABLE_NAME",
        [database.into()],
    )
    .await?;
    let references = db
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::MySql,
            "SELECT DISTINCT TABLE_SCHEMA AS child_schema, TABLE_NAME AS child_name,
                    REFERENCED_TABLE_NAME AS parent_name, CONSTRAINT_NAME AS constraint_name
             FROM information_schema.KEY_COLUMN_USAGE
             WHERE CAST(REFERENCED_TABLE_SCHEMA AS BINARY) = CAST(? AS BINARY)
             AND REFERENCED_TABLE_NAME IS NOT NULL",
            [database.into()],
        ))
        .await?
        .into_iter()
        .map(|row| {
            if row.try_get::<String>("", "child_schema")? != database {
                return Err(MigrationError::InvalidState(
                    "A table outside the target database references a table in the target".into(),
                ));
            }
            Ok((
                row.try_get::<String>("", "child_name")?,
                row.try_get::<String>("", "parent_name")?,
                row.try_get::<String>("", "constraint_name")?,
            ))
        })
        .collect::<MigrationResult<Vec<_>>>()?;
    let edges = references
        .iter()
        .map(|(child, parent, _)| (child.clone(), parent.clone()))
        .collect::<Vec<_>>();
    let ordered = drop_order(&tables, &edges);
    let cyclic: BTreeSet<_> = tables
        .iter()
        .filter(|table| !ordered.contains(table))
        .collect();
    if options.drop_views {
        drop_mysql_views(db, database).await?;
    }
    for (child, parent, constraint) in &references {
        if child != parent && cyclic.contains(child) && cyclic.contains(parent) {
            // Remove only constraints between tables that we will drop.
            // Other sessions and databases retain foreign-key enforcement.
            let table = qualified(DbBackend::MySql, database, child);
            let constraint = quote_identifier(DbBackend::MySql, constraint);
            db.execute_unprepared(&format!(
                "ALTER TABLE {table} DROP FOREIGN KEY {constraint}"
            ))
            .await?;
        }
    }
    for table in ordered.iter().chain(cyclic) {
        drop_table(db, database, table).await?;
    }
    Ok(())
}

async fn drop_mysql_views(db: &impl ConnectionTrait, database: &str) -> MigrationResult<()> {
    // MySQL provides this dependency catalog from 8.0.13. It must be
    // available for a confirmed view wipe to reject external dependents.
    let outside = names(
        db,
        "SELECT VIEW_NAME AS name FROM information_schema.VIEW_TABLE_USAGE
         WHERE CAST(TABLE_SCHEMA AS BINARY) = CAST(? AS BINARY)
           AND CAST(VIEW_SCHEMA AS BINARY) <> CAST(? AS BINARY) LIMIT 1",
        [database.into(), database.into()],
    )
    .await?;
    if !outside.is_empty() {
        return Err(MigrationError::InvalidState(
            "A view outside the target database depends on the target".into(),
        ));
    }
    let views = names(
        db,
        "SELECT TABLE_NAME AS name FROM information_schema.VIEWS
         WHERE CAST(TABLE_SCHEMA AS BINARY) = CAST(? AS BINARY)",
        [database.into()],
    )
    .await?;
    if !views.is_empty() {
        let views = views
            .iter()
            .map(|name| qualified(DbBackend::MySql, database, name))
            .collect::<Vec<_>>()
            .join(", ");
        db.execute_unprepared(&format!("DROP VIEW {views}")).await?;
    }
    Ok(())
}

fn drop_order(tables: &[String], references: &[(String, String)]) -> Vec<String> {
    let mut remaining: BTreeSet<_> = tables.iter().cloned().collect();
    let mut ordered = Vec::with_capacity(tables.len());
    while !remaining.is_empty() {
        let referenced: BTreeSet<_> = references
            .iter()
            .filter(|(child, parent)| child != parent && remaining.contains(child))
            .map(|(_, parent)| parent)
            .collect();
        let available: Vec<_> = remaining
            .iter()
            .filter(|table| !referenced.contains(table))
            .cloned()
            .collect();
        if available.is_empty() {
            break;
        }
        for table in available {
            remaining.remove(&table);
            ordered.push(table);
        }
    }
    ordered
}

async fn names(
    db: &impl ConnectionTrait,
    sql: &str,
    values: impl IntoIterator<Item = Value>,
) -> MigrationResult<Vec<String>> {
    db.query_all_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        sql,
        values,
    ))
    .await?
    .into_iter()
    .map(|row| row.try_get("", "name").map_err(Into::into))
    .collect()
}

async fn drop_table(db: &impl ConnectionTrait, schema: &str, table: &str) -> MigrationResult<()> {
    let table = qualified(db.get_database_backend(), schema, table);
    db.execute_unprepared(&format!("DROP TABLE {table}"))
        .await?;
    Ok(())
}

fn qualified(backend: DbBackend, schema: &str, table: &str) -> String {
    format!(
        "{}.{}",
        quote_identifier(backend, schema),
        quote_identifier(backend, table)
    )
}

fn quote_identifier(backend: DbBackend, name: &str) -> String {
    let quote = if backend == DbBackend::MySql {
        '`'
    } else {
        '"'
    };
    let escaped = quote.to_string().repeat(2);
    format!("{quote}{}{quote}", name.replace(quote, &escaped))
}

fn target_mismatch() -> MigrationError {
    MigrationError::InvalidState("Confirmed wipe target does not match the active database".into())
}
