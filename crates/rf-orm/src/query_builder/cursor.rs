use super::QueryBuilder;
use sea_orm::{
    sea_query::{FromValueTuple, IntoValueTuple, ValueTuple},
    ColumnTrait, Condition, ConnectionTrait, DbErr, EntityTrait, Iterable, ModelTrait,
    PrimaryKeyToColumn, PrimaryKeyTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait, Select,
};
use serde::{Deserialize, Serialize};

/// A direction and primary-key boundary for a keyset page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeysetCursor<K> {
    After(K),
    Before(K),
}

/// The traversal order of the entity's complete primary key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeysetOrder {
    #[default]
    Ascending,
    Descending,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeysetPage<M, K> {
    pub data: Vec<M>,
    pub previous: Option<KeysetCursor<K>>,
    pub next: Option<KeysetCursor<K>>,
}

type Key<E> = <<E as EntityTrait>::PrimaryKey as PrimaryKeyTrait>::ValueType;

impl<E: EntityTrait> QueryBuilder<E> {
    /// Page by the complete, non-null primary key, including composite keys.
    /// The supplied select's filters remain in effect. Page traversal owns
    /// the ordering, limit and offset. Reapply authorization on every call.
    pub async fn cursor_paginate(
        self,
        size: u32,
        order: KeysetOrder,
        cursor: Option<KeysetCursor<Key<E>>>,
    ) -> Result<KeysetPage<E::Model, Key<E>>, DbErr> {
        let query = self.materialize();
        paginate_keyset(query.db.as_ref(), query.select, size, order, cursor).await
    }
}

/// Page a SeaORM select on a caller-owned connection or transaction.
pub async fn paginate_keyset<E: EntityTrait>(
    db: &impl ConnectionTrait,
    mut base: Select<E>,
    size: u32,
    order: KeysetOrder,
    cursor: Option<KeysetCursor<Key<E>>>,
) -> Result<KeysetPage<E::Model, Key<E>>, DbErr> {
    if size == 0 {
        return Err(DbErr::Custom("cursor page size must be positive".into()));
    }
    QueryTrait::query(&mut base)
        .clear_order_by()
        .reset_offset()
        .reset_limit();

    let columns: Vec<_> = E::PrimaryKey::iter()
        .map(PrimaryKeyToColumn::into_column)
        .collect();
    let ascending = order == KeysetOrder::Ascending;
    let before = matches!(cursor, Some(KeysetCursor::Before(_)));
    let had_boundary = cursor.is_some();
    let forward = ascending != before;
    let mut window = base.clone();
    if let Some(cursor) = cursor {
        let boundary = match cursor {
            KeysetCursor::After(id) | KeysetCursor::Before(id) => id.into_value_tuple(),
        };
        window = window.filter(seek(&columns, &boundary, forward)?);
    }
    for &column in &columns {
        window = if forward {
            window.order_by_asc(column)
        } else {
            window.order_by_desc(column)
        };
    }
    let mut data = window.limit(u64::from(size) + 1).all(db).await?;
    let more_in_direction = data.len() > size as usize;
    if more_in_direction {
        data.pop();
    }
    if before {
        data.reverse();
    }
    let (Some(first), Some(last)) = (data.first(), data.last()) else {
        return Ok(KeysetPage {
            data,
            next: None,
            previous: None,
        });
    };
    let first = first.get_primary_key_value();
    let last = last.get_primary_key_value();
    check_key(&columns, &first)?;
    check_key(&columns, &last)?;

    let (earlier, later) = if before {
        let later = base
            .filter(seek(&columns, &last, ascending)?)
            .one(db)
            .await?
            .is_some();
        (more_in_direction, later)
    } else {
        let earlier = had_boundary
            && base
                .filter(seek(&columns, &first, !ascending)?)
                .one(db)
                .await?
                .is_some();
        (earlier, more_in_direction)
    };
    let previous = earlier.then(|| KeysetCursor::Before(Key::<E>::from_value_tuple(first)));
    let next = later.then(|| KeysetCursor::After(Key::<E>::from_value_tuple(last)));
    Ok(KeysetPage {
        data,
        previous,
        next,
    })
}

fn check_key<C>(columns: &[C], key: &ValueTuple) -> Result<(), DbErr> {
    if columns.is_empty() || columns.len() != key.arity() || key.iter().any(|part| !part.is_some())
    {
        Err(DbErr::Custom(
            "cursor requires a complete non-null primary key".into(),
        ))
    } else {
        Ok(())
    }
}

fn seek<C: ColumnTrait>(
    columns: &[C],
    key: &ValueTuple,
    greater: bool,
) -> Result<Condition, DbErr> {
    check_key(columns, key)?;
    let mut lexicographic = Condition::any();
    let mut preceding = Condition::all();
    for (&column, value) in columns.iter().zip(key.iter()) {
        let comparison = if greater {
            column.gt(value.clone())
        } else {
            column.lt(value.clone())
        };
        lexicographic = lexicographic.add(preceding.clone().add(comparison));
        preceding = preceding.add(column.eq(value.clone()));
    }
    Ok(lexicographic)
}
