#![cfg(feature = "sqlite")]

use rf_orm::events::{EventResult, ModelEvents, ModelMutation};
use sea_orm::{
    ConnectionTrait, Database, DbErr, EntityTrait, IntoActiveModel, PaginatorTrait, Set,
    TransactionTrait,
};
use std::sync::Mutex;

mod note {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "notes")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub title: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

static EVENTS: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

fn event(name: &'static str) {
    EVENTS.lock().unwrap().push(name);
}

fn observed() -> Vec<&'static str> {
    std::mem::take(&mut *EVENTS.lock().unwrap())
}

#[async_trait::async_trait]
impl ModelEvents for note::ActiveModel {
    async fn before_save(&mut self) -> EventResult {
        event("saving");
        let title = self.title.as_ref().trim().to_owned();
        if &title != self.title.as_ref() {
            self.title = Set(title);
        }
        Ok(())
    }
    async fn before_create(&mut self) -> EventResult {
        event("creating");
        if self.title.as_ref().is_empty() {
            return Err(DbErr::Custom("title required".into()));
        }
        Ok(())
    }
    async fn after_create(&self) -> EventResult {
        assert!(*self.id.as_ref() > 0);
        event("created");
        Ok(())
    }
    async fn before_update(&mut self) -> EventResult {
        event("updating");
        Ok(())
    }
    async fn after_update(&self) -> EventResult {
        event("updated");
        if self.title.as_ref() == "reject update" {
            return Err(DbErr::Custom("update rejected by lifecycle".into()));
        }
        Ok(())
    }
    async fn after_save(&self) -> EventResult {
        event("saved");
        Ok(())
    }
    async fn before_delete(&mut self) -> EventResult {
        event("deleting");
        Ok(())
    }
    async fn after_delete(&self) -> EventResult {
        event("deleted");
        Ok(())
    }
}

#[tokio::test]
async fn lifecycle_order_quiet_mode_and_savepoint_rollback_on_live_sqlite() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared("CREATE TABLE notes (id INTEGER PRIMARY KEY, title TEXT NOT NULL)")
        .await
        .unwrap();

    let blank = note::ActiveModel {
        title: Set("   ".into()),
        ..Default::default()
    };
    assert!(ModelMutation::new(blank).insert(&db).await.is_err());
    assert_eq!(observed(), ["saving", "creating"]);
    assert_eq!(note::Entity::find().count(&db).await.unwrap(), 0);

    let note = ModelMutation::new(note::ActiveModel {
        title: Set(" original ".into()),
        ..Default::default()
    })
    .insert(&db)
    .await
    .unwrap();
    assert_eq!(note.title, "original");
    assert_eq!(observed(), ["saving", "creating", "created", "saved"]);
    let unchanged = ModelMutation::new(note.clone().into_active_model())
        .update(&db)
        .await
        .unwrap();
    assert_eq!(unchanged, note);
    assert_eq!(observed(), ["saving", "saved"]);

    let outer = db.begin().await.unwrap();
    let mut update = note.clone().into_active_model();
    update.title = Set("reject update".into());
    assert!(ModelMutation::new(update).update(&outer).await.is_err());
    assert_eq!(observed(), ["saving", "updating", "updated"]);
    let stored = note::Entity::find_by_id(note.id)
        .one(&outer)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.title, "original");
    let mut quiet = stored.into_active_model();
    quiet.title = Set("  quiet  ".into());
    let stored = ModelMutation::new(quiet)
        .quietly()
        .update(&outer)
        .await
        .unwrap();
    assert_eq!(stored.title, "  quiet  ");
    assert!(observed().is_empty());
    outer.commit().await.unwrap();

    assert_eq!(
        ModelMutation::new(stored.into_active_model())
            .delete(&db)
            .await
            .unwrap()
            .rows_affected,
        1
    );
    assert_eq!(observed(), ["deleting", "deleted"]);
    assert_eq!(note::Entity::find().count(&db).await.unwrap(), 0);
}
