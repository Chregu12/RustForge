# Generic marketplace – initial vertical slice

Standalone experimental crate alongside RustForge (not a member of the root workspace).
Real estate is the first vertical; vehicles demonstrate extension without changing the core.

Run: cargo test --manifest-path examples/generic-marketplace/Cargo.toml

## Architecture
- Typed Listing<T> + ListingType; domain owns validation and OpenSearch attribute mapping.
- PostgreSQL authoritative listing and transactional outbox; optimistic concurrency and tenant-scoped keys.
- Kafka publisher consumes committed outbox rows, keyed by tenant/kind/listing ID. At-least-once; consumer offsets only after successful effects.
- OpenSearch versioned per-domain indexes with aliases, revision-guarded upserts, explicit mapping and tenant filter.
- Redis/Valkey optional cache; tenant/domain/id keys and revision-aware invalidation; TTL and stale-fill protection.
- Existing RustForge rf-orm, rf-cache, rf-events, rf-search and rf-web should be reused by adapters after integration review.
- No implicit lazy loading; batch operations and explicit routing.

## Status
Core traits, typed property/vehicle examples and unit tests are implemented. Infrastructure adapters, migration, API, authorization, Kafka delivery, cache consistency, search and performance tests are not implemented. No production use yet.
Domain-specific filters, currency semantics (including rental periods), listing lifecycle, moderation, geo search and images need further implementation. Tenant identity must come from authenticated context, never trusted request data.
