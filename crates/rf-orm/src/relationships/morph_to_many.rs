//! # MorphToMany (Polymorphic Many-to-Many Relationships)
//!
//! Support for Laravel-style polymorphic many-to-many relationships, allowing
//! a model to belong to multiple other model types through a pivot table.
//!
//! ## Overview
//!
//! Polymorphic many-to-many relationships are useful for features like:
//! - Tag systems where Posts, Videos, and Articles can all be tagged
//! - Like systems where users can like different content types
//! - Comment systems where comments can be attached to various models
//!
//! ## Pattern
//!
//! The pivot table stores:
//! - `{related}_id` - The ID of the related model (e.g., tag_id)
//! - `{name}_type` - The type of the parent model (e.g., "Post", "Video")
//! - `{name}_id` - The ID of the parent model
//!
//! ## Database Schema Example
//!
//! ```sql
//! -- Tags table
//! CREATE TABLE tags (
//!     id BIGINT PRIMARY KEY,
//!     name VARCHAR(255)
//! );
//!
//! -- Taggables pivot table
//! CREATE TABLE taggables (
//!     tag_id BIGINT,
//!     taggable_type VARCHAR(255),  -- "Post", "Video", etc.
//!     taggable_id BIGINT,
//!     created_at TIMESTAMP,
//!     FOREIGN KEY (tag_id) REFERENCES tags(id)
//! );
//! ```
//!
//! ## Example
//!
//! ```rust,no_run
//! use rf_orm::relationships::morph_to_many::{morph_to_many, attach_morph, MorphToManyResult};
//! use sea_orm::DatabaseConnection;
//! # fn main() {}
//! # mod post {
//! #     use sea_orm::entity::prelude::*;
//! #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
//! #     #[sea_orm(table_name = "posts")]
//! #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
//! #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
//! #     impl ActiveModelBehavior for ActiveModel {}
//! # }
//! # mod tag {
//! #     use sea_orm::entity::prelude::*;
//! #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
//! #     #[sea_orm(table_name = "tags")]
//! #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub name: String }
//! #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
//! #     impl ActiveModelBehavior for ActiveModel {}
//! # }
//! // In the Post model implementation
//! impl post::Model {
//!     pub async fn tags(&self, db: &DatabaseConnection) -> MorphToManyResult<Vec<tag::Model>> {
//!         morph_to_many::<tag::Entity>(
//!             db,
//!             "Post",
//!             self.id as i64,
//!             "taggables",
//!             "taggable",
//!         ).await
//!     }
//!
//!     pub async fn attach_tag(&self, db: &DatabaseConnection, tag_id: i64) -> MorphToManyResult<()> {
//!         attach_morph(
//!             db,
//!             "Post",
//!             self.id as i64,
//!             "taggables",
//!             "taggable",
//!             "tag_id",
//!             tag_id,
//!         ).await
//!     }
//! }
//! ```

use super::basic::{count_relationship, single_primary_key, RelationshipQueryOptions};
use async_trait::async_trait;
use sea_orm::{
    sea_query::{Condition, DynIden, Expr, ExprTrait, IntoTableRef, Query, TableRef},
    ConnectionTrait, DatabaseConnection, DbBackend, DbErr, EntityTrait, IdenStatic, QuerySelect,
    Select, TransactionTrait,
};
use std::collections::HashSet;

/// Result type for MorphToMany operations
pub type MorphToManyResult<T> = Result<T, DbErr>;

/// Trait for models that can have polymorphic many-to-many relationships
///
/// This trait defines the methods available for polymorphic many-to-many
/// relationships, including attaching, detaching, and syncing related models.
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::relationships::morph_to_many::{MorphToMany, MorphToManyResult};
/// use sea_orm::{DatabaseConnection, EntityTrait};
/// # mod tag {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "tags")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {} }
/// // A model implementing `MorphToMany<tag::Entity>` can load its tags:
/// async fn load_tags<M>(model: &M, db: &DatabaseConnection)
///     -> MorphToManyResult<Vec<tag::Model>>
/// where
///     M: MorphToMany<tag::Entity>,
/// {
///     model.morph_to_many(db, "taggables", "taggable").await
/// }
/// ```
#[async_trait]
pub trait MorphToMany<T: EntityTrait>: Sized {
    /// Load all related models through the polymorphic pivot table
    ///
    /// # Arguments
    ///
    /// * `db` - Database connection
    /// * `pivot_table` - Name of the pivot table (e.g., "taggables")
    /// * `morph_name` - Prefix for morph columns (e.g., "taggable")
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rf_orm::relationships::morph_to_many::{MorphToMany, MorphToManyResult};
    /// use sea_orm::DatabaseConnection;
    /// # mod tag {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "tags")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {} }
    /// async fn run<M: MorphToMany<tag::Entity>>(post: &M, db: &DatabaseConnection)
    ///     -> MorphToManyResult<Vec<tag::Model>>
    /// {
    ///     post.morph_to_many(db, "taggables", "taggable").await
    /// }
    /// ```
    async fn morph_to_many(
        &self,
        db: &DatabaseConnection,
        pivot_table: &str,
        morph_name: &str,
    ) -> MorphToManyResult<Vec<T::Model>>;

    /// Attach a related model through the pivot table
    ///
    /// # Arguments
    ///
    /// * `db` - Database connection
    /// * `pivot_table` - Name of the pivot table
    /// * `morph_name` - Prefix for morph columns
    /// * `related_id` - ID of the model to attach
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rf_orm::relationships::morph_to_many::{MorphToMany, MorphToManyResult};
    /// use sea_orm::DatabaseConnection;
    /// # mod tag {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "tags")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {} }
    /// async fn run<M: MorphToMany<tag::Entity>>(post: &M, db: &DatabaseConnection, tag_id: i64)
    ///     -> MorphToManyResult<()>
    /// {
    ///     post.attach_morph(db, "taggables", "taggable", tag_id).await
    /// }
    /// ```
    async fn attach_morph(
        &self,
        db: &DatabaseConnection,
        pivot_table: &str,
        morph_name: &str,
        related_id: i64,
    ) -> MorphToManyResult<()>;

    /// Detach a related model from the pivot table
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rf_orm::relationships::morph_to_many::{MorphToMany, MorphToManyResult};
    /// use sea_orm::DatabaseConnection;
    /// # mod tag {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "tags")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {} }
    /// async fn run<M: MorphToMany<tag::Entity>>(post: &M, db: &DatabaseConnection, tag_id: i64)
    ///     -> MorphToManyResult<()>
    /// {
    ///     post.detach_morph(db, "taggables", "taggable", tag_id).await
    /// }
    /// ```
    async fn detach_morph(
        &self,
        db: &DatabaseConnection,
        pivot_table: &str,
        morph_name: &str,
        related_id: i64,
    ) -> MorphToManyResult<()>;

    /// Sync related models (detach all and attach new ones)
    ///
    /// # Arguments
    ///
    /// * `db` - Database connection
    /// * `pivot_table` - Name of the pivot table
    /// * `morph_name` - Prefix for morph columns
    /// * `related_ids` - IDs of models to sync
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rf_orm::relationships::morph_to_many::{MorphToMany, MorphToManyResult};
    /// use sea_orm::DatabaseConnection;
    /// # mod tag {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "tags")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {} }
    /// async fn run<M: MorphToMany<tag::Entity>>(post: &M, db: &DatabaseConnection)
    ///     -> MorphToManyResult<()>
    /// {
    ///     post.sync_morph(db, "taggables", "taggable", &[1, 2, 3]).await
    /// }
    /// ```
    async fn sync_morph(
        &self,
        db: &DatabaseConnection,
        pivot_table: &str,
        morph_name: &str,
        related_ids: &[i64],
    ) -> MorphToManyResult<()>;

    /// Toggle a related model (attach if not attached, detach if attached)
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rf_orm::relationships::morph_to_many::{MorphToMany, MorphToManyResult};
    /// use sea_orm::DatabaseConnection;
    /// # mod tag {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "tags")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {} }
    /// async fn run<M: MorphToMany<tag::Entity>>(post: &M, db: &DatabaseConnection, tag_id: i64)
    ///     -> MorphToManyResult<bool>
    /// {
    ///     post.toggle_morph(db, "taggables", "taggable", tag_id).await
    /// }
    /// ```
    async fn toggle_morph(
        &self,
        db: &DatabaseConnection,
        pivot_table: &str,
        morph_name: &str,
        related_id: i64,
    ) -> MorphToManyResult<bool>;
}

/// Load all related models through a polymorphic pivot table
///
/// # Arguments
///
/// * `db` - Database connection
/// * `morph_type` - The type name of the parent model (e.g., "Post")
/// * `morph_id` - The ID of the parent model
/// * `pivot_table` - Name of the pivot table (e.g., "taggables")
/// * `morph_name` - Prefix for morph columns (e.g., "taggable")
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::relationships::morph_to_many::morph_to_many;
/// # fn main() {}
/// # mod tag {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "tags")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub name: String }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
/// # let post_id = 1i64;
/// // Get all tags for a post
/// let tags = morph_to_many::<tag::Entity>(
///     &db,
///     "Post",
///     post_id,
///     "taggables",
///     "taggable",
/// ).await?;
/// # Ok(())
/// # }
/// ```
pub async fn morph_to_many<T>(
    db: &DatabaseConnection,
    morph_type: &str,
    morph_id: i64,
    pivot_table: &str,
    morph_name: &str,
) -> MorphToManyResult<Vec<T::Model>>
where
    T: EntityTrait,
{
    MorphToManyBuilder::<T>::new(db.clone(), morph_type, morph_id, pivot_table, morph_name)
        .get()
        .await
}

/// Attach a related model through a polymorphic pivot table
///
/// # Arguments
///
/// * `db` - Database connection
/// * `morph_type` - The type name of the parent model
/// * `morph_id` - The ID of the parent model
/// * `pivot_table` - Name of the pivot table
/// * `morph_name` - Prefix for morph columns
/// * `related_key` - Column name for the related ID
/// * `related_id` - ID of the model to attach
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::relationships::morph_to_many::attach_morph;
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
/// # let (post_id, tag_id) = (1i64, 2i64);
/// attach_morph(
///     &db,
///     "Post",
///     post_id,
///     "taggables",
///     "taggable",
///     "tag_id",
///     tag_id,
/// ).await?;
/// # Ok(())
/// # }
/// ```
pub async fn attach_morph(
    db: &DatabaseConnection,
    morph_type: &str,
    morph_id: i64,
    pivot_table: &str,
    morph_name: &str,
    related_key: &str,
    related_id: i64,
) -> MorphToManyResult<()> {
    let pivot = MorphPivot::new(pivot_table, morph_name, morph_type, morph_id, related_key);
    if !pivot.contains(db, related_id).await? {
        pivot.insert(db, related_id).await?;
    }
    Ok(())
}

/// Detach a related model from a polymorphic pivot table
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::relationships::morph_to_many::detach_morph;
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
/// # let (post_id, tag_id) = (1i64, 2i64);
/// detach_morph(
///     &db,
///     "Post",
///     post_id,
///     "taggables",
///     "taggable",
///     "tag_id",
///     tag_id,
/// ).await?;
/// # Ok(())
/// # }
/// ```
pub async fn detach_morph(
    db: &DatabaseConnection,
    morph_type: &str,
    morph_id: i64,
    pivot_table: &str,
    morph_name: &str,
    related_key: &str,
    related_id: i64,
) -> MorphToManyResult<()> {
    let pivot = MorphPivot::new(pivot_table, morph_name, morph_type, morph_id, related_key);
    pivot.delete(db, related_id).await?;
    Ok(())
}

/// Atomically replace related IDs while preserving retained pivot rows.
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::relationships::morph_to_many::sync_morph;
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
/// # let post_id = 1i64;
/// // Replace all tags with new ones
/// sync_morph(
///     &db,
///     "Post",
///     post_id,
///     "taggables",
///     "taggable",
///     "tag_id",
///     &[1, 2, 3],
/// ).await?;
/// # Ok(())
/// # }
/// ```
pub async fn sync_morph(
    db: &DatabaseConnection,
    morph_type: &str,
    morph_id: i64,
    pivot_table: &str,
    morph_name: &str,
    related_key: &str,
    related_ids: &[i64],
) -> MorphToManyResult<()> {
    let pivot = MorphPivot::new(pivot_table, morph_name, morph_type, morph_id, related_key);
    let transaction = db.begin().await?;
    let requested: HashSet<_> = related_ids.iter().copied().collect();
    let mut existing = pivot.related_ids(&transaction).await?;
    for id in existing.difference(&requested) {
        pivot.delete(&transaction, *id).await?;
    }
    for &id in related_ids {
        if existing.insert(id) {
            pivot.insert(&transaction, id).await?;
        }
    }
    transaction.commit().await
}

/// Toggle a related model (attach if not exists, detach if exists)
///
/// Returns `true` if attached, `false` if detached
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::relationships::morph_to_many::toggle_morph;
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
/// # let (post_id, tag_id) = (1i64, 2i64);
/// let attached = toggle_morph(
///     &db,
///     "Post",
///     post_id,
///     "taggables",
///     "taggable",
///     "tag_id",
///     tag_id,
/// ).await?;
///
/// if attached {
///     println!("Tag attached");
/// } else {
///     println!("Tag detached");
/// }
/// # Ok(())
/// # }
/// ```
pub async fn toggle_morph(
    db: &DatabaseConnection,
    morph_type: &str,
    morph_id: i64,
    pivot_table: &str,
    morph_name: &str,
    related_key: &str,
    related_id: i64,
) -> MorphToManyResult<bool> {
    let pivot = MorphPivot::new(pivot_table, morph_name, morph_type, morph_id, related_key);
    let transaction = db.begin().await?;
    let attached = pivot.delete(&transaction, related_id).await? == 0;
    if attached {
        pivot.insert(&transaction, related_id).await?;
    }
    transaction.commit().await?;
    Ok(attached)
}

struct MorphPivot<'a> {
    table: TableRef,
    table_name: DynIden,
    type_column: DynIden,
    id_column: DynIden,
    parent_type: &'a str,
    parent_id: i64,
    related_key: DynIden,
}

impl<'a> MorphPivot<'a> {
    fn new(
        table: &str,
        name: &str,
        parent_type: &'a str,
        parent_id: i64,
        related_key: &str,
    ) -> Self {
        let (table, table_name) = match table.rsplit_once('.') {
            Some((schema, name)) => (
                (schema.to_owned(), name.to_owned()).into_table_ref(),
                name.to_owned(),
            ),
            None => (table.to_owned().into_table_ref(), table.to_owned()),
        };
        Self {
            table,
            table_name: table_name.into(),
            type_column: format!("{name}_type").into(),
            id_column: format!("{name}_id").into(),
            parent_type,
            parent_id,
            related_key: related_key.to_owned().into(),
        }
    }

    fn parent_condition(&self) -> Condition {
        Condition::all()
            .add(
                Expr::col((self.table_name.clone(), self.type_column.clone())).eq(self.parent_type),
            )
            .add(Expr::col((self.table_name.clone(), self.id_column.clone())).eq(self.parent_id))
    }

    async fn related_ids(&self, db: &impl ConnectionTrait) -> MorphToManyResult<HashSet<i64>> {
        let integer_type = match db.get_database_backend() {
            DbBackend::MySql => "SIGNED",
            _ => "BIGINT",
        };
        let query = Query::select()
            .expr_as(
                Expr::col(self.related_key.clone()).cast_as(integer_type),
                "related_id",
            )
            .from(self.table.clone())
            .cond_where(self.parent_condition())
            .to_owned();
        db.query_all(&query)
            .await?
            .into_iter()
            .map(|row| row.try_get::<i64>("", "related_id"))
            .collect()
    }

    async fn contains(
        &self,
        db: &impl ConnectionTrait,
        related_id: i64,
    ) -> MorphToManyResult<bool> {
        let query = Query::select()
            .expr(Expr::val(1))
            .from(self.table.clone())
            .cond_where(self.parent_condition())
            .and_where(Expr::col(self.related_key.clone()).eq(related_id))
            .limit(1)
            .to_owned();
        Ok(db.query_one(&query).await?.is_some())
    }

    async fn insert(&self, db: &impl ConnectionTrait, related_id: i64) -> MorphToManyResult<()> {
        let query = Query::insert()
            .into_table(self.table.clone())
            .columns([
                self.related_key.clone(),
                self.type_column.clone(),
                self.id_column.clone(),
                "created_at".into(),
            ])
            .values([
                Expr::val(related_id),
                Expr::val(self.parent_type),
                Expr::val(self.parent_id),
                Expr::cust("CURRENT_TIMESTAMP"),
            ])
            .map_err(|error| DbErr::Custom(error.to_string()))?
            .to_owned();
        db.execute(&query).await?;
        Ok(())
    }

    async fn delete(&self, db: &impl ConnectionTrait, related_id: i64) -> MorphToManyResult<u64> {
        let query = Query::delete()
            .from_table(self.table.clone())
            .cond_where(self.parent_condition())
            .and_where(Expr::col(self.related_key.clone()).eq(related_id))
            .to_owned();
        db.execute(&query)
            .await
            .map(|result| result.rows_affected())
    }
}

/// Query builder for polymorphic many-to-many relationships
///
/// Provides a fluent interface for building complex morph-to-many queries.
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::relationships::morph_to_many::MorphToManyBuilder;
/// # fn main() {}
/// # mod tag {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "tags")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub name: String }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
/// # let post_id = 1i64;
/// let tags = MorphToManyBuilder::<tag::Entity>::new(
///     db,
///     "Post",
///     post_id,
///     "taggables",
///     "taggable",
/// )
/// .where_raw("tags.status = 'active'")
/// .order_by("tags.name", "asc")
/// .limit(10)
/// .get()
/// .await?;
/// # Ok(())
/// # }
/// ```
pub struct MorphToManyBuilder<T>
where
    T: EntityTrait,
{
    db: DatabaseConnection,
    morph_type: String,
    morph_id: i64,
    pivot_table: String,
    morph_name: String,
    options: RelationshipQueryOptions,
    _phantom: std::marker::PhantomData<T>,
}

impl<T> MorphToManyBuilder<T>
where
    T: EntityTrait,
{
    /// Create a new morph-to-many query builder
    pub fn new(
        db: DatabaseConnection,
        morph_type: &str,
        morph_id: i64,
        pivot_table: &str,
        morph_name: &str,
    ) -> Self {
        Self {
            db,
            morph_type: morph_type.to_string(),
            morph_id,
            pivot_table: pivot_table.to_string(),
            morph_name: morph_name.to_string(),
            options: RelationshipQueryOptions::default(),
            _phantom: std::marker::PhantomData,
        }
    }

    /// Add a trusted SQL predicate inside the current relationship scope.
    pub fn where_raw(mut self, clause: &str) -> Self {
        self.options.where_clauses.push(clause.to_string());
        self
    }

    /// Order by a column name with an ascending or descending direction.
    pub fn order_by(mut self, column: &str, direction: &str) -> Self {
        self.options.order_by = Some((column.to_string(), direction.to_string()));
        self
    }

    /// Add a LIMIT clause
    pub fn limit(mut self, limit: u64) -> Self {
        self.options.limit = Some(limit);
        self
    }

    /// Add an OFFSET clause
    pub fn offset(mut self, offset: u64) -> Self {
        self.options.offset = Some(offset);
        self
    }

    /// Execute the query and return all results
    pub async fn get(self) -> MorphToManyResult<Vec<T::Model>> {
        self.select()?.all(&self.db).await
    }

    fn select(&self) -> MorphToManyResult<Select<T>> {
        let entity = T::default();
        let table = entity.table_name();
        let related_key = format!("{}_id", table.trim_end_matches('s'));
        let pivot = MorphPivot::new(
            &self.pivot_table,
            &self.morph_name,
            &self.morph_type,
            self.morph_id,
            &related_key,
        );
        let primary_key = single_primary_key::<T>()?;
        let mut select = T::find();
        let query = QuerySelect::query(&mut select);
        query
            .inner_join(
                pivot.table.clone(),
                Expr::col((table, primary_key.as_str()))
                    .equals((pivot.table_name.clone(), pivot.related_key.clone())),
            )
            .cond_where(pivot.parent_condition());
        self.options.apply(query, self.db.get_database_backend())?;
        Ok(select)
    }

    /// Execute the query and return the first result
    pub async fn first(self) -> MorphToManyResult<Option<T::Model>> {
        if self.options.limit == Some(0) {
            return Ok(None);
        }
        self.select()?.one(&self.db).await
    }

    /// Count the number of results
    pub async fn count(self) -> MorphToManyResult<u64> {
        count_relationship(self.select()?, &self.db).await
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::Statement;

    use super::{
        super::basic::test_fixture::{database, tag},
        *,
    };

    fn builder(db: &DatabaseConnection) -> MorphToManyBuilder<tag::Entity> {
        MorphToManyBuilder::new(db.clone(), "Post", 1, "taggables", "taggable")
    }

    async fn related_ids(db: &DatabaseConnection, kind: &str, id: i64) -> Vec<i32> {
        let mut keys: Vec<_> = morph_to_many::<tag::Entity>(db, kind, id, "taggables", "taggable")
            .await
            .unwrap()
            .into_iter()
            .map(|tag| tag.tag_key)
            .collect();
        keys.sort_unstable();
        keys
    }

    fn qualified_table(db: &DatabaseConnection) -> &'static str {
        match db.get_database_backend() {
            sea_orm::DbBackend::Postgres => "pg_temp.taggables",
            _ => "temp.taggables",
        }
    }

    #[tokio::test]
    async fn builder_filters_and_paginates_within_the_polymorphic_parent() {
        let db = database().await;
        let visible = builder(&db).where_raw("tags.active = TRUE OR tags.name = 'beta'");
        assert_eq!(visible.count().await.unwrap(), 3);
        let qualified = MorphToManyBuilder::<tag::Entity>::new(
            db.clone(),
            "Post",
            1,
            qualified_table(&db),
            "taggable",
        );
        assert_eq!(qualified.count().await.unwrap(), 3);
        let tags = builder(&db)
            .order_by("tags.name", "desc")
            .offset(1)
            .get()
            .await
            .unwrap();
        assert_eq!(
            tags.iter().map(|tag| tag.tag_key).collect::<Vec<_>>(),
            [20, 11]
        );
        let first = builder(&db)
            .order_by("tags.name", "asc")
            .offset(1)
            .first()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.tag_key, 20);
        assert!(builder(&db).limit(0).first().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn mutations_are_scoped_and_failed_sync_keeps_the_original_pivot_rows() {
        let db = database().await;
        let attach = || attach_morph(&db, "Post", 1, "taggables", "taggable", "tag_id", 40);
        assert_eq!(related_ids(&db, "Post", 1).await, [11, 20, 31]);
        attach().await.unwrap();
        attach().await.unwrap();
        assert_eq!(related_ids(&db, "Post", 1).await, [11, 20, 31, 40]);
        assert!(
            !toggle_morph(&db, "Post", 1, "taggables", "taggable", "tag_id", 40)
                .await
                .unwrap()
        );
        assert!(
            toggle_morph(&db, "Post", 1, "taggables", "taggable", "tag_id", 40)
                .await
                .unwrap()
        );
        detach_morph(&db, "Post", 1, "taggables", "taggable", "tag_id", 40)
            .await
            .unwrap();

        let sync = |ids| {
            sync_morph(
                &db,
                "Post",
                1,
                qualified_table(&db),
                "taggable",
                "tag_id",
                ids,
            )
        };
        assert!(sync(&[40, 999]).await.is_err());
        assert_eq!(related_ids(&db, "Post", 1).await, [11, 20, 31]);
        sync(&[11, 40, 40]).await.unwrap();
        assert_eq!(related_ids(&db, "Post", 1).await, [11, 40]);
        assert_eq!(related_ids(&db, "Post", 2).await, [40]);
        assert_eq!(related_ids(&db, "Video", 1).await, [40]);
        let retained = db.query_one_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT created_at FROM taggables WHERE taggable_type = 'Post' AND taggable_id = 1 AND tag_id = 11",
        )).await.unwrap().unwrap();
        assert_eq!(
            retained.try_get::<String>("", "created_at").unwrap(),
            "initial"
        );
        sync(&[]).await.unwrap();
        assert!(related_ids(&db, "Post", 1).await.is_empty());
    }
}
