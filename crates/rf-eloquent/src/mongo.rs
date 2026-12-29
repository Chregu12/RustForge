//! Eloquent-style models backed by the official MongoDB Rust driver.

pub use rf_orm::mongo::{
    bson, error, options, results, ClientSession, MongoDatabase, MongoModel, MongoPage, MongoQuery,
};

use bson::{doc, Document};
use error::Result;
use rf_orm::mongo::MongoCollection;

/// One logical model mutation. Bulk operations use the database query API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MongoMutation {
    Create,
    Replace,
    Update,
    Delete,
}

/// Application-owned model identity, default scope and persistence hooks.
pub trait MongoEntity: MongoModel {
    fn id(&self) -> Self::Id;

    fn scope() -> Document {
        Document::new()
    }

    /// Reject a mutation before the driver sends it to MongoDB.
    fn before_write(_mutation: MongoMutation, _model: Option<&Self>) -> Result<()> {
        Ok(())
    }

    /// Observe a successful write to a single model.
    fn after_write(_mutation: MongoMutation, _model: &Self) {}
}

/// A typed collection using the model's default query scope.
pub struct MongoRepository<M: MongoEntity> {
    collection: MongoCollection<M>,
}

impl<M: MongoEntity> MongoRepository<M> {
    pub fn new(database: &MongoDatabase) -> Self {
        Self {
            collection: database.collection(),
        }
    }

    pub fn query(&self) -> MongoQuery<'_, M> {
        self.collection.query(M::scope())
    }

    pub async fn find(&self, id: M::Id) -> Result<Option<M>> {
        self.query()
            .and_where(doc! { "_id": id.into() })
            .first()
            .await
    }

    pub async fn create(&self, model: &M) -> Result<results::InsertOneResult> {
        M::before_write(MongoMutation::Create, Some(model))?;
        let result = self.collection.create(model).await?;
        M::after_write(MongoMutation::Create, model);
        Ok(result)
    }

    /// Insert in a caller-managed session. The caller controls the commit and
    /// any notifications after a successful commit.
    pub async fn create_in_session(
        &self,
        model: &M,
        session: &mut ClientSession,
    ) -> Result<results::InsertOneResult> {
        M::before_write(MongoMutation::Create, Some(model))?;
        self.collection.create_in_session(model, session).await
    }

    pub async fn replace(&self, model: &M) -> Result<Option<M>> {
        M::before_write(MongoMutation::Replace, Some(model))?;
        let saved = self
            .query()
            .and_where(doc! { "_id": model.id().into() })
            .replace_first(model)
            .await?;
        if let Some(saved) = &saved {
            M::after_write(MongoMutation::Replace, saved);
        }
        Ok(saved)
    }

    pub async fn update(
        &self,
        id: M::Id,
        update: impl Into<options::UpdateModifications>,
    ) -> Result<Option<M>> {
        M::before_write(MongoMutation::Update, None)?;
        let saved = self
            .query()
            .and_where(doc! { "_id": id.into() })
            .update_first(update)
            .await?;
        if let Some(saved) = &saved {
            M::after_write(MongoMutation::Update, saved);
        }
        Ok(saved)
    }

    pub async fn delete(&self, id: M::Id) -> Result<Option<M>> {
        M::before_write(MongoMutation::Delete, None)?;
        let deleted = self
            .query()
            .and_where(doc! { "_id": id.into() })
            .delete_first()
            .await?;
        if let Some(deleted) = &deleted {
            M::after_write(MongoMutation::Delete, deleted);
        }
        Ok(deleted)
    }

    /// Build a scoped has-many query using the BSON foreign-key field.
    pub fn has_many<P: MongoEntity>(&self, parent: &P, foreign_key: &str) -> MongoQuery<'_, M> {
        self.query()
            .and_where(doc! { foreign_key: parent.id().into() })
    }

    /// Fetch a has-one relation. Order equal matches by document identity.
    pub async fn has_one<P: MongoEntity>(
        &self,
        parent: &P,
        foreign_key: &str,
    ) -> Result<Option<M>> {
        self.has_many(parent, foreign_key)
            .sort(doc! { "_id": 1 })
            .first()
            .await
    }

    pub async fn belongs_to(&self, foreign_id: Option<M::Id>) -> Result<Option<M>> {
        match foreign_id {
            Some(id) => self.find(id).await,
            None => Ok(None),
        }
    }

    /// Resolve an array of referenced identities through the related model's scope.
    pub fn belongs_to_many(&self, ids: impl IntoIterator<Item = M::Id>) -> MongoQuery<'_, M> {
        let ids: Vec<bson::Bson> = ids.into_iter().map(Into::into).collect();
        self.query().and_where(doc! { "_id": { "$in": ids } })
    }

    /// Fetch related documents in one query, preserving the model's scope.
    pub fn has_many_for<P: MongoEntity>(
        &self,
        parents: &[P],
        foreign_key: &str,
    ) -> MongoQuery<'_, M> {
        let ids: Vec<bson::Bson> = parents.iter().map(|parent| parent.id().into()).collect();
        self.query().and_where(doc! { foreign_key: { "$in": ids } })
    }
}

/// A forward page ordered by the model's unique BSON identity.
pub struct MongoIdentityPage<M: MongoEntity> {
    pub data: Vec<M>,
    pub next: Option<M::Id>,
}

/// A typed node in a loaded document graph.
pub struct MongoRelated<P, R> {
    pub model: P,
    pub related: Vec<R>,
}

impl<M: MongoEntity> MongoRepository<M> {
    /// Seek after the given identity within the model's current scope.
    pub async fn cursor_page(
        &self,
        after: Option<M::Id>,
        size: std::num::NonZeroU32,
    ) -> Result<MongoIdentityPage<M>> {
        let fetch = size
            .get()
            .checked_add(1)
            .and_then(std::num::NonZeroU32::new)
            .ok_or_else(|| error::Error::custom("MongoDB cursor page size is too large"))?;
        let mut query = self.query();
        if let Some(after) = after {
            query = query.and_where(doc! { "_id": { "$gt": after.into() } });
        }
        let mut data = query.sort(doc! { "_id": 1 }).limit(fetch).get().await?;
        let mut next = None;
        if data.len() == fetch.get() as usize {
            data.pop();
            next = data.last().map(MongoEntity::id);
        }
        Ok(MongoIdentityPage { data, next })
    }

    /// Resolve one polymorphic branch. The caller supplies an allowlisted discriminator.
    pub async fn morph_to(
        &self,
        discriminator: &str,
        expected: &str,
        id: Option<M::Id>,
    ) -> Result<Option<M>> {
        if discriminator != expected {
            return Ok(None);
        }
        self.belongs_to(id).await
    }

    /// Load a polymorphic has-many relation, retaining the related model's scope.
    pub fn morph_many<P: MongoEntity>(
        &self,
        parent: &P,
        foreign_key: &str,
        type_field: &str,
        discriminator: &str,
    ) -> MongoQuery<'_, M> {
        self.has_many(parent, foreign_key)
            .and_where(doc! { type_field: discriminator })
    }

    /// Batch-load children and grandchildren in one query per relationship level.
    pub async fn load_nested<P, G>(
        &self,
        parents: Vec<P>,
        child_key: &str,
        child_parent: impl Fn(&M) -> P::Id,
        grandchildren: &MongoRepository<G>,
        grandchild_key: &str,
        grandchild_parent: impl Fn(&G) -> M::Id,
    ) -> Result<Vec<MongoRelated<P, MongoRelated<M, G>>>>
    where
        P: MongoEntity,
        G: MongoEntity,
        P::Id: Eq + std::hash::Hash + Clone,
        M::Id: Eq + std::hash::Hash,
    {
        if parents.is_empty() {
            return Ok(Vec::new());
        }
        let children = self
            .has_many_for(&parents, child_key)
            .sort(doc! { "_id": 1 })
            .get()
            .await?;
        let descendants = if children.is_empty() {
            Vec::new()
        } else {
            grandchildren
                .has_many_for(&children, grandchild_key)
                .sort(doc! { "_id": 1 })
                .get()
                .await?
        };
        let mut children_by_parent = std::collections::HashMap::<_, Vec<_>>::new();
        let mut descendants_by_parent = std::collections::HashMap::<_, Vec<_>>::new();
        for descendant in descendants {
            let id = grandchild_parent(&descendant);
            descendants_by_parent
                .entry(id)
                .or_default()
                .push(descendant);
        }
        for child in children {
            let id = child.id();
            let parent_id = child_parent(&child);
            children_by_parent
                .entry(parent_id)
                .or_default()
                .push(MongoRelated {
                    model: child,
                    related: descendants_by_parent.remove(&id).unwrap_or_default(),
                });
        }
        let mut graph = Vec::with_capacity(parents.len());
        let mut seen = std::collections::HashSet::new();
        for parent in parents {
            let id = parent.id();
            if !seen.insert(id.clone()) {
                return Err(error::Error::custom(
                    "MongoDB nested load requires unique parent identities",
                ));
            }
            graph.push(MongoRelated {
                model: parent,
                related: children_by_parent.remove(&id).unwrap_or_default(),
            });
        }
        Ok(graph)
    }
}
