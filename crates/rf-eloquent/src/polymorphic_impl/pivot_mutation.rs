use super::polymorphic::{
    count_matches, exact_morph_type, matches_exist, PolymorphicError, PolymorphicResult,
};
use sea_orm::{
    sea_query::{
        Asterisk, ColumnType, Condition, DynIden, Expr, ExprTrait, IntoTableRef, JoinType, Query,
        SelectStatement, TableRef,
    },
    ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr,
    EntityTrait, FromQueryResult, IsolationLevel, Iterable, PrimaryKeyToColumn, QueryTrait,
    SqliteTransactionMode, TransactionOptions, TransactionTrait,
};
use std::collections::BTreeSet;

// Three parameters per inserted row. Leave room below SQLite's historical
// 999-bind limit and keep statements bounded on both backends.
const BATCH: usize = 250;
const ENTITY_ALIAS: &str = "rf_morph_entity";
const PIVOT_ALIAS: &str = "rf_morph_pivot";

pub(super) enum Mutation {
    Attach,
    Detach,
    Sync,
    Toggle,
}

pub(super) enum FixedSide {
    Parent(i64),
    Related(i64),
}

pub(super) struct Pivot<'a> {
    table: TableRef,
    lock_table: String,
    morph_kind: DynIden,
    fixed_key: DynIden,
    variable_key: DynIden,
    morph_type: &'a str,
    fixed_id: i64,
}

impl<'a> Pivot<'a> {
    pub(super) fn new(
        table: &str,
        relation: &str,
        related_key: &str,
        morph_type: &'a str,
        side: FixedSide,
    ) -> PolymorphicResult<Self> {
        let (table_ref, lock_table) = match table.split_once('.') {
            Some((schema, table)) => {
                check_identifier(schema)?;
                check_identifier(table)?;
                (
                    (schema.to_owned(), table.to_owned()).into_table_ref(),
                    format!("\"{schema}\".\"{table}\""),
                )
            }
            None => {
                check_identifier(table)?;
                (table.to_owned().into_table_ref(), format!("\"{table}\""))
            }
        };
        let morph_kind = format!("{relation}_type");
        let morph_id = format!("{relation}_id");
        for identifier in [relation, &morph_kind, &morph_id, related_key] {
            check_identifier(identifier)?;
        }
        if related_key.eq_ignore_ascii_case(&morph_kind)
            || related_key.eq_ignore_ascii_case(&morph_id)
        {
            return Err(PolymorphicError::MissingMorphColumns(
                "The related key must differ from the morph columns".into(),
            ));
        }
        if morph_type.trim().is_empty() || morph_type.chars().any(char::is_control) {
            return Err(PolymorphicError::InvalidMorphType(
                "Expected a non-empty morph type without control characters".into(),
            ));
        }

        let (fixed_key, variable_key, fixed_id) = match side {
            FixedSide::Parent(id) => (morph_id, related_key.to_owned(), id),
            FixedSide::Related(id) => (related_key.to_owned(), morph_id, id),
        };
        Ok(Self {
            table: table_ref,
            lock_table,
            morph_kind: morph_kind.into(),
            fixed_key: fixed_key.into(),
            variable_key: variable_key.into(),
            morph_type,
            fixed_id,
        })
    }

    pub(super) async fn get<E: EntityTrait, T: FromQueryResult>(
        &self,
        db: &DatabaseConnection,
        entity: E,
    ) -> PolymorphicResult<Vec<T>> {
        let backend = db.get_database_backend();
        let mut query = self.read_scope(backend, entity)?;
        query.expr(Expr::col((ENTITY_ALIAS, Asterisk)));
        Ok(T::find_by_statement(backend.build(&query)).all(db).await?)
    }

    pub(super) async fn count<E: EntityTrait>(
        &self,
        db: &DatabaseConnection,
        entity: E,
    ) -> PolymorphicResult<u64> {
        count_matches(db, self.read_scope(db.get_database_backend(), entity)?).await
    }

    pub(super) async fn exists<E: EntityTrait>(
        &self,
        db: &DatabaseConnection,
        entity: E,
    ) -> PolymorphicResult<bool> {
        matches_exist(db, self.read_scope(db.get_database_backend(), entity)?).await
    }

    fn read_scope<E: EntityTrait>(
        &self,
        backend: DbBackend,
        entity: E,
    ) -> PolymorphicResult<SelectStatement> {
        let mut keys = E::PrimaryKey::iter();
        let key = keys
            .next()
            .map(PrimaryKeyToColumn::into_column)
            .filter(|key| {
                keys.next().is_none()
                    && matches!(
                        key.def().get_column_type(),
                        ColumnType::TinyInteger
                            | ColumnType::SmallInteger
                            | ColumnType::Integer
                            | ColumnType::BigInteger
                            | ColumnType::TinyUnsigned
                            | ColumnType::SmallUnsigned
                            | ColumnType::Unsigned
                            | ColumnType::BigUnsigned
                    )
            })
            .ok_or_else(|| {
                PolymorphicError::MissingMorphColumns(
                    "A polymorphic pivot endpoint needs one integer primary key".into(),
                )
            })?;
        let (_, key) = key.as_column_ref();
        // Apply registered endpoint filters before aliasing. Use table.* here
        // so count and exists also work with partial endpoint projections.
        let mut source = E::find();
        QueryTrait::query(&mut source)
            .from_clear()
            .from(entity.table_ref());
        let mut source = crate::scopes::apply_global_scopes(source).into_query();
        source.clear_selects().expr(Expr::col((entity, Asterisk)));
        Ok(Query::select()
            .from_subquery(source, ENTITY_ALIAS)
            .join_as(
                JoinType::InnerJoin,
                self.table.clone(),
                PIVOT_ALIAS,
                Expr::col((ENTITY_ALIAS, key)).equals((PIVOT_ALIAS, self.variable_key.clone())),
            )
            .cond_where(self.condition(backend, Some(PIVOT_ALIAS)))
            .take())
    }

    pub(super) async fn apply(
        &self,
        db: &DatabaseConnection,
        mut ids: Vec<i64>,
        mutation: Mutation,
    ) -> PolymorphicResult<()> {
        let backend = db.get_database_backend();
        let options = match backend {
            DbBackend::Sqlite => TransactionOptions {
                sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
                ..Default::default()
            },
            DbBackend::Postgres => TransactionOptions {
                isolation_level: Some(IsolationLevel::ReadCommitted),
                ..Default::default()
            },
            _ => {
                return Err(PolymorphicError::NotImplemented(
                    "Pivot mutations require SQLite or PostgreSQL".into(),
                ));
            }
        };
        if ids.is_empty() && !matches!(mutation, Mutation::Sync) {
            return Ok(());
        }
        ids.sort_unstable();
        ids.dedup();

        let transaction = db.begin_with_options(options).await?;
        if backend == DbBackend::Postgres {
            // Forward and inverse callers may overlap even when no link
            // exists yet. Serialize writers on the physical pivot table.
            transaction
                .execute_unprepared(&format!(
                    "LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE",
                    self.lock_table
                ))
                .await?;
        }
        match self.mutate(&transaction, &ids, mutation).await {
            Ok(()) => transaction.commit().await?,
            Err(error) => {
                transaction.rollback().await?;
                return Err(error.into());
            }
        }
        Ok(())
    }

    async fn mutate(
        &self,
        db: &DatabaseTransaction,
        ids: &[i64],
        mutation: Mutation,
    ) -> Result<(), DbErr> {
        if matches!(mutation, Mutation::Detach) {
            return self.remove(db, ids).await;
        }

        let requested: BTreeSet<_> = ids.iter().copied().collect();
        let mut current = BTreeSet::new();
        if matches!(mutation, Mutation::Sync) {
            self.load_current(db, None, &mut current).await?;
        } else {
            for batch in ids.chunks(BATCH) {
                self.load_current(db, Some(batch), &mut current).await?;
            }
        }
        let removed: Vec<_> = match mutation {
            Mutation::Sync => current.difference(&requested).copied().collect(),
            Mutation::Toggle => current.intersection(&requested).copied().collect(),
            _ => Vec::new(),
        };
        let inserted: Vec<_> = requested.difference(&current).copied().collect();
        self.remove(db, &removed).await?;
        self.insert(db, &inserted).await
    }

    async fn load_current(
        &self,
        db: &DatabaseTransaction,
        ids: Option<&[i64]>,
        current: &mut BTreeSet<i64>,
    ) -> Result<(), DbErr> {
        let backend = db.get_database_backend();
        let key = Expr::col(self.variable_key.clone());
        let selected = if backend == DbBackend::Postgres {
            key.clone().cast_as("BIGINT")
        } else {
            key.clone()
        };
        let mut query = Query::select();
        query
            .expr_as(selected, "pivot_id")
            .from(self.table.clone())
            .cond_where(self.condition(backend, None));
        if let Some(ids) = ids {
            query.and_where(key.is_in(ids.iter().copied()));
        }
        for row in db.query_all(&query).await? {
            current.insert(row.try_get::<i64>("", "pivot_id")?);
        }
        Ok(())
    }

    async fn remove(&self, db: &DatabaseTransaction, ids: &[i64]) -> Result<(), DbErr> {
        for batch in ids.chunks(BATCH) {
            let mut query = Query::delete();
            query
                .from_table(self.table.clone())
                .cond_where(self.condition(db.get_database_backend(), None))
                .and_where(Expr::col(self.variable_key.clone()).is_in(batch.iter().copied()));
            db.execute(&query).await?;
        }
        Ok(())
    }

    async fn insert(&self, db: &DatabaseTransaction, ids: &[i64]) -> Result<(), DbErr> {
        for batch in ids.chunks(BATCH) {
            let mut query = Query::insert();
            query.into_table(self.table.clone()).columns([
                self.morph_kind.clone(),
                self.fixed_key.clone(),
                self.variable_key.clone(),
            ]);
            for &id in batch {
                query
                    .values([self.morph_type.into(), self.fixed_id.into(), id.into()])
                    .map_err(|error| DbErr::Custom(error.to_string()))?;
            }
            db.execute(&query).await?;
        }
        Ok(())
    }

    fn condition(&self, backend: DbBackend, alias: Option<&'static str>) -> Condition {
        let column = |key: &DynIden| match alias {
            Some(alias) => Expr::col((alias, key.clone())),
            None => Expr::col(key.clone()),
        };
        Condition::all()
            .add(exact_morph_type(
                backend,
                column(&self.morph_kind),
                self.morph_type,
            ))
            .add(column(&self.fixed_key).eq(self.fixed_id))
    }
}

fn check_identifier(value: &str) -> PolymorphicResult<()> {
    if value.len() > 63
        || !value
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(PolymorphicError::MissingMorphColumns(
            "Pivot identifiers must be ASCII SQL identifier components of at most 63 bytes".into(),
        ));
    }
    Ok(())
}
