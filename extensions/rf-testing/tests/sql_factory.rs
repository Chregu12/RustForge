#![cfg(feature = "orm")]

use rf_testing::factory::sql::SqlFactory;
use sea_orm::{
    ColumnTrait, ConnectionTrait, Database, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder,
    Set, TransactionTrait,
};

mod parent {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "owners")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub name: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod child {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "pets")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub owner_id: i32,
        pub label: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::parent::Entity",
            from = "Column::OwnerId",
            to = "super::parent::Column::Id"
        )]
        Owner,
    }

    impl Related<super::parent::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Owner.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

#[tokio::test]
async fn factory_persists_relationships_and_rolls_back_entire_batch_on_callback_failure() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared(
        "CREATE TABLE owners (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE pets (
            id INTEGER PRIMARY KEY, owner_id INTEGER NOT NULL REFERENCES owners(id), label TEXT NOT NULL
         );
         CREATE TABLE audit (owner_id INTEGER REFERENCES owners(id), event TEXT);",
    ).await.unwrap();

    let owners = SqlFactory::new(|| parent::ActiveModel {
        name: Set("test owner".into()),
        ..Default::default()
    })
    .state(|model| model.name = Set("default state".into()))
    .sequence(|sequence, model| {
        model.name = Set(format!(
            "owner {} of {}",
            sequence.index + 1,
            sequence.count
        ))
    })
    .after_making(|_, model| {
        model.name = Set(model.name.clone().unwrap().to_uppercase());
        Ok(())
    });

    let pets = SqlFactory::new(|| child::ActiveModel {
        label: Set("default pet".into()),
        ..Default::default()
    })
    .sequence(|sequence, model| model.label = Set(format!("pet {}", sequence.index + 1)));

    assert_eq!(
        owners.make_many(2).unwrap()[1].name,
        Set("OWNER 2 OF 2".into())
    );
    assert_eq!(parent::Entity::find().count(&db).await.unwrap(), 0);
    let saved = owners
        .clone()
        .has_children_with(pets.clone(), 2, |owner, pet| {
            pet.label = Set(format!("{} / {}", owner.name, pet.label.clone().unwrap()));
        })
        .create_many(&db, 2)
        .await
        .unwrap();
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[0].name, "OWNER 1 OF 2");
    let children = child::Entity::find()
        .filter(child::Column::OwnerId.eq(saved[1].id))
        .order_by_asc(child::Column::Id)
        .all(&db)
        .await
        .unwrap();
    assert_eq!(
        children
            .iter()
            .map(|pet| pet.label.as_str())
            .collect::<Vec<_>>(),
        ["OWNER 2 OF 2 / pet 1", "OWNER 2 OF 2 / pet 2"]
    );

    let explicitly_linked = pets
        .clone()
        .for_existing::<parent::Entity>(&saved[0])
        .unwrap()
        .create(&db)
        .await
        .unwrap();
    assert_eq!(explicitly_linked.owner_id, saved[0].id);
    let new_owner = pets
        .clone()
        .for_parent::<parent::Entity>(owners.clone())
        .create(&db)
        .await
        .unwrap();
    assert!(parent::Entity::find_by_id(new_owner.owner_id)
        .one(&db)
        .await
        .unwrap()
        .is_some());

    let failing = owners.has_children(pets, 1).after_creating(|model, tx| {
        Box::pin(async move {
            use sea_orm::{DbBackend, Statement};
            tx.execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "INSERT INTO audit (owner_id, event) VALUES (?, 'created')",
                [model.id.into()],
            ))
            .await?;
            if model.name.starts_with("OWNER 2 ") {
                return Err(sea_orm::DbErr::Custom(
                    "intentional callback failure".into(),
                ));
            }
            Ok(())
        })
    });
    let outer = db.begin().await.unwrap();
    assert!(failing.create_many(&outer, 2).await.is_err());
    outer.commit().await.unwrap();
    assert_eq!(parent::Entity::find().count(&db).await.unwrap(), 3);
    assert_eq!(child::Entity::find().count(&db).await.unwrap(), 6);
    let audit = db
        .query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DbBackend::Sqlite,
            "SELECT COUNT(*) AS count FROM audit",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(audit.try_get::<i64>("", "count").unwrap(), 0);
}

mod label {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "labels")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub name: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

mod owner_label {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "owner_labels")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub owner_id: i32,
        #[sea_orm(primary_key)]
        pub label_id: i32,
        pub ordinal: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "super::parent::Entity",
            from = "Column::OwnerId",
            to = "super::parent::Column::Id"
        )]
        Owner,
        #[sea_orm(
            belongs_to = "super::label::Entity",
            from = "Column::LabelId",
            to = "super::label::Column::Id"
        )]
        Label,
    }

    impl Related<super::parent::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Owner.def()
        }
    }

    impl Related<super::label::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Label.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

#[tokio::test]
async fn factory_builds_pivot_rows_and_rolls_back_failed_pivots() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared(
        "CREATE TABLE owners (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE labels (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE owner_labels (
             owner_id INTEGER NOT NULL REFERENCES owners(id),
             label_id INTEGER NOT NULL REFERENCES labels(id),
             ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
             PRIMARY KEY (owner_id, label_id)
         );",
    )
    .await
    .unwrap();

    let parents = SqlFactory::new(|| parent::ActiveModel {
        name: Set("owner".into()),
        ..Default::default()
    });
    let labels = SqlFactory::new(|| label::ActiveModel {
        ..Default::default()
    })
    .sequence(|sequence, model| model.name = Set(format!("label-{}", sequence.index)));
    let links = SqlFactory::new(|| owner_label::ActiveModel {
        ..Default::default()
    })
    .sequence(|sequence, model| model.ordinal = Set(sequence.index as i32));
    let owner = parents
        .clone()
        .has_attached(labels.clone(), links.clone(), 2)
        .create(&db)
        .await
        .unwrap();
    let pivots = owner_label::Entity::find()
        .filter(owner_label::Column::OwnerId.eq(owner.id))
        .order_by_asc(owner_label::Column::Ordinal)
        .all(&db)
        .await
        .unwrap();
    assert_eq!(pivots.len(), 2);
    assert_ne!(pivots[0].label_id, pivots[1].label_id);
    assert_eq!(pivots[1].ordinal, 1);
    assert_eq!(
        label::Entity::find_by_id(pivots[1].label_id)
            .one(&db)
            .await
            .unwrap()
            .unwrap()
            .name,
        "label-1"
    );

    let invalid = links.sequence(|sequence, row| {
        if sequence.index == 1 {
            row.ordinal = Set(-1);
        }
    });
    assert!(parents
        .has_attached(labels, invalid, 2)
        .create(&db)
        .await
        .is_err());
    assert_eq!(parent::Entity::find().count(&db).await.unwrap(), 1);
    assert_eq!(label::Entity::find().count(&db).await.unwrap(), 2);
    assert_eq!(owner_label::Entity::find().count(&db).await.unwrap(), 2);
}
