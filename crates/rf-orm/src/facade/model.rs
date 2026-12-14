//! Laravel-style Model trait for Eloquent-like database operations.
//!
//! This module provides the `Model` trait that enables Laravel-style syntax:
//!
//! ```rust,no_run
//! use rf_orm::ModelFacade as Model;
//! use serde_json::json;
//!
//! // Define a model by implementing the facade Model trait
//! struct User;
//! impl Model for User {
//!     const TABLE: &'static str = "users";
//! }
//!
//! async fn example() {
//!     // Now use Laravel-style syntax!
//!     let active_users = User::r#where("active", true).get().await.unwrap();
//!     let user = User::find(1).await.unwrap();
//!     let new_user = User::create(json!({
//!         "name": "John",
//!         "email": "john@example.com"
//!     })).await.unwrap();
//!
//!     // Chain queries like Laravel!
//!     let admins = User::r#where("role", "admin")
//!         .r#where("active", true)
//!         .order_by("name", "asc")
//!         .limit(10)
//!         .get().await.unwrap();
//! }
//! ```

use crate::facade::{LookupError, QueryBuilder};
use serde::Serialize;
use serde_json::Value;

/// The Model trait for Laravel-style Eloquent operations.
///
/// Implement this trait on a struct to enable Laravel-style database operations.
///
/// # Examples
///
/// ```rust,no_run
/// use rf_orm::ModelFacade as Model;
///
/// struct User;
///
/// impl Model for User {
///     const TABLE: &'static str = "users";
/// }
///
/// async fn example() {
///     // Now you can use Laravel-style syntax!
///     let users = User::r#where("active", true).get().await.unwrap();
///     let user = User::find(1).await.unwrap();
/// }
/// ```
#[allow(async_fn_in_trait)]
pub trait Model: Sized {
    /// The database table name for this model
    const TABLE: &'static str;

    /// Start a query with a where clause - Laravel style!
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// // Just like Laravel!
    /// User::r#where("active", true).get().await?;
    /// User::r#where("email", "john@example.com").first().await?;
    /// ```
    fn r#where<V: Into<Value>>(column: impl Into<String>, value: V) -> QueryBuilder {
        QueryBuilder::new(Self::TABLE).r#where(column, value)
    }

    /// Alias for `r#where` - cleaner syntax without r# prefix
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// // Clean and readable!
    /// User::filter("active", true).get().await?;
    /// User::filter("role", "admin").filter("active", true).get().await?;
    /// ```
    fn filter<V: Into<Value>>(column: impl Into<String>, value: V) -> QueryBuilder {
        QueryBuilder::new(Self::TABLE).filter(column, value)
    }

    /// Start a query (returns all records if no conditions added)
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let query = User::query()
    ///     .r#where("active", true)
    ///     .order_by("name", "asc");
    /// ```
    fn query() -> QueryBuilder {
        QueryBuilder::new(Self::TABLE)
    }

    /// Get all records
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let all_users = User::all().await?;
    /// ```
    async fn all() -> Result<Vec<Value>, String> {
        QueryBuilder::new(Self::TABLE).get().await
    }

    /// Find a record by ID
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let user = User::find(1).await?;
    /// let user = User::find("uuid-string").await?;
    /// ```
    async fn find<V: Into<Value>>(id: V) -> Result<Option<Value>, String> {
        QueryBuilder::new(Self::TABLE)
            .r#where("id", id)
            .first()
            .await
    }

    /// Fetch a typed row. A missing ID is `Ok(None)`. A row that does not
    /// match the model's schema is an error and must not turn into a 404.
    async fn find_typed<V: Into<Value>>(id: V) -> Result<Option<Self>, String>
    where
        Self: serde::de::DeserializeOwned,
    {
        Self::find(id)
            .await?
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| format!("could not decode row from {}: {error}", Self::TABLE))
    }

    /// Find a record by ID. In an `AppResult` handler, `?` maps a missing row
    /// to HTTP 404 and query failures to HTTP 500.
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let user = User::find_or_fail(1).await?; // Returns error if not found
    /// ```
    async fn find_or_fail<V: Into<Value>>(id: V) -> Result<Value, LookupError> {
        Self::find(id)
            .await
            .map_err(LookupError::Query)?
            .ok_or_else(|| LookupError::NotFound { table: Self::TABLE.into() })
    }

    /// Create a new record
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// // With json! macro:
    /// let user = User::create(serde_json::json!({
    ///     "name": "John",
    ///     "email": "john@example.com"
    /// })).await?;
    ///
    /// // With struct (recommended):
    /// #[derive(Serialize)]
    /// struct NewUser { name: String, email: String }
    /// let user = User::create(NewUser {
    ///     name: "John".into(),
    ///     email: "john@example.com".into()
    /// }).await?;
    ///
    /// println!("Created user with ID: {}", user["id"]);
    /// ```
    async fn create<D: Serialize>(data: D) -> Result<Value, String> {
        let value = serde_json::to_value(data).map_err(|e| e.to_string())?;
        QueryBuilder::new(Self::TABLE).create(value).await
    }

    /// Update a record by ID
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// // With json! macro:
    /// User::update_by_id(1, serde_json::json!({
    ///     "name": "John Doe"
    /// })).await?;
    ///
    /// // With struct (recommended):
    /// #[derive(Serialize)]
    /// struct UserUpdate { name: String }
    /// User::update_by_id(1, UserUpdate { name: "John Doe".into() }).await?;
    /// ```
    async fn update_by_id<V: Into<Value>, D: Serialize>(id: V, data: D) -> Result<u64, String> {
        let value = serde_json::to_value(data).map_err(|e| e.to_string())?;
        QueryBuilder::new(Self::TABLE)
            .r#where("id", id)
            .update(value)
            .await
    }

    /// Delete a record by ID
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// User::destroy(1).await?;
    /// ```
    async fn destroy<V: Into<Value>>(id: V) -> Result<u64, String> {
        QueryBuilder::new(Self::TABLE)
            .r#where("id", id)
            .delete()
            .await
    }

    /// Count all records
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// let total = User::count().await?;
    /// ```
    async fn count() -> Result<usize, String> {
        QueryBuilder::new(Self::TABLE).count().await
    }

    /// First or create - find first matching record or create it
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// // With json! macro:
    /// let user = User::first_or_create(
    ///     serde_json::json!({"email": "john@example.com"}),  // search
    ///     serde_json::json!({"name": "John", "email": "john@example.com"})  // create
    /// ).await?;
    ///
    /// // With structs:
    /// let user = User::first_or_create(
    ///     SearchEmail { email: "john@example.com".into() },
    ///     NewUser { name: "John".into(), email: "john@example.com".into() }
    /// ).await?;
    /// ```
    async fn first_or_create<S: Serialize, C: Serialize>(
        search: S,
        create_data: C,
    ) -> Result<Value, String> {
        let search_value = serde_json::to_value(search).map_err(|e| e.to_string())?;
        let create_value = serde_json::to_value(create_data).map_err(|e| e.to_string())?;

        // Build search query from search params
        let mut builder = QueryBuilder::new(Self::TABLE);

        if let Some(obj) = search_value.as_object() {
            for (key, value) in obj {
                builder = builder.r#where(key.clone(), value.clone());
            }
        }

        if let Some(found) = builder.first().await? {
            return Ok(found);
        }

        // Not found, create it
        QueryBuilder::new(Self::TABLE).create(create_value).await
    }

    /// Update or create - update matching record or create new
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// // With json! macro:
    /// let user = User::update_or_create(
    ///     serde_json::json!({"email": "john@example.com"}),  // search
    ///     serde_json::json!({"name": "John Updated"})  // update/create data
    /// ).await?;
    ///
    /// // With structs:
    /// let user = User::update_or_create(
    ///     SearchEmail { email: "john@example.com".into() },
    ///     UserUpdate { name: "John Updated".into() }
    /// ).await?;
    /// ```
    async fn update_or_create<S: Serialize, U: Serialize>(
        search: S,
        update_data: U,
    ) -> Result<Value, String> {
        let search_value = serde_json::to_value(search).map_err(|e| e.to_string())?;
        let update_value = serde_json::to_value(update_data).map_err(|e| e.to_string())?;

        // Build search query from search params
        let mut builder = QueryBuilder::new(Self::TABLE);

        if let Some(obj) = search_value.as_object() {
            for (key, value) in obj {
                builder = builder.r#where(key.clone(), value.clone());
            }
        }

        if let Some(found) = builder.first().await? {
            // Found, update it
            if let Some(id) = found.get("id") {
                QueryBuilder::new(Self::TABLE)
                    .r#where("id", id.clone())
                    .update(update_value.clone())
                    .await?;
                // Return updated record
                return QueryBuilder::new(Self::TABLE)
                    .r#where("id", id.clone())
                    .first()
                    .await?
                    .ok_or_else(|| "Update failed".to_string());
            }
        }

        // Not found, create with merged data
        let mut merged = search_value.clone();
        if let (Some(m), Some(u)) = (merged.as_object_mut(), update_value.as_object()) {
            for (key, value) in u {
                m.insert(key.clone(), value.clone());
            }
        }
        QueryBuilder::new(Self::TABLE).create(merged).await
    }

    // =========================================================================
    // Laravel-style camelCase aliases
    // =========================================================================

    /// Laravel-style alias for `first_or_create`
    #[allow(non_snake_case)]
    async fn firstOrCreate<S: Serialize, C: Serialize>(search: S, create_data: C) -> Result<Value, String> {
        Self::first_or_create(search, create_data).await
    }

    /// Laravel-style alias for `update_or_create`
    #[allow(non_snake_case)]
    async fn updateOrCreate<S: Serialize, U: Serialize>(search: S, update_data: U) -> Result<Value, String> {
        Self::update_or_create(search, update_data).await
    }

    /// Laravel-style alias for `find_or_fail`
    #[allow(non_snake_case)]
    async fn findOrFail<V: Into<Value>>(id: V) -> Result<Value, LookupError> {
        Self::find_or_fail(id).await
    }

    /// Laravel-style alias for `update_by_id`
    #[allow(non_snake_case)]
    async fn updateById<V: Into<Value>, D: Serialize>(id: V, data: D) -> Result<u64, String> {
        Self::update_by_id(id, data).await
    }
}

/// Macro for quickly defining a model
///
/// # Examples
///
/// The macro expands to a unit struct plus a `Model` trait implementation,
/// equivalent to writing:
///
/// ```rust,no_run
/// use rf_orm::ModelFacade as Model;
///
/// // `define_simple_model!(User, "users");` expands to:
/// pub struct User;
/// impl Model for User {
///     const TABLE: &'static str = "users";
/// }
///
/// async fn example() {
///     // Now use it:
///     let users = User::r#where("active", true).get().await.unwrap();
/// }
/// ```
/// Simple model definition macro (use rf_model_macro::model for full features)
#[macro_export]
macro_rules! define_simple_model {
    ($name:ident, $table:expr) => {
        pub struct $name;

        impl $crate::Model for $name {
            const TABLE: &'static str = $table;
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    // Define test models by directly implementing the facade Model trait
    pub struct User;

    impl Model for User {
        const TABLE: &'static str = "users";
    }

    pub struct Post;

    impl Model for Post {
        const TABLE: &'static str = "posts";
    }

    /// Ensure the `users` table exists on the shared global DB so the read-path
    /// query tests exercise real SQL (empty table is fine — they assert success).
    fn ensure_users_table() {
        crate::DB::statement(
            "CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY, name TEXT, email TEXT, role TEXT, active INTEGER, created_at TEXT)",
        )
        .unwrap();
    }

    #[test]
    fn test_model_table_name() {
        assert_eq!(<User as Model>::TABLE, "users");
        assert_eq!(<Post as Model>::TABLE, "posts");
    }

    #[tokio::test]
    async fn test_model_where() {
        ensure_users_table();
        let query = User::r#where("active", true);
        let results: Result<Vec<Value>, String> = query.get().await;
        assert!(results.is_ok());
    }

    #[tokio::test]
    async fn test_model_query() {
        ensure_users_table();
        let query = User::query()
            .r#where("active", true)
            .order_by("name", "asc")
            .limit(10);

        let results = query.get().await;
        assert!(results.is_ok());
    }

    #[tokio::test]
    async fn test_model_all() {
        ensure_users_table();
        let results = User::all().await;
        assert!(results.is_ok());
    }

    #[tokio::test]
    async fn test_model_find() {
        ensure_users_table();
        let result = User::find(1).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_model_create() {
        ensure_users_table();
        let result = User::create(serde_json::json!({
            "name": "Test User",
            "email": "test@example.com"
        })).await;

        assert!(result.is_ok());
        let user = result.unwrap();
        // Real INSERT returns the row id (not a hardcoded fake).
        assert!(user.get("id").is_some());
    }

    #[tokio::test]
    async fn test_model_destroy() {
        ensure_users_table();
        let result = User::destroy(1).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_model_chained_query() {
        ensure_users_table();
        let results = User::r#where("role", "admin")
            .r#where("active", true)
            .where_not_null("email")
            .order_by_desc("created_at")
            .limit(5)
            .get()
            .await;

        assert!(results.is_ok());
    }

    #[tokio::test]
    async fn test_model_count() {
        ensure_users_table();
        let count = User::count().await;
        assert!(count.is_ok());
    }
}
