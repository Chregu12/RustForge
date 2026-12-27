# rf-api-resources

rf api resources for RustForge

## Overview

This crate is part of the RustForge framework, providing essential functionality for building modern web applications in Rust.

## Features

- Type-safe and performant
- Async/await support with Tokio
- Seamless integration with other RustForge components
- Production-ready implementations

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
rf-api-resources = { path = "../rf-api-resources" }
```

## JSON:API responses

Use the Axum `JsonApiRequest` extractor to negotiate the JSON:API media type and parse sparse
fieldsets and compound includes. A `JsonApiProjection` exposes explicit fields without
serializing the whole model.

```rust
use axum::response::Response;
use rf_api_resources::{
    JsonApiDocument, JsonApiError, JsonApiFields, JsonApiProjection, JsonApiRequest,
    ResourceIdentifier,
};

struct Article<'a> {
    id: u64,
    title: &'a str,
    editorial_notes: &'a str,
    can_read_notes: bool,
}

impl JsonApiProjection for Article<'_> {
    fn identifier(&self) -> ResourceIdentifier {
        ResourceIdentifier::new("articles", self.id.to_string())
    }

    fn fields(&self, fields: &mut JsonApiFields<'_>) -> Result<(), JsonApiError> {
        fields.attribute("title", || self.title)?;
        fields.optional_attribute("editorial-notes", || {
            self.can_read_notes.then_some(self.editorial_notes)
        })
    }
}

fn article_response(request: JsonApiRequest, article: Article<'_>) -> Result<Response, JsonApiError> {
    let selection = request.select(&[])?;
    let resource = selection.resource(&article)?;
    Ok(selection.respond(JsonApiDocument::single(resource)))
}
```

- Pass the include paths the viewer may request to `request.select` before fetching any records.
  For each requested path, call `selection.load_include` with a batch loader scoped to authorized
  parent records. Load children only when that batch produced authorized parents.
- Use `selection.included` to project returned records and attach them to the document with
  `with_included`. Each resource must supply the matching relationship identifiers through
  `fields.relationship`. Use `fields.optional_relationship` when a requested relationship may
  be hidden for a particular record. The factory returns `None` to omit the relationship.
  An authorized empty to-one relationship uses `Relationship::to_one(None)`.
  Sparse fieldsets can omit linkage from the response while retaining linked compound resources.
  Keep authorization consistent for a resource that appears along several paths.
- For a numbered GET collection, call `request.numbered_page(default_size, max_size)`
  before querying. Use its `offset()` and `size()` on the authorized and filtered query,
  then pass `page.metadata(total)` and the document to `selection.respond_paginated`.
  Invalid page parameters return 400 with a parameter source. The top-level links use
  the original request path, including router prefixes, and preserve filters, sparse
  fieldsets, includes, and page size. A normal GET also adds a top-level `self` link
  unless the document already supplies one. Use `with_numbered_pagination` if the
  response needs an application-supplied URI.
- Use `JsonApiBody<T>` to check request `Content-Type` and `Accept` and deserialize
  an application-owned shape. The extractor also works on its own in write handlers.
  Return `JsonApiErrors::new(StatusCode::UNPROCESSABLE_ENTITY, first_error)` and append
  the remaining validation failures with `with_error`. Use `at_body_path` to build
  an escaped JSON Pointer from keys and indexes into the actual request body.

Applications own record authorization, filters, sorts, and mutation validation.
Numbered pagination uses one-based `u32` page numbers. The media helpers support
the base JSON:API representation and ignore unrecognized profiles. Endpoints add
any needed cache controls for viewer-specific responses. The original
`JsonApiResource` and document builder remain available for eagerly prepared responses.

See the [Laravel 13 resource guide](https://laravel.com/docs/13.x/eloquent-resources#json-api-resources)
[Laravel 13 pagination](https://laravel.com/docs/13.x/pagination#appending-query-string-values),
and the [JSON:API specification](https://jsonapi.org/format/).

### Generate a resource with Forge

In a starter created with `forge new ... --framework-path /path/to/RustForge`,
run:

```sh
forge make:resource ReadingNote --json-api
```

Forge creates `src/resources/reading_note_resource.rs`, registers its module,
and adds the local `rf-api-resources` dependency from the same checkout if the
project has no direct dependency on that package. Custom applications can
declare a compatible `rf-api-resources` dependency first and wire
`mod resources;` into their crate if needed. Forge preserves existing resource
files and dependency entries. The generated type derives its JSON:API type
`reading-notes` from the name.

Use the generated projection in a route that has already authorized the record:

```rust
use app::resources::ReadingNoteResource;
use axum::response::Response;
use rf_api_resources::{JsonApiDocument, JsonApiError, JsonApiRequest};

async fn reading_note(request: JsonApiRequest) -> Result<Response, JsonApiError> {
    let selection = request.select(&[])?;
    let note = ReadingNoteResource::new(7, |fields| {
        fields.attribute("title", || "A note")
    })
    .with_self_link("/api/reading-notes/7");

    let data = selection.resource(&note)?;
    Ok(selection.respond(JsonApiDocument::single(data)))
}
```

For relationships, declare the endpoint's allowed include paths and call
`selection.load_include` with a scoped loader before projecting the records.
Register linkage with `fields.relationship` or `fields.optional_relationship`
and attach the projected children with `with_included`. These helpers share the
request's include and sparse fieldset selection. Adding `--collection` creates
a `ReadingNoteCollection` wrapper that builds primary data using the same
selection.

## Documentation

For detailed documentation, run:

```bash
cargo doc --package rf-api-resources --open
```

## License

This project is licensed under the MIT OR Apache-2.0 license.

## Contributing

Contributions are welcome! Please see the main RustForge repository for guidelines.

## Part of RustForge

This crate is part of [RustForge](https://github.com/RustForge/RustForge), a comprehensive full-stack application framework for Rust.

## Typed SeaORM JSON:API resources

Enable the `orm` feature. An `OrmResource<Entity, Connection>` derives the
default resource type and identity from SeaORM metadata. List the columns
clients may read. Use `attribute` for computed or renamed fields and `id` for
objects backed by composite keys.

```rust,ignore
use rf_api_resources::jsonapi::orm::OrmResource;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use std::sync::Arc;

let authors = Arc::new(OrmResource::<author::Entity, _>::new().column(author::Column::Name));
let posts = OrmResource::<post::Entity, _>::new()
    .column(post::Column::Title)
    .to_one("author", authors, move || {
        author::Entity::find().filter(author::Column::TenantId.eq(tenant_id))
    });
let visible = post::Entity::find()
    .filter(post::Column::TenantId.eq(tenant_id))
    .order_by_asc(post::Column::Id);
posts.paginate(&db, request, visible, 20, 100).await
```

The endpoint supplies a scoped parent query and a scoped select for each allowed
relationship. The adapter uses SeaORM's typed relation metadata to load the
requested includes in batches, including nested paths. Requests validate
include names before querying, and fieldsets defer computation of omitted
attributes.

For standard JSON, `ResourceResponse` builds an Axum response with a data
envelope, status, headers, metadata and links. Use
`ResourceBuilder::loaded_relation` to distinguish an unloaded field from a
loaded empty collection or a loaded null to-one relation.

```bash
cargo test --locked -p rf-api-resources --features orm --test jsonapi_orm_http
cargo test --locked -p rf-api-resources --test resource_responses
```

The ORM test starts a loopback HTTP server and uses SQLite. It requires socket
binding and has no service or credential variables.

### Cursor links

With the `orm` feature, choose `OrmResource::paginate_cursor` when an
endpoint can use the entity's complete primary key for ordering. It accepts
`page[size]` and an opaque `page[cursor]`, returns `prev` and `next` when
available, and preserves includes, filters, and sparse fieldsets in links.
Cursor links carry boundaries. Each request still supplies an authorized
query and authorized relationship scopes.

```rust,ignore
use rf_api_resources::jsonapi::orm::KeysetOrder;

posts.paginate_cursor(&db, request, visible, KeysetOrder::Ascending, 20, 100).await
```

Run `cargo test --locked -p rf-api-resources --features orm --test jsonapi_orm_http`
to exercise the full HTTP cursor flow with SQLite and nested tenant-scoped
includes.

The PostgreSQL companion test creates an isolated schema, applies ORM
migrations, then traverses the same HTTP cursor and authorized include flow.
Set `RF_ORM_TEST_PG_URL` to a disposable server and run:

```bash
cargo test --locked -p rf-api-resources --features orm --test jsonapi_orm_http -- --ignored --exact postgres_migrations_and_jsonapi_cursor_preserve_authorized_includes
```
