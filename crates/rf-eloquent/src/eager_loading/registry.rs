//! Per-loader relation registry. Only the table of handlers is type-erased.
//! Each handler owns its parent's key type and its related model type.
use super::{
    EagerLoadError, EagerLoadRelation, EagerLoadResult, EagerLoadable, RelationshipLoader,
};
use async_trait::async_trait;
use futures::future::try_join_all;
use sea_orm::{
    ColumnTrait, DatabaseConnection, DbErr, EntityTrait, ModelTrait, QueryFilter, Select, Value,
};
use std::{
    any::{Any, TypeId},
    collections::{HashMap, HashSet},
    marker::PhantomData,
};

type Handlers<M> = HashMap<String, Box<dyn Relation<M>>>;
type Attach<M> = Box<dyn FnOnce(&mut [M]) + Send>;

#[derive(Default)]
pub(crate) struct Counts {
    pub(crate) batches: usize,
    pub(crate) relations: usize,
    pub(crate) rows: usize,
    pub(crate) parallel: usize,
}

impl Counts {
    fn include(&mut self, other: Counts) {
        self.batches += other.batches;
        self.relations += other.relations;
        self.rows += other.rows;
        self.parallel += other.parallel;
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct LoadOptions<'a> {
    pub(crate) batch_size: usize,
    pub(crate) parallel: &'a [String],
    pub(crate) concurrency: usize,
}

/// A registry belongs to one database connection and one application scope.
/// Register each named relationship once per parent type. The parent receives
/// a boxed `Vec<Related>` for every registered name it requested.
pub struct EagerLoader {
    db: DatabaseConnection,
    registry: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
}

fn validate_name(name: &str) -> EagerLoadResult<()> {
    if name.is_empty() || name.contains('.') || name.chars().any(char::is_whitespace) {
        return Err(EagerLoadError::InvalidPath(name.into()));
    }
    Ok(())
}

// Consolidate shared prefixes so "posts" and "posts.comments" load posts once.
fn merge(
    into: &mut Vec<EagerLoadRelation>,
    requested: &[EagerLoadRelation],
    depth: usize,
) -> EagerLoadResult<()> {
    for relation in requested {
        if depth >= 32 {
            return Err(EagerLoadError::InvalidPath("more than 32 levels".into()));
        }
        validate_name(&relation.name)?;
        let index = match into.iter().position(|item| item.name == relation.name) {
            Some(index) => index,
            None => {
                into.push(EagerLoadRelation::new(&relation.name));
                into.len() - 1
            }
        };
        merge(&mut into[index].nested, &relation.nested, depth + 1)?;
    }
    Ok(())
}

impl EagerLoader {
    pub fn new(db: DatabaseConnection) -> Self {
        Self {
            db,
            registry: HashMap::new(),
        }
    }

    /// Register an application-defined batch loader, including any tenant or
    /// visibility filters needed by the relationship.
    pub(crate) fn connection(&self) -> &DatabaseConnection {
        &self.db
    }

    pub fn register<L>(&mut self, name: &str, loader: L) -> EagerLoadResult<&mut Self>
    where
        L: RelationshipLoader + 'static,
        L::Parent: 'static,
        L::Related: 'static,
    {
        validate_name(name)?;
        let handlers = self
            .registry
            .entry(TypeId::of::<L::Parent>())
            .or_insert_with(|| Box::new(Handlers::<L::Parent>::new()))
            .downcast_mut::<Handlers<L::Parent>>()
            .expect("handler map is keyed by its parent type");
        if handlers.contains_key(name) {
            return Err(EagerLoadError::InvalidPath(format!(
                "duplicate relationship {name}"
            )));
        }
        handlers.insert(name.to_owned(), Box::new(Batch(loader)));
        Ok(self)
    }

    /// Load rows whose foreign key matches a parent primary key.
    pub fn register_has_many<P, E>(
        &mut self,
        name: &str,
        foreign_key: E::Column,
    ) -> EagerLoadResult<&mut Self>
    where
        P: EagerLoadable + 'static,
        P::PrimaryKey: Into<Value>,
        E: EntityTrait,
        E::Model: Sync,
    {
        self.register_has_many_where::<P, E>(name, foreign_key, sea_orm::Condition::all())
    }

    /// Load rows for the requested parents AND the supplied condition.
    /// A disjunction inside the condition cannot widen the parent selection.
    pub fn register_has_many_where<P, E>(
        &mut self,
        name: &str,
        foreign_key: E::Column,
        scope: impl sea_orm::sea_query::IntoCondition,
    ) -> EagerLoadResult<&mut Self>
    where
        P: EagerLoadable + 'static,
        P::PrimaryKey: Into<Value>,
        E: EntityTrait,
        E::Model: Sync,
    {
        self.register(
            name,
            HasMany::<P, E> {
                foreign_key,
                scope: scope.into_condition(),
                parent: PhantomData,
            },
        )
    }

    fn handler<M: 'static>(&self, name: &str) -> EagerLoadResult<&dyn Relation<M>> {
        self.registry
            .get(&TypeId::of::<M>())
            .and_then(|entry| entry.downcast_ref::<Handlers<M>>())
            .and_then(|map| map.get(name))
            .map(Box::as_ref)
            .ok_or_else(|| EagerLoadError::RelationshipNotFound(name.into()))
    }

    fn validate<M: 'static>(&self, plan: &[EagerLoadRelation]) -> EagerLoadResult<()> {
        for relation in plan {
            self.handler::<M>(&relation.name)?
                .validate_children(self, &relation.nested)?;
        }
        Ok(())
    }

    fn plan<M: 'static>(
        &self,
        requested: &[EagerLoadRelation],
    ) -> EagerLoadResult<Vec<EagerLoadRelation>> {
        let mut plan = Vec::new();
        merge(&mut plan, requested, 0)?;
        self.validate::<M>(&plan)?;
        Ok(plan)
    }

    /// Check a policy forbidding repeated names in the same branch.
    /// Loading finite self-referential paths is otherwise supported.
    pub fn check_circular(&self, relations: &[EagerLoadRelation]) -> EagerLoadResult<()> {
        fn check<'a>(
            relations: &'a [EagerLoadRelation],
            path: &mut HashSet<&'a str>,
        ) -> EagerLoadResult<()> {
            for relation in relations {
                if !path.insert(&relation.name) {
                    return Err(EagerLoadError::CircularDependency(relation.name.clone()));
                }
                check(&relation.nested, path)?;
                path.remove(relation.name.as_str());
            }
            Ok(())
        }
        let mut plan = Vec::new();
        merge(&mut plan, relations, 0)?;
        check(&plan, &mut HashSet::new())
    }

    /// Run one batch per relationship and attach only after every query succeeds.
    pub async fn load<M: EagerLoadable + 'static>(
        &self,
        models: &mut [M],
        relations: &[EagerLoadRelation],
    ) -> EagerLoadResult<()> {
        self.load_with(models, relations, LoadOptions::default())
            .await?;
        Ok(())
    }

    pub(crate) async fn load_with<M: EagerLoadable + 'static>(
        &self,
        models: &mut [M],
        relations: &[EagerLoadRelation],
        options: LoadOptions<'_>,
    ) -> EagerLoadResult<Counts> {
        let plan = self.plan::<M>(relations)?;
        self.load_plan(models, &plan, options).await
    }

    /// Validate the entire path before executing the base query.
    pub async fn load_query<E: EntityTrait>(
        &self,
        query: Select<E>,
        relations: &[EagerLoadRelation],
    ) -> EagerLoadResult<Vec<E::Model>>
    where
        E::Model: EagerLoadable + Sync,
    {
        Ok(self
            .query_with(query, relations, LoadOptions::default())
            .await?
            .0)
    }

    pub(crate) async fn query_with<E: EntityTrait>(
        &self,
        query: Select<E>,
        requested: &[EagerLoadRelation],
        options: LoadOptions<'_>,
    ) -> EagerLoadResult<(Vec<E::Model>, Counts)>
    where
        E::Model: EagerLoadable + Sync,
    {
        let plan = self.plan::<E::Model>(requested)?;
        let mut models = crate::scopes::apply_global_scopes(query)
            .all(&self.db)
            .await?;
        let mut counts = self.load_plan(&mut models, &plan, options).await?;
        counts.batches += 1;
        counts.rows += models.len();
        Ok((models, counts))
    }

    async fn load_plan<M: Send + Sync + 'static>(
        &self,
        models: &mut [M],
        plan: &[EagerLoadRelation],
        options: LoadOptions<'_>,
    ) -> EagerLoadResult<Counts> {
        let mut counts = Counts::default();
        if models.is_empty() || plan.is_empty() {
            return Ok(counts);
        }
        let mut ready = Vec::with_capacity(plan.len());
        let mut parallel = Vec::new();
        for relation in plan {
            let handler = self.handler::<M>(&relation.name)?;
            let load = handler.prepare(self, models, relation, options.batch_size);
            if options.concurrency > 1
                && options
                    .parallel
                    .iter()
                    .any(|path| path.split('.').next() == Some(relation.name.as_str()))
            {
                parallel.push(load);
            } else {
                ready.push(load.await?);
            }
        }
        counts.parallel = parallel.len();
        while !parallel.is_empty() {
            let n = parallel.len().min(options.concurrency);
            ready.extend(try_join_all(parallel.drain(..n)).await?);
        }
        drop(parallel);
        for (attach, result) in ready {
            counts.include(result);
            attach(models);
        }
        Ok(counts)
    }
}

#[async_trait]
trait Relation<M>: Send + Sync {
    fn validate_children(
        &self,
        engine: &EagerLoader,
        children: &[EagerLoadRelation],
    ) -> EagerLoadResult<()>;
    async fn prepare(
        &self,
        engine: &EagerLoader,
        parents: &[M],
        relation: &EagerLoadRelation,
        batch_size: usize,
    ) -> EagerLoadResult<(Attach<M>, Counts)>;
}

struct Batch<L>(L);

#[async_trait]
impl<L> Relation<L::Parent> for Batch<L>
where
    L: RelationshipLoader + 'static,
    L::Parent: 'static,
    L::Related: 'static,
{
    fn validate_children(
        &self,
        engine: &EagerLoader,
        children: &[EagerLoadRelation],
    ) -> EagerLoadResult<()> {
        engine.validate::<L::Related>(children)
    }

    async fn prepare(
        &self,
        engine: &EagerLoader,
        parents: &[L::Parent],
        relation: &EagerLoadRelation,
        batch_size: usize,
    ) -> EagerLoadResult<(Attach<L::Parent>, Counts)> {
        let mut unique = HashSet::new();
        let keys: Vec<_> = parents
            .iter()
            .map(EagerLoadable::primary_key)
            .filter(|id| unique.insert(id.clone()))
            .collect();
        let size = if batch_size == 0 {
            keys.len().max(1)
        } else {
            batch_size
        };
        let mut records = Vec::new();
        let mut foreign_keys = Vec::new();
        let mut counts = Counts {
            relations: 1,
            ..Counts::default()
        };
        for chunk in keys.chunks(size) {
            let loaded = self.0.load_for_keys(&engine.db, chunk).await?;
            // Validate each batch independently before nested loaders can see
            // any out-of-scope row, even one requested in a different batch.
            let expected: HashSet<_> = chunk.iter().map(|key| self.0.map_parent_key(key)).collect();
            for record in &loaded {
                let key = self.0.extract_foreign_key(record);
                if !expected.contains(&key) {
                    return Err(DbErr::Custom(
                        "relationship returned rows for an unrequested parent".into(),
                    )
                    .into());
                }
                foreign_keys.push(key);
            }
            counts.batches += 1;
            counts.rows += loaded.len();
            records.extend(loaded);
        }
        // Related models are owned by this batch. Nested assignments cannot
        // change a caller's models if a later relation fails.
        counts.include(
            engine
                .load_plan(
                    &mut records,
                    &relation.nested,
                    LoadOptions {
                        batch_size,
                        ..LoadOptions::default()
                    },
                )
                .await?,
        );
        let mut groups: HashMap<_, Vec<_>> = HashMap::new();
        for (key, record) in foreign_keys.into_iter().zip(records) {
            groups.entry(key).or_default().push(record);
        }
        let name = relation.name.clone();
        let mut copies = HashMap::new();
        let targets = parents
            .iter()
            .map(|model| {
                let key = self.0.map_parent_key(&model.primary_key());
                *copies.entry(key.clone()).or_insert(0usize) += 1;
                key
            })
            .collect::<Vec<_>>();
        let assigned = targets
            .into_iter()
            .map(|key| {
                let n = copies.get_mut(&key).expect("all target keys were counted");
                *n -= 1;
                if *n == 0 {
                    groups.remove(&key).unwrap_or_default()
                } else {
                    groups.get(&key).cloned().unwrap_or_default()
                }
            })
            .collect::<Vec<_>>();
        let attach: Attach<L::Parent> = Box::new(move |models| {
            for (model, rows) in models.iter_mut().zip(assigned) {
                model.set_loaded_relation(&name, Box::new(rows));
            }
        });
        Ok((attach, counts))
    }
}

struct HasMany<P, E: EntityTrait> {
    foreign_key: E::Column,
    scope: sea_orm::Condition,
    parent: PhantomData<fn() -> P>,
}

#[async_trait]
impl<P, E> RelationshipLoader for HasMany<P, E>
where
    P: EagerLoadable + 'static,
    P::PrimaryKey: Into<Value>,
    E: EntityTrait,
    E::Model: Sync,
{
    type Parent = P;
    type Related = E::Model;
    type ForeignKey = Value;

    async fn load_for_keys(
        &self,
        db: &DatabaseConnection,
        keys: &[P::PrimaryKey],
    ) -> EagerLoadResult<Vec<E::Model>> {
        Ok(crate::scopes::scoped_select::<E>()
            .filter(
                self.foreign_key
                    .is_in(crate::keys::bindings(self.foreign_key, keys)?),
            )
            .filter(self.scope.clone())
            .all(db)
            .await?)
    }

    fn extract_foreign_key(&self, related: &E::Model) -> Value {
        crate::eager_loading_impl::parent_key(&related.get(self.foreign_key))
    }

    fn map_parent_key(&self, parent_key: &P::PrimaryKey) -> Value {
        crate::eager_loading_impl::parent_key(&parent_key.clone().into())
    }
}
