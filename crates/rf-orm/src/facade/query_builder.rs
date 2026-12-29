//! Query builder for constructing database queries
//!
//! Provides a Laravel-style fluent query builder for database operations.

use crate::facade::db_manager::{
    dialect, global_delete, global_update, in_async_scope, insert_checked, is_mysql, is_sqlserver,
    savepoint, select_on, Dialect, InsertError,
};
use crate::facade::LookupError;
use crate::query_builder::{KeysetCursor, KeysetOrder, KeysetPage};
use serde::Serialize;
use serde_json::Value;

/// Outcome of an insert-first operation. Check the variant before running
/// side effects that belong to the request that created the row.
pub enum Creation {
    /// This caller inserted the row. An enclosing transaction may still roll back.
    Inserted(Value),
    /// A unique index matched an existing row on the primary connection.
    Existing(Value),
}

impl Creation {
    /// Whether the current call inserted a new record.
    pub fn was_recently_created(&self) -> bool {
        matches!(self, Self::Inserted(_))
    }

    /// Consume the result and return the model attributes.
    pub fn into_row(self) -> Value {
        match self {
            Self::Inserted(row) | Self::Existing(row) => row,
        }
    }
}

// Object keys are data, not SQL expressions. Table names and raw templates
// remain application-selected identifiers like other query builder calls.
fn write_column(name: &str, mysql: bool) -> Result<String, String> {
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err("column name must be non-empty and contain no control characters".into());
    }
    if is_sqlserver() {
        return Ok(format!("[{}]", name.replace(']', "]]")));
    }
    let quote = if mysql { '`' } else { '"' };
    let escaped = name.replace(quote, &format!("{quote}{quote}"));
    Ok(format!("{quote}{escaped}{quote}"))
}

struct BatchInsert {
    fields: Vec<String>,
    tuples: Vec<String>,
    bindings: Vec<Value>,
}

impl BatchInsert {
    fn statement(&self, table: &str) -> String {
        format!(
            "INSERT INTO {table} ({}) VALUES {}",
            self.fields.join(", "),
            self.tuples.join(", ")
        )
    }

    #[cfg(feature = "sqlserver")]
    fn merge_into(&self, table: &str, unique: &[String], updates: &[String]) -> String {
        let fields = self.fields.join(", ");
        let values = self.tuples.join(", ");
        let incoming = self
            .fields
            .iter()
            .map(|column| format!("rf_incoming.{column}"))
            .collect::<Vec<_>>()
            .join(", ");
        let matching = unique.iter().map(|column| {
            format!(
                "(rf_target.{column} = rf_incoming.{column} OR (rf_target.{column} IS NULL AND rf_incoming.{column} IS NULL))"
            )
        }).collect::<Vec<_>>().join(" AND ");
        let updates = if updates.is_empty() {
            String::new()
        } else {
            let assignments = updates
                .iter()
                .map(|column| format!("{column} = rf_incoming.{column}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(" WHEN MATCHED THEN UPDATE SET {assignments}")
        };
        format!(
            "MERGE INTO {table} WITH (HOLDLOCK) AS rf_target USING (VALUES {values}) AS rf_incoming ({fields}) +             ON {matching}{updates} WHEN NOT MATCHED THEN INSERT ({fields}) VALUES ({incoming});"
        )
    }
}

/// Escape character used for `LIKE ... ESCAPE` clauses built by
/// [`escape_like`] and [`QueryBuilder::where_like_escaped`].
const LIKE_ESCAPE_CHAR: char = '\\';

fn page_offset(size: usize, page_index: usize) -> Result<usize, String> {
    if size == 0 || i64::try_from(size).is_err() {
        return Err("Page or chunk size must be between 1 and i64::MAX".into());
    }
    size.checked_mul(page_index)
        .filter(|&offset| i64::try_from(offset).is_ok())
        .ok_or_else(|| "Page offset exceeds the supported range".into())
}

/// Escape LIKE wildcard metacharacters in `input` so it can be matched
/// literally inside a `LIKE ... ESCAPE '\'` pattern.
///
/// The SQL `LIKE` operator treats `%` (any sequence) and `_` (any single
/// character) as wildcards. When a user-supplied search term is placed inside a
/// `LIKE` pattern, those characters — plus the escape character `\` itself —
/// must be escaped so they are matched literally. This helper prefixes each of
/// `\`, `%` and `_` with a backslash; pair it with an `ESCAPE '\'` clause (as
/// [`QueryBuilder::where_like_escaped`] does).
///
/// # Examples
///
/// ```rust
/// use rf_orm::escape_like;
///
/// assert_eq!(escape_like("50%"), "50\\%");
/// assert_eq!(escape_like("a_b"), "a\\_b");
/// assert_eq!(escape_like("plain"), "plain");
/// ```
pub fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch == LIKE_ESCAPE_CHAR || ch == '%' || ch == '_' {
            out.push(LIKE_ESCAPE_CHAR);
        }
        out.push(ch);
    }
    out
}

/// Render a single `column op value` condition, appending the value (if any) to
/// `bindings` as a `?` placeholder. `NULL` values become `IS`/`IS NOT NULL`.
///
/// Special operator handling:
/// - `LIKE ESCAPE` / `NOT LIKE ESCAPE` → `column LIKE ? ESCAPE '\'`
/// - `IN` / `NOT IN` with a `Value::Array` → `column IN (?, ?, …)` with
///   individual bindings (empty array → always-false / always-true predicate).
/// - `NOT BETWEEN` with a two-element `Value::Array([min, max])` →
///   `column NOT BETWEEN ? AND ?` (atomic; no precedence issue when ANDed with
///   other conditions).
fn push_condition(
    out: &mut String,
    column: &str,
    op: &str,
    value: &Value,
    bindings: &mut Vec<Value>,
) {
    if let ("RAW", Value::Array(params)) = (op, value) {
        out.push('(');
        out.push_str(column);
        out.push(')');
        bindings.extend_from_slice(params);
    } else if value.is_null() {
        let op = if op == "IS NOT" || op == "!=" || op == "<>" {
            "IS NOT"
        } else {
            "IS"
        };
        out.push_str(&format!("{} {} NULL", column, op));
    } else if op == "LIKE ESCAPE" || op == "NOT LIKE ESCAPE" {
        bindings.push(value.clone());
        let like_op = if op == "NOT LIKE ESCAPE" {
            "NOT LIKE"
        } else {
            "LIKE"
        };
        if is_mysql() {
            // A hex literal also works with NO_BACKSLASH_ESCAPES.
            out.push_str(&format!("{column} {like_op} ? ESCAPE X'5C'"));
        } else {
            out.push_str(&format!("{column} {like_op} ? ESCAPE '{LIKE_ESCAPE_CHAR}'"));
        }
    } else if op == "IN" || op == "NOT IN" {
        // An IN/NOT IN value must be a JSON array; expand into individual `?`
        // placeholders so the SQL is valid across all backends.
        if let Value::Array(arr) = value {
            if arr.is_empty() {
                // Empty IN → always-false; empty NOT IN → always-true.
                if op == "IN" {
                    out.push_str("1 = 0");
                } else {
                    out.push_str("1 = 1");
                }
            } else {
                let placeholders = vec!["?"; arr.len()].join(", ");
                for v in arr {
                    bindings.push(v.clone());
                }
                out.push_str(&format!("{} {} ({})", column, op, placeholders));
            }
        }
    } else if op == "NOT BETWEEN" {
        // Packed as Value::Array([min, max]) to keep it as a single AND
        // condition (avoids the precedence bug that arises when splitting into
        // wheres + or_wheres).
        if let Value::Array(arr) = value {
            if arr.len() == 2 {
                bindings.push(arr[0].clone());
                bindings.push(arr[1].clone());
                out.push_str(&format!("{} NOT BETWEEN ? AND ?", column));
            }
        }
    } else {
        bindings.push(value.clone());
        out.push_str(&format!("{} {} ?", column, op));
    }
}

#[derive(Debug, Clone)]
enum Ordering {
    Column(String, String),
    Raw(String, Vec<Value>),
}

/// Query builder for fluent database queries
///
/// # Examples
///
/// ```rust,no_run
/// use rf_orm::DB;
/// use serde_json::json;
///
/// async fn example() {
///     // Select with conditions
///     let users = DB::table("users")
///         .where_clause("active", "=", true.into())
///         .order_by("name", "asc")
///         .limit(10)
///         .get().await.unwrap();
///
///     // Insert
///     let id = DB::table("users").insert(json!({
///         "name": "John",
///         "email": "john@example.com"
///     })).await.unwrap();
///
///     // Update
///     DB::table("users")
///         .where_clause("id", "=", 1.into())
///         .update(json!({"active": true})).await.unwrap();
///
///     // Delete
///     DB::table("users")
///         .where_clause("id", "=", 1.into())
///         .delete().await.unwrap();
/// }
/// ```
#[derive(Debug, Clone)]
pub struct QueryBuilder {
    connection: super::named::Binding,
    read_primary: bool,
    table: String,
    wheres: Vec<(String, String, Value)>,
    // Sorted positions in `wheres`. Reordering A OR B AND C to A AND C OR B
    // would change both the matching rows and the binding order.
    or_positions: Vec<usize>,
    group_by: Vec<String>,
    having: Vec<(String, String, Value)>,
    limit_value: Option<usize>,
    offset_value: Option<usize>,
    order_by: Vec<Ordering>,
    select_columns: Vec<(String, Vec<Value>)>,
    distinct: bool,
}

impl QueryBuilder {
    /// Create a new query builder for a table
    pub fn new(table: impl Into<String>) -> Self {
        Self {
            connection: super::named::Binding::capture(),
            read_primary: false,
            table: table.into(),
            wheres: Vec::new(),
            or_positions: Vec::new(),
            group_by: Vec::new(),
            having: Vec::new(),
            limit_value: None,
            offset_value: None,
            order_by: Vec::new(),
            select_columns: Vec::new(),
            distinct: false,
        }
    }

    /// Read this query from the primary, even before the first write.
    pub fn use_write_connection(mut self) -> Self {
        self.read_primary = true;
        self
    }

    fn matching_attributes(
        mut self,
        search: impl Serialize,
        changes: impl Serialize,
    ) -> Result<(Self, Value, serde_json::Map<String, Value>), String> {
        self.connection.verify()?;
        self.read_primary = true;
        let Value::Object(mut attributes) =
            serde_json::to_value(search).map_err(|e| e.to_string())?
        else {
            return Err("search attributes must be a nonempty JSON object".into());
        };
        if attributes.is_empty() {
            return Err("search attributes must be a nonempty JSON object".into());
        }
        let Value::Object(changes) = serde_json::to_value(changes).map_err(|e| e.to_string())?
        else {
            return Err("record attributes must be a JSON object".into());
        };
        if !self.or_positions.is_empty() {
            // (scope A OR scope B) AND match. Without this group the first
            // branch could update a record outside the requested identity.
            let mut values = Vec::new();
            let previous = self.build_where(&mut values);
            self.wheres.clear();
            self.or_positions.clear();
            self = self.where_raw(previous, values);
        }
        // SQLite can interpret an unknown double-quoted column as a literal.
        // Backticks make a misspelled identifier a query error on that driver.
        let backticks = dialect() != Dialect::Postgres;
        for (key, value) in &attributes {
            self = self.where_eq(write_column(key, backticks)?, value.clone());
        }
        attributes.extend(changes.clone());
        Ok((self, Value::Object(attributes), changes))
    }

    /// Select specific columns
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let users = DB::table("users")
    ///         .select(&["id", "name", "email"])
    ///         .get().await.unwrap();
    /// }
    /// ```
    pub fn select(mut self, columns: &[&str]) -> Self {
        self.select_columns = columns
            .iter()
            .map(|s| (s.to_string(), Vec::new()))
            .collect();
        self
    }

    /// Append a projection with bound parameters. Use application-defined
    /// SQL for the expression and put every external value in `bindings`.
    /// A subsequent [`Self::select`] replaces all projections and their binds.
    pub fn select_raw(mut self, expression: impl Into<String>, bindings: Vec<Value>) -> Self {
        self.select_columns.push((expression.into(), bindings));
        self
    }

    /// Add a where clause - Laravel-style!
    ///
    /// With 2 arguments: `where("column", value)` means `column = value`
    /// With 3 arguments: `where_op("column", ">=", value)`
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     // Simple equality (like Laravel!)
    ///     let users = DB::table("users")
    ///         .r#where("active", true)
    ///         .r#where("role", "admin")
    ///         .get().await.unwrap();
    /// }
    /// ```
    pub fn r#where<V: Into<Value>>(mut self, column: impl Into<String>, value: V) -> Self {
        self.wheres
            .push((column.into(), "=".to_string(), value.into()));
        self
    }

    /// Alias for `r#where` - more readable without the r# prefix
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     // Clean syntax without r# prefix!
    ///     let users = DB::table("users")
    ///         .filter("active", true)
    ///         .filter("role", "admin")
    ///         .get().await.unwrap();
    /// }
    /// ```
    pub fn filter<V: Into<Value>>(self, column: impl Into<String>, value: V) -> Self {
        self.r#where(column, value)
    }

    /// Where with custom operator
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let users = DB::table("users")
    ///         .where_op("age", ">=", 18)
    ///         .where_op("score", "<", 100)
    ///         .get().await.unwrap();
    /// }
    /// ```
    pub fn where_op<V: Into<Value>>(
        mut self,
        column: impl Into<String>,
        operator: impl Into<String>,
        value: V,
    ) -> Self {
        self.wheres
            .push((column.into(), operator.into(), value.into()));
        self
    }

    /// Legacy method - use `r#where` instead
    #[deprecated(note = "Use `r#where` for Laravel-style syntax")]
    pub fn where_clause(
        mut self,
        column: impl Into<String>,
        operator: impl Into<String>,
        value: Value,
    ) -> Self {
        self.wheres.push((column.into(), operator.into(), value));
        self
    }

    /// Shorthand for where equals (same as `r#where`)
    pub fn where_eq<V: Into<Value>>(self, column: impl Into<String>, value: V) -> Self {
        self.r#where(column, value)
    }

    /// Where column is null
    pub fn where_null(mut self, column: impl Into<String>) -> Self {
        self.wheres
            .push((column.into(), "IS".to_string(), Value::Null));
        self
    }

    /// Where column is not null
    pub fn where_not_null(mut self, column: impl Into<String>) -> Self {
        self.wheres
            .push((column.into(), "IS NOT".to_string(), Value::Null));
        self
    }

    /// Where column is in a list of values
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let users = DB::table("users")
    ///         .where_in("id", vec![1, 2, 3])
    ///         .get().await.unwrap();
    /// }
    /// ```
    pub fn where_in<V: Into<Value>>(mut self, column: impl Into<String>, values: Vec<V>) -> Self {
        let values: Vec<Value> = values.into_iter().map(|v| v.into()).collect();
        self.wheres
            .push((column.into(), "IN".to_string(), Value::Array(values)));
        self
    }

    /// Where column is not in a list
    pub fn where_not_in<V: Into<Value>>(
        mut self,
        column: impl Into<String>,
        values: Vec<V>,
    ) -> Self {
        let values: Vec<Value> = values.into_iter().map(|v| v.into()).collect();
        self.wheres
            .push((column.into(), "NOT IN".to_string(), Value::Array(values)));
        self
    }

    /// Where column is between two values
    pub fn where_between<V: Into<Value>>(
        mut self,
        column: impl Into<String>,
        min: V,
        max: V,
    ) -> Self {
        let col = column.into();
        self.wheres
            .push((col.clone(), ">=".to_string(), min.into()));
        self.wheres.push((col, "<=".to_string(), max.into()));
        self
    }

    /// Where column is like a **raw** LIKE pattern.
    ///
    /// The pattern is passed through verbatim, so `%` and `_` act as wildcards.
    /// This is intentional for callers that build their own patterns. When the
    /// pattern comes from user input, prefer [`where_like_escaped`](Self::where_like_escaped),
    /// which treats the term as a literal substring (a user term of `%` or `_`,
    /// or an empty term, will otherwise match far more rows than intended).
    pub fn where_like(mut self, column: impl Into<String>, pattern: impl Into<String>) -> Self {
        self.wheres.push((
            column.into(),
            "LIKE".to_string(),
            Value::String(pattern.into()),
        ));
        self
    }

    /// Where column contains `term` as a literal substring (wildcard-safe).
    ///
    /// Unlike [`where_like`](Self::where_like), the user-supplied `term` is
    /// escaped with [`escape_like`] and matched via `LIKE '%term%' ESCAPE '\'`,
    /// so any `%` or `_` in `term` is treated literally rather than as a
    /// wildcard. An **empty** `term` matches no rows (instead of matching every
    /// row, which a naive `%%` pattern would do).
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example(user_input: &str) {
    ///     // Safe search: a `%` in `user_input` is matched literally.
    ///     let tasks = DB::table("tasks")
    ///         .where_like_escaped("title", user_input)
    ///         .get().await.unwrap();
    /// }
    /// ```
    pub fn where_like_escaped(mut self, column: impl Into<String>, term: impl AsRef<str>) -> Self {
        let term = term.as_ref();
        if term.is_empty() {
            // An empty term would build the `%%` pattern, which matches every
            // row. Emit an always-false predicate so an empty search matches
            // nothing instead of leaking the whole table.
            self.wheres
                .push(("1".to_string(), "=".to_string(), Value::from(0)));
            return self;
        }
        let escaped = escape_like(term);
        let escaped = if is_sqlserver() {
            escaped.replace('[', "\\[")
        } else {
            escaped
        };
        let pattern = format!("%{escaped}%");
        self.wheres.push((
            column.into(),
            "LIKE ESCAPE".to_string(),
            Value::String(pattern),
        ));
        self
    }

    /// Laravel-style whereLikeEscaped (camelCase alias for
    /// [`where_like_escaped`](Self::where_like_escaped)).
    #[allow(non_snake_case)]
    pub fn whereLikeEscaped(self, column: impl Into<String>, term: impl AsRef<str>) -> Self {
        self.where_like_escaped(column, term)
    }

    /// Set limit
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit_value = Some(limit);
        self
    }

    /// Set offset
    pub fn offset(mut self, offset: usize) -> Self {
        self.offset_value = Some(offset);
        self
    }

    /// Add order by clause
    pub fn order_by(mut self, column: impl Into<String>, direction: impl Into<String>) -> Self {
        self.order_by
            .push(Ordering::Column(column.into(), direction.into()));
        self
    }

    /// Order a read by a trusted expression. Bind data separately from SQL.
    /// Raw orderings are rejected for writes on every driver.
    pub fn order_by_raw(mut self, expression: impl Into<String>, bindings: Vec<Value>) -> Self {
        self.order_by
            .push(Ordering::Raw(expression.into(), bindings));
        self
    }

    /// Laravel-style orderBy (camelCase alias)
    #[allow(non_snake_case)]
    pub fn orderBy(self, column: impl Into<String>, direction: impl Into<String>) -> Self {
        self.order_by(column, direction)
    }

    /// Order by ascending
    pub fn order_by_asc(self, column: impl Into<String>) -> Self {
        self.order_by(column, "ASC")
    }

    /// Order by descending
    pub fn order_by_desc(self, column: impl Into<String>) -> Self {
        self.order_by(column, "DESC")
    }

    // =========================================================================
    // Laravel-style camelCase aliases
    // =========================================================================

    /// Laravel-style whereIn (camelCase alias)
    #[allow(non_snake_case)]
    pub fn whereIn<V: Into<Value>>(self, column: impl Into<String>, values: Vec<V>) -> Self {
        self.where_in(column, values)
    }

    /// Laravel-style whereNotIn (camelCase alias)
    #[allow(non_snake_case)]
    pub fn whereNotIn<V: Into<Value>>(self, column: impl Into<String>, values: Vec<V>) -> Self {
        self.where_not_in(column, values)
    }

    /// Laravel-style whereBetween (camelCase alias)
    #[allow(non_snake_case)]
    pub fn whereBetween<V: Into<Value>>(self, column: impl Into<String>, min: V, max: V) -> Self {
        self.where_between(column, min, max)
    }

    /// Laravel-style whereNull (camelCase alias)
    #[allow(non_snake_case)]
    pub fn whereNull(self, column: impl Into<String>) -> Self {
        self.where_null(column)
    }

    /// Laravel-style whereNotNull (camelCase alias)
    #[allow(non_snake_case)]
    pub fn whereNotNull(self, column: impl Into<String>) -> Self {
        self.where_not_null(column)
    }

    /// Laravel-style whereLike (camelCase alias)
    #[allow(non_snake_case)]
    pub fn whereLike(self, column: impl Into<String>, pattern: impl Into<String>) -> Self {
        self.where_like(column, pattern)
    }

    /// Laravel-style orderByAsc (camelCase alias)
    #[allow(non_snake_case)]
    pub fn orderByAsc(self, column: impl Into<String>) -> Self {
        self.order_by_asc(column)
    }

    /// Laravel-style orderByDesc (camelCase alias)
    #[allow(non_snake_case)]
    pub fn orderByDesc(self, column: impl Into<String>) -> Self {
        self.order_by_desc(column)
    }

    /// Laravel-style take() - alias for limit()
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let users = DB::table("users").take(5).get().await.unwrap();
    /// }
    /// ```
    pub fn take(self, count: usize) -> Self {
        self.limit(count)
    }

    /// Laravel-style skip() - alias for offset()
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let users = DB::table("users").skip(10).take(5).get().await.unwrap();
    /// }
    /// ```
    pub fn skip(self, count: usize) -> Self {
        self.offset(count)
    }

    /// Laravel-style latest() - order by created_at DESC
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::query().latest().take(10).get().await?;
    /// ```
    pub fn latest(self) -> Self {
        self.order_by("created_at", "DESC")
    }

    /// Laravel-style oldest() - order by created_at ASC
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::query().oldest().first().await?;
    /// ```
    pub fn oldest(self) -> Self {
        self.order_by("created_at", "ASC")
    }

    /// Laravel-style insertMany (camelCase alias)
    #[allow(non_snake_case)]
    pub async fn insertMany<D: Serialize>(self, data: Vec<D>) -> Result<u64, String> {
        self.insert_many(data).await
    }

    // =========================================================================
    // OR Where conditions
    // =========================================================================

    fn push_or(&mut self, condition: (String, String, Value)) {
        self.or_positions.push(self.wheres.len());
        self.wheres.push(condition);
    }

    /// Append an equality predicate using SQL's normal AND/OR precedence.
    pub fn or_where<V: Into<Value>>(self, column: impl Into<String>, value: V) -> Self {
        self.orWhere(column, value)
    }

    /// Group a subquery's predicates under a single AND. Only WHERE
    /// predicates are inherited. An empty group leaves the parent unchanged.
    pub fn where_nested(self, callback: impl FnOnce(Self) -> Self) -> Self {
        self.nested(callback, false)
    }

    /// Group a subquery's predicates under a single OR.
    pub fn or_where_nested(self, callback: impl FnOnce(Self) -> Self) -> Self {
        self.nested(callback, true)
    }

    fn nested(self, callback: impl FnOnce(Self) -> Self, disjunction: bool) -> Self {
        let group = callback(Self::new(&self.table));
        let mut bindings = Vec::new();
        let predicates = group.build_where(&mut bindings);
        if predicates.is_empty() {
            self
        } else if disjunction {
            self.or_where_raw(predicates, bindings)
        } else {
            self.where_raw(predicates, bindings)
        }
    }

    /// Laravel-style orWhere - adds an OR condition
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::where("role", "admin")
    ///     .orWhere("role", "moderator")
    ///     .get().await?;
    /// ```
    #[allow(non_snake_case)]
    pub fn orWhere<V: Into<Value>>(mut self, column: impl Into<String>, value: V) -> Self {
        self.push_or((column.into(), "=".to_string(), value.into()));
        self
    }

    /// orWhere with custom operator
    #[allow(non_snake_case)]
    pub fn orWhereOp<V: Into<Value>>(
        mut self,
        column: impl Into<String>,
        operator: impl Into<String>,
        value: V,
    ) -> Self {
        self.push_or((column.into(), operator.into(), value.into()));
        self
    }

    /// orWhereNull - column IS NULL with OR
    #[allow(non_snake_case)]
    pub fn orWhereNull(mut self, column: impl Into<String>) -> Self {
        self.push_or((column.into(), "IS".to_string(), Value::Null));
        self
    }

    /// orWhereNotNull - column IS NOT NULL with OR
    #[allow(non_snake_case)]
    pub fn orWhereNotNull(mut self, column: impl Into<String>) -> Self {
        self.push_or((column.into(), "IS NOT".to_string(), Value::Null));
        self
    }

    /// orWhereIn - column IN (...) with OR
    #[allow(non_snake_case)]
    pub fn orWhereIn<V: Into<Value>>(mut self, column: impl Into<String>, values: Vec<V>) -> Self {
        let values: Vec<Value> = values.into_iter().map(|v| v.into()).collect();
        self.push_or((column.into(), "IN".to_string(), Value::Array(values)));
        self
    }

    // =========================================================================
    // Group By and Having
    // =========================================================================

    /// Laravel-style groupBy
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let stats = DB::table("orders")
    ///         .select(&["status", "COUNT(*) as count"])
    ///         .groupBy("status")
    ///         .get().await.unwrap();
    /// }
    /// ```
    #[allow(non_snake_case)]
    pub fn groupBy(mut self, column: impl Into<String>) -> Self {
        self.group_by.push(column.into());
        self
    }

    /// Laravel-style having
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let stats = DB::table("orders")
    ///         .select(&["user_id", "SUM(total) as total"])
    ///         .groupBy("user_id")
    ///         .having("total", ">", 1000)
    ///         .get().await.unwrap();
    /// }
    /// ```
    pub fn having<V: Into<Value>>(
        mut self,
        column: impl Into<String>,
        operator: impl Into<String>,
        value: V,
    ) -> Self {
        self.having
            .push((column.into(), operator.into(), value.into()));
        self
    }

    // =========================================================================
    // Date Where methods (Laravel-style)
    // =========================================================================

    /// Laravel-style whereDate - compare date part only
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::whereDate("created_at", "2024-01-15").get().await?;
    /// ```
    #[allow(non_snake_case)]
    pub fn whereDate(self, column: impl Into<String>, date: impl Into<String>) -> Self {
        let column = column.into();
        if dialect() == Dialect::Postgres || is_sqlserver() {
            self.where_raw(
                format!("CAST({column} AS DATE) = CAST(? AS DATE)"),
                vec![Value::String(date.into())],
            )
        } else {
            self.where_eq(format!("DATE({column})"), date.into())
        }
    }

    fn calendar_part(self, column: String, unit: &str, spec: &str, value: Value) -> Self {
        let expression = match dialect() {
            Dialect::Sqlite => format!("CAST(strftime('{spec}', {column}) AS INTEGER)"),
            Dialect::Postgres => format!("CAST(EXTRACT({unit} FROM {column}) AS BIGINT)"),
            #[cfg(feature = "mysql")]
            Dialect::MySql => format!("{unit}({column})"),
            #[cfg(feature = "sqlserver")]
            Dialect::SqlServer => format!("{unit}({column})"),
        };
        // Common inputs include both 3 and "03".
        let value = value
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
            .map(Value::from)
            .unwrap_or(value);
        self.where_eq(expression, value)
    }

    /// Laravel-style whereYear - compare year only
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::whereYear("created_at", 2024).get().await?;
    /// ```
    #[allow(non_snake_case)]
    pub fn whereYear<V: Into<Value>>(self, column: impl Into<String>, year: V) -> Self {
        self.calendar_part(column.into(), "YEAR", "%Y", year.into())
    }

    /// Laravel-style whereMonth - compare month only
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::whereMonth("created_at", 12).get().await?;
    /// ```
    #[allow(non_snake_case)]
    pub fn whereMonth<V: Into<Value>>(self, column: impl Into<String>, month: V) -> Self {
        self.calendar_part(column.into(), "MONTH", "%m", month.into())
    }

    /// Laravel-style whereDay - compare day only
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::whereDay("created_at", 25).get().await?;
    /// ```
    #[allow(non_snake_case)]
    pub fn whereDay<V: Into<Value>>(self, column: impl Into<String>, day: V) -> Self {
        self.calendar_part(column.into(), "DAY", "%d", day.into())
    }

    /// Laravel-style whereTime - compare time only
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::whereTime("created_at", ">=", "09:00:00").get().await?;
    /// ```
    #[allow(non_snake_case)]
    pub fn whereTime(
        self,
        column: impl Into<String>,
        operator: impl Into<String>,
        time: impl Into<String>,
    ) -> Self {
        let column = column.into();
        let operator = operator.into();
        if dialect() == Dialect::Postgres || is_sqlserver() {
            self.where_raw(
                format!("CAST({column} AS TIME) {operator} CAST(? AS TIME)"),
                vec![Value::String(time.into())],
            )
        } else {
            self.where_op(format!("TIME({column})"), operator, time.into())
        }
    }

    /// Laravel-style whereColumn - compare two columns
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::whereColumn("updated_at", ">", "created_at").get().await?;
    /// ```
    #[allow(non_snake_case)]
    pub fn whereColumn(
        self,
        first: impl Into<String>,
        operator: impl Into<String>,
        second: impl Into<String>,
    ) -> Self {
        let comparison = format!("{} {} {}", first.into(), operator.into(), second.into());
        self.where_raw(comparison, Vec::new())
    }

    /// Execute the query and get all results
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let users = DB::table("users")
    ///         .where_clause("active", "=", true.into())
    ///         .get().await.unwrap();
    /// }
    /// ```
    /// Append bound values in the same order as their predicates.
    fn build_where(&self, bindings: &mut Vec<Value>) -> String {
        let mut clause = String::new();
        let mut disjunctions = self.or_positions.iter().copied().peekable();
        for (index, (col, op, val)) in self.wheres.iter().enumerate() {
            let or = disjunctions.next_if_eq(&index).is_some();
            if !clause.is_empty() {
                clause.push_str(if or { " OR " } else { " AND " });
            }
            push_condition(&mut clause, col, op, val, bindings);
        }
        clause
    }

    /// Build the full `SELECT` statement and its bound values from this builder.
    fn build_select_sql(&self) -> (String, Vec<Value>) {
        self.build_select_sql_for(dialect())
    }

    fn build_select_sql_for(&self, driver: Dialect) -> (String, Vec<Value>) {
        let mut bindings = Vec::new();
        let columns = if self.select_columns.is_empty() {
            "*".to_string()
        } else {
            self.select_columns
                .iter()
                .map(|(sql, values)| {
                    bindings.extend_from_slice(values);
                    sql.as_str()
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let select_kw = if self.distinct {
            "SELECT DISTINCT"
        } else {
            "SELECT"
        };
        #[cfg(feature = "sqlserver")]
        let sqlserver = driver == Dialect::SqlServer;
        #[cfg(not(feature = "sqlserver"))]
        let sqlserver = false;
        let top = if sqlserver && (self.offset_value.is_none() || self.limit_value == Some(0)) {
            self.limit_value
                .map(|limit| format!(" TOP ({limit})"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let mut sql = format!("{select_kw}{top} {columns} FROM {}", self.table);

        let where_clause = self.build_where(&mut bindings);
        if !where_clause.is_empty() {
            sql.push_str(&format!(" WHERE {}", where_clause));
        }
        if !self.group_by.is_empty() {
            sql.push_str(&format!(" GROUP BY {}", self.group_by.join(", ")));
        }
        if !self.having.is_empty() {
            let mut having = String::new();
            for (col, op, val) in &self.having {
                if !having.is_empty() {
                    having.push_str(" AND ");
                }
                push_condition(&mut having, col, op, val, &mut bindings);
            }
            sql.push_str(&format!(" HAVING {}", having));
        }
        if !self.order_by.is_empty() {
            let orders: Vec<String> = self
                .order_by
                .iter()
                .map(|order| match order {
                    Ordering::Column(col, dir) => format!("{} {}", col, dir),
                    Ordering::Raw(sql, values) => {
                        bindings.extend_from_slice(values);
                        sql.clone()
                    }
                })
                .collect();
            sql.push_str(&format!(" ORDER BY {}", orders.join(", ")));
        }
        if sqlserver {
            if let Some(offset) = self.offset_value.filter(|_| self.limit_value != Some(0)) {
                if self.order_by.is_empty() {
                    sql.push_str(" ORDER BY (SELECT NULL)");
                }
                sql.push_str(&format!(" OFFSET {offset} ROWS"));
                if let Some(limit) = self.limit_value {
                    sql.push_str(&format!(" FETCH NEXT {limit} ROWS ONLY"));
                }
            }
        } else {
            if let Some(limit) = self.limit_value {
                sql.push_str(&format!(" LIMIT {limit}"));
            } else if self.offset_value.is_some() {
                match driver {
                    Dialect::Sqlite => sql.push_str(" LIMIT -1"),
                    #[cfg(feature = "mysql")]
                    Dialect::MySql => sql.push_str(" LIMIT 18446744073709551615"),
                    _ => {}
                }
            }
            if let Some(offset) = self.offset_value {
                sql.push_str(&format!(" OFFSET {offset}"));
            }
        }
        (sql, bindings)
    }

    pub async fn get(self) -> Result<Vec<Value>, String> {
        self.connection.verify()?;
        let (sql, bindings) = self.build_select_sql();
        select_on(&sql, &bindings, self.read_primary)
    }

    /// Get the first result
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let user = DB::table("users")
    ///         .where_clause("id", "=", 1.into())
    ///         .first().await.unwrap();
    /// }
    /// ```
    pub async fn first(self) -> Result<Option<Value>, String> {
        let limit = self.limit_value.unwrap_or(1).min(1);
        let results = self.limit(limit).get().await?;
        Ok(results.into_iter().next())
    }

    /// Get the first row. In an `AppResult` handler, `?` maps a missing row
    /// to HTTP 404 and query failures to HTTP 500.
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let user = DB::table("users").filter("id", 1).firstOrFail().await?;
    /// ```
    #[allow(non_snake_case)]
    pub async fn firstOrFail(self) -> Result<Value, LookupError> {
        let table = self.table.clone();
        self.first()
            .await
            .map_err(LookupError::Query)?
            .ok_or(LookupError::NotFound { table })
    }

    /// Laravel-style pluck - get array of single column values
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let emails = User::where("active", true).pluck("email").await?;
    /// // Returns: ["john@example.com", "jane@example.com", ...]
    /// ```
    pub async fn pluck(self, column: impl Into<String>) -> Result<Vec<Value>, String> {
        let col = column.into();
        let results = self.get().await?;
        Ok(results
            .into_iter()
            .filter_map(|row| row.get(&col).cloned())
            .collect())
    }

    /// Laravel-style value - get a single column value from first row
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let email = User::where("id", 1).value("email").await?;
    /// // Returns: Some("john@example.com")
    /// ```
    pub async fn value(self, column: impl Into<String>) -> Result<Option<Value>, String> {
        let col = column.into();
        let result = self.first().await?;
        Ok(result.and_then(|row| row.get(&col).cloned()))
    }

    /// Find a record by ID - Laravel-style!
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let user = DB::table("users").find(1).await.unwrap();
    ///     let post = DB::table("posts").find(42).await.unwrap();
    /// }
    /// ```
    pub async fn find<V: Into<Value>>(self, id: V) -> Result<Option<Value>, String> {
        self.r#where("id", id).first().await
    }

    /// Find a row by ID, with the same error behavior as [`Self::firstOrFail`].
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let user = DB::table("users").findOrFail(1).await.unwrap();
    /// }
    /// ```
    #[allow(non_snake_case)]
    pub async fn findOrFail<V: Into<Value>>(self, id: V) -> Result<Value, LookupError> {
        self.r#where("id", id).firstOrFail().await
    }

    /// Laravel-style inRandomOrder - randomize results
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let random_user = User::query().inRandomOrder().first().await?;
    /// ```
    #[allow(non_snake_case)]
    pub fn inRandomOrder(self) -> Self {
        let random = match dialect() {
            #[cfg(feature = "mysql")]
            Dialect::MySql => "RAND()",
            #[cfg(feature = "sqlserver")]
            Dialect::SqlServer => "NEWID()",
            _ => "RANDOM()",
        };
        self.order_by(random, "")
    }

    /// Laravel-style when - conditionally apply a query modification
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::query()
    ///     .when(is_admin, |q| q.where("role", "admin"))
    ///     .get().await?;
    /// ```
    pub fn when<F>(self, condition: bool, callback: F) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        if condition {
            callback(self)
        } else {
            self
        }
    }

    /// Laravel-style unless - inverse of when
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::query()
    ///     .unless(show_all, |q| q.where("active", true))
    ///     .get().await?;
    /// ```
    pub fn unless<F>(self, condition: bool, callback: F) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        if !condition {
            callback(self)
        } else {
            self
        }
    }

    /// Laravel-style tap - execute a callback without modifying the query
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::query()
    ///     .where("active", true)
    ///     .tap(|q| println!("Query: {:?}", q))
    ///     .get().await?;
    /// ```
    pub fn tap<F>(self, callback: F) -> Self
    where
        F: FnOnce(&Self),
    {
        callback(&self);
        self
    }

    /// Laravel-style distinct - select distinct rows
    ///
    /// Emits `SELECT DISTINCT ...` in the generated SQL (see [`get`](Self::get)
    /// and [`to_sql`](Self::to_sql)).
    pub fn distinct(mut self) -> Self {
        self.distinct = true;
        self
    }

    // =========================================================================
    // Additional Laravel-style methods
    // =========================================================================

    /// Laravel-style whereNotBetween - value NOT between min and max
    ///
    /// Generates `column NOT BETWEEN ? AND ?` as a single AND condition so it
    /// composes correctly when chained with other `.where_*` / `.filter` calls
    /// (earlier versions incorrectly split across the AND-wheres and OR-wheres
    /// lists, producing a wrong precedence when mixed with other conditions).
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::whereNotBetween("age", 18, 65).get().await?;
    /// ```
    #[allow(non_snake_case)]
    pub fn whereNotBetween<V: Into<Value> + Clone>(
        mut self,
        column: impl Into<String>,
        min: V,
        max: V,
    ) -> Self {
        // Pack [min, max] into a JSON array so push_condition can emit the
        // atomic `NOT BETWEEN ? AND ?` form in a single AND slot.
        self.wheres.push((
            column.into(),
            "NOT BETWEEN".to_string(),
            Value::Array(vec![min.into(), max.into()]),
        ));
        self
    }

    /// snake_case alias for whereNotBetween
    pub fn where_not_between<V: Into<Value> + Clone>(
        self,
        column: impl Into<String>,
        min: V,
        max: V,
    ) -> Self {
        self.whereNotBetween(column, min, max)
    }

    /// Laravel-style whereNotLike - NOT LIKE pattern
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::whereNotLike("email", "%@spam.com").get().await?;
    /// ```
    #[allow(non_snake_case)]
    pub fn whereNotLike(mut self, column: impl Into<String>, pattern: impl Into<String>) -> Self {
        self.wheres.push((
            column.into(),
            "NOT LIKE".to_string(),
            Value::String(pattern.into()),
        ));
        self
    }

    /// snake_case alias for whereNotLike
    pub fn where_not_like(self, column: impl Into<String>, pattern: impl Into<String>) -> Self {
        self.whereNotLike(column, pattern)
    }

    /// Add an application-defined SQL condition. Use `?` placeholders for input
    /// values and pass them as bindings. Only pass trusted SQL as the fragment.
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let users = User::whereRaw("age > ? AND status = ?", vec![18.into(), "active".into()]).get().await?;
    /// ```
    #[allow(non_snake_case)]
    pub fn whereRaw(mut self, sql: impl Into<String>, bindings: Vec<Value>) -> Self {
        self.wheres
            .push((sql.into(), "RAW".to_string(), Value::Array(bindings)));
        self
    }

    /// snake_case alias for whereRaw
    pub fn where_raw(self, sql: impl Into<String>, bindings: Vec<Value>) -> Self {
        self.whereRaw(sql, bindings)
    }

    /// Laravel-style orWhereRaw - add raw SQL OR where clause
    #[allow(non_snake_case)]
    pub fn orWhereRaw(mut self, sql: impl Into<String>, bindings: Vec<Value>) -> Self {
        self.push_or((sql.into(), "RAW".to_string(), Value::Array(bindings)));
        self
    }

    /// Append an OR predicate. Only the SQL template may contain trusted SQL.
    pub fn or_where_raw(self, sql: impl Into<String>, bindings: Vec<Value>) -> Self {
        self.orWhereRaw(sql, bindings)
    }

    // Silently discarding a filter, order or limit on a write can change
    // many more rows than requested. Reject unsupported combinations first.
    fn append_write_scope(&self, sql: &mut String) -> Result<(), String> {
        if self.offset_value.is_some() || !self.group_by.is_empty() || !self.having.is_empty() {
            return Err("grouping, HAVING and offsets are unsupported for this write".into());
        }
        if self.order_by.is_empty() && self.limit_value.is_none() {
            return Ok(());
        }
        if !is_mysql() {
            return Err("ordered or limited writes require MySQL".into());
        }
        if !self.order_by.is_empty() {
            let mut order = Vec::new();
            for order_by in &self.order_by {
                let Ordering::Column(column, direction) = order_by else {
                    return Err("raw ordering is unsupported for writes".into());
                };
                let direction = direction.to_ascii_uppercase();
                if !matches!(direction.as_str(), "ASC" | "DESC") {
                    return Err("write sort direction must be ASC or DESC".into());
                }
                order.push(format!("{} {}", write_column(column, true)?, direction));
            }
            sql.push_str(&format!(" ORDER BY {}", order.join(", ")));
        }
        if let Some(limit) = self.limit_value {
            sql.push_str(&format!(" LIMIT {limit}"));
        }
        Ok(())
    }

    /// Laravel-style increment - increment a column value
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// User::where("id", 1).increment("login_count", 1).await?;
    /// User::where("id", 1).increment("views", 5).await?;
    /// ```
    pub async fn increment(self, column: impl Into<String>, amount: i64) -> Result<u64, String> {
        self.connection.verify()?;
        let col = write_column(&column.into(), is_mysql())?;
        let mut bindings: Vec<Value> = vec![Value::from(amount)];
        let mut sql = format!("UPDATE {} SET {} = {} + ?", self.table, col, col);
        let where_clause = self.build_where(&mut bindings);
        if !where_clause.is_empty() {
            sql.push_str(&format!(" WHERE {}", where_clause));
        }

        self.append_write_scope(&mut sql)?;
        global_update(&sql, &bindings)
    }

    /// Laravel-style decrement - decrement a column value
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// User::where("id", 1).decrement("credits", 10).await?;
    /// ```
    pub async fn decrement(self, column: impl Into<String>, amount: i64) -> Result<u64, String> {
        self.increment(column, -amount).await
    }

    /// Laravel-style firstOr - get first result or execute callback
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let user = User::where("email", email)
    ///     .firstOr(|| User::default())
    ///     .await;
    /// ```
    #[allow(non_snake_case)]
    pub async fn firstOr<F, T>(self, default: F) -> T
    where
        F: FnOnce() -> T,
        T: From<Value> + Default,
    {
        match self.first().await {
            Ok(Some(v)) => T::from(v),
            _ => default(),
        }
    }

    /// Laravel-style sole - get the only matching record, error if 0 or >1
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let user = User::where("email", "unique@example.com").sole().await?;
    /// ```
    pub async fn sole(self) -> Result<Value, String> {
        let table = self.table.clone();
        let results = self.limit(2).get().await?;
        match results.len() {
            0 => Err(format!("No records found in {}", table)),
            1 => Ok(results.into_iter().next().unwrap()),
            _ => Err(format!(
                "Multiple records found in {} when one expected",
                table
            )),
        }
    }

    /// Laravel-style chunk - process records in chunks
    ///
    /// The chunk size must be positive. Use a stable order when paginating.
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// User::query().chunk(100, |users| {
    ///     for user in users {
    ///         // Process each user
    ///     }
    ///     true // Continue processing
    /// }).await?;
    /// ```
    pub async fn chunk<F>(self, size: usize, mut callback: F) -> Result<(), String>
    where
        F: FnMut(Vec<Value>) -> bool,
    {
        let mut page_index = 0;
        loop {
            let offset = page_offset(size, page_index)?;
            let results = self.clone().limit(size).offset(offset).get().await?;

            if results.is_empty() {
                break;
            }

            let last_chunk = results.len() < size;
            if !callback(results) || last_chunk {
                break;
            }

            page_index = page_index
                .checked_add(1)
                .ok_or_else(|| "Page offset exceeds the supported range".to_string())?;
        }
        Ok(())
    }

    /// Laravel-style each - iterate over all records one by one
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// User::query().each(|user| {
    ///     println!("User: {:?}", user);
    ///     true // Continue
    /// }).await?;
    /// ```
    pub async fn each<F>(self, mut callback: F) -> Result<(), String>
    where
        F: FnMut(Value) -> bool,
    {
        self.chunk(100, |records| {
            for record in records {
                if !callback(record) {
                    return false;
                }
            }
            true
        })
        .await
    }

    /// Laravel-style lazy - returns an iterator for memory-efficient processing
    ///
    /// The chunk size must be positive. Use a stable order when paginating.
    pub async fn lazy(self, chunk_size: usize) -> Result<LazyCollection, String> {
        page_offset(chunk_size, 0)?;
        Ok(LazyCollection {
            builder: self,
            chunk_size,
            page_index: 0,
            finished: false,
            current_items: vec![],
        })
    }

    /// Laravel-style dd - dump and die (for debugging)
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// User::where("active", true).dd();
    /// ```
    pub fn dd(self) -> ! {
        self.dump();
        std::process::exit(1);
    }

    /// Print the SQL template. This deliberately omits parameters.
    pub fn dump(self) -> Self {
        eprintln!("{}", self.to_sql());
        self
    }

    /// Get the SQL template using the same placeholders as `build_sql`.
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let sql = User::where("active", true).toSql();
    /// println!("SQL: {}", sql);
    /// ```
    #[allow(non_snake_case)]
    pub fn toSql(&self) -> String {
        self.build_select_sql().0
    }

    /// snake_case alias for toSql
    pub fn to_sql(&self) -> String {
        self.toSql()
    }

    // =========================================================================
    // Eloquent-style convenience methods
    // =========================================================================

    /// Laravel-style firstOrCreate - get first matching or create new
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// // With json! macro:
    /// let user = User::firstOrCreate(
    ///     json!({"email": "john@example.com"}),     // Search attributes
    ///     json!({"name": "John", "role": "user"})   // Additional attributes for create
    /// ).await?;
    ///
    /// // With structs (recommended):
    /// let user = User::firstOrCreate(
    ///     SearchEmail { email: "john@example.com".into() },
    ///     NewUser { name: "John".into(), role: "user".into() }
    /// ).await?;
    /// ```
    #[allow(non_snake_case)]
    pub async fn firstOrCreate<S: Serialize, C: Serialize>(
        self,
        search: S,
        create: C,
    ) -> Result<Value, String> {
        let (query, attributes, _) = self.matching_attributes(search, create)?;
        if let Some(found) = query.clone().first().await? {
            return Ok(found);
        }
        query
            .insert_or_find(attributes)
            .await
            .map(Creation::into_row)
    }

    /// Insert first. Only a unique-key violation triggers a lookup using all
    /// of the original search predicates on the primary. Add a unique index
    /// covering the full identity (including a tenant key when applicable).
    pub async fn create_or_first<S: Serialize, C: Serialize>(
        self,
        search: S,
        create: C,
    ) -> Result<Value, String> {
        self.create_or_first_with_status(search, create)
            .await
            .map(Creation::into_row)
    }

    /// Like [Self::create_or_first], with a typed insertion outcome.
    pub async fn create_or_first_with_status<S: Serialize, C: Serialize>(
        self,
        search: S,
        create: C,
    ) -> Result<Creation, String> {
        let (query, attributes, _) = self.matching_attributes(search, create)?;
        query.insert_or_find(attributes).await
    }

    #[allow(non_snake_case)]
    pub async fn createOrFirst<S: Serialize, C: Serialize>(
        self,
        search: S,
        create: C,
    ) -> Result<Value, String> {
        self.create_or_first(search, create).await
    }

    async fn insert_or_find(&self, attributes: Value) -> Result<Creation, String> {
        // A failed statement aborts the PostgreSQL transaction. Roll it back
        // to a savepoint before trying to read a concurrently inserted row.
        let attempt = || async { self.insert_value(&attributes) };
        let result = if in_async_scope() {
            savepoint::run(attempt).await
        } else {
            attempt().await
        };
        match result {
            Ok(id) => Ok(Creation::Inserted(Self::created_row(attributes, id))),
            Err(InsertError::Unique(reason)) => self
                .clone()
                .first()
                .await?
                .map(Creation::Existing)
                .ok_or(reason),
            Err(InsertError::Other(reason)) => Err(reason),
        }
    }

    /// snake_case alias for firstOrCreate
    pub async fn first_or_create<S: Serialize, C: Serialize>(
        self,
        search: S,
        create: C,
    ) -> Result<Value, String> {
        self.firstOrCreate(search, create).await
    }

    /// Laravel-style firstOrNew - get first matching or return new instance (not saved)
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// // With json! macro:
    /// let user = User::firstOrNew(
    ///     json!({"email": "john@example.com"}),
    ///     json!({"name": "John"})
    /// ).await;
    ///
    /// // With structs (recommended):
    /// let user = User::firstOrNew(
    ///     SearchEmail { email: "john@example.com".into() },
    ///     NewUser { name: "John".into() }
    /// ).await;
    /// ```
    #[allow(non_snake_case)]
    pub async fn firstOrNew<S: Serialize, C: Serialize>(self, search: S, create: C) -> Value {
        self.try_first_or_new(search, create)
            .await
            .unwrap_or(Value::Null)
    }

    /// Find a matching row or return the attributes for an unsaved row.
    /// Unlike the convenience alias this propagates SQL and conversion errors.
    pub async fn try_first_or_new<S: Serialize, C: Serialize>(
        self,
        search: S,
        create: C,
    ) -> Result<Value, String> {
        let (query, attributes, _) = self.matching_attributes(search, create)?;
        Ok(query.first().await?.unwrap_or(attributes))
    }

    /// snake_case alias for firstOrNew
    pub async fn first_or_new<S: Serialize, C: Serialize>(self, search: S, create: C) -> Value {
        self.firstOrNew(search, create).await
    }

    /// Laravel-style updateOrCreate - update existing or create new
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// // With json! macro:
    /// let user = User::updateOrCreate(
    ///     json!({"email": "john@example.com"}),  // Search attributes
    ///     json!({"name": "John Updated"})        // Values to update/create
    /// ).await?;
    ///
    /// // With structs (recommended):
    /// let user = User::updateOrCreate(
    ///     SearchEmail { email: "john@example.com".into() },
    ///     UserUpdate { name: "John Updated".into() }
    /// ).await?;
    /// ```
    #[allow(non_snake_case)]
    pub async fn updateOrCreate<S: Serialize, U: Serialize>(
        self,
        search: S,
        update: U,
    ) -> Result<Value, String> {
        let (query, attributes, changes) = self.matching_attributes(search, update)?;
        let mut found = match query.clone().first().await? {
            Some(row) => row,
            None => match query.insert_or_find(attributes).await? {
                Creation::Inserted(row) => return Ok(row),
                Creation::Existing(row) => row,
            },
        };
        if changes.is_empty() {
            return Ok(found);
        }
        let id = found
            .get("id")
            .filter(|id| !id.is_null())
            .ok_or("update_or_create requires an id column")?
            .clone();
        let target = query.where_eq("id", id);
        let affected = target.clone().update(&changes).await?;
        if affected == 0 {
            // An unchanged MySQL row may report zero affected rows. Recheck
            // the scoped row before treating that as a successful write.
            let row = target
                .first()
                .await?
                .ok_or("the selected row changed during update")?;
            if changes
                .iter()
                .any(|(key, value)| row.get(key) != Some(value))
            {
                return Err("the selected row did not receive the update".into());
            }
            return Ok(row);
        }
        found
            .as_object_mut()
            .ok_or("expected a database row")?
            .extend(changes);
        Ok(found)
    }

    /// snake_case alias for updateOrCreate
    pub async fn update_or_create<S: Serialize, U: Serialize>(
        self,
        search: S,
        update: U,
    ) -> Result<Value, String> {
        self.updateOrCreate(search, update).await
    }

    /// Laravel-style updateOrInsert - update or insert (no return value)
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// // With json! macro:
    /// User::updateOrInsert(
    ///     json!({"email": "john@example.com"}),
    ///     json!({"login_count": 1})
    /// ).await?;
    ///
    /// // With structs (recommended):
    /// User::updateOrInsert(
    ///     SearchEmail { email: "john@example.com".into() },
    ///     LoginUpdate { login_count: 1 }
    /// ).await?;
    /// ```
    #[allow(non_snake_case)]
    pub async fn updateOrInsert<S: Serialize, U: Serialize>(
        self,
        search: S,
        update: U,
    ) -> Result<bool, String> {
        let (query, attributes, changes) = self.matching_attributes(search, update)?;
        let row = match query.clone().first().await? {
            Some(row) => row,
            None => match query.insert_or_find(attributes).await? {
                Creation::Inserted(_) => return Ok(true),
                Creation::Existing(row) => row,
            },
        };
        if changes.is_empty() {
            return Ok(true);
        }
        let target = if let Some(id) = row.get("id").filter(|id| !id.is_null()) {
            query.where_eq("id", id.clone())
        } else {
            // Support composite natural keys. Never turn an ambiguous
            // single-record operation into a bulk update.
            if query.clone().count().await? != 1 {
                return Err("update_or_insert requires an unambiguous row".into());
            }
            query
        };
        if target.clone().update(&changes).await? > 0 {
            return Ok(true);
        }
        Ok(target.first().await?.is_some_and(|row| {
            changes
                .iter()
                .all(|(key, value)| row.get(key) == Some(value))
        }))
    }

    /// Insert a record or update one matching existing record.
    pub async fn update_or_insert<S: Serialize, U: Serialize>(
        self,
        search: S,
        update: U,
    ) -> Result<bool, String> {
        self.updateOrInsert(search, update).await
    }

    /// Laravel-style upsert - insert or update multiple records
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// // With json! macro:
    /// User::upsert(
    ///     vec![
    ///         json!({"email": "john@ex.com", "name": "John"}),
    ///         json!({"email": "jane@ex.com", "name": "Jane"}),
    ///     ],
    ///     &["email"],  // Unique columns
    ///     &["name"]    // Columns to update on conflict
    /// ).await?;
    ///
    /// // With structs (recommended):
    /// User::upsert(
    ///     vec![
    ///         NewUser { email: "john@ex.com".into(), name: "John".into() },
    ///         NewUser { email: "jane@ex.com".into(), name: "Jane".into() },
    ///     ],
    ///     &["email"],
    ///     &["name"]
    /// ).await?;
    /// ```
    pub async fn upsert<D: Serialize>(
        self,
        records: Vec<D>,
        unique_by: &[&str],
        update: &[&str],
    ) -> Result<u64, String> {
        self.connection.verify()?;
        if unique_by.is_empty() || unique_by.iter().any(|name| name.trim().is_empty()) {
            return Err("upsert() requires at least one non-empty unique key".into());
        }
        if records.is_empty() {
            return Ok(0);
        }
        let mysql = is_mysql();
        let quote = |name: &str| write_column(name, mysql);
        let batch = self.batch_insert(records, unique_by, update, mysql)?;
        let update_columns = update
            .iter()
            .map(|name| quote(name))
            .collect::<Result<Vec<_>, _>>()?;
        #[cfg(feature = "sqlserver")]
        if is_sqlserver() {
            let unique = unique_by
                .iter()
                .map(|column| quote(column))
                .collect::<Result<Vec<_>, _>>()?;
            return global_update(
                &batch.merge_into(&self.table, &unique, &update_columns),
                &batch.bindings,
            );
        }
        let mut sql = batch.statement(&self.table);
        if mysql {
            // MySQL chooses conflicts from the actual primary and unique indexes.
            if update_columns.is_empty() {
                // No incoming row alias here. It would make the right-hand
                // reference ambiguous and MySQL would reject the no-op.
                let key = quote(unique_by[0])?;
                sql.push_str(&format!(" ON DUPLICATE KEY UPDATE {key} = {key}"));
            } else {
                let sets = update_columns
                    .iter()
                    // The VALUES form works on both MySQL and MariaDB.
                    .map(|c| format!("{c} = VALUES({c})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                sql.push_str(&format!(" ON DUPLICATE KEY UPDATE {sets}"));
            }
        } else {
            let conflict = unique_by
                .iter()
                .map(|c| quote(c))
                .collect::<Result<Vec<_>, _>>()?
                .join(", ");
            let action = if update_columns.is_empty() {
                "DO NOTHING".to_string()
            } else {
                let sets = update_columns
                    .iter()
                    .map(|c| format!("{c} = excluded.{c}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("DO UPDATE SET {sets}")
            };
            sql.push_str(&format!(" ON CONFLICT({conflict}) {action}"));
        }
        global_update(&sql, &batch.bindings)
    }

    /// Laravel-style touch - update timestamps
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// User::where("id", 1).touch().await?;
    /// ```
    pub async fn touch(self) -> Result<u64, String> {
        self.update(serde_json::json!({
            "updated_at": jiff::Timestamp::now().to_string()
        }))
        .await
    }

    /// Laravel-style destroy - delete by IDs
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// User::destroy(vec![1, 2, 3]).await?;
    /// ```
    pub async fn destroy<V: Into<Value>>(self, ids: Vec<V>) -> Result<u64, String> {
        let ids: Vec<Value> = ids.into_iter().map(|id| id.into()).collect();
        self.where_in("id", ids).delete().await
    }

    /// Laravel-style truncate - delete all records
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// // Be careful! This deletes everything!
    /// User::truncate().await?;
    /// ```
    pub async fn truncate(self) -> Result<u64, String> {
        self.delete().await
    }

    /// Insert a new record and return the ID
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    /// use serde_json::json;
    /// use serde::Serialize;
    ///
    /// #[derive(Serialize)]
    /// struct NewUser { name: String, email: String }
    ///
    /// async fn example() {
    ///     // With json! macro:
    ///     let id = DB::table("users").insert(json!({
    ///         "name": "John",
    ///         "email": "john@example.com"
    ///     })).await.unwrap();
    ///
    ///     // With struct (recommended):
    ///     let id = DB::table("users").insert(NewUser {
    ///         name: "John".into(),
    ///         email: "john@example.com".into(),
    ///     }).await.unwrap();
    /// }
    /// ```
    pub async fn insert<D: Serialize>(self, data: D) -> Result<u64, String> {
        let value = serde_json::to_value(data).map_err(|e| e.to_string())?;
        self.insert_value(&value).map_err(InsertError::message)
    }

    fn insert_value(&self, value: &Value) -> Result<u64, InsertError> {
        self.connection.verify()?;
        let obj = value
            .as_object()
            .ok_or_else(|| "insert() data must be a JSON object".to_string())?;

        let (sql, bindings): (String, Vec<Value>) = if obj.is_empty() {
            // No fields supplied: let the database assign all defaults.
            // This supports create!(Model) with no arguments for tables where
            // every non-PK column is nullable or has a DEFAULT value.
            let defaults = if is_mysql() {
                "() VALUES ()"
            } else {
                "DEFAULT VALUES"
            };
            (format!("INSERT INTO {} {defaults}", self.table), vec![])
        } else {
            let mysql = is_mysql();
            let columns = obj
                .keys()
                .map(|name| write_column(name, mysql))
                .collect::<Result<Vec<_>, _>>()?;
            let placeholders = vec!["?"; columns.len()].join(", ");
            (
                format!(
                    "INSERT INTO {} ({}) VALUES ({})",
                    self.table,
                    columns.join(", "),
                    placeholders
                ),
                obj.values().cloned().collect(),
            )
        };

        insert_checked(&sql, &bindings)
    }

    /// Create a record and return it - Laravel-style!
    ///
    /// This is the preferred method for creating records.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    /// use serde_json::json;
    /// use serde::Serialize;
    ///
    /// #[derive(Serialize)]
    /// struct NewUser { name: String, email: String }
    ///
    /// async fn example() {
    ///     // With json! macro:
    ///     let user = DB::table("users").create(json!({
    ///         "name": "John",
    ///         "email": "john@example.com"
    ///     })).await.unwrap();
    ///
    ///     // With struct (recommended):
    ///     let user = DB::table("users").create(NewUser {
    ///         name: "John".into(),
    ///         email: "john@example.com".into(),
    ///     }).await.unwrap();
    ///
    ///     println!("Created user: {}", user["name"]);
    /// }
    /// ```
    pub async fn create<D: Serialize>(self, data: D) -> Result<Value, String> {
        let value = serde_json::to_value(data).map_err(|e| e.to_string())?;
        let id = self.insert_value(&value).map_err(InsertError::message)?;
        Ok(Self::created_row(value, id))
    }

    fn created_row(mut value: Value, id: u64) -> Value {
        if let Value::Object(ref mut map) = value {
            map.insert("id".to_owned(), Value::Number(id.into()));
        }
        value
    }

    fn batch_insert<D: Serialize>(
        &self,
        records: Vec<D>,
        unique_by: &[&str],
        update: &[&str],
        mysql: bool,
    ) -> Result<BatchInsert, String> {
        let mut columns = Vec::<String>::new();
        let mut bindings = Vec::new();
        let mut tuples = Vec::new();
        // Build one parameterized statement. A bad row cannot leave a prefix
        // of the batch committed.
        for record in records {
            let value = serde_json::to_value(record).map_err(|e| e.to_string())?;
            let obj = value
                .as_object()
                .filter(|map| !map.is_empty())
                .ok_or("batch inserts require non-empty records")?;
            if columns.is_empty() {
                columns.extend(obj.keys().cloned());
                if unique_by
                    .iter()
                    .chain(update)
                    .any(|key| !obj.contains_key(*key))
                {
                    return Err("upsert() key and update columns must exist in each record".into());
                }
            }
            if obj.len() != columns.len() {
                return Err("batch records must contain the same columns".into());
            }
            for col in &columns {
                bindings.push(
                    obj.get(col)
                        .ok_or("batch records must contain the same columns")?
                        .clone(),
                );
            }
            tuples.push(format!("({})", vec!["?"; columns.len()].join(", ")));
        }
        if is_sqlserver() && tuples.len() > 1000 {
            return Err("SQL Server accepts at most 1000 tuples in a batch insert".into());
        }
        let fields = columns
            .iter()
            .map(|col| write_column(col, mysql))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(BatchInsert {
            fields,
            tuples,
            bindings,
        })
    }

    /// Insert records with identical columns in a single atomic statement.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    /// use serde_json::json;
    /// use serde::Serialize;
    ///
    /// #[derive(Serialize)]
    /// struct NewUser { name: String }
    ///
    /// async fn example() {
    ///     // With json! macro:
    ///     DB::table("users").insert_many(vec![
    ///         json!({"name": "John"}),
    ///         json!({"name": "Jane"}),
    ///     ]).await.unwrap();
    ///
    ///     // With structs (recommended):
    ///     DB::table("users").insert_many(vec![
    ///         NewUser { name: "John".into() },
    ///         NewUser { name: "Jane".into() },
    ///     ]).await.unwrap();
    /// }
    /// ```
    pub async fn insert_many<D: Serialize>(self, data: Vec<D>) -> Result<u64, String> {
        self.connection.verify()?;
        if data.is_empty() {
            return Ok(0);
        }
        let batch = self.batch_insert(data, &[], &[], is_mysql())?;
        global_update(&batch.statement(&self.table), &batch.bindings)
    }

    /// Update records matching the where clauses
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    /// use serde_json::json;
    /// use serde::Serialize;
    ///
    /// #[derive(Serialize)]
    /// struct UserUpdate { active: bool }
    ///
    /// async fn example() {
    ///     // With json! macro:
    ///     let affected = DB::table("users")
    ///         .where_clause("id", "=", 1.into())
    ///         .update(json!({"active": true})).await.unwrap();
    ///
    ///     // With struct (recommended):
    ///     let affected = DB::table("users")
    ///         .where_clause("id", "=", 1.into())
    ///         .update(UserUpdate { active: true }).await.unwrap();
    /// }
    /// ```
    pub async fn update<D: Serialize>(self, data: D) -> Result<u64, String> {
        self.connection.verify()?;
        let value = serde_json::to_value(data).map_err(|e| e.to_string())?;
        let obj = value
            .as_object()
            .ok_or_else(|| "update() data must be a JSON object".to_string())?;
        if obj.is_empty() {
            return Ok(0);
        }

        let mut bindings: Vec<Value> = Vec::new();
        let mysql = is_mysql();
        let set_clause = obj
            .iter()
            .map(|(col, val)| {
                bindings.push(val.clone());
                write_column(col, mysql).map(|name| format!("{name} = ?"))
            })
            .collect::<Result<Vec<_>, _>>()?
            .join(", ");

        let mut sql = format!("UPDATE {} SET {}", self.table, set_clause);
        let where_clause = self.build_where(&mut bindings);
        if !where_clause.is_empty() {
            sql.push_str(&format!(" WHERE {}", where_clause));
        }

        self.append_write_scope(&mut sql)?;
        global_update(&sql, &bindings)
    }

    /// Delete records matching the where clauses
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let deleted = DB::table("users")
    ///         .where_clause("id", "=", 1.into())
    ///         .delete().await.unwrap();
    /// }
    /// ```
    pub async fn delete(self) -> Result<u64, String> {
        self.connection.verify()?;
        let mut bindings: Vec<Value> = Vec::new();
        let where_clause = self.build_where(&mut bindings);
        let mut sql = format!("DELETE FROM {}", self.table);
        if !where_clause.is_empty() {
            sql.push_str(&format!(" WHERE {}", where_clause));
        }

        self.append_write_scope(&mut sql)?;
        global_delete(&sql, &bindings)
    }

    /// Count the results
    pub async fn count(mut self) -> Result<usize, String> {
        self.connection.verify()?;
        let primary = self.read_primary;
        // Count the result set before page boundaries. Preserve GROUP BY,
        // HAVING and DISTINCT by counting the projected subquery.
        self.order_by.clear();
        self.limit_value = None;
        self.offset_value = None;
        let count = if is_sqlserver() {
            "COUNT_BIG(*)"
        } else {
            "COUNT(*)"
        };
        let (sql, bindings) =
            if self.distinct || !self.group_by.is_empty() || !self.having.is_empty() {
                let (inner, bindings) = self.build_select_sql();
                (
                    format!("SELECT {count} AS count FROM ({inner}) AS rf_count"),
                    bindings,
                )
            } else {
                self.select(&[&format!("{count} AS count")])
                    .build_select_sql()
            };
        let rows = select_on(&sql, &bindings, primary)?;
        let count = rows
            .first()
            .and_then(|row| row.get("count"))
            .and_then(Value::as_u64)
            .ok_or("invalid COUNT result")?;
        usize::try_from(count).map_err(|_| "COUNT result too large".to_string())
    }

    /// Check if any records exist
    pub async fn exists(self) -> Result<bool, String> {
        if self.limit_value == Some(0) {
            return Ok(false);
        }
        Ok(self.first().await?.is_some())
    }

    /// Paginate results. Page zero is treated as page one and a page size of
    /// zero as one item per page. Totals count the grouped or distinct rows
    /// before paging.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// async fn example() {
    ///     let page = DB::table("users")
    ///         .where_clause("active", "=", true.into())
    ///         .paginate(15, 1).await.unwrap();
    /// }
    /// ```
    pub async fn paginate(self, per_page: usize, page: usize) -> Result<PaginatedResult, String> {
        let per_page = per_page.max(1);
        let page = page.max(1);
        let offset = page_offset(per_page, page - 1)?;
        let data = self.clone().limit(per_page).offset(offset).get().await?;
        let total = self.count().await?;

        Ok(PaginatedResult {
            data,
            total,
            per_page,
            current_page: page,
            last_page: total.div_ceil(per_page),
        })
    }

    /// Page by a single unique, non-null column selected by this query.
    /// Filters and bindings remain in effect on all native facade drivers.
    pub async fn cursor_paginate_by(
        mut self,
        column: &str,
        size: u32,
        order: KeysetOrder,
        cursor: Option<KeysetCursor<Value>>,
    ) -> Result<KeysetPage<Value, Value>, String> {
        self.connection.verify()?;
        let size = usize::try_from(size).map_err(|_| "cursor page size is too large")?;
        let lookahead = size
            .checked_add(1)
            .filter(|_| size > 0)
            .ok_or("cursor page size must be positive and addressable")?;
        let key = write_column(column, is_mysql())?;
        self.order_by.clear();
        self.offset_value = None;
        self.limit_value = None;
        if !self.or_positions.is_empty() {
            let mut bindings = Vec::new();
            let predicate = self.build_where(&mut bindings);
            self.wheres.clear();
            self.or_positions.clear();
            self = self.where_raw(predicate, bindings);
        }
        let ascending = order == KeysetOrder::Ascending;
        let before = matches!(cursor, Some(KeysetCursor::Before(_)));
        let forward = ascending != before;
        let had_boundary = cursor.is_some();
        let mut window = self.clone();
        if let Some(cursor) = cursor {
            let bound = match cursor {
                KeysetCursor::After(value) | KeysetCursor::Before(value) => value,
            };
            if !cursor_value(&bound) {
                return Err("cursor requires a non-null string or number".into());
            }
            window = window.where_op(&key, if forward { ">" } else { "<" }, bound);
        }
        let mut data = window
            .order_by(&key, if forward { "asc" } else { "desc" })
            .limit(lookahead)
            .get()
            .await?;
        let more = data.len() > size;
        if more {
            data.pop();
        }
        if before {
            data.reverse();
        }
        let (Some(first), Some(last)) = (data.first(), data.last()) else {
            return Ok(KeysetPage {
                data,
                previous: None,
                next: None,
            });
        };
        let first = selected_cursor(first, column)?;
        let last = selected_cursor(last, column)?;
        let (earlier, later) = if before {
            let later = self
                .where_op(&key, if ascending { ">" } else { "<" }, last.clone())
                .exists()
                .await?;
            (more, later)
        } else {
            let earlier = had_boundary
                && self
                    .where_op(&key, if ascending { "<" } else { ">" }, first.clone())
                    .exists()
                    .await?;
            (earlier, more)
        };
        Ok(KeysetPage {
            data,
            previous: earlier.then_some(KeysetCursor::Before(first)),
            next: later.then_some(KeysetCursor::After(last)),
        })
    }

    /// Build the raw SQL query string and its bound values for inspection.
    ///
    /// Returns `(sql, bindings)` where `sql` uses `?` placeholders and
    /// `bindings` contains the values in the order they appear. Useful for
    /// asserting exact query structure in tests and for debugging.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use rf_orm::QueryBuilderFacade as QB;
    /// use serde_json::json;
    ///
    /// let (sql, bindings) = QB::new("users")
    ///     .filter("active", true)
    ///     .limit(10)
    ///     .build_sql();
    /// assert_eq!(sql, "SELECT * FROM users WHERE active = ? LIMIT 10");
    /// assert_eq!(bindings, vec![json!(true)]);
    /// ```
    pub fn build_sql(&self) -> (String, Vec<Value>) {
        self.build_select_sql()
    }

    /// Get the table name
    pub fn table_name(&self) -> &str {
        &self.table
    }

    /// Get the where clauses
    pub fn where_clauses(&self) -> &[(String, String, Value)] {
        &self.wheres
    }

    /// Get the limit value
    pub fn limit_val(&self) -> Option<usize> {
        self.limit_value
    }
}

fn cursor_value(value: &Value) -> bool {
    value.is_string() || value.is_number()
}

fn selected_cursor(row: &Value, column: &str) -> Result<Value, String> {
    row.get(column)
        .filter(|value| cursor_value(value))
        .cloned()
        .ok_or_else(|| "the query must select a non-null cursor column".into())
}

/// Paginated result set
#[derive(Debug, Clone)]
pub struct PaginatedResult {
    pub data: Vec<Value>,
    pub total: usize,
    pub per_page: usize,
    pub current_page: usize,
    pub last_page: usize,
}

/// Laravel-style lazy collection for memory-efficient iteration
#[derive(Debug, Clone)]
pub struct LazyCollection {
    builder: QueryBuilder,
    chunk_size: usize,
    page_index: usize,
    finished: bool,
    current_items: Vec<Value>,
}

impl LazyCollection {
    /// Get the next item, returning query or offset errors.
    pub async fn try_next(&mut self) -> Result<Option<Value>, String> {
        if self.current_items.is_empty() && !self.finished {
            let offset = page_offset(self.chunk_size, self.page_index)?;
            let mut results = self
                .builder
                .clone()
                .limit(self.chunk_size)
                .offset(offset)
                .get()
                .await?;

            self.finished = results.len() < self.chunk_size;
            if !self.finished {
                self.page_index = self
                    .page_index
                    .checked_add(1)
                    .ok_or_else(|| "Page offset exceeds the supported range".to_string())?;
            }
            results.reverse(); // For efficient pop()
            self.current_items = results;
        }

        Ok(self.current_items.pop())
    }

    /// Get the next item, treating query errors as the end of iteration.
    /// Use [Self::try_next] if the caller needs the error.
    pub async fn next(&mut self) -> Option<Value> {
        self.try_next().await.unwrap_or(None)
    }

    /// Collect all items, returning any query error.
    pub async fn try_collect(mut self) -> Result<Vec<Value>, String> {
        let mut all = Vec::new();
        while let Some(item) = self.try_next().await? {
            all.push(item);
        }
        Ok(all)
    }

    /// Collect items up to exhaustion or the first query error.
    /// Use [Self::try_collect] if the caller needs the error.
    pub async fn collect(mut self) -> Vec<Value> {
        let mut all = Vec::new();
        while let Some(item) = self.next().await {
            all.push(item);
        }
        all
    }

    /// Process each item with a callback
    pub async fn each<F>(mut self, mut callback: F) -> Result<(), String>
    where
        F: FnMut(Value) -> bool,
    {
        while let Some(item) = self.try_next().await? {
            if !callback(item) {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "sqlserver")]
    #[test]
    fn sqlserver_paging_and_merge_use_native_grammar() {
        let query = QueryBuilder::new("notes").where_eq("label", "Zürich");
        assert_eq!(
            query
                .clone()
                .limit(3)
                .build_select_sql_for(Dialect::SqlServer),
            (
                "SELECT TOP (3) * FROM notes WHERE label = ?".into(),
                vec![Value::from("Zürich")]
            ),
        );
        assert_eq!(
            query
                .clone()
                .limit(3)
                .offset(2)
                .order_by_asc("id")
                .build_select_sql_for(Dialect::SqlServer)
                .0,
            "SELECT * FROM notes WHERE label = ? ORDER BY id ASC OFFSET 2 ROWS FETCH NEXT 3 ROWS ONLY",
        );
        assert_eq!(
            query
                .clone()
                .offset(2)
                .build_select_sql_for(Dialect::SqlServer)
                .0,
            "SELECT * FROM notes WHERE label = ? ORDER BY (SELECT NULL) OFFSET 2 ROWS",
        );
        assert_eq!(
            query
                .limit(0)
                .offset(2)
                .build_select_sql_for(Dialect::SqlServer)
                .0,
            "SELECT TOP (0) * FROM notes WHERE label = ?",
        );

        let batch = BatchInsert {
            fields: vec!["[label]".into(), "[amount]".into()],
            tuples: vec!["(?, ?)".into()],
            bindings: vec![Value::from("new"), Value::from(7)],
        };
        let sql = batch.merge_into("notes", &["[label]".into()], &["[amount]".into()]);
        assert!(sql.starts_with("MERGE INTO notes WITH (HOLDLOCK) AS rf_target USING (VALUES (?, ?)) AS rf_incoming ([label], [amount])"));
        assert!(sql.contains("WHEN MATCHED THEN UPDATE SET [amount] = rf_incoming.[amount]"));
        assert!(sql.ends_with("WHEN NOT MATCHED THEN INSERT ([label], [amount]) VALUES (rf_incoming.[label], rf_incoming.[amount]);"));
    }

    #[test]
    fn expression_bindings_follow_sql_order_and_replaced_projections_are_discarded() {
        let query = QueryBuilder::new("invoices")
            .order_by_raw("ABS(total - ?) ASC", vec![Value::from(9)])
            .where_eq("tenant", "shop")
            .select_raw("? AS discarded", vec![Value::from("discarded")])
            .select(&["id"])
            .select_raw("total * ? AS taxed", vec![Value::from(2)])
            .order_by_asc("id")
            .order_by_raw(
                "CASE WHEN currency = ? THEN 1 END",
                vec![Value::from("CHF")],
            );
        let (sql, values) = query.build_sql();
        assert_eq!(
            sql,
            "SELECT id, total * ? AS taxed FROM invoices WHERE tenant = ? ORDER BY ABS(total - ?) ASC, id ASC, CASE WHEN currency = ? THEN 1 END"
        );
        assert_eq!(
            values,
            vec![
                Value::from(2),
                Value::from("shop"),
                Value::from(9),
                Value::from("CHF")
            ]
        );
        assert!(!query.to_sql().contains("CHF"));
    }

    #[test]
    fn test_query_builder_new() {
        let builder = QueryBuilder::new("users");
        assert_eq!(builder.table_name(), "users");
        assert_eq!(builder.where_clauses().len(), 0);
    }

    #[test]
    fn test_query_builder_where() {
        let builder = QueryBuilder::new("users").r#where("active", serde_json::json!(true));

        assert_eq!(builder.where_clauses().len(), 1);
        assert_eq!(builder.where_clauses()[0].0, "active");
        assert_eq!(builder.where_clauses()[0].1, "=");
    }

    #[test]
    fn test_query_builder_limit() {
        let builder = QueryBuilder::new("users").limit(10);

        assert_eq!(builder.limit_val(), Some(10));
    }

    #[test]
    fn test_query_builder_chaining() {
        let builder = QueryBuilder::new("users")
            .r#where("active", serde_json::json!(true))
            .r#where("verified", serde_json::json!(true))
            .limit(10)
            .offset(5)
            .order_by("created_at", "desc");

        assert_eq!(builder.where_clauses().len(), 2);
        assert_eq!(builder.limit_val(), Some(10));
    }

    #[tokio::test]
    async fn test_query_builder_get() {
        // Dedicated empty table so the result is deterministic on the shared global DB.
        crate::DB::statement("CREATE TABLE IF NOT EXISTS qb_get (id INTEGER PRIMARY KEY)").unwrap();
        crate::DB::statement("DELETE FROM qb_get").unwrap();
        let result = QueryBuilder::new("qb_get").get().await;
        assert_eq!(result.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn test_query_builder_get_returns_real_rows() {
        crate::DB::statement(
            "CREATE TABLE IF NOT EXISTS qb_rows (id INTEGER PRIMARY KEY, active INTEGER)",
        )
        .unwrap();
        crate::DB::statement("DELETE FROM qb_rows").unwrap();
        crate::DB::insert(
            "INSERT INTO qb_rows (id, active) VALUES (1, 1), (2, 0)",
            &[],
        )
        .unwrap();
        let rows = QueryBuilder::new("qb_rows")
            .r#where("active", serde_json::json!(1))
            .get()
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], serde_json::json!(1));
    }

    #[tokio::test]
    async fn test_query_builder_count() {
        crate::DB::statement("CREATE TABLE IF NOT EXISTS qb_count (id INTEGER PRIMARY KEY)")
            .unwrap();
        crate::DB::statement("DELETE FROM qb_count").unwrap();
        assert_eq!(QueryBuilder::new("qb_count").count().await.unwrap(), 0);
        crate::DB::insert("INSERT INTO qb_count (id) VALUES (1), (2), (3)", &[]).unwrap();
        assert_eq!(QueryBuilder::new("qb_count").count().await.unwrap(), 3);
    }

    #[test]
    fn test_escape_like_escapes_metacharacters() {
        assert_eq!(escape_like("50%"), "50\\%");
        assert_eq!(escape_like("a_b"), "a\\_b");
        assert_eq!(escape_like("back\\slash"), "back\\\\slash");
        assert_eq!(escape_like("plain text"), "plain text");
        assert_eq!(escape_like(""), "");
    }

    #[test]
    fn test_where_like_escaped_builds_escape_clause() {
        let (sql, bindings) = QueryBuilder::new("tasks")
            .where_like_escaped("title", "50%")
            .build_select_sql();
        assert!(
            sql.contains("title LIKE ? ESCAPE '\\'"),
            "expected ESCAPE clause, got: {sql}"
        );
        assert_eq!(bindings, vec![Value::String("%50\\%%".to_string())]);
    }

    #[test]
    fn test_where_like_escaped_empty_term_matches_nothing() {
        let (sql, bindings) = QueryBuilder::new("tasks")
            .where_like_escaped("title", "")
            .build_select_sql();
        assert!(
            sql.contains("WHERE 1 = ?"),
            "expected always-false clause, got: {sql}"
        );
        assert_eq!(bindings, vec![Value::from(0)]);
    }

    #[tokio::test]
    async fn test_where_like_escaped_real_sqlite() {
        crate::DB::statement(
            "CREATE TABLE IF NOT EXISTS qb_like (id INTEGER PRIMARY KEY, title TEXT)",
        )
        .unwrap();
        crate::DB::statement("DELETE FROM qb_like").unwrap();
        for title in [
            "Write report",
            "50% off sale",
            "snake_case docs",
            "Read book",
        ] {
            crate::DB::insert(
                "INSERT INTO qb_like (title) VALUES (?)",
                &[serde_json::json!(title)],
            )
            .unwrap();
        }

        // Plain term: only real substring match.
        let hits = QueryBuilder::new("qb_like")
            .where_like_escaped("title", "report")
            .get()
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["title"], serde_json::json!("Write report"));

        // Literal `%` matches only the row that actually contains `%`.
        let percent = QueryBuilder::new("qb_like")
            .where_like_escaped("title", "%")
            .get()
            .await
            .unwrap();
        assert_eq!(percent.len(), 1);
        assert_eq!(percent[0]["title"], serde_json::json!("50% off sale"));

        // Empty term matches nothing (not the whole table).
        let empty = QueryBuilder::new("qb_like")
            .where_like_escaped("title", "")
            .get()
            .await
            .unwrap();
        assert_eq!(empty.len(), 0);
    }

    #[tokio::test]
    async fn test_query_builder_exists() {
        crate::DB::statement("CREATE TABLE IF NOT EXISTS qb_exists (id INTEGER PRIMARY KEY)")
            .unwrap();
        crate::DB::statement("DELETE FROM qb_exists").unwrap();
        assert!(!QueryBuilder::new("qb_exists").exists().await.unwrap());
        crate::DB::insert("INSERT INTO qb_exists (id) VALUES (1)", &[]).unwrap();
        assert!(QueryBuilder::new("qb_exists").exists().await.unwrap());
    }
}
