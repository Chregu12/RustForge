//! Database-backed model factories using SeaORM transactions.

use sea_orm::{
    ActiveModelBehavior, ActiveModelTrait, DatabaseTransaction, DbErr, EntityTrait, IdenStatic,
    IntoActiveModel, Iterable, ModelTrait, Related, RelationType, TransactionTrait, Value,
};
use std::{future::Future, pin::Pin, sync::Arc};

type Model<A> = <<A as ActiveModelTrait>::Entity as EntityTrait>::Model;
type State<A> = Arc<dyn Fn(FactorySequence, &mut A) -> Result<(), DbErr> + Send + Sync>;
type Before<A> =
    Arc<dyn for<'a> Fn(&'a mut A, &'a DatabaseTransaction) -> FactoryFuture<'a> + Send + Sync>;
type After<A> =
    Arc<dyn for<'a> Fn(&'a Model<A>, &'a DatabaseTransaction) -> FactoryFuture<'a> + Send + Sync>;

/// An asynchronous persistence callback borrowing a model and transaction.
pub type FactoryFuture<'a> = Pin<Box<dyn Future<Output = Result<(), DbErr>> + Send + 'a>>;

/// Current position in a batch, starting at zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FactorySequence {
    pub index: usize,
    pub count: usize,
}

/// Reusable factory for one SeaORM active model. Every invocation starts
/// from a newly generated definition.
#[derive(Clone)]
pub struct SqlFactory<A: ActiveModelBehavior> {
    definition: Arc<dyn Fn() -> A + Send + Sync>,
    states: Vec<State<A>>,
    make_callbacks: Vec<State<A>>,
    before_create: Vec<Before<A>>,
    after_create: Vec<After<A>>,
}

impl<A> SqlFactory<A>
where
    A: ActiveModelBehavior + Send + 'static,
    Model<A>: IntoActiveModel<A> + Send + Sync,
{
    pub fn new(definition: impl Fn() -> A + Send + Sync + 'static) -> Self {
        Self {
            definition: Arc::new(definition),
            states: Vec::new(),
            make_callbacks: Vec::new(),
            before_create: Vec::new(),
            after_create: Vec::new(),
        }
    }

    pub fn state(mut self, modifier: impl Fn(&mut A) + Send + Sync + 'static) -> Self {
        self.states.push(Arc::new(move |_, model| {
            modifier(model);
            Ok(())
        }));
        self
    }

    /// Apply indexed state to each model in a batch.
    pub fn sequence(
        mut self,
        modifier: impl Fn(FactorySequence, &mut A) + Send + Sync + 'static,
    ) -> Self {
        self.states.push(Arc::new(move |sequence, model| {
            modifier(sequence, model);
            Ok(())
        }));
        self
    }

    /// A callback that runs after each model and its states are generated.
    pub fn after_making(
        mut self,
        callback: impl Fn(FactorySequence, &mut A) -> Result<(), DbErr> + Send + Sync + 'static,
    ) -> Self {
        self.make_callbacks.push(Arc::new(callback));
        self
    }

    /// A callback for persisted records, with access to the batch transaction.
    pub fn after_creating(
        mut self,
        callback: impl for<'a> Fn(&'a Model<A>, &'a DatabaseTransaction) -> FactoryFuture<'a>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.after_create.push(Arc::new(callback));
        self
    }

    /// Use the foreign-key columns declared by SeaORM for a saved parent.
    pub fn for_existing<P>(mut self, parent: &P::Model) -> Result<Self, DbErr>
    where
        P: EntityTrait,
        A::Entity: Related<P>,
    {
        let keys = parent_keys::<A::Entity, P>(parent)?;
        self.states
            .push(Arc::new(move |_, record| set_keys(record, &keys)));
        Ok(self)
    }

    /// Create a parent in the batch transaction before inserting each child.
    pub fn for_parent<P>(mut self, parent: SqlFactory<P::ActiveModel>) -> Self
    where
        P: EntityTrait,
        P::ActiveModel: Send,
        P::Model: IntoActiveModel<P::ActiveModel> + Send + Sync,
        A::Entity: Related<P>,
    {
        self.before_create.push(Arc::new(move |model, transaction| {
            let parent = parent.clone();
            Box::pin(async move {
                let parent = parent
                    .insert_one(transaction, FactorySequence { index: 0, count: 1 })
                    .await?;
                set_keys(model, &parent_keys::<A::Entity, P>(&parent)?)
            })
        }));
        self
    }

    /// Insert children linked to each saved parent through their SeaORM
    /// relationship metadata.
    pub fn has_children<B>(self, children: SqlFactory<B>, count: usize) -> Self
    where
        B: ActiveModelBehavior + Send + 'static,
        B::Entity: Related<A::Entity>,
        Model<B>: IntoActiveModel<B> + Send + Sync,
    {
        self.has_children_with(children, count, |_, _| {})
    }

    /// Apply state derived from the saved parent to each generated child.
    pub fn has_children_with<B>(
        self,
        children: SqlFactory<B>,
        count: usize,
        state: impl Fn(&Model<A>, &mut B) + Send + Sync + 'static,
    ) -> Self
    where
        B: ActiveModelBehavior + Send + 'static,
        B::Entity: Related<A::Entity>,
        Model<B>: IntoActiveModel<B> + Send + Sync,
    {
        let state = Arc::new(state);
        self.after_creating(move |parent, transaction| {
            let children = children.clone();
            let state = state.clone();
            Box::pin(async move {
                let saved_parent = parent.clone();
                let children = children
                    .state(move |child| state(&saved_parent, child))
                    .for_existing::<A::Entity>(parent)?;
                children.insert_batch(transaction, count).await?;
                Ok(())
            })
        })
    }

    /// Create related records and their pivot rows in the same transaction.
    /// The pivot's two SeaORM belongs-to relationships supply the foreign
    /// keys. Define any additional pivot attributes in its factory.
    pub fn has_attached<B, P>(
        self,
        related: SqlFactory<B>,
        pivot: SqlFactory<P>,
        count: usize,
    ) -> Self
    where
        B: ActiveModelBehavior + Send + 'static,
        P: ActiveModelBehavior + Send + 'static,
        P::Entity: Related<A::Entity> + Related<B::Entity>,
        Model<B>: IntoActiveModel<B> + Send + Sync,
        Model<P>: IntoActiveModel<P> + Send + Sync,
    {
        self.after_creating(move |parent, transaction| {
            let related = related.clone();
            let pivot = pivot.clone();
            Box::pin(async move {
                if std::any::TypeId::of::<A::Entity>() == std::any::TypeId::of::<B::Entity>() {
                    return Err(DbErr::Custom(
                        "A self-referential pivot needs two distinct relationship mappings".into(),
                    ));
                }
                let pivot = pivot.for_existing::<A::Entity>(parent)?;
                for index in 0..count {
                    let sequence = FactorySequence { index, count };
                    let target = related.insert_one(transaction, sequence).await?;
                    let link = pivot.clone().for_existing::<B::Entity>(&target)?;
                    link.insert_one(transaction, sequence).await?;
                }
                Ok(())
            })
        })
    }

    /// Build an unsaved active model. This never starts a database transaction.
    pub fn make(&self) -> Result<A, DbErr> {
        self.make_at(FactorySequence { index: 0, count: 1 })
    }

    pub fn make_many(&self, count: usize) -> Result<Vec<A>, DbErr> {
        (0..count)
            .map(|index| self.make_at(FactorySequence { index, count }))
            .collect()
    }

    /// Insert one model, related records, and callback writes atomically.
    pub async fn create(
        &self,
        db: &impl TransactionTrait<Transaction = DatabaseTransaction>,
    ) -> Result<Model<A>, DbErr> {
        let transaction = db.begin().await?;
        let result = self
            .insert_one(&transaction, FactorySequence { index: 0, count: 1 })
            .await;
        finish(transaction, result).await
    }

    /// Insert a batch atomically. A callback failure rolls back every model and
    /// relation created in this batch.
    pub async fn create_many(
        &self,
        db: &impl TransactionTrait<Transaction = DatabaseTransaction>,
        count: usize,
    ) -> Result<Vec<Model<A>>, DbErr> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let transaction = db.begin().await?;
        let result = self.insert_batch(&transaction, count).await;
        finish(transaction, result).await
    }

    fn make_at(&self, sequence: FactorySequence) -> Result<A, DbErr> {
        let mut record = (self.definition)();
        for state in self.states.iter().chain(&self.make_callbacks) {
            state(sequence, &mut record)?;
        }
        Ok(record)
    }

    async fn insert_batch(
        &self,
        transaction: &DatabaseTransaction,
        count: usize,
    ) -> Result<Vec<Model<A>>, DbErr> {
        let mut records = Vec::with_capacity(count);
        for index in 0..count {
            records.push(
                self.insert_one(transaction, FactorySequence { index, count })
                    .await?,
            );
        }
        Ok(records)
    }

    async fn insert_one(
        &self,
        transaction: &DatabaseTransaction,
        sequence: FactorySequence,
    ) -> Result<Model<A>, DbErr> {
        let mut model = self.make_at(sequence)?;
        for callback in &self.before_create {
            callback(&mut model, transaction).await?;
        }
        let record = model.insert(transaction).await?;
        for callback in &self.after_create {
            callback(&record, transaction).await?;
        }
        Ok(record)
    }
}

async fn finish<T>(transaction: DatabaseTransaction, result: Result<T, DbErr>) -> Result<T, DbErr> {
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

fn parent_keys<E, P>(parent: &P::Model) -> Result<Vec<(E::Column, Value)>, DbErr>
where
    E: EntityTrait + Related<P>,
    P: EntityTrait,
{
    let relation = E::to();
    if relation.rel_type != RelationType::HasOne
        || relation.is_owner
        || E::via().is_some()
        || relation.from_col.arity() != relation.to_col.arity()
    {
        return Err(DbErr::Custom(
            "Expected a direct belongs-to relation".into(),
        ));
    }
    relation
        .from_col
        .iter()
        .zip(relation.to_col.iter())
        .map(|(local, referenced)| {
            let local_name = local.to_string();
            let referenced_name = referenced.to_string();
            let local = E::Column::iter()
                .find(|column| column.as_str() == local_name)
                .ok_or_else(|| DbErr::Custom("Missing local factory foreign-key column".into()))?;
            let referenced = P::Column::iter()
                .find(|column| column.as_str() == referenced_name)
                .ok_or_else(|| {
                    DbErr::Custom("Missing referenced factory foreign-key column".into())
                })?;
            Ok((local, parent.get(referenced)))
        })
        .collect()
}

fn set_keys<A: ActiveModelTrait>(
    record: &mut A,
    keys: &[(<A::Entity as EntityTrait>::Column, Value)],
) -> Result<(), DbErr> {
    for (column, value) in keys {
        record.try_set(*column, value.clone())?;
    }
    Ok(())
}
