# Deploy the RustForge JSON API

The [reference app](../examples/reference-app/README.md) is a complete
HTTP server with authentication, SQL persistence, a welcome queue and
private uploads. Use the [production review](PRODUCTION_READINESS.md)
to assess the exact build. The [blog](../examples/blog-slice/src/main.rs)
uses in-memory storage and allows public writes.

## Prerequisites

Use the [pinned Rust toolchain](../rust-toolchain.toml) and the repository
root for these commands. Choose a [build profile](../examples/reference-app/README.md#build-profiles)
before requesting credentials or provisioning storage. PostgreSQL and
local files work in every build. The default build also includes SQLite
and S3.

For PostgreSQL with local files, build and test the release binary on
disposable services first. The check needs PostgreSQL server tools,
Redis, Python and `cargo-audit`.

```sh
bash scripts/production_check.sh --postgres-local
```

For an independently packaged application, see the [Forge deployment
recipe](COOKBOOK.md#16-deploy-artifacts). The commands below target the
reference application.

## Environment configuration

Inject configuration into the process through your deployment environment.
Keep passwords and signing material outside source control. This command
assumes that the PostgreSQL URL and signing secret have already been set
and the service account can write to both data directories.

```sh
: "${DATABASE_URL:?Set the PostgreSQL URL}"
: "${JWT_SECRET:?Set a deployment-specific signing secret}"
export DATABASE_URL JWT_SECRET
APP_ENV=production HOST=127.0.0.1 PORT=3000 \
  RF_STORAGE_ROOT=./data/uploads MAIL_MAILBOX=./data/mailbox \
  ./target/release/reference-app
```

| Setting | Behavior |
| --- | --- |
| `APP_ENV=production` | Checks persistent SQL configuration and rejects development signing keys. Use a randomly generated secret of at least 32 bytes. |
| `HOST`, `PORT` | Bind to loopback for a local reverse proxy. In a container use an address reachable from the service network. |
| `RF_STORAGE_DISK` | Defaults to local files. For `s3` use an S3-enabled binary and the [private bucket settings](../examples/reference-app/README.md#private-uploads). |
| `MAIL_MAILBOX` | Directory for local welcome messages. For external delivery configure the [TLS relay](../examples/reference-app/README.md#smtp-delivery) and an approved sender. |
| `RF_QUEUE_WORKER` | Defaults to `true`. When disabled, another instance serving the same database must handle pending jobs. |
| `RF_POSTS_REDIS_URL` | Enables a shared post-list cache. A SQL version check detects stale results across replicas. |

## Database setup

Start with an empty database or a verified backup. The reference app
creates its schema during startup. Rehearse any [driver upgrade](../examples/reference-app/README.md#rehearse-a-driver-upgrade)
before changing the deployed binary. The migration and queue tests use
temporary services. Run them only against disposable data.

```sh
python3 scripts/check-service-tests.py --postgres-bin "$(pg_config --bindir)" --rounds 3
```

Keep the database, private files and mailbox in your backup plan. A
database restore can bring pending jobs back. The local mailbox deduplicates
by message key. An SMTP retry can send a second message. Reconcile
unpublished files and legacy uploads before enabling downloads.

## Redis setup

Start with the built-in local cache or supply a dedicated Redis URL in
`RF_POSTS_REDIS_URL`. Give each deployment a separate `RF_POSTS_REDIS_PREFIX`.
When the cache is unavailable the reference API reads from SQL. Its
[transactional queue](PRODUCTION_BACKENDS.md#transactional-queue) also uses
SQL. Check that the database can handle the traffic during a cache outage.

## Health checks

Run these probes from a second terminal. Adjust the address if needed.

```sh
curl -fsS http://127.0.0.1:3000/health/live
curl -fsS http://127.0.0.1:3000/health/ready
curl -fsS http://127.0.0.1:3000/posts
curl -fsS http://127.0.0.1:3000/metrics
```

Route traffic only after readiness returns 200. A working process can
return 200 on liveness while readiness returns 503. Inspect the individual
checks for database availability, upload access and memory. An SMTP
connection is first tested on delivery. Send a message to an approved
test inbox before enabling the worker for real users.

## Docker deployment

The [container walkthrough](deployment/docker.md) covers the repository
build context, Docker Compose and persistent volumes. Use the supplied
Compose credentials only for local testing. With BuildKit and a dedicated
test daemon, check both runtime images using these commands.

```sh
bash scripts/reference-container-smoke.sh
bash scripts/reference-container-smoke.sh --postgres
```

These checks use a disposable volume, run as a non-root user, test a clean
shutdown, then replace the container and read the previous data. Neither
test exposes host ports.

## Kubernetes deployment

The [manifests](../examples/reference-app/k8s/) use a single replica with a
`ReadWriteOnce` volume and a `Recreate` update. Expect an interruption when
replacing the pod. Replace the image tag with a verified digest. Provide
real credentials through the cluster's secret management and check the
volume's ownership before the first rollout.

For [several replicas](../examples/reference-app/README.md#running-several-instances),
use shared PostgreSQL and shared storage or a private bucket. With file
mailboxes, workers must also share the mailbox. Update the rollout strategy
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
