use rf_eloquent::{
    add_global_scope, has_many, remove_global_scope, without_global_scopes,
    without_global_scopes_async, EagerLoadRelation, EagerLoadable, EagerLoader, HasManyBuilder,
    HasManyRef, HasOneRef, ScopeBuilder, SoftDeleteScope,
};
use sea_orm::{ColumnTrait, ConnectionTrait, Database, EntityTrait, QueryFilter, QueryOrder};
use std::any::Any;

mod row {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "items")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub tenant_id: i32,
        pub parent_id: i32,
        pub deleted_at: Option<i32>,
        #[sea_orm(ignore)]
        pub children: Vec<Model>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

use row::{Column, Entity, Model};

impl EagerLoadable for Model {
    type PrimaryKey = i32;
    fn primary_key(&self) -> i32 {
        self.id
    }
    fn set_loaded_relation(&mut self, name: &str, data: Box<dyn Any + Send + Sync>) {
        assert_eq!(name, "children");
        self.children = *data.downcast::<Vec<Model>>().unwrap();
    }
    fn get_loaded_relation(&self, name: &str) -> Option<&(dyn Any + Send + Sync)> {
        (name == "children").then_some(&self.children as &(dyn Any + Send + Sync))
    }
}

fn ids(rows: &[Model]) -> Vec<i32> {
    let mut ids = rows.iter().map(|m| m.id).collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

fn skip_tenant() -> Vec<String> {
    vec!["tenant".into()]
}

#[tokio::test]
async fn global_scopes_are_isolated_across_await_tasks_nested_bypasses_and_cancellation() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared(
        "CREATE TABLE items (id INTEGER PRIMARY KEY, tenant_id INTEGER, parent_id INTEGER, deleted_at INTEGER);
         INSERT INTO items VALUES(1,1,0,NULL),(2,1,1,NULL),(3,2,1,NULL),(4,1,1,5),(5,2,0,NULL);",
    ).await.unwrap();
    add_global_scope::<Entity, _>("tenant", |q| q.filter(Column::TenantId.eq(1)));
    add_global_scope::<Entity, _>("visible", |q| q.filter(Column::DeletedAt.is_null()));
    let query = rf_eloquent::ScopedCondition::all()
        .predicate(Column::ParentId.eq(1))
        .nested(
            rf_eloquent::ScopedCondition::any()
                .predicate(Column::Id.eq(2))
                .predicate(Column::Id.eq(3))
                .predicate(Column::Id.eq(4))
                .without_global_scope("tenant"),
        )
        .apply(Entity::find());
    assert_eq!(ids(&query.all(&db).await.unwrap()), [2, 3]);
    let explicitly_scoped = rf_eloquent::ScopedCondition::all()
        .nested(rf_eloquent::ScopedCondition::all().without_global_scope("tenant"))
        .apply(Entity::find().filter(Column::TenantId.eq(1)));
    assert_eq!(ids(&explicitly_scoped.all(&db).await.unwrap()), [1, 2]);
    let mut loader = EagerLoader::new(db.clone());
    loader
        .register_has_many::<Model, Entity>("children", Column::ParentId)
        .unwrap();

    let (started, wait_start) = tokio::sync::oneshot::channel();
    let (finish, wait_finish) = tokio::sync::oneshot::channel();
    let bypass = without_global_scopes_async::<Entity, _>(skip_tenant(), async {
        started.send(()).unwrap();
        wait_finish.await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(
            ids(&ScopeBuilder::<Entity>::new().get(&db).await.unwrap()),
            [1, 2, 3, 5]
        );
        let all = without_global_scopes::<Entity, _, _>(
            vec!["visible".into()],
            ScopeBuilder::<Entity>::new,
        );
        assert_eq!(ids(&all.get(&db).await.unwrap()), [1, 2, 3, 4, 5]);
        let all = without_global_scopes_async::<Entity, _>(vec!["visible".into()], async {
            tokio::task::yield_now().await;
            ScopeBuilder::<Entity>::new().get(&db).await.unwrap()
        })
        .await;
        assert_eq!(all.len(), 5);
        let child_db = db.clone();
        let child =
            tokio::spawn(
                async move { ScopeBuilder::<Entity>::new().get(&child_db).await.unwrap() },
            );
        assert_eq!(ids(&child.await.unwrap()), [1, 2]);
        assert_eq!(
            ids(&has_many::<Entity, Model, _>(&db, 1, Column::ParentId)
                .await
                .unwrap()),
            [2, 3]
        );
    });
    let ordinary = async {
        wait_start.await.unwrap();
        let base = Entity::find()
            .filter(Column::ParentId.eq(0))
            .order_by_asc(Column::Id);
        let roots = loader
            .load_query(base, &[EagerLoadRelation::new("children")])
            .await
            .unwrap();
        assert_eq!(ids(&roots), [1]);
        assert_eq!(ids(&roots[0].children), [2]);
        assert_eq!(
            ids(&has_many::<Entity, Model, _>(&db, 1, Column::ParentId)
                .await
                .unwrap()),
            [2]
        );
        assert_eq!(
            HasManyRef::<Entity>::new(Column::ParentId, 1)
                .count(&db)
                .await
                .unwrap(),
            1
        );
        assert!(!HasOneRef::<Entity>::new(Column::Id, 3)
            .exists(&db)
            .await
            .unwrap());
        assert_eq!(
            ids(
                &ScopeBuilder::from_select(Entity::find().filter(Column::ParentId.eq(0)))
                    .get(&db)
                    .await
                    .unwrap()
            ),
            [1]
        );
        finish.send(()).unwrap();
    };
    tokio::join!(bypass, ordinary);

    let mut future = Box::pin(without_global_scopes_async::<Entity, _>(
        skip_tenant(),
        async {
            let _query = ScopeBuilder::<Entity>::new();
            std::future::pending::<()>().await;
        },
    ));
    assert!(futures::poll!(&mut future).is_pending());
    assert_eq!(
        ids(&ScopeBuilder::<Entity>::new().get(&db).await.unwrap()),
        [1, 2]
    );
    drop(future);
    assert!(std::panic::catch_unwind(|| {
        without_global_scopes::<Entity, _, _>(skip_tenant(), || panic!("abort bypass"));
    })
    .is_err());
    assert_eq!(
        ids(&ScopeBuilder::<Entity>::new().get(&db).await.unwrap()),
        [1, 2]
    );

    remove_global_scope::<Entity>("visible");
    assert_eq!(
        HasManyBuilder::<Entity>::new(db.clone(), Column::ParentId, 1)
            .limit(1)
            .count()
            .await
            .unwrap(),
        1
    );
    let all = SoftDeleteScope::<Entity>::new()
        .with_trashed()
        .query(Column::DeletedAt)
        .all(&db)
        .await
        .unwrap();
    assert_eq!(ids(&all), [1, 2, 4]);

    // Changes during the callback apply to the next query. Exiting an
    // exception must never overwrite a replacement registered in the meantime.
    add_global_scope::<Entity, _>("one_shot", |q| {
        remove_global_scope::<Entity>("one_shot");
        q.filter(Column::Id.eq(1))
    });
    assert_eq!(
        ids(&ScopeBuilder::<Entity>::new().get(&db).await.unwrap()),
        [1]
    );
    assert_eq!(
        ids(&ScopeBuilder::<Entity>::new().get(&db).await.unwrap()),
        [1, 2, 4]
    );
    without_global_scopes::<Entity, _, _>(skip_tenant(), || {
        add_global_scope::<Entity, _>("tenant", |q| q.filter(Column::TenantId.eq(2)));
    });
    assert_eq!(
        ids(&ScopeBuilder::<Entity>::new().get(&db).await.unwrap()),
        [3, 5]
    );
    remove_global_scope::<Entity>("tenant");
}
