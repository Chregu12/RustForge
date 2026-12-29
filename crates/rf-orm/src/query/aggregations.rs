//! # Advanced Aggregations
//!
//! Laravel-style aggregate functions with relationship support.
//!
//! ## Overview
//!
//! This module provides advanced aggregation capabilities similar to Laravel's
//! `withCount()`, `withSum()`, `withAvg()`, etc. These allow you to load
//! relationship aggregates alongside your models without N+1 queries.
//!
//! ## Example
//!
//! The [`AggregationBuilder`] lets you compose relationship aggregates and
//! execute them against the database:
//!
//! ```rust,no_run
//! use rf_orm::query::aggregations::AggregationBuilder;
//! # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), sea_orm::DbErr> {
//! # mod user {
//! #     use sea_orm::entity::prelude::*;
//! #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
//! #     #[sea_orm(table_name = "users")]
//! #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
//! #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
//! #     impl ActiveModelBehavior for ActiveModel {}
//! # }
//! // Load users with post aggregates
//! let results = AggregationBuilder::new(db)
//!     .add_count("posts")
//!     .add_sum("posts", "views")
//!     .add_avg("posts", "rating")
//!     .execute::<user::Entity>("users", "id")
//!     .await?;
//!
//! for (user_id, aggregates) in results {
//!     println!("User {} has {} posts", user_id, aggregates.get("posts_count").unwrap_or(&0.0));
//! }
//! # Ok(())
//! # }
//! ```

use sea_orm::{
    sea_query::{Alias, Expr, ExprTrait, Func, Query},
    ConnectionTrait, DatabaseConnection, DbErr, EntityTrait, QueryResult,
};
use std::collections::HashMap;

/// Result type for aggregation operations
pub type AggregationResult<T> = Result<T, DbErr>;

/// Types of aggregation operations
#[derive(Debug, Clone, PartialEq)]
pub enum AggregateType {
    /// Count the number of related records
    Count,
    /// Sum a column value across related records
    Sum(String),
    /// Average a column value across related records
    Avg(String),
    /// Minimum value of a column across related records
    Min(String),
    /// Maximum value of a column across related records
    Max(String),
}

// The numeric APIs return f64. Promote integer columns before aggregation
// so drivers agree on the result type for SUM, AVG, MIN and MAX.
fn numeric_expr(kind: &AggregateType) -> Expr {
    let col = || Expr::col(Alias::new(kind.column())).mul(1.0f64);
    match kind {
        AggregateType::Count => Expr::cust("COUNT(*)"),
        AggregateType::Sum(_) => Func::sum(col()).into(),
        AggregateType::Avg(_) => Func::avg(col()).into(),
        AggregateType::Min(_) => Func::min(col()).into(),
        AggregateType::Max(_) => Func::max(col()).into(),
    }
}

async fn load_value(
    db: &DatabaseConnection,
    table: &str,
    kind: AggregateType,
    foreign_key: &str,
    parent_id: i64,
) -> AggregationResult<QueryResult> {
    let query = Query::select()
        .expr_as(numeric_expr(&kind), "rf_value")
        .from(Alias::new(table))
        .and_where(Expr::col(Alias::new(foreign_key)).eq(parent_id))
        .to_owned();
    db.query_one(&query)
        .await?
        .ok_or_else(|| DbErr::Custom("aggregate returned no row".into()))
}

impl AggregateType {
    /// Get the SQL function name for this aggregate type
    pub fn sql_function(&self) -> &str {
        match self {
            AggregateType::Count => "COUNT",
            AggregateType::Sum(_) => "SUM",
            AggregateType::Avg(_) => "AVG",
            AggregateType::Min(_) => "MIN",
            AggregateType::Max(_) => "MAX",
        }
    }

    /// Get the column to aggregate (or "*" for COUNT)
    pub fn column(&self) -> &str {
        match self {
            AggregateType::Count => "*",
            AggregateType::Sum(col)
            | AggregateType::Avg(col)
            | AggregateType::Min(col)
            | AggregateType::Max(col) => col,
        }
    }

    /// Get the alias for this aggregate in the result set
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rf_orm::query::aggregations::AggregateType;
    ///
    /// assert_eq!(AggregateType::Count.alias("posts"), "posts_count");
    /// assert_eq!(
    ///     AggregateType::Sum("views".to_string()).alias("posts"),
    ///     "posts_views_sum"
    /// );
    /// ```
    pub fn alias(&self, relation: &str) -> String {
        match self {
            AggregateType::Count => format!("{}_count", relation),
            AggregateType::Sum(col) => format!("{}_{}_sum", relation, col),
            AggregateType::Avg(col) => format!("{}_{}_avg", relation, col),
            AggregateType::Min(col) => format!("{}_{}_min", relation, col),
            AggregateType::Max(col) => format!("{}_{}_max", relation, col),
        }
    }
}

/// Represents a single aggregate to be loaded
#[derive(Debug, Clone)]
pub struct Aggregate {
    /// The relationship name (e.g., "posts", "comments")
    pub relation: String,
    /// The type of aggregation
    pub aggregate_type: AggregateType,
    /// Optional WHERE clause for filtering the aggregation
    pub where_clause: Option<String>,
}

impl Aggregate {
    /// Create a new COUNT aggregate
    pub fn count(relation: impl Into<String>) -> Self {
        Self {
            relation: relation.into(),
            aggregate_type: AggregateType::Count,
            where_clause: None,
        }
    }

    /// Create a new SUM aggregate
    pub fn sum(relation: impl Into<String>, column: impl Into<String>) -> Self {
        Self {
            relation: relation.into(),
            aggregate_type: AggregateType::Sum(column.into()),
            where_clause: None,
        }
    }

    /// Create a new AVG aggregate
    pub fn avg(relation: impl Into<String>, column: impl Into<String>) -> Self {
        Self {
            relation: relation.into(),
            aggregate_type: AggregateType::Avg(column.into()),
            where_clause: None,
        }
    }

    /// Create a new MIN aggregate
    pub fn min(relation: impl Into<String>, column: impl Into<String>) -> Self {
        Self {
            relation: relation.into(),
            aggregate_type: AggregateType::Min(column.into()),
            where_clause: None,
        }
    }

    /// Create a new MAX aggregate
    pub fn max(relation: impl Into<String>, column: impl Into<String>) -> Self {
        Self {
            relation: relation.into(),
            aggregate_type: AggregateType::Max(column.into()),
            where_clause: None,
        }
    }

    /// Add a WHERE clause to filter the aggregation
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rf_orm::query::aggregations::Aggregate;
    ///
    /// let aggregate = Aggregate::count("posts").with_where("published = true");
    /// ```
    /// This expression is raw SQL for trusted application code only.
    /// Use a typed query filter for request values.
    pub fn with_where(mut self, clause: impl Into<String>) -> Self {
        self.where_clause = Some(clause.into());
        self
    }

    /// Get the alias for this aggregate in the result set
    pub fn alias(&self) -> String {
        self.aggregate_type.alias(&self.relation)
    }

    /// Format a raw SQL expression from trusted table and column names.
    /// The executable builder quotes identifiers independently.
    ///
    /// # Arguments
    ///
    /// * `parent_table` - The parent table name
    /// * `parent_key` - The parent key column
    /// * `relation_table` - The relation table name
    /// * `foreign_key` - The foreign key column in the relation table
    pub fn build_sql(
        &self,
        parent_table: &str,
        parent_key: &str,
        relation_table: &str,
        foreign_key: &str,
    ) -> String {
        let function = self.aggregate_type.sql_function();
        let column = self.aggregate_type.column();

        let mut sql = format!(
            "(SELECT {}({}) FROM {} WHERE {}.{} = {}.{}",
            function, column, relation_table, relation_table, foreign_key, parent_table, parent_key
        );

        // Add WHERE clause if provided
        if let Some(ref where_clause) = self.where_clause {
            sql.push_str(&format!(" AND ({})", where_clause));
        }

        sql.push_str(&format!(") AS {}", self.alias()));

        sql
    }
}

/// Trait for adding aggregate loading to queries
///
/// This trait provides methods for loading relationship aggregates
/// alongside your models.
///
/// # Example
///
/// ```text
/// use rf_orm::query::aggregations::WithAggregates;
///
/// let users = User::query(db)
///     .with_count("posts")
///     .with_sum("posts", "views")
///     .get()
///     .await?;
/// ```
pub trait WithAggregates: Sized {
    /// Add a COUNT aggregate for a relationship
    ///
    /// # Example
    ///
    /// ```text
    /// User::query(db).with_count("posts")
    /// ```
    fn with_count(self, relation: &str) -> Self;

    /// Add a SUM aggregate for a relationship column
    ///
    /// # Example
    ///
    /// ```text
    /// User::query(db).with_sum("posts", "views")
    /// ```
    fn with_sum(self, relation: &str, column: &str) -> Self;

    /// Add an AVG aggregate for a relationship column
    ///
    /// # Example
    ///
    /// ```text
    /// User::query(db).with_avg("posts", "rating")
    /// ```
    fn with_avg(self, relation: &str, column: &str) -> Self;

    /// Add a MIN aggregate for a relationship column
    ///
    /// # Example
    ///
    /// ```text
    /// Product::query(db).with_min("prices", "amount")
    /// ```
    fn with_min(self, relation: &str, column: &str) -> Self;

    /// Add a MAX aggregate for a relationship column
    ///
    /// # Example
    ///
    /// ```text
    /// Product::query(db).with_max("prices", "amount")
    /// ```
    fn with_max(self, relation: &str, column: &str) -> Self;

    /// Add a custom aggregate
    ///
    /// # Example
    ///
    /// ```text
    /// User::query(db).with_aggregate(
    ///     Aggregate::count("posts")
    ///         .with_where("published = true")
    /// )
    /// ```
    fn with_aggregate(self, aggregate: Aggregate) -> Self;
}

/// Builder for creating complex aggregation queries
///
/// This builder allows you to construct queries with multiple aggregates
/// and execute them to get both the models and their aggregate values.
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::query::aggregations::AggregationBuilder;
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), sea_orm::DbErr> {
/// # mod user {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "users")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// let builder = AggregationBuilder::new(db)
///     .add_count("posts")
///     .add_sum("posts", "views")
///     .add_avg("comments", "rating");
///
/// let results = builder.execute::<user::Entity>("users", "id").await?;
/// # Ok(())
/// # }
/// ```
pub struct AggregationBuilder {
    db: DatabaseConnection,
    aggregates: Vec<Aggregate>,
}

impl AggregationBuilder {
    /// Create a new aggregation builder
    pub fn new(db: DatabaseConnection) -> Self {
        Self {
            db,
            aggregates: Vec::new(),
        }
    }

    /// Add a COUNT aggregate
    pub fn add_count(mut self, relation: impl Into<String>) -> Self {
        self.aggregates.push(Aggregate::count(relation));
        self
    }

    /// Add a SUM aggregate
    pub fn add_sum(mut self, relation: impl Into<String>, column: impl Into<String>) -> Self {
        self.aggregates.push(Aggregate::sum(relation, column));
        self
    }

    /// Add an AVG aggregate
    pub fn add_avg(mut self, relation: impl Into<String>, column: impl Into<String>) -> Self {
        self.aggregates.push(Aggregate::avg(relation, column));
        self
    }

    /// Add a MIN aggregate
    pub fn add_min(mut self, relation: impl Into<String>, column: impl Into<String>) -> Self {
        self.aggregates.push(Aggregate::min(relation, column));
        self
    }

    /// Add a MAX aggregate
    pub fn add_max(mut self, relation: impl Into<String>, column: impl Into<String>) -> Self {
        self.aggregates.push(Aggregate::max(relation, column));
        self
    }

    /// Add a custom aggregate
    pub fn add_aggregate(mut self, aggregate: Aggregate) -> Self {
        self.aggregates.push(aggregate);
        self
    }

    /// Execute the aggregation query
    ///
    /// # Arguments
    ///
    /// * `parent_table` - The parent table name
    /// * `parent_key` - The parent key column
    ///
    /// # Returns
    ///
    /// A map of model IDs to their aggregate values
    pub async fn execute<E>(
        &self,
        parent_table: &str,
        parent_key: &str,
    ) -> AggregationResult<HashMap<i64, HashMap<String, f64>>>
    where
        E: EntityTrait,
    {
        if self.aggregates.is_empty() {
            return Ok(HashMap::new());
        }

        let mut query = Query::select();
        let parent_id = Expr::col((Alias::new(parent_table), Alias::new(parent_key)));
        query
            .expr_as(parent_id.clone(), "rf_parent_id")
            .from(Alias::new(parent_table));
        let foreign_key = format!(
            "{}_id",
            parent_table.strip_suffix('s').unwrap_or(parent_table)
        );
        let mut aliases = std::collections::HashSet::new();
        for aggregate in &self.aggregates {
            let alias = aggregate.alias();
            if !aliases.insert(alias.clone()) {
                return Err(DbErr::Custom(format!("duplicate aggregate alias {alias}")));
            }
            let relation = Alias::new(&aggregate.relation);
            let mut subquery = Query::select();
            subquery
                .expr(numeric_expr(&aggregate.aggregate_type))
                .from(relation.clone())
                .and_where(Expr::col((relation, Alias::new(&foreign_key))).eq(parent_id.clone()));
            if let Some(clause) = &aggregate.where_clause {
                // Keep OR inside the parent relation. The clause is trusted SQL.
                subquery.and_where(Expr::cust(format!("({clause})")));
            }
            query.expr_as(Expr::from(subquery), Alias::new(alias));
        }

        let rows = self.db.query_all(&query).await?;
        let mut map = HashMap::with_capacity(rows.len());
        for row in rows {
            let id = row
                .try_get::<i64>("", "rf_parent_id")
                .or_else(|_| row.try_get::<i32>("", "rf_parent_id").map(i64::from))?;
            let mut values = HashMap::with_capacity(self.aggregates.len());
            for aggregate in &self.aggregates {
                let alias = aggregate.alias();
                let value = if aggregate.aggregate_type == AggregateType::Count {
                    row.try_get::<i64>("", &alias)? as f64
                } else {
                    row.try_get::<Option<f64>>("", &alias)?.unwrap_or_default()
                };
                values.insert(alias, value);
            }
            map.insert(id, values);
        }
        Ok(map)
    }

    /// Get a reference to the database connection
    pub fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    /// Get the list of aggregates
    pub fn aggregates(&self) -> &[Aggregate] {
        &self.aggregates
    }
}

/// Helper function to load relationship count
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::query::aggregations::load_count;
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), sea_orm::DbErr> {
/// # let user_id = 1i64;
/// let count = load_count(&db, "posts", "user_id", user_id).await?;
/// println!("User has {} posts", count);
/// # Ok(())
/// # }
/// ```
pub async fn load_count(
    db: &DatabaseConnection,
    table: &str,
    foreign_key: &str,
    parent_id: i64,
) -> AggregationResult<i64> {
    let row = load_value(db, table, AggregateType::Count, foreign_key, parent_id).await?;
    row.try_get("", "rf_value")
}

/// Helper function to load relationship sum
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::query::aggregations::load_sum;
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), sea_orm::DbErr> {
/// # let user_id = 1i64;
/// let total_views = load_sum(&db, "posts", "views", "user_id", user_id).await?;
/// println!("Total views: {}", total_views);
/// # Ok(())
/// # }
/// ```
pub async fn load_sum(
    db: &DatabaseConnection,
    table: &str,
    column: &str,
    foreign_key: &str,
    parent_id: i64,
) -> AggregationResult<f64> {
    let row = load_value(
        db,
        table,
        AggregateType::Sum(column.to_owned()),
        foreign_key,
        parent_id,
    )
    .await?;
    Ok(row
        .try_get::<Option<f64>>("", "rf_value")?
        .unwrap_or_default())
}

/// Helper function to load relationship average
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::query::aggregations::load_avg;
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), sea_orm::DbErr> {
/// # let user_id = 1i64;
/// let avg_rating = load_avg(&db, "posts", "rating", "user_id", user_id).await?;
/// println!("Average rating: {:?}", avg_rating);
/// # Ok(())
/// # }
/// ```
pub async fn load_avg(
    db: &DatabaseConnection,
    table: &str,
    column: &str,
    foreign_key: &str,
    parent_id: i64,
) -> AggregationResult<Option<f64>> {
    let row = load_value(
        db,
        table,
        AggregateType::Avg(column.to_owned()),
        foreign_key,
        parent_id,
    )
    .await?;
    row.try_get("", "rf_value")
}

/// Helper function to load relationship minimum
pub async fn load_min(
    db: &DatabaseConnection,
    table: &str,
    column: &str,
    foreign_key: &str,
    parent_id: i64,
) -> AggregationResult<Option<f64>> {
    let row = load_value(
        db,
        table,
        AggregateType::Min(column.to_owned()),
        foreign_key,
        parent_id,
    )
    .await?;
    row.try_get("", "rf_value")
}

/// Helper function to load relationship maximum
pub async fn load_max(
    db: &DatabaseConnection,
    table: &str,
    column: &str,
    foreign_key: &str,
    parent_id: i64,
) -> AggregationResult<Option<f64>> {
    let row = load_value(
        db,
        table,
        AggregateType::Max(column.to_owned()),
        foreign_key,
        parent_id,
    )
    .await?;
    row.try_get("", "rf_value")
}

#[cfg(test)]
pub(crate) async fn verify_relationships(db: std::sync::Arc<DatabaseConnection>) {
    // Populate a parent without children, a parent with multiple matching
    // children and a separate parent that would leak through an ungrouped OR.
    for sql in [
        "CREATE TEMPORARY TABLE widgets (id INTEGER PRIMARY KEY)",
        "CREATE TEMPORARY TABLE prices (widget_id INTEGER, amount INTEGER)",
        "INSERT INTO widgets VALUES (1),(2),(3)",
        "INSERT INTO prices VALUES (1,10),(1,20),(2,30)",
    ] {
        db.execute_unprepared(sql).await.unwrap();
    }
    let query = AggregationBuilder::new(db.as_ref().clone())
        .add_count("prices")
        .add_sum("prices", "amount")
        .add_avg("prices", "amount")
        .add_min("prices", "amount")
        .add_max("prices", "amount");
    let rows = query
        .execute::<crate::test_entities::Entity>("widgets", "id")
        .await
        .unwrap();
    assert_eq!(rows[&1]["prices_count"], 2.0);
    assert_eq!(rows[&1]["prices_amount_sum"], 30.0);
    assert_eq!(rows[&1]["prices_amount_avg"], 15.0);
    assert_eq!(rows[&1]["prices_amount_min"], 10.0);
    assert_eq!(rows[&1]["prices_amount_max"], 20.0);
    assert_eq!(rows[&3]["prices_count"], 0.0);
    assert_eq!(rows[&3]["prices_amount_sum"], 0.0);
    let filtered = AggregationBuilder::new(db.as_ref().clone())
        .add_aggregate(Aggregate::count("prices").with_where("amount = 20 OR amount = 30"))
        .execute::<crate::test_entities::Entity>("widgets", "id")
        .await
        .unwrap();
    assert_eq!(filtered[&1]["prices_count"], 1.0);
    assert_eq!(filtered[&3]["prices_count"], 0.0);
    assert_eq!(load_count(&db, "prices", "widget_id", 1).await.unwrap(), 2);
    assert_eq!(
        load_sum(&db, "prices", "amount", "widget_id", 1)
            .await
            .unwrap(),
        30.0
    );
    assert_eq!(
        load_sum(&db, "prices", "amount", "widget_id", 3)
            .await
            .unwrap(),
        0.0
    );
    assert_eq!(
        load_avg(&db, "prices", "amount", "widget_id", 1)
            .await
            .unwrap(),
        Some(15.0)
    );
    assert_eq!(
        load_avg(&db, "prices", "amount", "widget_id", 3)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        load_min(&db, "prices", "amount", "widget_id", 1)
            .await
            .unwrap(),
        Some(10.0)
    );
    assert_eq!(
        load_max(&db, "prices", "amount", "widget_id", 1)
            .await
            .unwrap(),
        Some(20.0)
    );
    assert!(load_count(&db, "no such table", "widget_id", 1)
        .await
        .is_err());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_aggregate_type_alias() {
        assert_eq!(AggregateType::Count.alias("posts"), "posts_count");
        assert_eq!(
            AggregateType::Sum("views".to_string()).alias("posts"),
            "posts_views_sum"
        );
        assert_eq!(
            AggregateType::Avg("rating".to_string()).alias("posts"),
            "posts_rating_avg"
        );
    }

    #[test]
    fn test_aggregate_creation() {
        let count = Aggregate::count("posts");
        assert_eq!(count.relation, "posts");
        assert_eq!(count.aggregate_type, AggregateType::Count);

        let sum = Aggregate::sum("posts", "views");
        assert_eq!(sum.relation, "posts");
        assert_eq!(sum.aggregate_type, AggregateType::Sum("views".to_string()));
    }

    #[test]
    fn test_aggregate_with_where() {
        let count = Aggregate::count("posts").with_where("published = true");
        assert_eq!(count.where_clause, Some("published = true".to_string()));
    }

    #[tokio::test]
    async fn sqlite_relationship_aggregates() {
        super::verify_relationships(crate::test_entities::sqlite().await).await;
    }
}
