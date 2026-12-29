//! # Query Helper Functions for Eloquent Relationships
//!
//! These functions load a relationship with the supplied SeaORM connection.
//! Use `EagerLoader` to share a batch across multiple parent models.
//!
//! ## Example Usage
//!
//! ```rust,no_run
//! use rf_eloquent::query_helpers::*;
//! use sea_orm::*;
//! # fn main() {}
//! # mod user {
//! #     use sea_orm::entity::prelude::*;
//! #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
//! #     #[sea_orm(table_name = "users")]
//! #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
//! #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
//! #     impl ActiveModelBehavior for ActiveModel {}
//! # }
//! # mod post {
//! #     use sea_orm::entity::prelude::*;
//! #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
//! #     #[sea_orm(table_name = "posts")]
//! #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32, pub title: String }
//! #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
//! #     impl ActiveModelBehavior for ActiveModel {}
//! # }
//! # async fn example(db: &DatabaseConnection, user: &user::Model) -> Result<(), DbErr> {
//! // Load has-many relationship: User -> Posts
//! let posts = has_many::<post::Entity, post::Model, _>(
//!     db,
//!     user.id,
//!     post::Column::UserId
//! ).await?;
//!
//! // Load belongs-to relationship: Post -> User
//! let post_user_id = 1;
//! let author = belongs_to::<user::Entity, user::Model, _>(
//!     db,
//!     post_user_id,
//!     user::Column::Id
//! ).await?;
//! # Ok(())
//! # }
//! ```

use sea_orm::*;

mod pivot_sync;

/// Load has-one relationship
///
/// Executes a database query to load a single related model where the foreign key
/// matches the parent ID.
///
/// # Arguments
///
/// * `db` - Database connection
/// * `parent_id` - The ID of the parent model
/// * `foreign_key` - The column in the related table that references the parent
///
/// # Returns
///
/// An Option containing the related model if found, None otherwise.
///
/// # Example
///
/// ```rust,no_run
/// # use rf_eloquent::query_helpers::*;
/// # use sea_orm::*;
/// # fn main() {}
/// # mod user {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "users")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # mod profile {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "profiles")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32, pub bio: String }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # async fn example(db: &DatabaseConnection) -> Result<(), DbErr> {
/// let user = user::Model { id: 1 };
/// let profile = has_one::<profile::Entity, profile::Model, _>(
///     db,
///     user.id,
///     profile::Column::UserId
/// ).await?;
/// assert!(profile.is_some()); // User has one profile
/// # Ok(())
/// # }
/// ```
pub async fn has_one<E, M, K>(
    db: &DatabaseConnection,
    parent_id: K,
    foreign_key: E::Column,
) -> Result<Option<M>, DbErr>
where
    E: EntityTrait,
    M: FromQueryResult + Sized + Send,
    K: Into<Value> + Clone,
    <E as EntityTrait>::Column: ColumnTrait,
{
    crate::scopes::scoped_select::<E>()
        .filter(foreign_key.eq(crate::keys::binding(foreign_key, parent_id.into())?))
        .into_model::<M>()
        .one(db)
        .await
}

/// Load has-many relationship
///
/// Executes a database query to load all related models where the foreign key
/// matches the parent ID.
///
/// # Arguments
///
/// * `db` - Database connection
/// * `parent_id` - The ID of the parent model
/// * `foreign_key` - The column in the related table that references the parent
///
/// # Returns
///
/// A vector of related models. Returns an empty vector if no related models exist.
///
/// # Example
///
/// ```rust,no_run
/// # use rf_eloquent::query_helpers::*;
/// # use sea_orm::*;
/// # fn main() {}
/// # mod user {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "users")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # mod post {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "posts")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # async fn example(db: &DatabaseConnection) -> Result<(), DbErr> {
/// let user = user::Model { id: 1 };
/// let posts = has_many::<post::Entity, post::Model, _>(
///     db,
///     user.id,
///     post::Column::UserId
/// ).await?;
/// assert_eq!(posts.len(), 3); // User has 3 posts
/// # Ok(())
/// # }
/// ```
pub async fn has_many<E, M, K>(
    db: &DatabaseConnection,
    parent_id: K,
    foreign_key: E::Column,
) -> Result<Vec<M>, DbErr>
where
    E: EntityTrait,
    M: FromQueryResult + Sized + Send,
    K: Into<Value> + Clone,
    <E as EntityTrait>::Column: ColumnTrait,
{
    crate::scopes::scoped_select::<E>()
        .filter(foreign_key.eq(crate::keys::binding(foreign_key, parent_id.into())?))
        .into_model::<M>()
        .all(db)
        .await
}

/// Load belongs-to relationship
///
/// Executes a database query to load the parent model by its primary key.
///
/// # Arguments
///
/// * `db` - Database connection
/// * `foreign_key_value` - The foreign key value from the child model
/// * `primary_key` - The primary key column of the parent table
///
/// # Returns
///
/// An Option containing the parent model if found, None otherwise.
///
/// # Example
///
/// ```rust,no_run
/// # use rf_eloquent::query_helpers::*;
/// # use sea_orm::*;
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
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # async fn example(db: &DatabaseConnection) -> Result<(), DbErr> {
/// let post = post::Model { id: 1, user_id: 42 };
/// let author = belongs_to::<user::Entity, user::Model, _>(
///     db,
///     post.user_id,
///     user::Column::Id
/// ).await?;
/// assert!(author.is_some()); // Post has an author
/// # Ok(())
/// # }
/// ```
pub async fn belongs_to<E, M, K>(
    db: &DatabaseConnection,
    foreign_key_value: K,
    primary_key: E::Column,
) -> Result<Option<M>, DbErr>
where
    E: EntityTrait,
    M: FromQueryResult + Sized + Send,
    K: Into<Value> + Clone,
    <E as EntityTrait>::Column: ColumnTrait,
{
    crate::scopes::scoped_select::<E>()
        .filter(primary_key.eq(crate::keys::binding(primary_key, foreign_key_value.into())?))
        .into_model::<M>()
        .one(db)
        .await
}

/// Load belongs-to-many relationship (with pivot table)
///
/// Executes a two-step query to load related models through a pivot table:
/// 1. Query the pivot table to find related IDs
/// 2. Query the related table to load the actual models
///
/// # Arguments
///
/// * `db` - Database connection
/// * `parent_id` - The ID of the parent model
/// * `pivot_entity` - The pivot table entity type
/// * `foreign_pivot_key` - Column in pivot table that references the parent
/// * `related_pivot_key` - Column in pivot table that references the related model
/// * `related_primary_key` - Primary key column of the related table
///
/// # Returns
///
/// A vector of related models. Returns an empty vector if no related models exist.
///
/// # Example
///
/// ```rust,no_run
/// # use rf_eloquent::query_helpers::*;
/// # use sea_orm::*;
/// # fn main() {}
/// # mod user {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "users")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # mod role {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "roles")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub name: String }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # mod user_role {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "user_roles")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub user_id: i32, #[sea_orm(primary_key)] pub role_id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # async fn example(db: &DatabaseConnection) -> Result<(), DbErr> {
/// let user = user::Model { id: 1 };
/// let roles = belongs_to_many::<role::Entity, user_role::Entity, role::Model, _>(
///     db,
///     user.id,
///     user_role::Column::UserId,
///     user_role::Column::RoleId,
///     role::Column::Id
/// ).await?;
/// assert_eq!(roles.len(), 2); // User has 2 roles
/// # Ok(())
/// # }
/// ```
pub async fn belongs_to_many<RE, PE, M, K>(
    db: &DatabaseConnection,
    parent_id: K,
    foreign_pivot_key: PE::Column,
    related_pivot_key: PE::Column,
    related_primary_key: RE::Column,
) -> Result<Vec<M>, DbErr>
where
    RE: EntityTrait, // Related Entity
    PE: EntityTrait, // Pivot Entity
    M: FromQueryResult + Sized + Send,
    K: Into<Value> + Clone,
    <RE as EntityTrait>::Column: ColumnTrait,
    <PE as EntityTrait>::Column: ColumnTrait,
    PE::Model: ModelTrait,
{
    let keys = crate::scopes::scoped_select::<PE>()
        .filter(foreign_pivot_key.eq(crate::keys::binding(foreign_pivot_key, parent_id.into())?))
        .select_only()
        .column(related_pivot_key)
        .into_query();
    let related_models = crate::scopes::scoped_select::<RE>()
        .filter(related_primary_key.in_subquery(keys))
        .into_model::<M>()
        .all(db)
        .await?;

    Ok(related_models)
}

/// Attach a relationship in a pivot table (many-to-many)
///
/// Inserts a row into the pivot table to create a relationship between two models.
///
/// # Arguments
///
/// * `db` - Database connection
/// * `parent_id` - The ID of the parent model
/// * `related_id` - The ID of the related model
/// * `foreign_pivot_key` - Column in pivot table that references the parent
/// * `related_pivot_key` - Column in pivot table that references the related model
///
/// # Returns
///
/// Ok(()) if the relationship was attached successfully
pub async fn attach<PE, PK, RK>(
    db: &DatabaseConnection,
    parent_id: PK,
    related_id: RK,
    foreign_pivot_key: PE::Column,
    related_pivot_key: PE::Column,
) -> Result<(), DbErr>
where
    PE: EntityTrait,
    PK: Into<Value> + Clone,
    RK: Into<Value> + Clone,
    <PE as EntityTrait>::Column: ColumnTrait,
{
    let parent = crate::keys::binding(foreign_pivot_key, parent_id.into())?;
    let related = crate::keys::binding(related_pivot_key, related_id.into())?;
    pivot_sync::validate::<PE>(&parent, foreign_pivot_key, related_pivot_key)?;
    pivot_sync::require_id(&related)?;
    pivot_sync::insert::<PE>(
        db,
        &parent,
        &[related],
        foreign_pivot_key,
        related_pivot_key,
    )
    .await
}

/// Detach a relationship from a pivot table (many-to-many)
///
/// Deletes a row from the pivot table to remove a relationship between two models.
///
/// # Arguments
///
/// * `db` - Database connection
/// * `parent_id` - The ID of the parent model
/// * `related_id` - The ID of the related model (if None, detaches all)
/// * `foreign_pivot_key` - Column in pivot table that references the parent
/// * `related_pivot_key` - Column in pivot table that references the related model
///
/// # Returns
///
/// Ok(()) if the relationship was detached successfully
pub async fn detach<PE, PK, RK>(
    db: &DatabaseConnection,
    parent_id: PK,
    related_id: Option<RK>,
    foreign_pivot_key: PE::Column,
    related_pivot_key: PE::Column,
) -> Result<(), DbErr>
where
    PE: EntityTrait,
    PK: Into<Value> + Clone,
    RK: Into<Value> + Clone,
    <PE as EntityTrait>::Column: ColumnTrait,
{
    let parent = crate::keys::binding(foreign_pivot_key, parent_id.into())?;
    pivot_sync::validate::<PE>(&parent, foreign_pivot_key, related_pivot_key)?;
    let mut delete = PE::delete_many().filter(foreign_pivot_key.eq(parent));
    if let Some(id) = related_id {
        let id = crate::keys::binding(related_pivot_key, id.into())?;
        pivot_sync::require_id(&id)?;
        delete = delete.filter(related_pivot_key.eq(id));
    }
    delete.exec(db).await?;
    Ok(())
}

/// Sync relationships in a pivot table (many-to-many)
///
/// Atomically replace the complete link set of one parent. Existing links keep
/// their metadata. Repeated IDs are collapsed. An empty list detaches every link.
/// Use distinct non-null ID columns with a unique constraint on the pair.
/// Read scopes do not restrict writes. Authorize the complete parent first.
/// Serialization failures are returned to the caller for retry.
///
/// # Arguments
///
/// * `db` - Database connection
/// * `parent_id` - The ID of the parent model
/// * `related_ids` - The IDs of the related models to sync
/// * `foreign_pivot_key` - Column in pivot table that references the parent
/// * `related_pivot_key` - Column in pivot table that references the related model
///
/// # Returns
///
/// Ok(()) if the sync was successful
pub async fn sync<PE, PK, RK>(
    db: &DatabaseConnection,
    parent_id: PK,
    related_ids: Vec<RK>,
    foreign_pivot_key: PE::Column,
    related_pivot_key: PE::Column,
) -> Result<(), DbErr>
where
    PE: EntityTrait,
    PK: Into<Value> + Clone,
    RK: Into<Value> + Clone,
    <PE as EntityTrait>::Column: ColumnTrait,
{
    pivot_sync::replace::<PE>(
        db,
        parent_id.into(),
        related_ids.into_iter().map(Into::into).collect(),
        foreign_pivot_key,
        related_pivot_key,
    )
    .await
}

/// Load has-many-through relationship
///
/// Executes queries to load related models through an intermediate table.
/// For example: Country -> Users -> Posts (Country has many Posts through Users)
///
/// # Arguments
///
/// * `db` - Database connection
/// * `parent_id` - The ID of the parent model
/// * `through_foreign_key` - Column in through table that references the parent
/// * `final_foreign_key` - Column in final table that references the through model
/// * `through_primary_key` - Primary key of the through table
///
/// # Returns
///
/// A vector of related models. Returns an empty vector if no related models exist.
///
/// # Example
///
/// ```rust,no_run
/// # use rf_eloquent::query_helpers::*;
/// # use sea_orm::*;
/// # fn main() {}
/// # mod country {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "countries")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # mod user {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "users")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub country_id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # mod post {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "posts")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub user_id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # async fn example(db: &DatabaseConnection) -> Result<(), DbErr> {
/// let country = country::Model { id: 1 };
/// let posts = has_many_through::<post::Entity, user::Entity, post::Model, _>(
///     db,
///     country.id,
///     user::Column::CountryId,
///     post::Column::UserId,
///     user::Column::Id
/// ).await?;
/// assert!(posts.len() > 0); // Country has posts through users
/// # Ok(())
/// # }
/// ```
pub async fn has_many_through<FE, TE, M, K>(
    db: &DatabaseConnection,
    parent_id: K,
    through_foreign_key: TE::Column,
    final_foreign_key: FE::Column,
    through_primary_key: TE::Column,
) -> Result<Vec<M>, DbErr>
where
    FE: EntityTrait, // Final Entity (e.g., Post)
    TE: EntityTrait, // Through Entity (e.g., User)
    M: FromQueryResult + Sized + Send,
    K: Into<Value> + Clone,
    <FE as EntityTrait>::Column: ColumnTrait,
    <TE as EntityTrait>::Column: ColumnTrait,
{
    let keys = crate::scopes::scoped_select::<TE>()
        .filter(
            through_foreign_key.eq(crate::keys::binding(through_foreign_key, parent_id.into())?),
        )
        .select_only()
        .column(through_primary_key)
        .into_query();
    let final_models = crate::scopes::scoped_select::<FE>()
        .filter(final_foreign_key.in_subquery(keys))
        .into_model::<M>()
        .all(db)
        .await?;

    Ok(final_models)
}

// All query helper functions require a live DatabaseConnection; they are
// exercised through integration tests and sandbox probes, not unit tests.
