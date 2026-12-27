# Deploy the RustForge reference API

Use the [reference app](../../examples/reference-app/README.md) as the
deployment example for the authenticated JSON API. Review the current
[verification results and release criteria](../PRODUCTION_READINESS.md)
against your target environment.

## Build and configure

Run one of the [documented build profiles](../../examples/reference-app/README.md#build-profiles)
from the repository root. This example builds with PostgreSQL and local
files.

```sh
cargo build --locked --release -p reference-app --no-default-features
```

Provide a persistent `DATABASE_URL`, a deployment-specific `JWT_SECRET`
of at least 32 bytes, a private `RF_STORAGE_ROOT` and a persistent
`MAIL_MAILBOX`. Set `APP_ENV=production` and run
`target/release/reference-app`. The app opens the database and runs its
migrations before binding the listener. Set `HOST` and `PORT` for your
proxy or container. For containers, follow the [Docker guide](docker.md).

## Configure probes and shared state

Use `GET /health/live` for liveness and `GET /health/ready` for readiness.
The readiness check covers database and upload storage availability and
host memory use. Restrict `/metrics` and internal probes to their intended
clients. See the [probe details](../../examples/reference-app/README.md#database-and-probes).

For multiple instances, configure the same PostgreSQL database, signing key
and private storage. Keep at least one welcome-mail worker active and share
the mailbox between file workers. The [replica guide](../../examples/reference-app/README.md#running-several-instances)
describes the cache, storage and delivery behavior. The [Kubernetes example](../../examples/reference-app/k8s)
uses a persistent SQLite volume with one replica and a `Recreate` strategy.

## Rehearse deployment

Use the app's [HTTP smoke tests](../../examples/reference-app/README.md#test-the-running-api)
and [container smoke tests](../../examples/reference-app/README.md#container-deployment).
Before deploying an upgrade, rehearse backup, restore and recovery with
the [driver-upgrade checks](../../examples/reference-app/README.md#rehearse-a-driver-upgrade).
