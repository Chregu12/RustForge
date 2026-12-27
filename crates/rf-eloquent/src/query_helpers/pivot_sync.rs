use crate::eager_loading_impl::parent_key;
use sea_orm::{sea_query::Query, *};
use std::collections::HashSet;

// Two parameters per inserted row, including on older SQLite builds.
const BATCH: usize = 400;

pub(super) fn validate<PE: EntityTrait>(
    parent: &Value,
    foreign: PE::Column,
    related: PE::Column,
) -> Result<(), DbErr> {
    if foreign.as_str() == related.as_str() {
        return Err(DbErr::Custom("Pivot columns must be distinct".into()));
    }
    require_id(parent)
}

pub(super) fn require_id(value: &Value) -> Result<(), DbErr> {
    if value == &value.as_null() {
        return Err(DbErr::Custom("Pivot IDs must not be null".into()));
    }
    Ok(())
}

pub(super) async fn insert<PE: EntityTrait>(
    db: &impl ConnectionTrait,
    parent: &Value,
    values: &[Value],
    foreign: PE::Column,
    related: PE::Column,
) -> Result<(), DbErr> {
    for chunk in values.chunks(BATCH) {
        let mut insert = Query::insert();
        insert
            .into_table(PE::default().table_ref())
            .columns([foreign, related]);
        for id in chunk {
            insert
                .values([parent.clone().into(), id.clone().into()])
                .map_err(|error| DbErr::Custom(error.to_string()))?;
        }
        db.execute(&insert).await?;
    }
    Ok(())
}

pub(super) async fn replace<PE: EntityTrait>(
    db: &DatabaseConnection,
    parent: Value,
    ids: Vec<Value>,
    foreign: PE::Column,
    related: PE::Column,
) -> Result<(), DbErr> {
    let parent = crate::keys::binding(foreign, parent)?;
    validate::<PE>(&parent, foreign, related)?;
    let mut requested = HashSet::with_capacity(ids.len());
    let mut unique = Vec::with_capacity(ids.len());
    for id in ids {
        let id = crate::keys::binding(related, id)?;
        require_id(&id)?;
        if requested.insert(parent_key(&id)) {
            unique.push(id);
        }
    }

    // Acquire a write transaction before reading the current set. On a
    // serialization conflict the caller gets an error and can retry the set.
    let options = if db.get_database_backend() == DbBackend::Sqlite {
        TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            ..Default::default()
        }
    } else {
        TransactionOptions {
            isolation_level: Some(IsolationLevel::Serializable),
            ..Default::default()
        }
    };
    let transaction = db.begin_with_options(options).await?;
    let change = async {
        // Writes address all links for this parent. A read filter cannot
        // safely define which hidden links to keep during replacement.
        let previous = PE::find()
            .filter(foreign.eq(parent.clone()))
            .all(&transaction)
            .await?;
        let mut removed = Vec::new();
        let mut retained = HashSet::new();
        for row in previous {
            let id = row.get(related);
            require_id(&id)?;
            let key = parent_key(&id);
            if requested.contains(&key) {
                retained.insert(key);
            } else {
                removed.push(id);
            }
        }
        for chunk in removed.chunks(BATCH) {
            PE::delete_many()
                .filter(foreign.eq(parent.clone()))
                .filter(related.is_in(chunk.iter().cloned()))
                .exec(&transaction)
                .await?;
        }
        unique.retain(|id| !retained.contains(&parent_key(id)));
        insert::<PE>(&transaction, &parent, &unique, foreign, related).await
    }
    .await;
    match change {
        Ok(()) => transaction.commit().await,
        Err(error) => {
            transaction.rollback().await?;
            Err(error)
        }
    }
}
