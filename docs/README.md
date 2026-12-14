# RustForge Documentation

Start with the [application in the repository README](../README.md#the-complete-application)
and the [installation guide](wiki/Installation.md). The example uses the current
checkout, `rf::run`, controller methods with optional await, and a lightweight
SQLite database. The [getting-started guide](GETTING_STARTED.md) explains how
to extend it.

[TIERS.md](TIERS.md) records the maturity of each package. The
[stable core API reference](STABLE_CORE.md) and [API philosophy](API_PHILOSOPHY.md)
cover the facade and explicit Rust paths.

---

## Start here

| File | Purpose |
|------|---------|
| [TIERS.md](./TIERS.md) | **Canonical tier taxonomy** — the 122 packages under `crates/` and `extensions/` with its `stable`/`beta`/`experimental`/`stub` tier and one-line justification. Read before making any maturity claim. |
| [GETTING_STARTED.md](./GETTING_STARTED.md) | First application, controller syntax, validation, explicit runtime setup, and a REST resource example. |
| [COOKBOOK.md](./COOKBOOK.md) | Task-oriented recipes for every verified surface (routing, ORM, auth, jobs, broadcast, mail, i18n, health, CLI, deploy…).  |
| [EXAMPLES.md](./EXAMPLES.md) | Gallery of runnable, CI-tested examples with descriptions. |
| [Installation](./wiki/Installation.md) | Pinned Rust toolchain and application setup against a local checkout. |
| [Quick Start](./wiki/Quick-Start.md) | Requests for the runnable blog, with expected HTTP responses. |

---

## Reference

| File | Purpose |
|------|---------|
| [ERROR_CODES.md](./ERROR_CODES.md) | RF001–RF999 error code reference for all framework domains. |
| [DEPLOYMENT_GUIDE.md](./DEPLOYMENT_GUIDE.md) | Production deployment: environment config, Docker, Kubernetes, monitoring. |
| [Production readiness](./PRODUCTION_READINESS.md) | Verified API behavior, service tests and outstanding deployment checks. |
| [Backend guide](./PRODUCTION_BACKENDS.md) | Shared Redis cache, local disks, persistent queues and worker recovery. |

---

## Laravel-style helpers

| File | Purpose |
|------|---------|
| [Laravel 13 comparison](LARAVEL_PARITY.md) | Chapter-by-chapter assessment, evidence and priority integration tests. |
| [PHP and Rust side by side](LARAVEL_SYNTAX_AUDIT.md) | Compare syntax and behavior for common Laravel calls. |
| [Page metadata](HEAD.md) | Set per-request titles, canonical links, social cards and JSON-LD. |
| [Browser sessions](SESSIONS.md) | Carry messages, old input and field errors across a redirect and control their lifetime. |
| [Precognition](PRECOGNITION.md) | Validate draft JSON with the submission rules, send a preview from JavaScript and protect the route. |
| [LARAVEL_SYNTAX.md](./LARAVEL_SYNTAX.md) | Controllers, models, queries, validation and request-scoped helpers. |
| [LARAVEL_SYNTAX_QUICK_START.md](./LARAVEL_SYNTAX_QUICK_START.md) | Run a small blog API and check its responses. |

---

## CLI / foundry-cli

| File | Purpose |
|------|---------|
| [quickstart.md](./quickstart.md) | Start the blog and open the legacy CLI help. |

---

## Architecture and design decisions

| Location | Purpose |
|----------|---------|
| [architecture.md](./architecture.md) | Current architecture: four pillars, crate map by layer, request flow, AsyncBridge pattern, design ceilings, ADR summary. Supersedes the old v0.2.0 "Foundry Core" blueprint. |
| [adr/](./adr/) | Architecture Decision Records: web framework (axum 0.8), error handling (RFC 7807), DI, observability, config, ORM (SeaORM), queue (Redis). All active; none contradicts current implementation. |

---

## Guides

| Location | Purpose |
|----------|---------|
| [guides/database-persistence.md](./guides/database-persistence.md) | Database persistence guide. |
| [guides/migration.md](./guides/migration.md) | Migration guide. |
| [guides/websocket.md](./guides/websocket.md) | WebSocket / Broadcast guide. |
| [guides/graphql.md](./guides/graphql.md) | GraphQL integration guide. |
| [guides/quick-start-performance.md](./guides/quick-start-performance.md) | Performance quick-start. |

---

## Security

| Location | Purpose |
|----------|---------|
| [security/README.md](./security/README.md) | Security overview index. |
| [security/SECURITY_BEST_PRACTICES.md](./security/SECURITY_BEST_PRACTICES.md) | Security best practices checklist. |
| [security/AUTHORIZATION.md](./security/AUTHORIZATION.md) | Authorization (gates, policies, RBAC). |
| [security/CSRF_PROTECTION.md](./security/CSRF_PROTECTION.md) | CSRF protection. |
| [security/RATE_LIMITING.md](./security/RATE_LIMITING.md) | Rate limiting. |
| [security/OAUTH_SETUP.md](./security/OAUTH_SETUP.md) | OAuth provider setup. |

---

## Deployment

| Location | Purpose |
|----------|---------|
| [deployment/guide.md](./deployment/guide.md) | Detailed deployment guide. |
| [deployment/docker.md](./deployment/docker.md) | Docker-specific deployment. |

---

## Development

| Location | Purpose |
|----------|---------|
| [development/testing.md](./development/testing.md) | Testing guide. |
| [development/benchmarks.md](./development/benchmarks.md) | Benchmarking guide. |
| [development/metrics.md](./development/metrics.md) | Metrics and observability development guide. |

---

## Wiki

| Location | Purpose |
|----------|---------|
| [wiki/README.md](./wiki/README.md) | Wiki index. |
| [wiki/Laravel-Syntax.md](./wiki/Laravel-Syntax.md) | Honest summary of Laravel-style helpers and what is vs. is not functional. |
| [wiki/Home.md](./wiki/Home.md) | Wiki home. |
| [wiki/Features.md](./wiki/Features.md) | Feature overview. Use [TIERS.md](TIERS.md) for current maturity classifications. |

---

## Tutorials and Snippets

| Location | Purpose |
|----------|---------|
| [tutorials/](./tutorials/) | Step-by-step tutorials. |
| [snippets/](./snippets/) | Code snippets: authentication, database. |

---

## Grounding documents (repo root, not this directory)

| File | Purpose |
|------|---------|
| `README.md` | Current release status, runnable blog and deployment examples. |
| `VISION_GAP.md` | Full audit of implementation vs. vision; 16 areas graded; roadmap. |
| `CONTRIBUTING.md` | How to contribute; stub-hunt process; CI requirements. |
| `CHANGELOG.md` | Version history. |

---

## What is not here (intentionally removed)

The following files were removed because they contradicted the honest verified state:

- `100_PERCENT_PARITY_REPORT.md` — falsely claimed 100% Laravel 12 feature parity
- `PRODUCTION_READINESS_CHECKLIST.md` — falsely claimed 100/100 production certification
- `WIKI_UPDATE.md` — falsely claimed a completed fully-sync "Phase 21" API
- `FEATURES.md` — used obsolete `foundry_*` crate names; claimed all features complete
- `COMMANDS.md` — used obsolete `foundry` CLI command names
- `BEST_PRACTICES.md` — contained incorrect API signatures and unreachable crate names
- `METRICS.md` — used obsolete `foundry_infra` crate names; written in German
- `LARAVEL_SYNTAX_FIXES_REPORT.md` — stale development notes about a superseded design direction
- `architecture/roadmap.md` — wholesale "Foundry" era crate names throughout; superseded by `VISION_GAP.md` for current priorities
