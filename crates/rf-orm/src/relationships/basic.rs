use async_trait::async_trait;
use sea_orm::{
    sea_query::{Expr, IntoColumnRef, Order, Query, SelectStatement},
    ConnectionTrait, DatabaseConnection, DbBackend, DbErr, EntityTrait, Iterable, LoaderTrait,
    ModelTrait, PrimaryKeyToColumn, QueryTrait, Related, Select,
};

/// Simplified Relationship helpers for Laravel-like syntax
///
/// Note: SeaORM already has a powerful relationship system.
/// These helpers provide Laravel-style convenience methods.
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::relationships::RelationshipHelpers;
/// # fn main() {}
/// # mod user {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "users")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub name: String }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # mod post {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "posts")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter)] pub enum Relation { User }
/// #     impl RelationTrait for Relation {
/// #         fn def(&self) -> RelationDef {
/// #             Entity::belongs_to(super::user::Entity)
/// #                 .from(Column::UserId).to(super::user::Column::Id).into()
/// #         }
/// #     }
/// #     impl Related<super::user::Entity> for Entity {
/// #         fn to() -> RelationDef { Relation::User.def() }
/// #     }
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
/// # use sea_orm::EntityTrait;
/// let post = post::Entity::find_by_id(1).one(&db).await?.unwrap();
/// // Use Laravel-style helpers
/// let user = post.load_belongs_to::<user::Entity>(&db).await?;
/// # Ok(())
/// # }
/// ```
/// Helper trait for loading relationships
#[async_trait]
pub trait RelationshipHelpers: ModelTrait + Sized {
    /// Load a BelongsTo relationship
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rf_orm::relationships::RelationshipHelpers;
    /// # fn main() {}
    /// # mod user {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "users")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub name: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter)] pub enum Relation { User }
    /// #     impl RelationTrait for Relation {
    /// #         fn def(&self) -> RelationDef {
    /// #             Entity::belongs_to(super::user::Entity)
    /// #                 .from(Column::UserId).to(super::user::Column::Id).into()
    /// #         }
    /// #     }
    /// #     impl Related<super::user::Entity> for Entity {
    /// #         fn to() -> RelationDef { Relation::User.def() }
    /// #     }
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// # use sea_orm::EntityTrait;
    /// let post = post::Entity::find_by_id(1).one(&db).await?.unwrap();
    /// let author = post.load_belongs_to::<user::Entity>(&db).await?;
    /// # Ok(())
    /// # }
    /// ```
    async fn load_belongs_to<R>(&self, db: &DatabaseConnection) -> Result<Option<R::Model>, DbErr>
    where
        R: EntityTrait,
        Self::Entity: Related<R>,
    {
        self.find_related(R::default()).one(db).await
    }

    /// Load a HasMany relationship
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rf_orm::relationships::RelationshipHelpers;
    /// # fn main() {}
    /// # mod post {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "posts")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32 }
    /// #     #[derive(Copy, Clone, Debug, EnumIter)] pub enum Relation { User }
    /// #     impl RelationTrait for Relation {
    /// #         fn def(&self) -> RelationDef {
    /// #             Entity::belongs_to(super::user::Entity)
    /// #                 .from(Column::UserId).to(super::user::Column::Id).into()
    /// #         }
    /// #     }
    /// #     impl Related<super::user::Entity> for Entity {
    /// #         fn to() -> RelationDef { Relation::User.def() }
    /// #     }
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # mod user {
    /// #     use sea_orm::entity::prelude::*;
    /// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    /// #     #[sea_orm(table_name = "users")]
    /// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub name: String }
    /// #     #[derive(Copy, Clone, Debug, EnumIter)] pub enum Relation { Post }
    /// #     impl RelationTrait for Relation {
    /// #         fn def(&self) -> RelationDef {
    /// #             Entity::has_many(super::post::Entity).into()
    /// #         }
    /// #     }
    /// #     impl Related<super::post::Entity> for Entity {
    /// #         fn to() -> RelationDef { Relation::Post.def() }
    /// #     }
    /// #     impl ActiveModelBehavior for ActiveModel {}
    /// # }
    /// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
    /// # use sea_orm::EntityTrait;
    /// let user = user::Entity::find_by_id(1).one(&db).await?.unwrap();
    /// let posts = user.load_has_many::<post::Entity>(&db).await?;
    /// # Ok(())
    /// # }
    /// ```
    async fn load_has_many<R>(&self, db: &DatabaseConnection) -> Result<Vec<R::Model>, DbErr>
    where
        R: EntityTrait,
        Self::Entity: Related<R>,
    {
        self.find_related(R::default()).all(db).await
    }
}

// Blanket implementation for all ModelTrait types
impl<T> RelationshipHelpers for T where T: ModelTrait {}

/// Eager loading helper: batch-load a `has_many` / `belongs_to` relation for a
/// whole collection of parent models in a SINGLE query (no N+1), returning each
/// parent paired with its loaded children.
///
/// This is the ergonomic "attach the relation" surface: the returned
/// `Vec<(parent, Vec<child>)>` lets a caller consume `parent.1` as the populated
/// relation (e.g. `user.posts`) directly. Rust cannot write a preloaded value
/// into an arbitrary user struct field without codegen, so the loaded children
/// are handed back alongside each parent instead of mutated into a bare field
/// (a `#[derive]` for bare-field population is a future extension).
///
/// Internally this uses SeaORM's [`LoaderTrait::load_many`], which issues one
/// `SELECT ... WHERE parent_id IN (...)` and returns the children aligned by
/// index with the parents — so the pairing is exact and requires no per-parent
/// query.
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::relationships::eager_load;
/// # fn main() {}
/// # mod user {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "users")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub name: String }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # mod post {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "posts")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter)] pub enum Relation { User }
/// #     impl RelationTrait for Relation {
/// #         fn def(&self) -> RelationDef {
/// #             Entity::belongs_to(super::user::Entity)
/// #                 .from(Column::UserId).to(super::user::Column::Id).into()
/// #         }
/// #     }
/// #     impl Related<super::user::Entity> for Entity {
/// #         fn to() -> RelationDef { Relation::User.def() }
/// #     }
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # async fn example(db: sea_orm::DatabaseConnection) -> Result<(), Box<dyn std::error::Error>> {
/// # use sea_orm::EntityTrait;
/// let posts = post::Entity::find().all(&db).await?;
/// let with_authors = eager_load::<post::Entity, user::Entity>(posts, &db).await?;
/// # Ok(())
/// # }
/// ```
pub async fn eager_load<E, R>(
    models: Vec<E::Model>,
    db: &DatabaseConnection,
) -> Result<Vec<(E::Model, Vec<R::Model>)>, DbErr>
where
    E: EntityTrait,
    R: EntityTrait,
    E: Related<R>,
    E::Model: ModelTrait + Sync,
    R::Model: Send + Sync,
{
    if models.is_empty() {
        return Ok(Vec::new());
    }

    // Single batched query for ALL parents (no N+1): `load_many` collects every
    // parent key, issues one `WHERE parent_key IN (...)` query, and returns the
    // children aligned by index with `models`.
    let related: Vec<Vec<R::Model>> = models.load_many(R::default(), db).await?;

    // Pair each parent with its (already grouped) children.
    Ok(models.into_iter().zip(related).collect())
}

pub(super) fn single_primary_key<E: EntityTrait>() -> Result<E::Column, DbErr> {
    let mut keys = E::PrimaryKey::iter();
    match (keys.next(), keys.next()) {
        (Some(key), None) => Ok(key.into_column()),
        _ => Err(DbErr::Custom(format!(
            "Relationship requires a single-column primary key on {}",
            E::default().table_name()
        ))),
    }
}

#[derive(Default)]
pub(super) struct RelationshipQueryOptions {
    pub(super) where_clauses: Vec<String>,
    pub(super) order_by: Option<(String, String)>,
    pub(super) limit: Option<u64>,
    pub(super) offset: Option<u64>,
}

impl RelationshipQueryOptions {
    pub(super) fn apply(
        &self,
        query: &mut SelectStatement,
        backend: DbBackend,
    ) -> Result<(), DbErr> {
        for clause in &self.where_clauses {
            // A compound predicate remains scoped to the relationship.
            query.and_where(Expr::cust(format!("({clause})")));
        }

        if let Some((column, direction)) = &self.order_by {
            let parts: Vec<_> = column.split('.').collect();
            let column = match parts.as_slice() {
                [name] => name.to_string().into_column_ref(),
                [table, name] => (table.to_string(), name.to_string()).into_column_ref(),
                [schema, table, name] => {
                    (schema.to_string(), table.to_string(), name.to_string()).into_column_ref()
                }
                _ => return Err(DbErr::Custom("Invalid relationship order column".into())),
            };
            let order = match direction.to_ascii_lowercase().as_str() {
                "asc" => Order::Asc,
                "desc" => Order::Desc,
                _ => {
                    return Err(DbErr::Custom(
                        "Expected asc or desc for relationship ordering".into(),
                    ))
                }
            };
            query.order_by_expr(Expr::col(column), order);
        }

        let limit = match (self.limit, self.offset, backend) {
            (None, Some(_), DbBackend::Sqlite) => Some(i64::MAX as u64),
            (None, Some(_), DbBackend::MySql) => Some(u64::MAX),
            (limit, _, _) => limit,
        };
        if let Some(limit) = limit {
            query.limit(limit);
        }
        if let Some(offset) = self.offset {
            query.offset(offset);
        }
        Ok(())
    }
}

pub(super) async fn count_relationship<E: EntityTrait>(
    select: Select<E>,
    db: &DatabaseConnection,
) -> Result<u64, DbErr> {
    let mut rows = select.into_query();
    rows.clear_order_by();
    let count = Query::select()
        .expr_as(Expr::cust("COUNT(*)"), "row_count")
        .from_subquery(rows, "relationship_rows")
        .to_owned();
    match db.query_one(&count).await? {
        Some(row) => row
            .try_get::<i64>("", "row_count")
            .map(|count| count as u64),
        None => Ok(0),
    }
}

#[cfg(test)]
#[path = "test_fixture.rs"]
pub(super) mod test_fixture;

#[cfg(test)]
mod tests {
    use super::{
        test_fixture::{article, author, database},
        *,
    };

    #[tokio::test]
    async fn relationships_load_typed_rows_and_preserve_batch_alignment() {
        let db = database().await;
        let alice = author::Entity::find_by_id(10)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let bob = author::Entity::find_by_id(20)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let missing = author::Entity::find_by_id(40)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        let mut posts = alice.load_has_many::<article::Entity>(&db).await.unwrap();
        posts.sort_by_key(|post| post.id);
        assert_eq!(
            posts.iter().map(|post| post.id).collect::<Vec<_>>(),
            [101, 103]
        );
        assert_eq!(
            posts[0]
                .load_belongs_to::<author::Entity>(&db)
                .await
                .unwrap(),
            Some(alice.clone())
        );

        let orphan = article::Entity::find_by_id(401)
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            orphan.load_belongs_to::<author::Entity>(&db).await.unwrap(),
            None
        );
        let authors =
            eager_load::<article::Entity, author::Entity>(vec![orphan, posts.remove(0)], &db)
                .await
                .unwrap();
        assert!(authors[0].1.is_empty());
        assert_eq!(authors[1].1, std::slice::from_ref(&alice));

        let attached = eager_load::<author::Entity, article::Entity>(
            vec![bob, missing, alice.clone(), alice],
            &db,
        )
        .await
        .unwrap();
        let grouped: Vec<_> = attached
            .into_iter()
            .map(|(author, posts)| {
                let mut ids: Vec<_> = posts.into_iter().map(|post| post.id).collect();
                ids.sort_unstable();
                (author.author_key, ids)
            })
            .collect();
        assert_eq!(
            grouped,
            [
                (20, vec![205]),
                (40, vec![]),
                (10, vec![101, 103]),
                (10, vec![101, 103])
            ]
        );
        assert!(
            eager_load::<author::Entity, article::Entity>(Vec::new(), &db)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
