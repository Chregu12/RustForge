# GraphQL with RustForge

The beta [`rf-graphql` extension](../../extensions/rf-graphql/src/lib.rs)
provides Axum routing helpers for schemas built with `async-graphql`.
Applications define their own schema, resolvers and data sources.

## Mount a schema

The extension's [router documentation and tests](../../extensions/rf-graphql/src/lib.rs)
use `Schema::build` with application-defined roots. Pass the finished schema
to `graphql_router` to expose `POST /graphql`. Use `EmptyMutation` or
`EmptySubscription` for unused roots. A subscription needs a WebSocket
route wired to `GraphQLSubscription` separately.

For local development, merge `graphql_playground_router()` to expose
`GET /playground`. The Playground targets `/graphql`.

## Request context and authorization

Use `graphql_router_with_context` when resolvers need the authenticated
user. It calls an application-supplied function for every HTTP request.
Map verified claims from your authentication middleware to an `AuthUser`
in that function. The router inserts the returned user and the request headers
into the GraphQL context. See the [context handling and tests](../../extensions/rf-graphql/src/lib.rs)
and the [authorization guards](../../extensions/rf-graphql/src/auth.rs).

## DataLoader

Implement `rf_graphql::Loader` and construct your loader with
`DataLoader::new(loader, tokio::spawn)`. The loader batches concurrent
requests and coalesces duplicate keys, including requests for a batch
already in progress. Use `load_one` or `load_many` in resolvers.

`NoCache` is the default. Use `HashMapCache` for request-scoped caching of
successful lookups. See the [DataLoader tests](../../extensions/rf-graphql/src/dataloader.rs)
and [extension README](../../extensions/rf-graphql/README.md#4-dataloader-n1-prevention)
for the API and migration notes. The RF loader uses the standard-library
hash map and removes the upstream LRU dependency affected by
RUSTSEC-2026-0253. See the [dependency review](../PRODUCTION_READINESS.md#dependency-review).

## Tests

Run the extension's tests from the repository root.

```sh
cargo test --locked -p rf-graphql
```
