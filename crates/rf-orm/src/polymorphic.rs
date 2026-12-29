//! # Polymorphic Relations
//!
//! Support for Laravel-style polymorphic relationships in SeaORM.
//!
//! ## Overview
//!
//! Polymorphic relations allow a model to belong to multiple other model types
//! on a single association. This is useful for features like comments, tags, or
//! attachments that can be associated with different types of content.
//!
//! ## Pattern
//!
//! Polymorphic relations use two columns:
//! - `{name}_type`: Stores the model type (e.g., "Post", "Video")
//! - `{name}_id`: Stores the model ID
//!
//! ## Example
//!
//! ```rust,no_run
//! use rf_orm::polymorphic::*;
//! use sea_orm::entity::prelude::*;
//!
//! // Comment can belong to Post or Video
//! mod comment {
//!     use sea_orm::entity::prelude::*;
//!     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
//!     #[sea_orm(table_name = "comments")]
//!     pub struct Model {
//!         #[sea_orm(primary_key)]
//!         pub id: i32,
//!         pub body: String,
//!         pub commentable_type: String, // "Post" or "Video"
//!         pub commentable_id: i32,
//!     }
//!     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
//!     pub enum Relation {}
//!     impl ActiveModelBehavior for ActiveModel {}
//! }
//! mod post {
//!     use sea_orm::entity::prelude::*;
//!     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
//!     #[sea_orm(table_name = "posts")]
//!     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
//!     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
//!     pub enum Relation {}
//!     impl ActiveModelBehavior for ActiveModel {}
//! }
//!
//! // Mark entities as morphable
//! impl Morphable for post::Entity {
//!     fn morph_name() -> &'static str { "Post" }
//! }
//!
//! # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
//! // Load polymorphic relation
//! let comment = comment::Entity::find_by_id(1).one(&db).await?.unwrap();
//! let parent = morph_to::<post::Entity>(&db, &comment.commentable_type, comment.commentable_id as i64).await?;
//! # Ok(())
//! # }
//! ```

use async_trait::async_trait;
use sea_orm::{
    sea_query::{Alias, Expr, ExprTrait, Order},
    ColumnTrait, DatabaseConnection, DbErr, EntityTrait, PrimaryKeyToColumn, QueryFilter,
    QueryOrder, QuerySelect, Select,
};

/// Trait for entities that can be used in polymorphic relations
///
/// Implement this trait to mark an entity as "morphable", meaning it can be
/// referenced by polymorphic relations.
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::polymorphic::Morphable;
/// # mod post {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "posts")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// impl Morphable for post::Entity {
///     fn morph_name() -> &'static str {
///         "Post"
///     }
/// }
/// ```
pub trait Morphable: EntityTrait {
    /// Return the morphable type name
    ///
    /// This is the string stored in the `{name}_type` column.
    fn morph_name() -> &'static str;
}

/// Helper macro to implement Morphable trait
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::morphable;
/// # mod post {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "posts")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # mod video {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "videos")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// morphable!(post::Entity, "Post");
/// morphable!(video::Entity, "Video");
/// ```
#[macro_export]
macro_rules! morphable {
    ($entity:ty, $type:literal) => {
        impl $crate::polymorphic::Morphable for $entity {
            fn morph_name() -> &'static str {
                $type
            }
        }
    };
}

/// Result type for polymorphic relation queries
pub type PolymorphicResult<T> = Result<T, DbErr>;

/// Represents a polymorphic "belongs to" relationship
///
/// This is the inverse of MorphMany/MorphOne. A model with a morph_to
/// relation has `{name}_type` and `{name}_id` columns.
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::polymorphic::{morph_to, Morphable, PolymorphicResult};
/// use sea_orm::DatabaseConnection;
/// # fn main() {}
/// # mod post {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "posts")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # impl Morphable for post::Entity {
/// #     fn morph_name() -> &'static str { "Post" }
/// # }
/// # mod comment {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "comments")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub commentable_type: String, pub commentable_id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// // In the Comment model: load its polymorphic parent (a Post)
/// impl comment::Model {
///     pub async fn commentable(&self, db: &DatabaseConnection)
///         -> PolymorphicResult<Option<post::Model>>
///     {
///         morph_to::<post::Entity>(db, &self.commentable_type, self.commentable_id as i64).await
///     }
/// }
/// ```
#[async_trait]
pub trait MorphTo {
    /// Load the polymorphic parent
    async fn morph_to<E>(
        &self,
        db: &DatabaseConnection,
        relation_name: &str,
    ) -> PolymorphicResult<Option<E::Model>>
    where
        E: Morphable;
}

/// Represents a polymorphic "has many" relationship
///
/// A model has many of another model, where that model can belong to
/// multiple parent types.
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::polymorphic::{morph_many, PolymorphicResult};
/// use sea_orm::DatabaseConnection;
/// # fn main() {}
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
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub commentable_type: String, pub commentable_id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// // In the Post model: load all its comments
/// impl post::Model {
///     pub async fn comments(&self, db: &DatabaseConnection)
///         -> PolymorphicResult<Vec<comment::Model>>
///     {
///         morph_many::<comment::Entity>(db, "Post", self.id as i64, "commentable").await
///     }
/// }
/// ```
#[async_trait]
pub trait MorphMany<E: EntityTrait> {
    /// Load all related models
    async fn morph_many(
        &self,
        db: &DatabaseConnection,
        relation_name: &str,
    ) -> PolymorphicResult<Vec<E::Model>>;
}

/// Represents a polymorphic "has one" relationship
///
/// Similar to MorphMany but returns only one result.
#[async_trait]
pub trait MorphOne<E: EntityTrait> {
    /// Load the related model
    async fn morph_one(
        &self,
        db: &DatabaseConnection,
        relation_name: &str,
    ) -> PolymorphicResult<Option<E::Model>>;
}

/// Represents a polymorphic "many to many" relationship
///
/// Used for features like tagging where tags can be attached to multiple
/// model types (posts, videos, etc).
///
/// Requires a pivot table with:
/// - `tag_id`
/// - `taggable_type`
/// - `taggable_id`
#[async_trait]
pub trait MorphToMany<E: EntityTrait> {
    /// Load all related models through the pivot table
    async fn morph_to_many(
        &self,
        db: &DatabaseConnection,
        pivot_table: &str,
        relation_name: &str,
    ) -> PolymorphicResult<Vec<E::Model>>;
}

/// Helper function to load a morph_to relationship
///
/// # Arguments
///
/// * `db` - Database connection
/// * `morph_type` - The value of the `{name}_type` column
/// * `morph_id` - The value of the `{name}_id` column
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::polymorphic::{morph_to, Morphable};
/// # fn main() {}
/// # mod post {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "posts")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # impl Morphable for post::Entity {
/// #     fn morph_name() -> &'static str { "Post" }
/// # }
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
/// let parent = morph_to::<post::Entity>(&db, "Post", 123).await?;
/// # Ok(())
/// # }
/// ```
pub async fn morph_to<E>(
    db: &DatabaseConnection,
    morph_type: &str,
    morph_id: i64,
) -> PolymorphicResult<Option<E::Model>>
where
    E: Morphable,
{
    if morph_type != E::morph_name() {
        return Ok(None);
    }

    let mut keys = <E::PrimaryKey as sea_orm::Iterable>::iter();
    let key = keys
        .next()
        .ok_or_else(|| DbErr::Custom("missing polymorphic key".into()))?;
    if keys.next().is_some() {
        return Err(DbErr::Custom(
            "a polymorphic ID requires one primary key column".into(),
        ));
    }
    E::find()
        .filter(key.into_column().eq(morph_id))
        .one(db)
        .await
}

/// Helper function to load a morph_many relationship
///
/// # Arguments
///
/// * `db` - Database connection
/// * `parent_type` - The parent model type name
/// * `parent_id` - The parent model ID
/// * `relation_name` - The name of the relation (e.g., "commentable")
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::polymorphic::morph_many;
/// # fn main() {}
/// # mod comment {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "comments")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub commentable_type: String, pub commentable_id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
/// let comments = morph_many::<comment::Entity>(&db, "Post", 123, "commentable").await?;
/// # Ok(())
/// # }
/// ```
pub async fn morph_many<E>(
    db: &DatabaseConnection,
    parent_type: &str,
    parent_id: i64,
    relation_name: &str,
) -> PolymorphicResult<Vec<E::Model>>
where
    E: EntityTrait,
{
    PolymorphicQueryBuilder::new()
        .morph_type(parent_type)
        .morph_id(parent_id)
        .relation_name(relation_name)
        .get::<E>(db)
        .await
}

/// Helper function to load a morph_one relationship
///
/// Similar to morph_many but returns only one result.
pub async fn morph_one<E>(
    db: &DatabaseConnection,
    parent_type: &str,
    parent_id: i64,
    relation_name: &str,
) -> PolymorphicResult<Option<E::Model>>
where
    E: EntityTrait,
{
    PolymorphicQueryBuilder::new()
        .morph_type(parent_type)
        .morph_id(parent_id)
        .relation_name(relation_name)
        .first::<E>(db)
        .await
}

/// Polymorphic relation builder for more complex queries
///
/// Provides a fluent interface for building polymorphic relation queries.
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::polymorphic::PolymorphicQueryBuilder;
/// # fn main() {}
/// # mod comment {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "comments")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub commentable_type: String, pub commentable_id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
/// let comments = PolymorphicQueryBuilder::new()
///     .morph_type("Post")
///     .morph_id(123)
///     .relation_name("commentable")
///     .with_trashed()  // If using soft deletes
///     .order_by("created_at", "desc")
///     .limit(10)
///     .get::<comment::Entity>(&db)
///     .await?;
/// # Ok(())
/// # }
/// ```
#[derive(Default)]
pub struct PolymorphicQueryBuilder {
    morph_type: Option<String>,
    morph_id: Option<i64>,
    relation_name: Option<String>,
    with_trashed: bool,
    order_by: Option<(String, String)>,
    limit: Option<u64>,
}

impl PolymorphicQueryBuilder {
    /// Create a new polymorphic query builder
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the morph type
    pub fn morph_type(mut self, morph_type: impl Into<String>) -> Self {
        self.morph_type = Some(morph_type.into());
        self
    }

    /// Set the morph ID
    pub fn morph_id(mut self, morph_id: i64) -> Self {
        self.morph_id = Some(morph_id);
        self
    }

    /// Set the relation name
    pub fn relation_name(mut self, relation_name: impl Into<String>) -> Self {
        self.relation_name = Some(relation_name.into());
        self
    }

    /// Include soft-deleted records
    pub fn with_trashed(mut self) -> Self {
        self.with_trashed = true;
        self
    }

    /// Add order by clause
    pub fn order_by(mut self, column: impl Into<String>, direction: impl Into<String>) -> Self {
        self.order_by = Some((column.into(), direction.into()));
        self
    }

    /// Add limit clause
    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Execute the query and return results
    pub async fn get<E: EntityTrait>(
        self,
        db: &DatabaseConnection,
    ) -> PolymorphicResult<Vec<E::Model>> {
        self.select::<E>()?.all(db).await
    }

    fn select<E: EntityTrait>(&self) -> PolymorphicResult<Select<E>> {
        let morph_type = self
            .morph_type
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| DbErr::Custom("a polymorphic type is required".into()))?;
        let morph_id = self
            .morph_id
            .ok_or_else(|| DbErr::Custom("a polymorphic ID is required".into()))?;
        let relation = self.relation_name.as_deref().unwrap_or("morphable");
        let mut query = E::find()
            .filter(Expr::col(Alias::new(format!("{relation}_type"))).eq(morph_type))
            .filter(Expr::col(Alias::new(format!("{relation}_id"))).eq(morph_id));
        if !self.with_trashed {
            if let Ok(deleted_at) = "deleted_at".parse::<E::Column>() {
                query = query.filter(deleted_at.is_null());
            }
        }
        if let Some((col, dir)) = &self.order_by {
            let order = if dir.eq_ignore_ascii_case("desc") {
                Order::Desc
            } else {
                Order::Asc
            };
            query = query.order_by(Expr::col(Alias::new(col)), order);
        }
        Ok(query.limit(self.limit))
    }

    /// Execute the query and return at most one related model.
    pub async fn first<E: EntityTrait>(
        self,
        db: &DatabaseConnection,
    ) -> PolymorphicResult<Option<E::Model>> {
        let query = self.select::<E>()?;
        if self.limit == Some(0) {
            return Ok(None);
        }
        query.one(db).await
    }

    /// Count selected relations on the server without loading their data.
    pub async fn count<E: EntityTrait>(self, db: &DatabaseConnection) -> PolymorphicResult<u64> {
        crate::QueryBuilder::from_select(self.select::<E>()?, db.clone())
            .count()
            .await
    }
}

/// Enum representing possible polymorphic parent types
///
/// Use this when you need to work with multiple possible parent types.
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::polymorphic::MorphableType;
/// fn handle_post(_post: String) {}
/// fn handle_video(_video: String) {}
/// let parent: MorphableType<String, String> = MorphableType::Post("p".to_string());
/// match parent {
///     MorphableType::Post(post) => handle_post(post),
///     MorphableType::Video(video) => handle_video(video),
///     MorphableType::Unknown => {},
/// }
/// ```
pub enum MorphableType<P, V> {
    /// First possible type
    Post(P),
    /// Second possible type
    Video(V),
    /// Unknown or unhandled type
    Unknown,
}

impl<P, V> MorphableType<P, V> {
    /// Check if this is a Post
    pub fn is_post(&self) -> bool {
        matches!(self, MorphableType::Post(_))
    }

    /// Check if this is a Video
    pub fn is_video(&self) -> bool {
        matches!(self, MorphableType::Video(_))
    }

    /// Check if this is Unknown
    pub fn is_unknown(&self) -> bool {
        matches!(self, MorphableType::Unknown)
    }

    /// Get the Post if this is a Post
    pub fn as_post(&self) -> Option<&P> {
        if let MorphableType::Post(p) = self {
            Some(p)
        } else {
            None
        }
    }

    /// Get the Video if this is a Video
    pub fn as_video(&self) -> Option<&V> {
        if let MorphableType::Video(v) = self {
            Some(v)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_polymorphic_query_builder() {
        let builder = PolymorphicQueryBuilder::new()
            .morph_type("Post")
            .morph_id(123)
            .relation_name("commentable");

        assert_eq!(builder.morph_type, Some("Post".to_string()));
        assert_eq!(builder.morph_id, Some(123));
    }

    #[test]
    fn test_morphable_type_enum() {
        let post_type: MorphableType<String, i32> = MorphableType::Post("test".to_string());
        assert!(post_type.is_post());
        assert!(!post_type.is_video());
        assert_eq!(post_type.as_post(), Some(&"test".to_string()));
    }

    #[tokio::test]
    async fn polymorphic_queries_respect_type_owner_and_soft_deletion() {
        super::verify_polymorphic(crate::test_entities::sqlite().await).await;
    }
}

#[cfg(test)]
mod notes {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "rf_probe_notes")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub note_key: i32,
        pub notable_type: String,
        pub notable_id: i32,
        pub deleted_at: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
    crate::morphable!(Entity, "Note");
}

#[cfg(test)]
pub(crate) async fn verify_polymorphic(db: std::sync::Arc<DatabaseConnection>) {
    use notes::Entity as Note;
    use sea_orm::ConnectionTrait;

    db.execute_unprepared("CREATE TEMPORARY TABLE rf_probe_notes (
        note_key INTEGER PRIMARY KEY, notable_type TEXT NOT NULL, notable_id INTEGER NOT NULL, deleted_at TEXT
    )").await.unwrap();
    db.execute_unprepared(
        "INSERT INTO rf_probe_notes VALUES
        (1, 'Post', 1, NULL), (2, 'Post', 1, '2025-02-03'), (3, 'Post', 2, NULL),
        (4, 'Video', 1, NULL), (5, 'Post', 1, NULL)",
    )
    .await
    .unwrap();
    let rows = morph_many::<Note>(&db, "Post", 1, "notable").await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| matches!(row.note_key, 1 | 5)));
    assert!(morph_one::<Note>(&db, "Post", 3, "notable")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        morph_to::<Note>(&db, "Note", 4)
            .await
            .unwrap()
            .unwrap()
            .notable_type,
        "Video"
    );
    assert!(morph_to::<Note>(&db, "Other", 4).await.unwrap().is_none());
    let query = || {
        PolymorphicQueryBuilder::new()
            .morph_type("Post")
            .morph_id(1)
            .relation_name("notable")
    };
    assert_eq!(
        query()
            .order_by("note_key", "desc")
            .first::<Note>(&db)
            .await
            .unwrap()
            .unwrap()
            .note_key,
        5
    );
    assert_eq!(query().with_trashed().count::<Note>(&db).await.unwrap(), 3);
    assert_eq!(query().limit(1).count::<Note>(&db).await.unwrap(), 1);
    assert!(PolymorphicQueryBuilder::new()
        .get::<Note>(&db)
        .await
        .is_err());
}
