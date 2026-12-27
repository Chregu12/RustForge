use sea_orm::{
    sea_query::{Expr, ExprTrait, IntoCondition, LockBehavior, LockType, Query, UnionType},
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait, ModelTrait,
    Order, PrimaryKeyToColumn, QueryFilter, QueryOrder, QuerySelect, QueryTrait, Select, Value,
};
mod cursor;
mod expressions;
pub use cursor::{paginate_keyset, KeysetCursor, KeysetOrder, KeysetPage};
use expressions::{comparison, date_part, date_value, identifier, join_clause, order_expr};
use std::sync::Arc;

/// Laravel-like Query Builder for Eloquent-style queries
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::prelude::*;
/// #
/// # mod post {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "posts")]
/// #     pub struct Model {
/// #         #[sea_orm(primary_key)] pub id: i32,
/// #         pub published: bool,
/// #         pub views: i32,
/// #         pub created_at: String,
/// #     }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
/// #     pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # use post::Entity as Post;
/// #
/// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
/// let posts = Post::query(db)
///     .where_eq(post::Column::Published, true)
///     .where_gt(post::Column::Views, 100)
///     .order_by(post::Column::CreatedAt, "desc")
///     .limit(10)
///     .get()
///     .await?;
/// # Ok(())
/// # }
/// ```
pub struct QueryBuilder<E>
where
    E: EntityTrait,
{
    select: Select<E>,
    db: std::sync::Arc<DatabaseConnection>,
    predicates: Option<Condition>,
    having: Option<Condition>,
    skip: u64,
    take: Option<u64>,
}

// Keep a builder's predicates separate from any conditions already applied
// to its Select (e.g. an authorization scope). An OR in the application
// may only expand the predicates inside that scope.
fn combine(slot: &mut Option<Condition>, predicate: impl IntoCondition, disjunction: bool) {
    let added = predicate.into_condition();
    *slot = Some(match slot.take() {
        Some(previous) if disjunction => Condition::any().add(previous).add(added),
        Some(previous) => Condition::all().add(previous).add(added),
        None => added,
    });
}

impl<E> QueryBuilder<E>
where
    E: EntityTrait,
{
    fn batch_size(&self, size: u64, consumed: u64) -> u64 {
        self.take.map_or(size, |limit| {
            std::cmp::min(size, limit.saturating_sub(consumed))
        })
    }

    fn materialize(mut self) -> Self {
        if let Some(predicates) = self.predicates.take() {
            self.select = self.select.filter(predicates);
        }
        if let Some(having) = self.having.take() {
            self.select = self.select.having(having);
        }
        self
    }

    /// Create a new query builder
    pub fn new(db: impl Into<Arc<DatabaseConnection>>) -> Self {
        Self {
            select: E::find(),
            db: db.into(),
            predicates: None,
            having: None,
            skip: 0,
            take: None,
        }
    }

    /// Create query builder from existing Select
    pub fn from_select(select: Select<E>, db: impl Into<Arc<DatabaseConnection>>) -> Self {
        Self {
            select,
            db: db.into(),
            predicates: None,
            having: None,
            skip: 0,
            take: None,
        }
    }

    /// Add a WHERE clause (equals)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub published: bool }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db).where_eq(post::Column::Published, true).get().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_eq<C, V>(mut self, column: C, value: V) -> Self
    where
        C: ColumnTrait,
        V: Into<sea_orm::Value>,
    {
        combine(&mut self.predicates, column.eq(value), false);
        self
    }

    /// Add a WHERE clause (not equals)
    pub fn where_ne<C, V>(mut self, column: C, value: V) -> Self
    where
        C: ColumnTrait,
        V: Into<sea_orm::Value>,
    {
        combine(&mut self.predicates, column.ne(value), false);
        self
    }

    /// Add a WHERE clause (greater than)
    pub fn where_gt<C, V>(mut self, column: C, value: V) -> Self
    where
        C: ColumnTrait,
        V: Into<sea_orm::Value>,
    {
        combine(&mut self.predicates, column.gt(value), false);
        self
    }

    /// Add a WHERE clause (greater than or equal)
    pub fn where_gte<C, V>(mut self, column: C, value: V) -> Self
    where
        C: ColumnTrait,
        V: Into<sea_orm::Value>,
    {
        combine(&mut self.predicates, column.gte(value), false);
        self
    }

    /// Add a WHERE clause (less than)
    pub fn where_lt<C, V>(mut self, column: C, value: V) -> Self
    where
        C: ColumnTrait,
        V: Into<sea_orm::Value>,
    {
        combine(&mut self.predicates, column.lt(value), false);
        self
    }

    /// Add a WHERE clause (less than or equal)
    pub fn where_lte<C, V>(mut self, column: C, value: V) -> Self
    where
        C: ColumnTrait,
        V: Into<sea_orm::Value>,
    {
        combine(&mut self.predicates, column.lte(value), false);
        self
    }

    /// Add a WHERE IN clause
    pub fn where_in<C, V>(mut self, column: C, values: Vec<V>) -> Self
    where
        C: ColumnTrait,
        V: Into<sea_orm::Value>,
    {
        combine(&mut self.predicates, column.is_in(values), false);
        self
    }

    /// Add a WHERE NOT IN clause
    pub fn where_not_in<C, V>(mut self, column: C, values: Vec<V>) -> Self
    where
        C: ColumnTrait,
        V: Into<sea_orm::Value>,
    {
        combine(&mut self.predicates, column.is_not_in(values), false);
        self
    }

    /// Add a WHERE LIKE clause
    pub fn where_like<C>(mut self, column: C, pattern: &str) -> Self
    where
        C: ColumnTrait,
    {
        combine(&mut self.predicates, column.like(pattern), false);
        self
    }

    /// Add a WHERE IS NULL clause
    pub fn where_null<C>(mut self, column: C) -> Self
    where
        C: ColumnTrait,
    {
        combine(&mut self.predicates, column.is_null(), false);
        self
    }

    /// Add a WHERE IS NOT NULL clause
    pub fn where_not_null<C>(mut self, column: C) -> Self
    where
        C: ColumnTrait,
    {
        combine(&mut self.predicates, column.is_not_null(), false);
        self
    }

    /// Add an OR WHERE clause
    pub fn or_where<F>(mut self, f: F) -> Self
    where
        F: FnOnce() -> Condition,
    {
        combine(&mut self.predicates, f(), true);
        self
    }

    /// Add an ORDER BY clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub created_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db).order_by(post::Column::CreatedAt, "desc").get().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn order_by<C>(mut self, column: C, direction: &str) -> Self
    where
        C: ColumnTrait,
    {
        let order = match direction.to_lowercase().as_str() {
            "desc" | "descending" => Order::Desc,
            _ => Order::Asc,
        };

        self.select = self.select.order_by(column, order);
        self
    }

    /// Add an ORDER BY ASC clause
    pub fn order_by_asc<C>(mut self, column: C) -> Self
    where
        C: ColumnTrait,
    {
        self.select = self.select.order_by_asc(column);
        self
    }

    /// Add an ORDER BY DESC clause
    pub fn order_by_desc<C>(mut self, column: C) -> Self
    where
        C: ColumnTrait,
    {
        self.select = self.select.order_by_desc(column);
        self
    }

    /// Add a LIMIT clause
    pub fn limit(mut self, limit: u64) -> Self {
        self.take = Some(limit);
        self.select = self.select.limit(limit);
        self
    }

    /// Add an OFFSET clause
    pub fn offset(mut self, offset: u64) -> Self {
        self.skip = offset;
        self.select = self.select.offset(offset);
        self
    }

    /// Select specific columns
    pub fn select_columns<C>(mut self, columns: Vec<C>) -> Self
    where
        C: ColumnTrait,
    {
        self.select = self.select.select_only().columns(columns);
        self
    }

    /// Get the first result
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let post = Post::query(db).where_eq(post::Column::Id, 1).first().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn first(self) -> Result<Option<E::Model>, sea_orm::DbErr> {
        let (select, db) = self.into_select();
        select.one(db.as_ref()).await
    }

    /// Get all results
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub published: bool }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db).where_eq(post::Column::Published, true).get().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get(self) -> Result<Vec<E::Model>, sea_orm::DbErr> {
        let (select, db) = self.into_select();
        select.all(db.as_ref()).await
    }

    /// Get the underlying Select for advanced usage
    ///
    /// You can use this to access SeaORM's full query API
    pub fn into_select(self) -> (Select<E>, Arc<DatabaseConnection>) {
        let query = self.materialize();
        (query.select, query.db)
    }

    /// Get a reference to the database connection
    pub fn db(&self) -> &DatabaseConnection {
        self.db.as_ref()
    }

    // ===== PHASE 15: Advanced Query Builder Features =====

    // ----- Subquery Support -----

    /// Add a WHERE IN subquery clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # mod user {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "users")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub active: bool }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # use user::Entity as User;
    /// # async fn example(db: DatabaseConnection, db2: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// // Get posts where user_id is in the subquery result
    /// let posts = Post::query(db)
    ///     .where_in_subquery(post::Column::UserId, User::query(db2).where_eq(user::Column::Active, true))
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_in_subquery<C, E2>(mut self, column: C, subquery: QueryBuilder<E2>) -> Self
    where
        C: ColumnTrait,
        E2: EntityTrait,
    {
        let (sub_select, _) = subquery.into_select();
        combine(
            &mut self.predicates,
            column.in_subquery(sub_select.into_query()),
            false,
        );
        self
    }

    /// Add a WHERE NOT IN subquery clause
    pub fn where_not_in_subquery<C, E2>(mut self, column: C, subquery: QueryBuilder<E2>) -> Self
    where
        C: ColumnTrait,
        E2: EntityTrait,
    {
        let (sub_select, _) = subquery.into_select();
        combine(
            &mut self.predicates,
            column.not_in_subquery(sub_select.into_query()),
            false,
        );
        self
    }

    /// Add a WHERE EXISTS subquery clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # mod comment {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "comments")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub post_id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # use comment::Entity as Comment;
    /// # async fn example(db: DatabaseConnection, db2: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// // Get posts that have comments
    /// let posts = Post::query(db)
    ///     .where_exists(
    ///         Comment::query(db2).where_raw("comments.post_id = posts.id")
    ///     )
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_exists<E2>(mut self, subquery: QueryBuilder<E2>) -> Self
    where
        E2: EntityTrait,
    {
        let (sub_select, _) = subquery.into_select();
        combine(
            &mut self.predicates,
            Expr::exists(sub_select.into_query()),
            false,
        );
        self
    }

    /// Add a WHERE NOT EXISTS subquery clause
    pub fn where_not_exists<E2>(mut self, subquery: QueryBuilder<E2>) -> Self
    where
        E2: EntityTrait,
    {
        let (sub_select, _) = subquery.into_select();
        combine(
            &mut self.predicates,
            Expr::exists(sub_select.into_query()).not(),
            false,
        );
        self
    }

    // ----- Union Operations -----

    /// Combine this query with another using UNION
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub published: bool, pub featured: bool }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection, db2: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let published = Post::query(db).where_eq(post::Column::Published, true);
    /// let featured = Post::query(db2).where_eq(post::Column::Featured, true);
    /// let results = published.union(featured).get().await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Both selects run on the first builder's connection as a single statement.
    pub fn union<E2>(self, other: QueryBuilder<E2>) -> Self
    where
        E2: EntityTrait<Model = E::Model>,
    {
        let mut query = self.materialize();
        let (right, _) = other.into_select();
        QueryTrait::query(&mut query.select).union(UnionType::Distinct, right.into_query());
        query
    }

    /// Combine this query with another using UNION ALL (includes duplicates)
    pub fn union_all<E2>(self, other: QueryBuilder<E2>) -> Self
    where
        E2: EntityTrait<Model = E::Model>,
    {
        let mut query = self.materialize();
        let (right, _) = other.into_select();
        QueryTrait::query(&mut query.select).union(UnionType::All, right.into_query());
        query
    }

    // ----- Raw Expressions -----

    /// Add a raw SELECT expression
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub created_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let rows = Post::query(db)
    ///     .select_raw("COUNT(*) as total, DATE(created_at) as date")
    ///     .group_by_raw("DATE(created_at)")
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn select_raw(mut self, raw_sql: &str) -> Self {
        QueryTrait::query(&mut self.select)
            .clear_selects()
            .expr(Expr::cust(raw_sql.to_owned()));
        self
    }

    /// Add a raw WHERE clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub created_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .where_raw("DATE(created_at) = CURDATE()")
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_raw(mut self, raw_sql: &str) -> Self {
        combine(&mut self.predicates, Expr::cust(raw_sql.to_owned()), false);
        self
    }

    /// Add an OR WHERE clause with raw SQL
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub status: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .where_eq(post::Column::Status, "published")
    ///     .or_where_raw("featured = 1 AND views > 1000")
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn or_where_raw(mut self, raw_sql: &str) -> Self {
        let condition = Condition::any().add(Expr::cust(raw_sql.to_owned()));
        combine(&mut self.predicates, condition, true);
        self
    }

    /// Add a raw WHERE clause with bindings
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # use sea_orm::Value;
    /// # mod product {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "products")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub price: i32, pub category: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use product::Entity as Product;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let products = Product::query(db)
    ///     .where_raw_with_bindings("price > ? AND category = ?", vec![
    ///         Value::from(100),
    ///         Value::from("electronics")
    ///     ])
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_raw_with_bindings(mut self, raw_sql: &str, bindings: Vec<Value>) -> Self {
        let expr = Expr::cust_with_values(raw_sql.to_owned(), bindings);
        combine(&mut self.predicates, expr, false);
        self
    }

    /// Add a raw ORDER BY clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub status: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .order_by_raw("FIELD(status, 'published', 'draft', 'archived')")
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn order_by_raw(mut self, raw_sql: &str) -> Self {
        let (expression, direction) = order_expr(raw_sql);
        self.select = self
            .select
            .order_by(Expr::cust(expression.to_owned()), direction);
        self
    }

    /// Add a GROUP BY clause
    pub fn group_by<C>(mut self, column: C) -> Self
    where
        C: ColumnTrait,
    {
        self.select = self.select.group_by(column);
        self
    }

    /// Add a raw GROUP BY clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub created_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let rows = Post::query(db)
    ///     .select_raw("YEAR(created_at) as year, COUNT(*) as count")
    ///     .group_by_raw("YEAR(created_at), MONTH(created_at)")
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn group_by_raw(mut self, raw_sql: &str) -> Self {
        self.select = self.select.group_by(Expr::cust(raw_sql.to_owned()));
        self
    }

    /// Add a raw JOIN clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let rows = Post::query(db)
    ///     .join_raw("INNER JOIN users ON posts.user_id = users.id")
    ///     .select_raw("posts.*, users.name as author_name")
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Accepts one trusted JOIN clause with a table, optional alias and ON condition.
    /// Use [`Self::try_join_raw`] for a recoverable error on unsupported syntax.
    ///
    /// # Panics
    /// Panics if the clause has unsupported syntax.
    pub fn join_raw(self, raw_sql: &str) -> Self {
        self.try_join_raw(raw_sql).expect("invalid raw JOIN clause")
    }

    /// Add a single trusted JOIN clause. Never pass untrusted expressions here.
    pub fn try_join_raw(mut self, raw_sql: &str) -> Result<Self, DbErr> {
        join_clause(QueryTrait::query(&mut self.select), raw_sql)?;
        Ok(self)
    }

    /// Add a HAVING clause
    pub fn having<C>(mut self, column: C) -> Self
    where
        C: ColumnTrait,
    {
        combine(&mut self.having, column.eq(true), false);
        self
    }

    // ----- Aggregate Functions -----

    /// Count all records
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub published: bool }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection, db2: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let total = Post::query(db).count().await?;
    /// let published = Post::query(db2).where_eq(post::Column::Published, true).count().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn count(self) -> Result<u64, DbErr> {
        let (select, db) = self.into_select();
        // Count the result of the complete query, including DISTINCT, grouped
        // expressions and any caller-provided window, without decoding models.
        let statement = Query::select()
            .expr_as(Expr::cust("COUNT(*)"), "num_items")
            .from_subquery(select.into_query(), "rf_count")
            .to_owned();
        let row = db
            .query_one(&statement)
            .await?
            .ok_or_else(|| DbErr::Custom("COUNT returned no row".into()))?;
        let count = row.try_get::<i64>("", "num_items")?;
        u64::try_from(count).map_err(|_| DbErr::Custom("invalid row count".into()))
    }

    /// Sum a column
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub views: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let total_views = Post::query(db).sum("views").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn sum(self, column_name: &str) -> Result<Option<f64>, DbErr> {
        use sea_orm::sea_query::Func;
        self.aggregate(Func::sum(Self::float_column(column_name)))
            .await
    }

    /// Builds a column expression coerced to a floating-point value
    /// (`column * 1.0`). This keeps the aggregate result decodable as `f64`
    /// across backends: SQLite otherwise returns an `INTEGER`-typed value for
    /// `SUM`/`MIN`/`MAX` over integer columns, which strict decoders reject.
    fn float_column(column_name: &str) -> sea_orm::sea_query::SimpleExpr {
        use sea_orm::sea_query::{Alias, Expr};
        Expr::col(Alias::new(column_name)).mul(1.0)
    }

    /// Executes the current query's filters wrapped in the given SQL aggregate
    /// function, returning the scalar result (or `None` when there are no
    /// matching rows / the aggregate is SQL `NULL`).
    async fn aggregate(self, func: sea_orm::sea_query::FunctionCall) -> Result<Option<f64>, DbErr> {
        let (select, db) = self.into_select();
        let result: Option<Option<f64>> = select
            .select_only()
            .expr_as(func, "aggregate")
            .into_tuple::<Option<f64>>()
            .one(db.as_ref())
            .await?;
        Ok(result.flatten())
    }

    /// Average a column
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub rating: f64 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let avg_rating = Post::query(db).avg("rating").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn avg(self, column_name: &str) -> Result<Option<f64>, DbErr> {
        use sea_orm::sea_query::Func;
        self.aggregate(Func::avg(Self::float_column(column_name)))
            .await
    }

    /// Minimum value of a column
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod product {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "products")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub price: f64 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use product::Entity as Product;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let min_price = Product::query(db).min("price").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn min(self, column_name: &str) -> Result<Option<f64>, DbErr> {
        use sea_orm::sea_query::Func;
        self.aggregate(Func::min(Self::float_column(column_name)))
            .await
    }

    /// Maximum value of a column
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod product {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "products")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub price: f64 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use product::Entity as Product;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let max_price = Product::query(db).max("price").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn max(self, column_name: &str) -> Result<Option<f64>, DbErr> {
        use sea_orm::sea_query::Func;
        self.aggregate(Func::max(Self::float_column(column_name)))
            .await
    }

    // ----- Chunking -----

    /// Process large datasets in chunks to avoid memory issues
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn process_post(_post: post::Model) -> Result<(), DbErr> { Ok(()) }
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// Post::query(db)
    ///     .chunk(100, |posts| async {
    ///         for post in posts {
    ///             process_post(post).await?;
    ///         }
    ///         Ok(())
    ///     })
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn chunk<F, Fut>(self, chunk_size: u64, mut callback: F) -> Result<(), DbErr>
    where
        F: FnMut(Vec<E::Model>) -> Fut,
        Fut: std::future::Future<Output = Result<(), DbErr>>,
    {
        let query = self.materialize();
        if chunk_size == 0 {
            return Err(DbErr::Custom("chunk size must be positive".into()));
        }
        let mut consumed = 0;
        loop {
            let size = query.batch_size(chunk_size, consumed);
            if size == 0 {
                break;
            }
            let offset = query
                .skip
                .checked_add(consumed)
                .ok_or_else(|| DbErr::Custom("chunk offset overflow".into()))?;
            let chunk = Self::from_select(query.select.clone(), query.db.clone())
                .limit(size)
                .offset(offset)
                .get()
                .await?;
            let len = chunk.len() as u64;
            if len == 0 {
                break;
            }
            callback(chunk).await?;
            if len < size {
                break;
            }
            consumed += len;
        }
        Ok(())
    }

    /// Process large datasets in chunks using ID-based pagination (safer for updates)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn update_post(_post: post::Model) -> Result<(), DbErr> { Ok(()) }
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// Post::query(db)
    ///     .chunk_by_id(100, |posts| async {
    ///         for post in posts {
    ///             update_post(post).await?;
    ///         }
    ///         Ok(())
    ///     }, post::Column::Id)
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn chunk_by_id<F, Fut, C>(
        self,
        chunk_size: u64,
        mut callback: F,
        id_column: C,
    ) -> Result<(), DbErr>
    where
        F: FnMut(Vec<E::Model>) -> Fut,
        Fut: std::future::Future<Output = Result<(), DbErr>>,
        C: ColumnTrait,
        E: EntityTrait<Column = C>,
    {
        if chunk_size == 0 {
            return Err(DbErr::Custom("chunk size must be positive".into()));
        }
        // Cursor pagination requires one unique, non-null, stable key. The
        // key also determines ordering, including after the caller edits rows.
        let mut query = self.materialize();
        QueryTrait::query(&mut query.select)
            .clear_order_by()
            .reset_offset();
        let mut last_id: Option<Value> = None;
        let mut consumed = 0;
        loop {
            let size = query.batch_size(chunk_size, consumed);
            if size == 0 {
                break;
            }
            let mut page = Self::from_select(query.select.clone(), query.db.clone());
            if let Some(id) = &last_id {
                page = page.where_gt(id_column, id.clone());
            } else if query.skip > 0 {
                page = page.offset(query.skip);
            }
            let rows = page.order_by_asc(id_column).limit(size).get().await?;
            let Some(last) = rows.last() else { break };
            let next = ModelTrait::get(last, id_column);
            if !next.is_some() || last_id.as_ref() == Some(&next) {
                return Err(DbErr::Custom(
                    "chunk cursor is null or did not advance".into(),
                ));
            }
            let len = rows.len() as u64;
            last_id = Some(next);
            callback(rows).await?;
            if len < size {
                break;
            }
            consumed += len;
        }
        Ok(())
    }

    /// Lazy iteration over results (memory efficient)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn process_post(_post: post::Model) -> Result<(), DbErr> { Ok(()) }
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// Post::query(db)
    ///     .lazy(100)
    ///     .for_each(|post| async {
    ///         process_post(post).await?;
    ///         Ok(())
    ///     })
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn lazy(self, chunk_size: u64) -> LazyIterator<E> {
        LazyIterator {
            query_builder: self.materialize(),
            chunk_size,
            consumed: 0,
            current_chunk: Vec::new(),
            current_index: 0,
            exhausted: false,
        }
    }

    // ----- Pessimistic Locking -----

    /// Add a FOR UPDATE lock (exclusive lock)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let post = Post::query(db)
    ///     .lock_for_update()
    ///     .where_eq(post::Column::Id, 1)
    ///     .first()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn lock_for_update(mut self) -> Self {
        self.select = self.select.lock(LockType::Update);
        self
    }

    /// Add a LOCK IN SHARE MODE / FOR SHARE lock (shared lock)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let post = Post::query(db)
    ///     .shared_lock()
    ///     .where_eq(post::Column::Id, 1)
    ///     .first()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn shared_lock(mut self) -> Self {
        self.select = self.select.lock(LockType::Share);
        self
    }

    /// Skip locked rows (SKIP LOCKED)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .lock_for_update()
    ///     .skip_locked()
    ///     .limit(10)
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn skip_locked(mut self) -> Self {
        self.select = self
            .select
            .lock_with_behavior(LockType::Update, LockBehavior::SkipLocked);
        self
    }

    /// Don't wait for locks (NOWAIT)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let post = Post::query(db)
    ///     .lock_for_update()
    ///     .no_wait()
    ///     .where_eq(post::Column::Id, 1)
    ///     .first()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn no_wait(mut self) -> Self {
        self.select = self
            .select
            .lock_with_behavior(LockType::Update, LockBehavior::Nowait);
        self
    }

    // ===== PHASE 19: Complete Laravel Parity - Additional Query Methods =====

    /// Add a WHERE BETWEEN clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub views: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .where_between(post::Column::Views, 100, 1000)
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_between<C, V>(mut self, column: C, min: V, max: V) -> Self
    where
        C: ColumnTrait,
        V: Into<sea_orm::Value> + Clone,
    {
        combine(&mut self.predicates, column.between(min, max), false);
        self
    }

    /// Add a WHERE NOT BETWEEN clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub views: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .where_not_between(post::Column::Views, 0, 10)
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_not_between<C, V>(mut self, column: C, min: V, max: V) -> Self
    where
        C: ColumnTrait,
        V: Into<sea_orm::Value> + Clone,
    {
        combine(&mut self.predicates, column.not_between(min, max), false);
        self
    }

    /// Add a WHERE DATE clause (compares date part only)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub created_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .where_date("created_at", "2024-01-01")
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_date(mut self, column: &str, date: &str) -> Self {
        let expr = date_value(self.db.get_database_backend(), column, "date", date);
        combine(&mut self.predicates, expr, false);
        self
    }

    /// Add a WHERE MONTH clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub created_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .where_month("created_at", 12)
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_month(mut self, column: &str, month: u8) -> Self {
        let expr = date_part(
            self.db.get_database_backend(),
            column,
            "month",
            i32::from(month),
        );
        combine(&mut self.predicates, expr, false);
        self
    }

    /// Add a WHERE DAY clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub created_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .where_day("created_at", 25)
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_day(mut self, column: &str, day: u8) -> Self {
        let expr = date_part(
            self.db.get_database_backend(),
            column,
            "day",
            i32::from(day),
        );
        combine(&mut self.predicates, expr, false);
        self
    }

    /// Add a WHERE YEAR clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub created_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .where_year("created_at", 2024)
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_year(mut self, column: &str, year: i32) -> Self {
        let expr = date_part(self.db.get_database_backend(), column, "year", year);
        combine(&mut self.predicates, expr, false);
        self
    }

    /// Add a WHERE TIME clause (compares time part only)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub created_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .where_time("created_at", "14:30:00")
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_time(mut self, column: &str, time: &str) -> Self {
        let expr = date_value(self.db.get_database_backend(), column, "time", time);
        combine(&mut self.predicates, expr, false);
        self
    }

    /// Add a WHERE column comparison clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub created_at: String, pub updated_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .where_column("updated_at", ">", "created_at")
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn where_column(mut self, col1: &str, op: &str, col2: &str) -> Self {
        let expr = comparison(identifier(col1), op, identifier(col2));
        combine(&mut self.predicates, expr, false);
        self
    }

    /// Add a raw HAVING clause
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let rows = Post::query(db)
    ///     .select_raw("COUNT(*) as count")
    ///     .group_by(post::Column::UserId)
    ///     .having_raw("count > 5")
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn having_raw(mut self, raw_sql: &str) -> Self {
        combine(&mut self.having, Expr::cust(raw_sql.to_owned()), false);
        self
    }

    /// Add an OR HAVING clause with raw SQL
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub category: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let rows = Post::query(db)
    ///     .select_raw("category, COUNT(*) as count")
    ///     .group_by(post::Column::Category)
    ///     .having_raw("count > 10")
    ///     .or_having_raw("category = 'featured'")
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn or_having_raw(mut self, raw_sql: &str) -> Self {
        combine(&mut self.having, Expr::cust(raw_sql.to_owned()), true);
        self
    }

    /// Convenience method - order by latest (DESC)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub created_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .latest(post::Column::CreatedAt)
    ///     .limit(10)
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn latest<C>(self, column: C) -> Self
    where
        C: ColumnTrait,
    {
        self.order_by_desc(column)
    }

    /// Convenience method - order by oldest (ASC)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub created_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .oldest(post::Column::CreatedAt)
    ///     .limit(10)
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn oldest<C>(self, column: C) -> Self
    where
        C: ColumnTrait,
    {
        self.order_by_asc(column)
    }

    /// Conditional query building
    ///
    /// Only applies the callback if condition is true.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub published: bool }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let published_only = true;
    ///
    /// let posts = Post::query(db)
    ///     .when(published_only, |q| q.where_eq(post::Column::Published, true))
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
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

    /// Conditional query building with else clause
    ///
    /// Applies first callback if condition is true, otherwise applies second callback.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub published: bool, pub created_at: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let filter_published = Some(true);
    ///
    /// let posts = Post::query(db)
    ///     .when_else(
    ///         filter_published.is_some(),
    ///         |q| q.where_eq(post::Column::Published, filter_published.unwrap()),
    ///         |q| q.order_by_desc(post::Column::CreatedAt)
    ///     )
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn when_else<F, G>(self, condition: bool, if_callback: F, else_callback: G) -> Self
    where
        F: FnOnce(Self) -> Self,
        G: FnOnce(Self) -> Self,
    {
        if condition {
            if_callback(self)
        } else {
            else_callback(self)
        }
    }

    /// Tap into query for debugging or side effects
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub published: bool }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let posts = Post::query(db)
    ///     .where_eq(post::Column::Published, true)
    ///     .tap(|_q| println!("inspecting query"))
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn tap<F>(self, callback: F) -> Self
    where
        F: FnOnce(&Self),
    {
        callback(&self);
        self
    }

    /// Add a simple lock (alias for lock_for_update)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let post = Post::query(db)
    ///     .lock()
    ///     .first()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn lock(self) -> Self {
        self.lock_for_update()
    }

    /// Get distinct results
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let user_ids = Post::query(db)
    ///     .select_columns(vec![post::Column::UserId])
    ///     .distinct()
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn distinct(mut self) -> Self {
        self.select = self.select.distinct();
        self
    }

    /// Add a HAVING clause with operator
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let rows = Post::query(db)
    ///     .select_raw("COUNT(*) as count")
    ///     .group_by(post::Column::UserId)
    ///     .having_op("count", ">", 5)
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn having_op(mut self, column: &str, op: &str, value: i64) -> Self {
        let expr = comparison(identifier(column), op, Expr::val(value));
        combine(&mut self.having, expr, false);
        self
    }

    /// Find a model by ID
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let post = Post::query(db)
    ///     .find::<post::Column, _>(1)
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn find<C, V>(mut self, id: V) -> Result<Option<E::Model>, sea_orm::DbErr>
    where
        E: EntityTrait<Column = C>,
        C: ColumnTrait,
        V: Into<sea_orm::Value>,
    {
        let mut keys = <E::PrimaryKey as sea_orm::Iterable>::iter();
        let column = keys
            .next()
            .ok_or_else(|| DbErr::Custom("Entity has no primary key".into()))?
            .into_column();
        if keys.next().is_some() {
            return Err(DbErr::Custom(
                "find requires a single-column primary key".into(),
            ));
        }
        self.select = self.select.filter(column.eq(id));
        self.first().await
    }

    /// Find a model by ID or fail
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let post = Post::query(db)
    ///     .find_or_fail::<post::Column, _>(1)
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn find_or_fail<C, V>(self, id: V) -> Result<E::Model, sea_orm::DbErr>
    where
        E: EntityTrait<Column = C>,
        C: ColumnTrait,
        V: Into<sea_orm::Value>,
    {
        self.find::<C, V>(id)
            .await?
            .ok_or_else(|| sea_orm::DbErr::RecordNotFound("Model not found".into()))
    }

    /// Get the first result or fail
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub slug: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let post = Post::query(db)
    ///     .where_eq(post::Column::Slug, "hello-world")
    ///     .first_or_fail()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn first_or_fail(self) -> Result<E::Model, sea_orm::DbErr> {
        self.first()
            .await?
            .ok_or_else(|| sea_orm::DbErr::RecordNotFound("Model not found".into()))
    }

    /// Paginate results
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let page = Post::query(db)
    ///     .paginate(1, 15)
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn paginate(
        mut self,
        page: u64,
        per_page: u64,
    ) -> Result<PaginatedResults<E::Model>, sea_orm::DbErr> {
        let page = std::cmp::max(page, 1);
        let per_page = std::cmp::max(per_page, 1);
        self = self.materialize();
        let mut count_query = Self::from_select(self.select.clone(), self.db.clone());
        QueryTrait::query(&mut count_query.select)
            .reset_limit()
            .reset_offset()
            .clear_order_by();
        let total = count_query.count().await?;

        // Calculate pagination
        let total_pages = total.div_ceil(per_page);
        let offset = page
            .saturating_sub(1)
            .checked_mul(per_page)
            .ok_or_else(|| DbErr::Custom("page offset overflow".into()))?;

        // Get page data
        self = self.limit(per_page).offset(offset);
        let data = self.get().await?;

        let data_len = data.len() as u64;
        let is_empty = data.is_empty();

        Ok(PaginatedResults {
            data,
            current_page: page,
            per_page,
            total,
            total_pages,
            from: if is_empty { 0 } else { offset + 1 },
            to: if is_empty { 0 } else { offset + data_len },
        })
    }

    /// Simple pagination (just prev/next, no count)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let results = Post::query(db)
    ///     .simple_paginate(1, 15)
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn simple_paginate(
        mut self,
        page: u64,
        per_page: u64,
    ) -> Result<Vec<E::Model>, sea_orm::DbErr> {
        let per_page = std::cmp::max(per_page, 1);
        let offset = page
            .saturating_sub(1)
            .checked_mul(per_page)
            .ok_or_else(|| DbErr::Custom("page offset overflow".into()))?;
        self = self.limit(per_page).offset(offset);
        self.get().await
    }

    /// Check if any records exist
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub published: bool }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let has_published = Post::query(db)
    ///     .where_eq(post::Column::Published, true)
    ///     .exists()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn exists(self) -> Result<bool, sea_orm::DbErr> {
        let (select, db) = self.into_select();
        let query = Query::select()
            .expr_as(Expr::exists(select.into_query()), "present")
            .to_owned();
        let row = db
            .query_one(&query)
            .await?
            .ok_or_else(|| DbErr::Custom("EXISTS returned no row".into()))?;
        row.try_get("", "present")
    }

    /// Check if no records exist
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::prelude::*;
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub published: bool }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # use post::Entity as Post;
    /// # async fn example(db: DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// let no_drafts = Post::query(db)
    ///     .where_eq(post::Column::Published, false)
    ///     .doesnt_exist()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn doesnt_exist(self) -> Result<bool, sea_orm::DbErr> {
        let exists = self.exists().await?;
        Ok(!exists)
    }
}

/// Paginated results container
#[derive(Debug, Clone)]
pub struct PaginatedResults<T> {
    pub data: Vec<T>,
    pub current_page: u64,
    pub per_page: u64,
    pub total: u64,
    pub total_pages: u64,
    pub from: u64,
    pub to: u64,
}

impl<T> PaginatedResults<T> {
    /// Check if there's a next page
    pub fn has_more_pages(&self) -> bool {
        self.current_page < self.total_pages
    }

    /// Check if on first page
    pub fn on_first_page(&self) -> bool {
        self.current_page == 1
    }

    /// Check if on last page
    pub fn on_last_page(&self) -> bool {
        self.current_page == self.total_pages
    }

    /// Get next page number
    pub fn next_page(&self) -> Option<u64> {
        if self.has_more_pages() {
            Some(self.current_page + 1)
        } else {
            None
        }
    }

    /// Get previous page number
    pub fn previous_page(&self) -> Option<u64> {
        if self.current_page > 1 {
            Some(self.current_page - 1)
        } else {
            None
        }
    }
}

/// Lazy iterator for memory-efficient result streaming
pub struct LazyIterator<E>
where
    E: EntityTrait,
{
    query_builder: QueryBuilder<E>,
    chunk_size: u64,
    consumed: u64,
    current_chunk: Vec<E::Model>,
    current_index: usize,
    exhausted: bool,
}

impl<E> LazyIterator<E>
where
    E: EntityTrait,
{
    /// Execute a callback for each item
    pub async fn for_each<F, Fut>(mut self, mut callback: F) -> Result<(), DbErr>
    where
        F: FnMut(E::Model) -> Fut,
        Fut: std::future::Future<Output = Result<(), DbErr>>,
    {
        while let Some(item) = self.next().await? {
            callback(item).await?;
        }
        Ok(())
    }

    /// Get the next item
    async fn next(&mut self) -> Result<Option<E::Model>, DbErr> {
        if self.exhausted {
            return Ok(None);
        }
        if self.chunk_size == 0 {
            return Err(DbErr::Custom("chunk size must be positive".into()));
        }
        if self.current_index >= self.current_chunk.len() {
            let query = &self.query_builder;
            let size = query.batch_size(self.chunk_size, self.consumed);
            if size == 0 {
                self.exhausted = true;
                return Ok(None);
            }
            let offset = query
                .skip
                .checked_add(self.consumed)
                .ok_or_else(|| DbErr::Custom("chunk offset overflow".into()))?;
            self.current_chunk = QueryBuilder::from_select(query.select.clone(), query.db.clone())
                .limit(size)
                .offset(offset)
                .get()
                .await?;
            self.current_index = 0;
            if self.current_chunk.is_empty() {
                self.exhausted = true;
                return Ok(None);
            }
        }
        let item = self.current_chunk.get(self.current_index).cloned();
        self.current_index += 1;
        self.consumed += 1;
        Ok(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_paginated_results() {
        let results = PaginatedResults {
            data: vec![1, 2, 3],
            current_page: 2,
            per_page: 10,
            total: 25,
            total_pages: 3,
            from: 11,
            to: 20,
        };

        assert!(results.has_more_pages());
        assert!(!results.on_first_page());
        assert!(!results.on_last_page());
        assert_eq!(results.next_page(), Some(3));
        assert_eq!(results.previous_page(), Some(1));
    }

    #[test]
    fn test_paginated_results_last_page() {
        let results = PaginatedResults {
            data: vec![1, 2, 3],
            current_page: 3,
            per_page: 10,
            total: 25,
            total_pages: 3,
            from: 21,
            to: 25,
        };

        assert!(!results.has_more_pages());
        assert!(!results.on_first_page());
        assert!(results.on_last_page());
        assert_eq!(results.next_page(), None);
        assert_eq!(results.previous_page(), Some(2));
    }

    #[test]
    fn test_paginated_results_first_page() {
        let results = PaginatedResults {
            data: vec![1, 2, 3],
            current_page: 1,
            per_page: 10,
            total: 25,
            total_pages: 3,
            from: 1,
            to: 10,
        };

        assert!(results.has_more_pages());
        assert!(results.on_first_page());
        assert!(!results.on_last_page());
        assert_eq!(results.next_page(), Some(2));
        assert_eq!(results.previous_page(), None);
    }
}
#[cfg(test)]
mod database_tests;
