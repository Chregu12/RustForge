use async_trait::async_trait;
use sea_orm::{
    ActiveModelBehavior, ActiveModelTrait, DbErr, DeleteResult, EntityTrait, IntoActiveModel,
    TransactionSession, TransactionTrait,
};

/// Model events that can be fired during model lifecycle
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelEvent {
    /// Fired before a model is created
    Creating,
    /// Fired after a model is created
    Created,
    /// Fired before a model is updated
    Updating,
    /// Fired after a model is updated
    Updated,
    /// Fired before a model is deleted
    Deleting,
    /// Fired after a model is deleted
    Deleted,
    /// Fired before a model is saved (create or update)
    Saving,
    /// Fired after a model is saved (create or update)
    Saved,
}

/// Result of an event handler
pub type EventResult = Result<(), DbErr>;

/// Trait for models that support lifecycle events
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::events::{ModelEvents, EventResult};
/// use async_trait::async_trait;
/// use sea_orm::Set;
/// # mod post {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "posts")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub title: String, pub slug: String }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
///
/// #[async_trait]
/// impl ModelEvents for post::ActiveModel {
///     async fn before_create(&mut self) -> EventResult {
///         // Set slug from title before creating
///         if self.slug.is_not_set() {
///             self.slug = Set(self.title.as_ref().to_lowercase());
///         }
///         Ok(())
///     }
///
///     async fn after_create(&self) -> EventResult {
///         // Send notification after creating
///         Ok(())
///     }
/// }
/// ```
#[async_trait]
pub trait ModelEvents: ActiveModelTrait {
    /// Called before creating a new model
    async fn before_create(&mut self) -> EventResult {
        Ok(())
    }

    /// Called after creating a new model
    async fn after_create(&self) -> EventResult {
        Ok(())
    }

    /// Called before updating a model
    async fn before_update(&mut self) -> EventResult {
        Ok(())
    }

    /// Called after updating a model
    async fn after_update(&self) -> EventResult {
        Ok(())
    }

    /// Called before deleting a model
    async fn before_delete(&mut self) -> EventResult {
        Ok(())
    }

    /// Called after deleting a model
    async fn after_delete(&self) -> EventResult {
        Ok(())
    }

    /// Called before saving (create or update)
    async fn before_save(&mut self) -> EventResult {
        Ok(())
    }

    /// Called after saving (create or update)
    async fn after_save(&self) -> EventResult {
        Ok(())
    }
}

/// Global event observer system
///
/// Allows registering observers for specific models
pub struct EventObserver {
    observers:
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<ObserverCallback>>>>,
}

type ObserverCallback = std::sync::Arc<dyn Fn(ModelEvent) -> EventResult + Send + Sync>;

impl EventObserver {
    pub fn new() -> Self {
        Self {
            observers: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Register an observer for a model
    pub fn observe<F>(&self, model_name: &str, callback: F)
    where
        F: Fn(ModelEvent) -> EventResult + Send + Sync + 'static,
    {
        let mut observers = self.observers.lock().unwrap();
        observers
            .entry(model_name.to_string())
            .or_default()
            .push(std::sync::Arc::new(callback));
    }

    /// Fire an event for a model
    pub fn fire(&self, model_name: &str, event: ModelEvent) -> EventResult {
        let callbacks = self
            .observers
            .lock()
            .unwrap()
            .get(model_name)
            .cloned()
            .unwrap_or_default();
        for callback in callbacks {
            callback(event)?;
        }

        Ok(())
    }
}

type Record<A> = <<A as ActiveModelTrait>::Entity as EntityTrait>::Model;

/// A typed SeaORM mutation with RustForge lifecycle hooks. Hooks run in order
/// and can reject the write before the transaction commits. Infallible
/// external notifications belong in the caller after the outer commit.
pub struct ModelMutation<A> {
    model: A,
    quiet: bool,
}

impl<A> ModelMutation<A>
where
    A: ActiveModelBehavior + ModelEvents + Send + Sync,
    Record<A>: IntoActiveModel<A>,
{
    pub fn new(model: A) -> Self {
        Self {
            model,
            quiet: false,
        }
    }

    /// Skip RustForge lifecycle callbacks while retaining SeaORM's model
    /// behaviors such as timestamps and validation.
    pub fn quietly(mut self) -> Self {
        self.quiet = true;
        self
    }

    pub async fn insert(self, db: &impl TransactionTrait) -> Result<Record<A>, DbErr> {
        self.save(db, true).await
    }

    pub async fn update(self, db: &impl TransactionTrait) -> Result<Record<A>, DbErr> {
        self.save(db, false).await
    }

    async fn save(mut self, db: &impl TransactionTrait, insert: bool) -> Result<Record<A>, DbErr> {
        let transaction = db.begin().await?;
        let changed = async {
            if !self.quiet {
                ModelEvents::before_save(&mut self.model).await?;
            }
            let updating = !insert && self.model.is_changed();
            if !self.quiet && insert {
                ModelEvents::before_create(&mut self.model).await?;
            } else if !self.quiet && updating {
                ModelEvents::before_update(&mut self.model).await?;
            }
            let record = if insert {
                self.model.insert(&transaction).await?
            } else {
                self.model.update(&transaction).await?
            };
            if !self.quiet {
                let stored = record.clone().into_active_model();
                if insert {
                    ModelEvents::after_create(&stored).await?;
                } else if updating {
                    ModelEvents::after_update(&stored).await?;
                }
                ModelEvents::after_save(&stored).await?;
            }
            Ok(record)
        }
        .await;
        finish(transaction, changed).await
    }

    pub async fn delete(mut self, db: &impl TransactionTrait) -> Result<DeleteResult, DbErr> {
        let transaction = db.begin().await?;
        let changed = async {
            if !self.quiet {
                ModelEvents::before_delete(&mut self.model).await?;
            }
            let deleted = self.model.clone().delete(&transaction).await?;
            if !self.quiet && deleted.rows_affected != 0 {
                ModelEvents::after_delete(&self.model).await?;
            }
            Ok(deleted)
        }
        .await;
        finish(transaction, changed).await
    }
}

async fn finish<T>(
    transaction: impl TransactionSession,
    result: Result<T, DbErr>,
) -> Result<T, DbErr> {
    match result {
        Ok(value) => {
            transaction.commit().await?;
            Ok(value)
        }
        Err(error) => {
            transaction.rollback().await?;
            Err(error)
        }
    }
}

impl Default for EventObserver {
    fn default() -> Self {
        Self::new()
    }
}

/// Macro to automatically implement timestamps
///
/// # Example
///
/// ```rust,no_run
/// use rf_orm::timestamps;
/// # mod post {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "posts")]
/// #     pub struct Model {
/// #         #[sea_orm(primary_key)] pub id: i32,
/// #         pub created_at: TimeDateTimeWithTimeZone,
/// #         pub updated_at: TimeDateTimeWithTimeZone,
/// #     }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
///
/// timestamps!(post::ActiveModel, created_at, updated_at);
/// ```
#[macro_export]
macro_rules! timestamps {
    ($model:ty, $created_at:ident, $updated_at:ident) => {
        #[async_trait::async_trait]
        impl $crate::events::ModelEvents for $model {
            async fn before_create(&mut self) -> $crate::events::EventResult {
                use sea_orm::ActiveValue::Set;
                use time::OffsetDateTime;

                let now = OffsetDateTime::now_utc();
                if self.$created_at.is_not_set() {
                    self.$created_at = Set(now);
                }
                if self.$updated_at.is_not_set() {
                    self.$updated_at = Set(now);
                }

                Ok(())
            }

            async fn before_update(&mut self) -> $crate::events::EventResult {
                use sea_orm::ActiveValue::Set;
                use time::OffsetDateTime;

                self.$updated_at = Set(OffsetDateTime::now_utc());

                Ok(())
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_observer() {
        let observer = EventObserver::new();

        observer.observe("Post", |event| {
            match event {
                ModelEvent::Creating => {
                    // Do something
                }
                ModelEvent::Created => {
                    // Do something
                }
                _ => {}
            }
            Ok(())
        });

        assert!(observer.fire("Post", ModelEvent::Creating).is_ok());
    }
}
