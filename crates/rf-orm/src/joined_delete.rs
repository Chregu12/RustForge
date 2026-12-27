//! Typed, single-target deletes with optional related-row predicates.

use sea_orm::{
    sea_query::{Expr, ExprTrait, Query},
    ColumnTrait, Condition, ConnectionTrait, DbBackend, DbErr, EntityTrait, IdenStatic, Iterable,
    Order, PrimaryKeyToColumn, Statement, Value,
};
use std::marker::PhantomData;

/// Delete rows from one entity under an explicit equality scope.
///
/// Related-row predicates refer to a different entity and use one or more
/// column pairs. The database checks the related rows and deletes the target
/// rows in a single statement. Like a query-builder delete, this is a physical
/// delete and does not load models or dispatch per-model events.
pub struct DeleteBuilder<E: EntityTrait> {
    condition: Condition,
    limit: Option<u64>,
    ordering: Vec<(E::Column, Order)>,
    entity: PhantomData<E>,
}

impl<E: EntityTrait> DeleteBuilder<E> {
    /// Start a delete with a bound equality predicate on the target entity.
    pub fn where_eq(column: E::Column, value: impl Into<Value>) -> Self {
        Self {
            condition: Condition::all().add(column.eq(value)),
            limit: None,
            ordering: Vec::new(),
            entity: PhantomData,
        }
    }

    /// Narrow the target scope with another bound equality predicate.
    pub fn and_where_eq(mut self, column: E::Column, value: impl Into<Value>) -> Self {
        self.condition = self.condition.add(column.eq(value));
        self
    }

    /// Match deletion targets with a related row satisfying every column
    /// pair and the supplied filter.
    ///
    /// For tenant-local IDs, pass the tenant columns as an additional pair.
    /// Use typed column expressions and bound values in the related filter.
    pub fn where_related<R: EntityTrait>(
        self,
        pairs: impl IntoIterator<Item = (E::Column, R::Column)>,
        filter: Condition,
    ) -> Result<Self, DbErr> {
        self.with_related::<R>(pairs, filter, false)
    }

    /// Match deletion targets without a related row satisfying the pairs and filter.
    pub fn where_not_related<R: EntityTrait>(
        self,
        pairs: impl IntoIterator<Item = (E::Column, R::Column)>,
        filter: Condition,
    ) -> Result<Self, DbErr> {
        self.with_related::<R>(pairs, filter, true)
    }

    fn with_related<R: EntityTrait>(
        mut self,
        pairs: impl IntoIterator<Item = (E::Column, R::Column)>,
        filter: Condition,
        absent: bool,
    ) -> Result<Self, DbErr> {
        // An equal unqualified table name would shadow the outer reference,
        // even if the two entities have different schema names.
        if E::default()
            .table_name()
            .eq_ignore_ascii_case(R::default().table_name())
        {
            return Err(DbErr::Custom(
                "Related deletes require distinct table names".into(),
            ));
        }
        let mut relation = Condition::all();
        for (target, related) in pairs {
            relation = relation
                .add(Expr::col(related.as_column_ref()).eq(Expr::col(target.as_column_ref())));
        }
        if relation.is_empty() {
            return Err(DbErr::Custom(
                "Related deletes require at least one column pair".into(),
            ));
        }

        let matching = Query::select()
            .expr(Expr::cust("1"))
            .from(R::default().table_ref())
            .cond_where(relation)
            .cond_where(filter)
            .take();
        let predicate = if absent {
            Expr::not_exists(matching)
        } else {
            Expr::exists(matching)
        };
        self.condition = self.condition.add(predicate);
        Ok(self)
    }

    /// Order the target rows before applying a limit. The primary key breaks ties.
    pub fn order_by(mut self, column: E::Column, order: Order) -> Self {
        self.ordering.push((column, order));
        self
    }

    /// Delete at most this many target rows, chosen by ascending primary key by default.
    ///
    /// Duplicate related matches never consume additional slots. A zero
    /// limit deletes no rows. The entity's declared primary key must identify
    /// a row uniquely and be non-null, including on SQLite.
    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Compile the delete with parameters kept separate from SQL text.
    pub fn build_statement(&self, backend: DbBackend) -> Result<Statement, DbErr> {
        if !matches!(
            backend,
            DbBackend::Sqlite | DbBackend::Postgres | DbBackend::MySql
        ) {
            return Err(DbErr::Custom(
                "Unsupported database for scoped deletes".into(),
            ));
        }
        if self.limit.is_none() && !self.ordering.is_empty() {
            return Err(DbErr::Custom("Ordered deletes require a limit".into()));
        }
        let table = E::default().table_ref();
        let mut delete = Query::delete();
        delete
            .from_table(table.clone())
            .cond_where(self.condition.clone());

        if let Some(limit) = self.limit {
            if limit > i64::MAX as u64 {
                return Err(DbErr::Custom(
                    "Delete limit exceeds the supported range".into(),
                ));
            }
            let primary_columns: Vec<_> = E::PrimaryKey::iter()
                .map(PrimaryKeyToColumn::into_column)
                .collect();
            let keys: Vec<_> = primary_columns
                .iter()
                .map(ColumnTrait::as_column_ref)
                .collect();
            let ordered_columns = self
                .ordering
                .iter()
                .map(|(column, order)| (column.as_column_ref(), order.clone()))
                .chain(
                    primary_columns
                        .iter()
                        .filter(|key| {
                            !self
                                .ordering
                                .iter()
                                .any(|(column, _)| column.as_str() == key.as_str())
                        })
                        .map(|key| (key.as_column_ref(), Order::Asc)),
                );
            if keys.is_empty() {
                return Err(DbErr::Custom(
                    "A limited delete requires a primary key".into(),
                ));
            }
            if backend == DbBackend::MySql {
                // EXISTS/NOT EXISTS leaves this a single-table MySQL delete,
                // so the backend can enforce the native ORDER BY and LIMIT.
                for (column, order) in ordered_columns {
                    delete.order_by(column, order);
                }
                delete.limit(limit);
            } else {
                // SQLite does not guarantee native DELETE LIMIT support, and
                // PostgreSQL does not have it. Select the bounded key set
                // within this statement and keep the outer scope predicate.
                let mut victims = Query::select();
                victims
                    .from(table)
                    .cond_where(self.condition.clone())
                    .limit(limit);
                for key in &keys {
                    victims.column(key.clone());
                }
                for (column, order) in ordered_columns {
                    victims.order_by(column, order);
                }
                let key = if keys.len() == 1 {
                    Expr::col(keys[0].clone())
                } else {
                    Expr::tuple(keys.into_iter().map(Expr::col))
                };
                delete.and_where(key.in_subquery(victims));
            }
        }
        Ok(backend.build(&delete))
    }

    /// Execute on the supplied connection or transaction, returning the
    /// number of target rows deleted.
    pub async fn exec(&self, db: &impl ConnectionTrait) -> Result<u64, DbErr> {
        let statement = self.build_statement(db.get_database_backend())?;
        Ok(db.execute_raw(statement).await?.rows_affected())
    }
}
