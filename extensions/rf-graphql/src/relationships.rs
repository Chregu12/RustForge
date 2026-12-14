//! Relationship support for GraphQL models
//!
//! Provides traits and utilities for handling relationships between GraphQL objects.

use async_graphql::{Context, Result};
use futures::future::BoxFuture;

/// Trait for models with relationships
pub trait HasRelationships: Send + Sync {
    /// The ID type for this model
    type Id: Send + Sync;

    /// Get the model's ID
    fn id(&self) -> Self::Id;
}

/// Trait for "has many" relationships
pub trait HasMany<Related>: HasRelationships
where
    Related: Send + Sync,
{
    /// Load related items
    fn load_many<'model, 'ctx, 'schema, 'call>(
        &'model self,
        ctx: &'ctx Context<'schema>,
    ) -> BoxFuture<'call, Result<Vec<Related>>>
    where
        'model: 'call,
        'ctx: 'call,
        'schema: 'call,
        Self: 'call;
}

/// Trait for "belongs to" relationships
pub trait BelongsTo<Related>: HasRelationships
where
    Related: Send + Sync,
{
    /// Get the foreign key value
    fn foreign_key(&self) -> Option<i64>;

    /// Load the related item
    fn load_one<'model, 'ctx, 'schema, 'call>(
        &'model self,
        ctx: &'ctx Context<'schema>,
    ) -> BoxFuture<'call, Result<Option<Related>>>
    where
        'model: 'call,
        'ctx: 'call,
        'schema: 'call,
        Self: 'call;
}

/// Trait for "has one" relationships
pub trait HasOne<Related>: HasRelationships
where
    Related: Send + Sync,
{
    /// Load the related item
    fn load_one<'model, 'ctx, 'schema, 'call>(
        &'model self,
        ctx: &'ctx Context<'schema>,
    ) -> BoxFuture<'call, Result<Option<Related>>>
    where
        'model: 'call,
        'ctx: 'call,
        'schema: 'call,
        Self: 'call;
}

/// Trait for "many to many" relationships
pub trait BelongsToMany<Related>: HasRelationships
where
    Related: Send + Sync,
{
    /// Load related items through a pivot table
    fn load_many<'model, 'ctx, 'schema, 'call>(
        &'model self,
        ctx: &'ctx Context<'schema>,
    ) -> BoxFuture<'call, Result<Vec<Related>>>
    where
        'model: 'call,
        'ctx: 'call,
        'schema: 'call,
        Self: 'call;
}

// Note: Helper functions for DataLoader removed due to Rust trait limitations
// Users should access DataLoader directly from context:
//
// Example:
// let loader = ctx.data::<DataLoader<UserLoader>>()?;
// let user = loader.load_one(user_id).await?;

#[cfg(test)]
mod tests {
    use super::*;
    use async_graphql::*;

    #[derive(Clone, SimpleObject)]
    struct User {
        id: i64,
        name: String,
    }

    impl HasRelationships for User {
        type Id = i64;

        fn id(&self) -> Self::Id {
            self.id
        }
    }

    #[derive(Clone, SimpleObject)]
    struct Post {
        id: i64,
        title: String,
        user_id: i64,
    }

    impl HasRelationships for Post {
        type Id = i64;

        fn id(&self) -> Self::Id {
            self.id
        }
    }

    #[async_trait::async_trait]
    impl HasMany<Post> for User {
        async fn load_many(&self, _ctx: &Context<'_>) -> Result<Vec<Post>> {
            // Simulate loading posts for this user
            Ok(vec![
                Post {
                    id: 1,
                    title: "Post 1".to_string(),
                    user_id: self.id,
                },
                Post {
                    id: 2,
                    title: "Post 2".to_string(),
                    user_id: self.id,
                },
            ])
        }
    }

    #[async_trait::async_trait]
    impl BelongsTo<User> for Post {
        fn foreign_key(&self) -> Option<i64> {
            Some(self.user_id)
        }

        async fn load_one(&self, _ctx: &Context<'_>) -> Result<Option<User>> {
            // Simulate loading user
            Ok(Some(User {
                id: self.user_id,
                name: format!("User {}", self.user_id),
            }))
        }
    }

    struct QueryRoot;

    #[Object]
    impl QueryRoot {
        async fn posts(&self, ctx: &Context<'_>, user_id: i64) -> Result<Vec<Post>> {
            User {
                id: user_id,
                name: String::new(),
            }
            .load_many(ctx)
            .await
        }

        async fn author(&self, ctx: &Context<'_>, user_id: i64) -> Result<Option<User>> {
            let post = Post {
                id: 1,
                title: "Post 1".to_string(),
                user_id,
            };
            post.load_one(ctx).await
        }
    }

    #[tokio::test]
    async fn test_load_relationships() {
        let schema = Schema::new(QueryRoot, EmptyMutation, EmptySubscription);
        let response = schema
            .execute("{ posts(userId: 7) { id title userId } author(userId: 7) { id name } }")
            .await;
        assert!(response.errors.is_empty(), "{:?}", response.errors);
        assert_eq!(
            response.data.into_json().unwrap(),
            serde_json::json!({
                "posts": [
                    {"id": 1, "title": "Post 1", "userId": 7},
                    {"id": 2, "title": "Post 2", "userId": 7}
                ],
                "author": {"id": 7, "name": "User 7"}
            })
        );
    }
}
