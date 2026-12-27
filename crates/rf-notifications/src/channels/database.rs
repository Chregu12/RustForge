//! Database notification channel using SeaORM

use crate::channels::NotificationChannel;
use crate::entities::{notification, prelude::*};
use crate::messages::DatabaseNotification;
use crate::{Notifiable, Notification, NotificationError, NotificationResult};
use async_trait::async_trait;
use sea_orm::{
    sea_query::Expr, ColumnTrait, Condition, DatabaseConnection, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, Select, Set,
};
use uuid::Uuid;

/// Database channel that stores notifications in database
pub struct DatabaseChannel {
    db: DatabaseConnection,
}

impl DatabaseChannel {
    /// Create a new database channel
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Get all notifications for a user
    pub async fn get_notifications(
        &self,
        user_id: i64,
    ) -> NotificationResult<Vec<notification::Model>> {
        Ok(for_user(user_id).all(&self.db).await?)
    }

    /// Get unread notifications for a user, newest first.
    pub async fn get_unread_notifications(
        &self,
        user_id: i64,
    ) -> NotificationResult<Vec<notification::Model>> {
        Ok(for_user(user_id)
            .filter(notification::Column::ReadAt.is_null())
            .all(&self.db)
            .await?)
    }

    /// Get previously read notifications for a user, newest first.
    pub async fn get_read_notifications(
        &self,
        user_id: i64,
    ) -> NotificationResult<Vec<notification::Model>> {
        Ok(for_user(user_id)
            .filter(notification::Column::ReadAt.is_not_null())
            .all(&self.db)
            .await?)
    }

    /// Mark a user's notification as read and preserve its original read time.
    ///
    /// Unknown IDs and IDs owned by another recipient both return "Notification not found".
    /// Pass the application's authenticated user ID.
    pub async fn mark_as_read_for(
        &self,
        user_id: i64,
        notification_id: Uuid,
    ) -> NotificationResult<notification::Model> {
        self.mark_read(user_scope(user_id).add(notification::Column::Id.eq(notification_id)))
            .await
    }

    /// Mark a notification as read by ID for trusted administrative callers.
    ///
    /// For user-facing requests, use [`Self::mark_as_read_for`] to enforce ownership.
    pub async fn mark_as_read(
        &self,
        notification_id: Uuid,
    ) -> NotificationResult<notification::Model> {
        self.mark_read(Condition::all().add(notification::Column::Id.eq(notification_id)))
            .await
    }

    async fn mark_read(&self, scope: Condition) -> NotificationResult<notification::Model> {
        self.update_unread(scope.clone()).await?;
        NotificationEntity::find()
            .filter(scope)
            .one(&self.db)
            .await?
            .ok_or_else(|| NotificationError::SendError("Notification not found".to_string()))
    }

    async fn update_unread(&self, scope: Condition) -> NotificationResult<()> {
        NotificationEntity::update_many()
            .col_expr(
                notification::Column::ReadAt,
                Expr::value(time::OffsetDateTime::now_utc()),
            )
            .filter(scope)
            .filter(notification::Column::ReadAt.is_null())
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// Mark all of a user's unread notifications as read in one update.
    pub async fn mark_all_as_read(&self, user_id: i64) -> NotificationResult<()> {
        self.update_unread(user_scope(user_id)).await
    }

    /// Count a user's unread notifications.
    pub async fn unread_count(&self, user_id: i64) -> NotificationResult<u64> {
        Ok(NotificationEntity::find()
            .filter(user_scope(user_id))
            .filter(notification::Column::ReadAt.is_null())
            .count(&self.db)
            .await?)
    }

    /// Delete a user's notification, reporting whether an owned row was deleted.
    ///
    /// Pass the application's authenticated user ID. Unknown and foreign IDs return `false`.
    pub async fn delete_for(
        &self,
        user_id: i64,
        notification_id: Uuid,
    ) -> NotificationResult<bool> {
        let result = NotificationEntity::delete_by_id(notification_id)
            .filter(user_scope(user_id))
            .exec(&self.db)
            .await?;
        Ok(result.rows_affected != 0)
    }

    /// Delete a notification by ID for trusted administrative callers.
    ///
    /// For user-facing requests, use [`Self::delete_for`] to enforce ownership.
    pub async fn delete(&self, notification_id: Uuid) -> NotificationResult<()> {
        NotificationEntity::delete_by_id(notification_id)
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// Delete all notifications for a user.
    pub async fn delete_all(&self, user_id: i64) -> NotificationResult<()> {
        NotificationEntity::delete_many()
            .filter(user_scope(user_id))
            .exec(&self.db)
            .await?;
        Ok(())
    }
}

fn for_user(user_id: i64) -> Select<NotificationEntity> {
    NotificationEntity::find()
        .filter(user_scope(user_id))
        .order_by_desc(notification::Column::CreatedAt)
        .order_by_desc(notification::Column::Id)
}

fn user_scope(user_id: i64) -> Condition {
    Condition::all()
        .add(notification::Column::NotifiableId.eq(user_id))
        .add(notification::Column::NotifiableType.eq("User"))
}

#[async_trait]
impl NotificationChannel for DatabaseChannel {
    async fn send(
        &self,
        notification: &dyn Notification,
        notifiable: &dyn Notifiable,
    ) -> NotificationResult<()> {
        let delivery = DatabaseDelivery::prepare(notification, notifiable).await?;
        NotificationEntity::insert(delivery.into_model(Uuid::new_v4()))
            .exec_without_returning(&self.db)
            .await?;
        Ok(())
    }
}

#[cfg_attr(feature = "queue", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct DatabaseDelivery {
    kind: String,
    recipient_id: i64,
    message: DatabaseNotification,
}

impl DatabaseDelivery {
    pub(crate) async fn prepare(
        notification: &dyn Notification,
        notifiable: &dyn Notifiable,
    ) -> NotificationResult<Self> {
        let recipient_id = notifiable
            .route_notification_for_database()
            .ok_or_else(|| NotificationError::RoutingError("No user ID found".to_string()))?;
        let message = notification.to_database().await.ok_or_else(|| {
            NotificationError::ChannelError("No database notification provided".to_string())
        })?;
        Ok(Self {
            kind: notification.database_type().to_owned(),
            recipient_id,
            message,
        })
    }

    pub(crate) fn into_model(self, id: Uuid) -> notification::ActiveModel {
        notification::ActiveModel {
            id: Set(id),
            r#type: Set(self.kind),
            notifiable_id: Set(self.recipient_id),
            notifiable_type: Set("User".to_owned()),
            data: Set(serde_json::json!({
                "title": self.message.title,
                "message": self.message.message,
                "data": self.message.data,
            })),
            read_at: Set(None),
            created_at: Set(time::OffsetDateTime::now_utc()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DbBackend, MockDatabase, MockExecResult};

    struct TestUser {
        id: i64,
    }

    impl Notifiable for TestUser {
        fn route_notification_for_database(&self) -> Option<i64> {
            Some(self.id)
        }
    }

    struct TestNotification;

    #[async_trait]
    impl Notification for TestNotification {
        fn via(&self) -> Vec<crate::Channel> {
            vec![crate::Channel::Database]
        }

        async fn to_database(&self) -> Option<DatabaseNotification> {
            Some(DatabaseNotification {
                title: "Test".to_string(),
                message: "Test message".to_string(),
                data: serde_json::json!({"key": "value"}),
            })
        }
    }

    #[tokio::test]
    async fn test_database_channel_send() {
        let db = MockDatabase::new(DbBackend::Postgres)
            .append_exec_results([MockExecResult {
                last_insert_id: 1,
                rows_affected: 1,
            }])
            .into_connection();

        let channel = DatabaseChannel::new(db);
        let user = TestUser { id: 1 };
        let notification = TestNotification;

        // This will execute the mock
        let result = channel.send(&notification, &user).await;
        assert!(result.is_ok());
    }
}
