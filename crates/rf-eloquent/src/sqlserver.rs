//! Typed SQL Server repositories over the RustForge TDS facade.

use rf_orm::{sqlserver::quote_identifier, DB};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use std::{collections::HashSet, marker::PhantomData};
use thiserror::Error;

/// A single-primary-key SQL Server row. Serde names match selected columns.
pub trait SqlServerModel: DeserializeOwned {
    type Id: Into<Value>;

    const SCHEMA: &'static str;
    const TABLE: &'static str;
    const PRIMARY_KEY: &'static str = "id";
    const COLUMNS: &'static [&'static str];

    fn id(&self) -> Self::Id;
}

#[derive(Error)]
pub enum SqlServerModelError {
    #[error("invalid SQL Server model operation: {0}")]
    Invalid(String),
    #[error("SQL Server model operation failed")]
    Driver(String),
    #[error("could not serialize SQL Server write attributes")]
    Encode(serde_json::Error),
    #[error("could not decode SQL Server row")]
    Decode(serde_json::Error),
}

impl std::fmt::Debug for SqlServerModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

type Result<T> = std::result::Result<T, SqlServerModelError>;

/// Describes the link table between two typed models.
pub struct SqlServerPivot<'a> {
    pub schema: &'a str,
    pub table: &'a str,
    pub parent_key: &'a str,
    pub related_key: &'a str,
}

/// A typed repository that resolves the active SQL Server connection per call.
pub struct SqlServerRepository<M> {
    table: String,
    columns: String,
    inserted: String,
    deleted: String,
    primary_key: String,
    model: PhantomData<fn() -> M>,
}

impl<M: SqlServerModel> SqlServerRepository<M> {
    pub fn new() -> Result<Self> {
        Self::in_schema(M::SCHEMA)
    }

    /// Route to an explicitly selected schema using the same model mapping.
    pub fn in_schema(schema: &str) -> Result<Self> {
        let mut names = HashSet::new();
        let mut columns = Vec::new();
        for column in M::COLUMNS {
            if !names.insert(column.to_ascii_lowercase()) {
                return Err(invalid("model columns must be unique"));
            }
            columns.push(quote_identifier(column).map_err(invalid)?);
        }
        if !M::COLUMNS.contains(&M::PRIMARY_KEY) {
            return Err(invalid(
                "the primary key must be present in the model columns",
            ));
        }
        let projection = |qualifier| {
            columns
                .iter()
                .map(|column| format!("{qualifier}.{column}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        Ok(Self {
            table: format!(
                "{}.{}",
                quote_identifier(schema).map_err(invalid)?,
                quote_identifier(M::TABLE).map_err(invalid)?
            ),
            columns: columns.join(", "),
            inserted: projection("INSERTED"),
            deleted: projection("DELETED"),
            primary_key: quote_identifier(M::PRIMARY_KEY).map_err(invalid)?,
            model: PhantomData,
        })
    }

    pub fn find(&self, id: M::Id) -> Result<Option<M>> {
        let sql = format!(
            "SELECT {} FROM {} WHERE {} = ?",
            self.columns, self.table, self.primary_key
        );
        first(&sql, &[key(id.into())?])
    }

    /// Create from a serializable object containing only declared columns.
    /// Omitted columns use database defaults.
    pub fn create(&self, attributes: impl Serialize) -> Result<M> {
        let (names, values) = Self::attributes(attributes, false)?;
        let sql = if names.is_empty() {
            format!(
                "INSERT INTO {} OUTPUT {} DEFAULT VALUES",
                self.table, self.inserted
            )
        } else {
            let placeholders = vec!["?"; values.len()].join(", ");
            format!(
                "INSERT INTO {} ({}) OUTPUT {} VALUES ({placeholders})",
                self.table,
                names.join(", "),
                self.inserted
            )
        };
        first(&sql, &values)?.ok_or_else(|| invalid("insert returned no row"))
    }

    pub fn update(&self, id: M::Id, attributes: impl Serialize) -> Result<Option<M>> {
        let (names, mut values) = Self::attributes(attributes, true)?;
        if names.is_empty() {
            return Err(invalid("an update requires at least one attribute"));
        }
        let assignments = names
            .into_iter()
            .map(|name| format!("{name} = ?"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "UPDATE {} SET {assignments} OUTPUT {} WHERE {} = ?",
            self.table, self.inserted, self.primary_key
        );
        values.push(key(id.into())?);
        first(&sql, &values)
    }

    pub fn delete(&self, id: M::Id) -> Result<Option<M>> {
        let sql = format!(
            "DELETE FROM {} OUTPUT {} WHERE {} = ?",
            self.table, self.deleted, self.primary_key
        );
        first(&sql, &[key(id.into())?])
    }

    pub fn belongs_to(&self, foreign_id: Option<M::Id>) -> Result<Option<M>> {
        foreign_id
            .map(|id| self.find(id))
            .transpose()
            .map(Option::flatten)
    }

    /// Resolve children whose declared foreign-key column holds the parent's key.
    pub fn has_many<P: SqlServerModel>(&self, parent: &P, foreign_key: &str) -> Result<Vec<M>> {
        let foreign_key = Self::column(foreign_key)?;
        let sql = format!(
            "SELECT {} FROM {} WHERE {foreign_key} = ? ORDER BY {}",
            self.columns, self.table, self.primary_key
        );
        query(&sql, &[key(parent.id().into())?])
    }

    /// Select the first related row in primary-key order.
    pub fn has_one<P: SqlServerModel>(&self, parent: &P, foreign_key: &str) -> Result<Option<M>> {
        let foreign_key = Self::column(foreign_key)?;
        let sql = format!(
            "SELECT TOP (1) {} FROM {} WHERE {foreign_key} = ? ORDER BY {}",
            self.columns, self.table, self.primary_key
        );
        first(&sql, &[key(parent.id().into())?])
    }

    /// Resolve linked models through a pivot table, in primary-key order.
    pub fn belongs_to_many<P: SqlServerModel>(
        &self,
        parent: &P,
        pivot: SqlServerPivot<'_>,
    ) -> Result<Vec<M>> {
        let identifier = |name| quote_identifier(name).map_err(invalid);
        let table = format!("{}.{}", identifier(pivot.schema)?, identifier(pivot.table)?);
        let parent_key = identifier(pivot.parent_key)?;
        let related_key = identifier(pivot.related_key)?;
        let columns = M::COLUMNS
            .iter()
            .map(|column| identifier(column).map(|column| format!("r.{column}")))
            .collect::<Result<Vec<_>>>()?
            .join(", ");
        let sql = format!(
            "SELECT {columns} FROM {} AS r
             WHERE EXISTS (SELECT 1 FROM {table} AS p WHERE p.{parent_key} = ? AND p.{related_key} = r.{})
             ORDER BY r.{}",
            self.table, self.primary_key, self.primary_key,
        );
        query(&sql, &[key(parent.id().into())?])
    }

    fn column(name: &str) -> Result<String> {
        if !M::COLUMNS.contains(&name) {
            return Err(invalid(format!("undeclared model column {name:?}")));
        }
        quote_identifier(name).map_err(invalid)
    }

    fn attributes(attributes: impl Serialize, update: bool) -> Result<(Vec<String>, Vec<Value>)> {
        let value = serde_json::to_value(attributes).map_err(SqlServerModelError::Encode)?;
        let Value::Object(attributes) = value else {
            return Err(invalid("write attributes must be an object"));
        };
        attributes
            .into_iter()
            .map(|(column, value)| {
                if update && column == M::PRIMARY_KEY {
                    return Err(invalid("cannot update the model's primary key"));
                }
                Ok((Self::column(&column)?, scalar(value)?))
            })
            .collect()
    }
}

fn invalid(message: impl Into<String>) -> SqlServerModelError {
    SqlServerModelError::Invalid(message.into())
}

fn scalar(value: Value) -> Result<Value> {
    match value {
        Value::Array(_) | Value::Object(_) => Err(invalid("attributes must be scalar SQL values")),
        _ => Ok(value),
    }
}

fn key(value: Value) -> Result<Value> {
    if value.is_null() {
        return Err(invalid("model key cannot be null"));
    }
    scalar(value)
}

fn query<M: DeserializeOwned>(sql: &str, values: &[Value]) -> Result<Vec<M>> {
    if DB::driver_name() != "sqlserver" {
        return Err(invalid("an active SQL Server connection is required"));
    }
    DB::select_from_write_connection(sql, values)
        .map_err(SqlServerModelError::Driver)?
        .into_iter()
        .map(|row| serde_json::from_value(row).map_err(SqlServerModelError::Decode))
        .collect()
}

fn first<M: DeserializeOwned>(sql: &str, values: &[Value]) -> Result<Option<M>> {
    let mut rows = query(sql, values)?;
    if rows.len() > 1 {
        return Err(invalid(
            "expected at most one row; ensure the model key is unique",
        ));
    }
    Ok(rows.pop())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Deserialize)]
    struct Note {
        id: i64,
    }
    impl SqlServerModel for Note {
        type Id = i64;
        const SCHEMA: &'static str = "dbo";
        const TABLE: &'static str = "notes";
        const COLUMNS: &'static [&'static str] = &["id", "label"];
        fn id(&self) -> i64 {
            self.id
        }
    }

    #[test]
    fn validates_shape_and_keeps_identifiers_separate_from_bound_values() {
        let notes = SqlServerRepository::<Note>::in_schema("a].b").unwrap();
        assert_eq!(notes.table, "[a]].b].[notes]");
        assert_eq!(notes.inserted, "INSERTED.[id], INSERTED.[label]");
        let text = "Zürich'); DROP TABLE notes; --";
        let (names, values) =
            SqlServerRepository::<Note>::attributes(json!({"label": text}), false).unwrap();
        assert_eq!(names, ["[label]"]);
        assert_eq!(values, [json!(text)]);
        assert!(matches!(
            notes.update(1, json!({"id": 2})),
            Err(SqlServerModelError::Invalid(_))
        ));
        assert!(matches!(
            notes.create(json!({"label": []})),
            Err(SqlServerModelError::Invalid(_))
        ));
        assert!(matches!(
            notes.create(json!({"unknown": "value"})),
            Err(SqlServerModelError::Invalid(_))
        ));
    }
}
