//! Project typed SeaORM entities, batching declared relationship includes.

use super::{
    request::is_member_name, JsonApiDocument, JsonApiError, JsonApiRequest, JsonApiRequestError,
    JsonApiSelection, Relationship, ResourceIdentifier, ResourceObject,
};
use async_trait::async_trait;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
pub use rf_orm::query_builder::KeysetOrder;
use sea_orm::{
    sea_query::{sea_value_to_json_value, ValueTuple},
    ConnectionTrait, DbErr, EntityTrait, IdenStatic, LoaderTrait, ModelTrait, PaginatorTrait,
    QuerySelect, Related, Select, Value as SqlValue,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, sync::Arc};

/// Failures from typed resource projection. Database errors remain available
/// to the handler and the default HTTP response omits their details.
#[derive(Debug, thiserror::Error)]
pub enum OrmResourceError {
    #[error(transparent)]
    Request(#[from] JsonApiRequestError),
    #[error("ORM resource query failed")]
    Database(#[from] DbErr),
    #[error("Invalid ORM resource schema: {0}")]
    Schema(&'static str),
    #[error("Cannot serialize an ORM resource field")]
    Attribute(#[from] serde_json::Error),
    #[error("Invalid pagination request or configuration")]
    Pagination(JsonApiError),
    #[error("Resource not found")]
    NotFound,
}

impl IntoResponse for OrmResourceError {
    fn into_response(self) -> Response {
        match self {
            Self::Request(error) => error.into_response(),
            Self::Pagination(error) => error.into_response(),
            Self::NotFound => {
                JsonApiError::new(StatusCode::NOT_FOUND, "Resource not found").into_response()
            }
            _ => JsonApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Unable to resolve the JSON:API resource",
            )
            .into_response(),
        }
    }
}

type Attribute<M> = Box<dyn Fn(&M) -> Result<Value, OrmResourceError> + Send + Sync>;
type Identifier<M> = Box<dyn Fn(&M) -> Option<String> + Send + Sync>;
type SelfLink<M> = Box<dyn Fn(&M) -> String + Send + Sync>;

/// A resource schema for one SeaORM entity. Only registered attributes and
/// relations are visible. Supply scoped queries for the current viewer.
pub struct OrmResource<E: EntityTrait, C> {
    resource_type: &'static str,
    identifier: Identifier<E::Model>,
    self_link: Option<SelfLink<E::Model>>,
    attributes: BTreeMap<&'static str, Attribute<E::Model>>,
    relations: BTreeMap<&'static str, Box<dyn Relation<E::Model, C>>>,
}

impl<E, C> OrmResource<E, C>
where
    E: EntityTrait,
    E::Model: Sync,
    C: ConnectionTrait + 'static,
{
    /// Infer the type from the SeaORM table name and the ID from its scalar
    /// primary key. For composite keys, configure an explicit string ID.
    pub fn new() -> Self {
        Self {
            resource_type: E::default().table_name(),
            identifier: Box::new(|model| match model.get_primary_key_value() {
                ValueTuple::One(value) => match sql_json(value) {
                    Value::String(id) => Some(id),
                    Value::Number(id) => Some(id.to_string()),
                    _ => None,
                },
                _ => None,
            }),
            self_link: None,
            attributes: BTreeMap::new(),
            relations: BTreeMap::new(),
        }
    }

    pub fn resource_type(mut self, name: &'static str) -> Self {
        self.resource_type = name;
        self
    }

    pub fn id(mut self, extract: impl Fn(&E::Model) -> String + Send + Sync + 'static) -> Self {
        self.identifier = Box::new(move |model| Some(extract(model)));
        self
    }

    pub fn self_link(mut self, link: impl Fn(&E::Model) -> String + Send + Sync + 'static) -> Self {
        self.self_link = Some(Box::new(link));
        self
    }

    /// Expose an allowed SQL attribute under its column name. Column access and
    /// conversion are deferred until the request's fieldset selects it.
    pub fn column(self, column: E::Column) -> Self {
        self.attribute(column.as_str(), move |model| sql_json(model.get(column)))
    }

    /// Expose a computed attribute, a renamed column or a custom cast.
    pub fn attribute<T: Serialize>(
        mut self,
        name: &'static str,
        read: impl Fn(&E::Model) -> T + Send + Sync + 'static,
    ) -> Self {
        self.attributes.insert(
            name,
            Box::new(move |model| serde_json::to_value(read(model)).map_err(Into::into)),
        );
        self
    }

    /// Register a to-one relation using the entity's SeaORM `Related`
    /// implementation. Restrict the supplied select to the current viewer.
    pub fn to_one<R>(
        mut self,
        name: &'static str,
        related: Arc<OrmResource<R, C>>,
        scope: impl Fn() -> Select<R> + Send + Sync + 'static,
    ) -> Self
    where
        R: EntityTrait,
        R::Model: Sync,
        E: Related<R>,
    {
        self.relations.insert(
            name,
            Box::new(OrmRelation::<R, C> {
                related,
                scope: Box::new(scope),
                to_many: false,
            }),
        );
        self
    }

    /// Register a to-many relation. SeaORM uses its direct or pivot relation
    /// metadata and applies the supplied select to the related model.
    pub fn to_many<R>(
        mut self,
        name: &'static str,
        related: Arc<OrmResource<R, C>>,
        scope: impl Fn() -> Select<R> + Send + Sync + 'static,
    ) -> Self
    where
        R: EntityTrait,
        R::Model: Sync,
        E: Related<R>,
    {
        self.relations.insert(
            name,
            Box::new(OrmRelation::<R, C> {
                related,
                scope: Box::new(scope),
                to_many: true,
            }),
        );
        self
    }

    /// Render one already authorized model and load its requested includes.
    pub async fn single(
        &self,
        db: &C,
        request: JsonApiRequest,
        record: E::Model,
    ) -> Result<Response, OrmResourceError> {
        let selection = self.select(request)?;
        self.render_single(db, selection, record).await
    }

    /// Find one record using a caller-supplied, authorized query.
    pub async fn find(
        &self,
        db: &C,
        request: JsonApiRequest,
        query: Select<E>,
    ) -> Result<Response, OrmResourceError> {
        let selection = self.select(request)?;
        let record = query.one(db).await?.ok_or(OrmResourceError::NotFound)?;
        self.render_single(db, selection, record).await
    }

    /// Render already authorized records and batch-load requested includes.
    pub async fn collection(
        &self,
        db: &C,
        request: JsonApiRequest,
        records: &[E::Model],
    ) -> Result<Response, OrmResourceError> {
        let selection = self.select(request)?;
        let document = self.render_collection(db, &selection, records).await?;
        Ok(selection.respond(document))
    }

    /// Count and page an authorized query with stable ordering supplied by the
    /// caller. Its offset and limit are replaced by the requested page.
    pub async fn paginate(
        &self,
        db: &C,
        request: JsonApiRequest,
        query: Select<E>,
        default_size: u32,
        max_size: u32,
    ) -> Result<Response, OrmResourceError> {
        let page = request
            .numbered_page(default_size, max_size)
            .map_err(OrmResourceError::Pagination)?;
        let selection = self.select(request)?;
        let total = query.clone().limit(None).offset(None).count(db).await?;
        let records = query
            .offset(page.offset())
            .limit(u64::from(page.size()))
            .all(db)
            .await?;
        let document = self.render_collection(db, &selection, &records).await?;
        selection
            .respond_paginated(document, &page.metadata(total))
            .map_err(OrmResourceError::Pagination)
    }

    /// Apply keyset pagination to an authorized query and build cursor links
    /// that retain the request's includes and sparse fieldsets.
    pub async fn paginate_cursor(
        &self,
        db: &C,
        request: JsonApiRequest,
        query: Select<E>,
        order: KeysetOrder,
        default_size: u32,
        max_size: u32,
    ) -> Result<Response, OrmResourceError>
    where
        <E::PrimaryKey as sea_orm::PrimaryKeyTrait>::ValueType: Serialize + DeserializeOwned,
    {
        let mut page = super::orm_cursor::RequestPage::parse(&request, default_size, max_size)
            .map_err(OrmResourceError::Pagination)?;
        let selection = self.select(request)?;
        let records =
            rf_orm::query_builder::paginate_keyset(db, query, page.size, order, page.cursor.take())
                .await?;
        let document = self
            .render_collection(db, &selection, &records.data)
            .await?;
        let document = page
            .with_links(document, records.previous.as_ref(), records.next.as_ref())
            .map_err(OrmResourceError::Pagination)?;
        Ok(selection.respond(document))
    }

    fn select(&self, request: JsonApiRequest) -> Result<JsonApiSelection, OrmResourceError> {
        if let Some(paths) = request.requested_includes() {
            if paths.iter().any(|path| !self.supports(path)) {
                return Err(JsonApiRequestError::UnsupportedInclude.into());
            }
        }
        Ok(JsonApiSelection { request })
    }

    fn supports(&self, path: &str) -> bool {
        let (name, rest) = path.split_once('.').unwrap_or((path, ""));
        self.relations
            .get(name)
            .is_some_and(|relation| rest.is_empty() || relation.supports(rest))
    }

    async fn render_single(
        &self,
        db: &C,
        selection: JsonApiSelection,
        record: E::Model,
    ) -> Result<Response, OrmResourceError> {
        let mut batch = self
            .project(db, &selection, "", std::slice::from_ref(&record))
            .await?;
        let object = batch.objects.pop().ok_or(OrmResourceError::NotFound)?;
        Ok(selection.respond(JsonApiDocument::single(object).with_included(batch.included)))
    }

    async fn render_collection(
        &self,
        db: &C,
        selection: &JsonApiSelection,
        records: &[E::Model],
    ) -> Result<JsonApiDocument, OrmResourceError> {
        let batch = self.project(db, selection, "", records).await?;
        Ok(JsonApiDocument::collection(batch.objects).with_included(batch.included))
    }

    async fn project(
        &self,
        db: &C,
        selection: &JsonApiSelection,
        path: &str,
        records: &[E::Model],
    ) -> Result<ProjectedBatch, OrmResourceError> {
        if !is_member_name(self.resource_type) {
            return Err(OrmResourceError::Schema("Invalid resource type"));
        }

        let attributes = self
            .attributes
            .iter()
            .filter(|(name, _)| selection.field_is_requested(self.resource_type, name))
            .collect::<Vec<_>>();
        let mut batch = ProjectedBatch::default();
        for record in records {
            let id = (self.identifier)(record)
                .filter(|id| !id.is_empty())
                .ok_or(OrmResourceError::Schema(
                    "Expected a nonempty primary key ID",
                ))?;
            let mut fields = Map::new();
            for (&name, read) in &attributes {
                validate_field(name)?;
                if self.relations.contains_key(name) {
                    return Err(OrmResourceError::Schema(
                        "Attribute and relation share a name",
                    ));
                }
                fields.insert(name.to_owned(), read(record)?);
            }
            let links = self
                .self_link
                .as_ref()
                .map(|link| Map::from_iter([("self".into(), Value::String(link(record)))]));
            batch.objects.push(ResourceObject {
                resource_type: self.resource_type.into(),
                id,
                attributes: fields,
                relationships: None,
                links,
            });
        }
        if records.is_empty() {
            return Ok(batch);
        }

        for (&name, relation) in &self.relations {
            let path = if path.is_empty() {
                name.to_owned()
            } else {
                format!("{path}.{name}")
            };
            if !selection.includes(&path) {
                continue;
            }
            validate_field(name)?;
            let related = relation.load(records, db, selection, &path).await?;
            for (object, linkage) in batch.objects.iter_mut().zip(related.linkage) {
                object
                    .relationships
                    .get_or_insert_with(BTreeMap::new)
                    .insert(name.into(), linkage);
            }
            batch.included.extend(related.included);
        }
        Ok(batch)
    }
}

impl<E, C> Default for OrmResource<E, C>
where
    E: EntityTrait,
    E::Model: Sync,
    C: ConnectionTrait + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

fn sql_json(value: SqlValue) -> Value {
    // The SeaQuery JSON converter expects binary data to be UTF-8. Preserve
    // arbitrary bytes as JSON octets.
    match value {
        SqlValue::Bytes(Some(bytes)) => {
            Value::Array(bytes.iter().copied().map(Value::from).collect())
        }
        SqlValue::Decimal(Some(decimal)) => Value::String(decimal.to_string()),
        other => sea_value_to_json_value(&other),
    }
}

fn validate_field(name: &str) -> Result<(), OrmResourceError> {
    if matches!(name, "id" | "type") || !is_member_name(name) {
        Err(OrmResourceError::Schema("Invalid field name"))
    } else {
        Ok(())
    }
}

#[derive(Default)]
struct ProjectedBatch {
    objects: Vec<ResourceObject>,
    included: Vec<ResourceObject>,
}

struct LoadedRelation {
    linkage: Vec<Relationship>,
    included: Vec<ResourceObject>,
}

#[async_trait]
trait Relation<M, C>: Send + Sync {
    fn supports(&self, rest: &str) -> bool;

    async fn load(
        &self,
        records: &[M],
        db: &C,
        selection: &JsonApiSelection,
        path: &str,
    ) -> Result<LoadedRelation, OrmResourceError>;
}

struct OrmRelation<R: EntityTrait, C> {
    related: Arc<OrmResource<R, C>>,
    scope: Box<dyn Fn() -> Select<R> + Send + Sync>,
    to_many: bool,
}

#[async_trait]
impl<M, R, C> Relation<M, C> for OrmRelation<R, C>
where
    M: ModelTrait + Send + Sync,
    M::Entity: Related<R>,
    R: EntityTrait,
    R::Model: Sync,
    C: ConnectionTrait + 'static,
{
    fn supports(&self, rest: &str) -> bool {
        self.related.supports(rest)
    }

    async fn load(
        &self,
        records: &[M],
        db: &C,
        selection: &JsonApiSelection,
        path: &str,
    ) -> Result<LoadedRelation, OrmResourceError> {
        let scope = (self.scope)();
        let mut sizes = Vec::with_capacity(records.len());
        let mut models = Vec::new();
        for parents in records.chunks(200) {
            if self.to_many {
                for children in parents.load_many(scope.clone(), db).await? {
                    sizes.push(children.len());
                    models.extend(children);
                }
            } else {
                for child in parents.load_one(scope.clone(), db).await? {
                    sizes.push(usize::from(child.is_some()));
                    models.extend(child);
                }
            }
        }

        let mut projected = self.related.project(db, selection, path, &models).await?;
        let mut identifiers = projected
            .objects
            .iter()
            .map(|object| ResourceIdentifier::new(&object.resource_type, &object.id));
        let linkage = sizes
            .into_iter()
            .map(|size| {
                if self.to_many {
                    Relationship::to_many(identifiers.by_ref().take(size).collect())
                } else {
                    Relationship::to_one((size > 0).then(|| identifiers.next()).flatten())
                }
            })
            .collect();
        projected.included.extend(projected.objects);
        Ok(LoadedRelation {
            linkage,
            included: projected.included,
        })
    }
}
