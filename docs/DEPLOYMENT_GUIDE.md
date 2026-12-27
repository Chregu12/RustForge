# Deploy the RustForge JSON API

The [reference app](../examples/reference-app/README.md) is a complete
HTTP server with authentication, SQL persistence, a welcome queue and
private uploads. Use the [production review](PRODUCTION_READINESS.md)
to assess the exact build. The [blog](../examples/blog-slice/src/main.rs)
uses in-memory storage and allows public writes.

## Prerequisites

Run these commands at the repository root with the
[pinned Rust toolchain](../rust-toolchain.toml). The default
[reference app](../examples/reference-app/README.md#build-profiles)
includes SQLite for development. Production mode requires PostgreSQL in
all profiles. Add `--features reference-app/s3` for S3 storage.

Build the PostgreSQL and local file profile with its HTTPS probe.

```sh
cargo build --locked --release --no-default-features -p reference-app -p rf-transport
```

Use [Forge deployment recipes](COOKBOOK.md#16-deploy-artifacts) for an
independently packaged application.

## Environment configuration

This example binds HTTPS to loopback. Mount the files below outside the
checkout, restrict their permissions to the service account and create
the private uploads directory. Set these variables in each terminal.

```sh
export DATABASE_URL_FILE=/run/secrets/database-url
export JWT_SECRET_FILE=/run/secrets/jwt
export RF_TLS_CERT_FILE=/run/secrets/app-cert
export RF_TLS_KEY_FILE=/run/secrets/app-key
export RF_TLS_CA_FILE=/run/secrets/ca
export RF_STORAGE_ROOT=/var/lib/rustforge/uploads
export HOST=127.0.0.1 PORT=3000 APP_ENV=production
```

Run `./target/release/reference-app` as an unprivileged user. Adjust the
path if you set `CARGO_TARGET_DIR`.

| Setting | Behavior |
| --- | --- |
| `DATABASE_URL_FILE` | A one-line PostgreSQL URL. Use [verified TLS over TCP](PRODUCTION_BACKENDS.md#verify-transport-first) or a protected local socket. |
| `JWT_SECRET_FILE` | A single line of 64 random hexadecimal characters. Generate it once with `openssl rand -hex 32` and keep it across restarts. Never set a secret and its `_FILE` variant together. |
| `RF_TLS_CERT_FILE`, `RF_TLS_KEY_FILE` | The server certificate chain and private key. Include `127.0.0.1` and the service DNS name in the certificate. The probe trusts the CA from `RF_TLS_CA_FILE`. |
| `RF_STORAGE_ROOT` | Absolute, writable, persistent directory. For `RF_STORAGE_DISK=s3` follow the [private bucket guide](../examples/reference-app/README.md#private-uploads). |
| `SMTP_HOST` | Production registration queues welcome messages only with [SMTP configured](../examples/reference-app/README.md#smtp-delivery). `MAIL_MAILBOX` is for development. |
| `RF_QUEUE_WORKER` | Defaults to `true`. If you disable it, run a worker against the same database to deliver queued mail. |
| `RF_POSTS_REDIS_URL` | Enables a shared post-list cache. A SQL version check detects stale results across replicas. |

## Database setup

Start with an empty database or a verified backup. The reference app
creates its schema during startup. Rehearse any [driver upgrade](../examples/reference-app/README.md#rehearse-a-driver-upgrade)
before changing the deployed binary. The migration and queue tests use
temporary services. Run them only against disposable data.

```sh
python3 scripts/check-service-tests.py --postgres-bin "$(pg_config --bindir)" --rounds 3
```

Back up database records and private files together. A restore can bring
pending jobs back. SMTP retries can deliver a message twice. Reconcile
unpublished files and legacy uploads before enabling downloads.

## Redis setup

Start with the built-in local cache or supply a dedicated Redis URL in
`RF_POSTS_REDIS_URL`. Give each deployment a separate `RF_POSTS_REDIS_PREFIX`.
When the cache is unavailable the reference API reads from SQL. Its
[transactional queue](PRODUCTION_BACKENDS.md#transactional-queue) also uses
SQL. Check that the database can handle the traffic during a cache outage.

## Health checks

From the second terminal, run the loopback probes against the service
above. They require a trusted certificate and pure ML-KEM-768.

```sh
for path in /health/live /health/ready /posts /metrics; do
  ./target/release/rf-transport get --ca "$RF_TLS_CA_FILE" \
    --peer "$HOST:$PORT" --path "$path" || exit 1
done
```

Route traffic only after readiness returns 200. A working process can
return 200 on liveness while readiness returns 503. Inspect the individual
checks for database availability, upload access and memory. An SMTP
connection is first tested on delivery. Send a message to an approved
test inbox before enabling the worker for real users.

## Docker deployment

The [container walkthrough](deployment/docker.md) covers the Docker build,
private credentials and persistent volumes. With BuildKit and an isolated
test daemon, run `bash scripts/reference-container-smoke.sh`. It creates a
temporary Compose project with PostgreSQL, publishes HTTPS on loopback,
and checks graceful shutdown, replacement and data recovery. Set
`SMOKE_PORT` to choose a free loopback port.

## Kubernetes deployment

The [manifests](../examples/reference-app/k8s/) use a single replica with a
`ReadWriteOnce` volume and a `Recreate` update. Expect an interruption when
replacing the pod. Replace the image tag with a verified digest. Provide
real credentials through the cluster's secret management and check the
volume's ownership before the first rollout.

For [several replicas](../examples/reference-app/README.md#running-several-instances),
use shared PostgreSQL and shared storage or a private bucket. Configure the same
SMTP relay for each mail worker. Update the rollout strategy
only after verifying overlapping old and new processes against the same
schema. Test failover and SIGTERM with requests and jobs in progress.

## Monitoring

Restrict access to health and metrics endpoints to their intended clients.
The [metrics middleware](../crates/rf-metrics/src/lib.rs) records
`http_requests_total`, `http_request_duration_seconds` and
`active_connections`. Group HTTP samples by route template, method and
status. Monitor job backlog, repeated deliveries and disk usage separately.
The optional [OTLP integration](../extensions/rf-observability/README.md)
requires application setup and flushing on shutdown.

## Middleware in custom applications

Choose these components explicitly when assembling your own router.
The reference server's [entry point](../examples/reference-app/src/main.rs)
shows which layers it actually mounts.

- Configure [CORS](../crates/rf-web/src/middleware/cors.rs) with the specific
  origins, methods and headers that browser clients require. Exercise
  preflight and normal requests through the deployment proxy.
- Enable [compression](../crates/rf-web/src/middleware/compression.rs) in
  the application or proxy and check response size and CPU cost.
- Decide how [rate limiting](security/RATE_LIMITING.md) should behave on
  backend failure. Test the selected policy under load.
- For [broadcasting](../crates/rf-broadcast/src/redis.rs), verify channel
  membership, delivery and reconnection across instances.
- Review [authentication and session boundaries](security/README.md)
  before exposing routes. The built-in [session store](SESSIONS.md)
  is process-local.

## Performance tuning and recovery

Use the [load and recovery test](../examples/reference-app/README.md#concurrency-and-recovery)
on a dedicated test host. Vary concurrency and record tail latency,
database waits, memory and error rates. Compare results at the same
traffic mix and restore a backup into a separate environment. Successful
loopback measurements alone cannot predict capacity on a deployment.

Before switching traffic, exercise the [rollback and deployment checklist](PRODUCTION_READINESS.md#before-approving-a-deployment).
Keep the previous image and a tested restoration procedure for database,
uploads and mailbox data. Verify the old binary can read the upgraded
schema before attempting an application-only rollback.
