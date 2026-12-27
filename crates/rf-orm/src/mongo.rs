//! Typed MongoDB models and queries using the official asynchronous driver.

pub use mongodb::{
    bson, error, options, results, Client, ClientSession, Collection, Database, IndexModel,
};

use bson::{doc, Bson, Document};
use error::Result;
use futures::TryStreamExt;
use mongodb::Cursor;
use serde::{de::DeserializeOwned, Serialize};

/// A BSON model stored in a named MongoDB collection. Use
/// `#[serde(rename = "_id")]` on the identity field.
pub trait MongoModel: Serialize + DeserializeOwned + Send + Sync {
    const COLLECTION: &'static str;
    type Id: Into<Bson> + Send;
}

/// A reusable database handle backed by the driver's connection pool.
#[derive(Clone)]
pub struct MongoDatabase {
    database: Database,
}

impl MongoDatabase {
    /// Establish the client and verify that the database is reachable.
    pub async fn connect(uri: &str, database: &str) -> Result<Self> {
        let client = Client::with_uri_str(uri).await?;
        let database = client.database(database);
        database.run_command(doc! { "ping": 1 }).await?;
        Ok(Self::from_database(database))
    }

    pub fn from_database(database: Database) -> Self {
        Self { database }
    }

    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Open a driver session for explicit transactions and causal operation groups.
    pub async fn start_session(&self) -> Result<ClientSession> {
        self.database.client().start_session().await
    }

    pub fn collection<M: MongoModel>(&self) -> MongoCollection<M> {
        MongoCollection {
            collection: self.database.collection(M::COLLECTION),
        }
    }
}

/// CRUD operations with typed documents and native BSON filters, updates and IDs.
pub struct MongoCollection<M: MongoModel> {
    collection: Collection<M>,
}

impl<M: MongoModel> MongoCollection<M> {
    /// The driver's typed collection for indexes, sessions, and operations
    /// beyond the model API.
    pub fn collection(&self) -> &Collection<M> {
        &self.collection
    }

    pub fn query(&self, filter: Document) -> MongoQuery<'_, M> {
        MongoQuery {
            collection: &self.collection,
            filter,
            sort: None,
            offset: None,
            limit: None,
        }
    }

    pub async fn find(&self, id: M::Id) -> Result<Option<M>> {
        self.collection.find_one(id_filter(id)).await
    }

    pub async fn create(&self, model: &M) -> Result<results::InsertOneResult> {
        self.collection.insert_one(model).await
    }

    pub async fn create_in_session(
        &self,
        model: &M,
        session: &mut ClientSession,
    ) -> Result<results::InsertOneResult> {
        self.collection.insert_one(model).session(session).await
    }

    pub async fn create_many<'a>(
        &self,
        models: impl IntoIterator<Item = &'a M>,
    ) -> Result<results::InsertManyResult>
    where
        M: 'a,
    {
        self.collection.insert_many(models).await
    }

    /// Replace a document while leaving its identity under MongoDB's immutable
    /// `_id` constraint.
    pub async fn replace(&self, id: M::Id, model: &M) -> Result<results::UpdateResult> {
        self.collection.replace_one(id_filter(id), model).await
    }

    pub async fn update(
        &self,
        id: M::Id,
        update: impl Into<options::UpdateModifications>,
    ) -> Result<results::UpdateResult> {
        self.collection.update_one(id_filter(id), update).await
    }

    pub async fn delete(&self, id: M::Id) -> Result<results::DeleteResult> {
        self.collection.delete_one(id_filter(id)).await
    }
}

/// One offset page with the total number of matching documents.
#[derive(Debug, Serialize)]
pub struct MongoPage<M> {
    pub data: Vec<M>,
    pub page: std::num::NonZeroU32,
    pub per_page: std::num::NonZeroU32,
    pub total: u64,
}

/// A filtered query over a MongoDB collection.
pub struct MongoQuery<'a, M: MongoModel> {
    collection: &'a Collection<M>,
    filter: Document,
    sort: Option<Document>,
    offset: Option<u64>,
    limit: Option<std::num::NonZeroU32>,
}

impl<M: MongoModel> MongoQuery<'_, M> {
    fn check_write(&self, bulk: bool) -> Result<()> {
        if self.offset.is_some() || self.limit.is_some() || (bulk && self.sort.is_some()) {
            return Err(error::Error::custom(
                "MongoDB mutations do not support skip or limit, and bulk mutations do not support sort",
            ));
        }
        Ok(())
    }

    /// Intersect predicates without overwriting clauses on the same field.
    pub fn and_where(mut self, filter: Document) -> Self {
        if self.filter.is_empty() {
            self.filter = filter;
        } else if !filter.is_empty() {
            self.filter = doc! { "$and": [self.filter, filter] };
        }
        self
    }

    /// Offset pagination with an identity tie-breaker.
    pub async fn paginate(
        mut self,
        page: std::num::NonZeroU32,
        per_page: std::num::NonZeroU32,
    ) -> Result<MongoPage<M>> {
        let total = self.count().await?;
        let sort = self.sort.get_or_insert_with(Document::new);
        if !sort.contains_key("_id") {
            sort.insert("_id", 1);
        }
        let offset = u64::from(page.get() - 1) * u64::from(per_page.get());
        let data = self.skip(offset).limit(per_page).get().await?;
        Ok(MongoPage {
            data,
            page,
            per_page,
            total,
        })
    }

    pub async fn update_many(
        self,
        update: impl Into<options::UpdateModifications>,
    ) -> Result<results::UpdateResult> {
        self.check_write(true)?;
        self.collection.update_many(self.filter, update).await
    }

    /// Atomically update or insert a document matching this query.
    pub async fn upsert_one(
        self,
        update: impl Into<options::UpdateModifications>,
    ) -> Result<Option<M>> {
        self.check_write(false)?;
        self.collection
            .find_one_and_update(self.filter, update)
            .sort(self.sort.unwrap_or_default())
            .upsert(true)
            .return_document(options::ReturnDocument::After)
            .await
    }

    pub async fn delete_many(self) -> Result<results::DeleteResult> {
        self.check_write(true)?;
        self.collection.delete_many(self.filter).await
    }

    pub async fn update_first(
        self,
        update: impl Into<options::UpdateModifications>,
    ) -> Result<Option<M>> {
        self.check_write(false)?;
        self.collection
            .find_one_and_update(self.filter, update)
            .sort(self.sort.unwrap_or_default())
            .return_document(options::ReturnDocument::After)
            .await
    }

    pub async fn replace_first(self, model: &M) -> Result<Option<M>> {
        self.check_write(false)?;
        self.collection
            .find_one_and_replace(self.filter, model)
            .sort(self.sort.unwrap_or_default())
            .return_document(options::ReturnDocument::After)
            .await
    }

    pub async fn delete_first(self) -> Result<Option<M>> {
        self.check_write(false)?;
        self.collection
            .find_one_and_delete(self.filter)
            .sort(self.sort.unwrap_or_default())
            .await
    }

    /// BSON field ordering, for example `doc! { "created_at": -1, "_id": 1 }`.
    pub fn sort(mut self, sort: Document) -> Self {
        self.sort = Some(sort);
        self
    }

    pub fn skip(mut self, offset: u64) -> Self {
        self.offset = Some(offset);
        self
    }

    pub fn limit(mut self, limit: std::num::NonZeroU32) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Return the number of documents matching the filter before pagination.
    pub async fn count(&self) -> Result<u64> {
        self.collection.count_documents(self.filter.clone()).await
    }

    pub async fn cursor(self) -> Result<Cursor<M>> {
        let mut options = options::FindOptions::default();
        options.sort = self.sort;
        options.skip = self.offset;
        options.limit = self.limit.map(|limit| i64::from(limit.get()));
        self.collection
            .find(self.filter)
            .with_options(options)
            .await
    }

    pub async fn first(self) -> Result<Option<M>> {
        let mut options = options::FindOneOptions::default();
        options.sort = self.sort;
        options.skip = self.offset;
        self.collection
            .find_one(self.filter)
            .with_options(options)
            .await
    }

    pub async fn get(self) -> Result<Vec<M>> {
        self.cursor().await?.try_collect().await
    }
}

fn id_filter(id: impl Into<Bson>) -> Document {
    doc! { "_id": id.into() }
}
