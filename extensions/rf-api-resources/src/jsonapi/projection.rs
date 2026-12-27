//! Explicit resource fields and request-scoped loading of compound documents.

use super::{
    request::is_member_name, JsonApiDocument, JsonApiError, JsonApiRequest, Relationship,
    RelationshipMap, ResourceIdentifier, ResourceObject,
};
use crate::PaginationMeta;
use axum::{http::StatusCode, response::Response};
use serde::Serialize;
use serde_json::{Map, Value};
use std::future::Future;

/// A typed read view of a model that explicitly exposes its JSON:API fields.
///
/// The model itself need not implement `Serialize`. The application controls
/// authorization by registering only the fields the current viewer may see.
pub trait JsonApiProjection {
    /// The type and ID used for both resource objects and relationship linkage.
    fn identifier(&self) -> ResourceIdentifier;

    /// Register the fields accessible to the current viewer.
    fn fields(&self, fields: &mut JsonApiFields<'_>) -> Result<(), JsonApiError>;

    /// The resource's self link.
    fn self_link(&self) -> Option<String> {
        None
    }
}

/// Request options whose include paths the endpoint has already authorized.
pub struct JsonApiSelection {
    pub(super) request: JsonApiRequest,
}

impl JsonApiSelection {
    /// Whether an exact include or a descendant of this path was requested.
    ///
    /// A descendant needs its intermediate resources for compound linkage.
    /// This flag never authorizes records. Scope each load to the current
    /// viewer and the records linked from authorized parents.
    pub fn includes(&self, path: &str) -> bool {
        self.request.requested_includes().is_some_and(|paths| {
            paths.iter().any(|requested| {
                requested == path
                    || requested
                        .strip_prefix(path)
                        .is_some_and(|rest| rest.starts_with('.'))
            })
        })
    }

    /// Run an async batch load only when its path is requested.
    ///
    /// The factory itself is not invoked for unrequested paths. Call once
    /// per path with all authorized parents on the page to avoid N+1 queries.
    pub async fn load_include<T, E, F>(
        &self,
        path: &str,
        load: impl FnOnce() -> F,
    ) -> Result<Option<T>, E>
    where
        F: Future<Output = Result<T, E>>,
    {
        if self.includes(path) {
            load().await.map(Some)
        } else {
            Ok(None)
        }
    }

    /// Project a resource that belongs in the document's primary data.
    pub fn resource(
        &self,
        resource: &impl JsonApiProjection,
    ) -> Result<ResourceObject, JsonApiError> {
        self.project(resource, None)
    }

    /// Project an authorized included resource only when its path is requested.
    pub fn included(
        &self,
        path: &str,
        resource: &impl JsonApiProjection,
    ) -> Result<Option<ResourceObject>, JsonApiError> {
        if self.includes(path) {
            self.project(resource, Some(path)).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Whether the sparse fieldset selects this field. For async fields, check
    /// this before loading and apply the same authorization as synchronous fields.
    pub fn field_is_requested(&self, resource_type: &str, name: &str) -> bool {
        self.request.field_is_requested(resource_type, name)
    }

    /// Build a JSON:API response after selecting linked compound data.
    pub fn respond(self, document: JsonApiDocument) -> Response {
        self.respond_with_status(StatusCode::OK, document)
    }

    /// Respond with a numbered GET collection using the original request path and query.
    pub fn respond_paginated(
        self,
        document: JsonApiDocument,
        page: &PaginationMeta,
    ) -> Result<Response, JsonApiError> {
        let uri = self.request.uri.as_ref().ok_or_else(|| {
            JsonApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Pagination has no GET request URI",
            )
        })?;
        let document = document.with_numbered_pagination(uri, page);
        Ok(self.respond(document))
    }

    /// Build a JSON:API response with a body-bearing success status such as 201.
    pub fn respond_with_status(self, status: StatusCode, document: JsonApiDocument) -> Response {
        self.request.respond_with_status(status, document)
    }

    fn project(
        &self,
        resource: &impl JsonApiProjection,
        path: Option<&str>,
    ) -> Result<ResourceObject, JsonApiError> {
        let ResourceIdentifier { resource_type, id } = resource.identifier();
        if !is_member_name(&resource_type) {
            return Err(projection_error());
        }
        let mut fields = JsonApiFields {
            selection: self,
            resource_type: &resource_type,
            path,
            attributes: Map::new(),
            relationships: RelationshipMap::new(),
        };
        resource.fields(&mut fields)?;
        let JsonApiFields {
            attributes,
            relationships,
            ..
        } = fields;
        let links = resource
            .self_link()
            .map(|link| Map::from_iter([("self".into(), Value::String(link))]));
        Ok(ResourceObject {
            resource_type,
            id,
            attributes,
            relationships: (!relationships.is_empty()).then_some(relationships),
            links,
        })
    }
}

/// Lazy writers for the explicitly declared fields of one resource.
pub struct JsonApiFields<'a> {
    selection: &'a JsonApiSelection,
    resource_type: &'a str,
    path: Option<&'a str>,
    attributes: Map<String, Value>,
    relationships: RelationshipMap,
}

impl JsonApiFields<'_> {
    /// Serialize an authorized field only if the request selects it.
    pub fn attribute<T: Serialize>(
        &mut self,
        name: &str,
        value: impl FnOnce() -> T,
    ) -> Result<(), JsonApiError> {
        self.optional_attribute(name, || Some(value()))
    }

    /// Evaluate a selected attribute and omit it when the factory returns `None`.
    ///
    /// The factory can check record-level visibility before computing the value.
    /// To emit an explicit JSON null, return `Some(Value::Null)`.
    pub fn optional_attribute<T: Serialize>(
        &mut self,
        name: &str,
        value: impl FnOnce() -> Option<T>,
    ) -> Result<(), JsonApiError> {
        if !self.selection.field_is_requested(self.resource_type, name) {
            return Ok(());
        }
        if !is_field_name(name) || self.relationships.contains_key(name) {
            return Err(projection_error());
        }
        if let Some(value) = value() {
            self.attributes.insert(
                name.to_owned(),
                serde_json::to_value(value).map_err(|_| projection_error())?,
            );
        }
        Ok(())
    }

    /// Write linkage for a requested include from records already loaded and
    /// authorized by the handler. Linkage may still be needed for traversal
    /// when a sparse fieldset excludes the relationship from the wire response.
    pub fn relationship(
        &mut self,
        name: &str,
        linkage: impl FnOnce() -> Relationship,
    ) -> Result<(), JsonApiError> {
        self.optional_relationship(name, || Some(linkage()))
    }

    /// Evaluate linkage for a requested include and omit it when the factory
    /// returns `None`, for example when a relationship is hidden on this record.
    ///
    /// The handler owns authorization and loading. Use `Relationship::to_one(None)`
    /// or empty to-many linkage for an authorized relationship with no records.
    /// Linkage for requested compound data is resolved before sparse fieldsets
    /// remove relationship members from the response.
    pub fn optional_relationship(
        &mut self,
        name: &str,
        linkage: impl FnOnce() -> Option<Relationship>,
    ) -> Result<(), JsonApiError> {
        let included = self.path.map_or_else(
            || self.selection.includes(name),
            |path| self.selection.includes(&format!("{path}.{name}")),
        );
        if !included {
            return Ok(());
        }
        if !is_field_name(name) || self.attributes.contains_key(name) {
            return Err(projection_error());
        }
        if let Some(relationship) = linkage() {
            if relationship.data.is_none() && relationship.links.as_ref().is_none_or(Map::is_empty)
            {
                return Err(projection_error());
            }
            self.relationships.insert(name.to_owned(), relationship);
        }
        Ok(())
    }
}

fn is_field_name(name: &str) -> bool {
    !matches!(name, "id" | "type") && is_member_name(name)
}

fn projection_error() -> JsonApiError {
    JsonApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Unable to serialize the JSON:API resource",
    )
}
