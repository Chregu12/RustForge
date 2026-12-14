# RustForge Reference App

Run the blog API locally with `cargo run --locked -p reference-app`.
The server listens on `0.0.0.0:3000` by default. Set `HOST=127.0.0.1` to
restrict it to loopback and `PORT` to choose a different port.

Post creation uses the authenticated user as the owner. Updating or deleting a
post requires the owner's token. Both routes return HTTP 404 if the post is
missing or belongs to a different user.

## Build profiles

Choose the drivers at compile time, then select a configured driver at startup.
Run `cargo build --locked --release -p reference-app` from the repository root
with the flags in the last column. All builds support PostgreSQL and local files.
The JSON API omits the `rf/views` feature and its Tera dependencies in all profiles.

| Profile | Additional drivers | Cargo flags |
| --- | --- | --- |
| `postgres-local` | None | `--no-default-features` |
| `sqlite-local` | SQLite | `--no-default-features --features sqlite` |
| `postgres-s3` | S3 | `--no-default-features --features s3` |
| `default` | SQLite and S3 | None |

Without `sqlite`, supply a PostgreSQL connection URL in every environment.
With `s3` disabled, setting `RF_STORAGE_DISK=s3` stops startup. Switching a
runtime setting cannot remove the SDK or SQLite bindings from a default build.
Review the [dependency report](../../docs/PRODUCTION_READINESS.md#dependency-review)
for the selected profile.

To try the smallest profile without touching an existing database, install the
PostgreSQL server tools and run these commands as an ordinary user. The script
creates and removes its own cluster on loopback.

```sh
cargo build --locked --release -p reference-app --no-default-features
python3 scripts/reference-app-smoke.py target/release/reference-app --postgres-bin "$(pg_config --bindir)"
```

For the full local check of this profile, install `cargo-audit`,
PostgreSQL server tools, `redis-server`, `redis-cli` and Python 3.9 or later.
Run as an ordinary user. The script uses `pg_config --bindir` or the
directory specified by `RF_PG_BIN`.

```sh
bash scripts/production_check.sh --postgres-local
```

This checks the host dependency graph against RustSec, builds a release
binary and uses disposable PostgreSQL and Redis instances for HTTP,
replica, crash recovery, load and restore checks. It runs independently
of the [workspace release checks](../../docs/RELEASING.md#release-procedure).

For a persistent instance, set `DATABASE_URL`, `JWT_SECRET`, `RF_STORAGE_ROOT`
and `MAIL_MAILBOX` before running `APP_ENV=production target/release/reference-app`.
Keep the upload directory private. See [private uploads](#private-uploads)
for object storage and [running several instances](#running-several-instances)
for shared state.

## Database and probes

With the default features, an unset or empty `DATABASE_URL` selects
in-memory SQLite for local development.
For persistence, set `DATABASE_URL` to a SQLite file path or a
`postgres://` or `postgresql://` connection URL. If the database cannot be
opened or the startup migrations fail, the process exits before opening its
HTTP listener.

Set `APP_ENV=production` (or `APP_ENV=prod`) to require a persistent database
and a deployment-specific `JWT_SECRET` of at least 32 bytes. The Kubernetes
example enables this mode. Supply your signing secret through a Secret before
deploying.

Use `GET /health/ready` to determine whether the app can receive traffic. The
database check returns HTTP 503 if the application tables or post-cache version
are unavailable, or if the probe exceeds two seconds. Readiness also returns 503 when the
[system memory check](../../crates/rf-health/src/checks/checks_impl.rs)
reports usage at or above 80%. This includes memory used by other workloads.
Both `/health/ready` and `/health` check [upload storage](#private-uploads).
`GET /health` returns 200 for a memory warning below the 95% critical
threshold when the database and storage are healthy. `GET /health/live`
checks whether the server can respond independently of those services.

`GET /metrics` returns Prometheus text. The counter `http_requests_total`
and histogram `http_request_duration_seconds` use method, route template
and status labels. For example, a request to `/posts/42` has the path label
`/posts/{id}`. Unmatched routes share the label `unmatched`. The
`active_connections` gauge tracks handlers currently executing. Scraping
`/metrics` does not increment the counters. Restrict access to internal probes
and monitoring clients at the ingress.

## Test the running API

Use `bash scripts/reference-app-smoke.sh` from the repository root. The script
builds a release binary and uses Python 3 to start it on loopback in production
mode with temporary SQLite storage, a random JWT key and a local mailbox.
It registers two users, verifies ownership and validation through HTTP, checks
the uploaded bytes on disk and cache invalidation after writes, then sends
SIGTERM to the server. On exit it verifies that each user received exactly one
welcome message in the local mailbox.

For faster development use `SMOKE_PROFILE=dev bash scripts/reference-app-smoke.sh`.
To test PostgreSQL, point `RF_PG_TEST_URL` at an **empty disposable database**
and add `--postgres`. This creates tables and leaves test users in that database.

## Running several instances

Use one PostgreSQL database and the same signing secret for every instance.
During startup each instance acquires a transaction-scoped PostgreSQL advisory
lock before creating the tables, trigger function and statement trigger.
Use PostgreSQL 13 or newer. The startup user needs the corresponding schema
permissions. Other roles writing to `posts` need SELECT, INSERT and UPDATE
on `rf_posts_cache_state`. SQLite supports local testing and persistent
single-host installations. Keep the SQLite file on local storage. Startup
migrations use `DB::write_transaction` to acquire the SQLite writer before
reading the schema. When initializing a fresh file, the driver retries
temporary WAL setup lock conflicts with bounded backoff.

**List cache.** Each write to `posts` changes a random version in the same
SQL transaction. Every list request reads that version before looking up a
cached response. A read already in progress can see an earlier snapshot.
A late cache write cannot replace the current version. Restarting an instance
also rotates the version, including after a database restore. Set
`RF_POSTS_REDIS_URL` to share the list in Redis and use the same
`RF_POSTS_REDIS_PREFIX` on all replicas of one application. The default
prefix is `rustforge:reference-app`. Entries expire after 60 seconds.
Redis operations have a 150 ms timeout. Reads fall back to SQL on a cache
error. With no URL each process keeps a single versioned list in memory.
A hit still requires one SQL lookup, and writes to the version row serialize.

**Welcome mail.** A registration commits the user and a job in
`rf_queue_jobs` together. Each instance processes the `reference-welcome`
queue unless `RF_QUEUE_WORKER=false` is set. This setting requires a
persistent database. Keep at least one worker active. Normal shutdown
finishes the current job and polls for up to 16 more jobs. Pending,
delayed and failed jobs survive in the database. See the
[retry and recovery procedure](../../docs/PRODUCTION_BACKENDS.md#transactional-queue).

**Repeated delivery.** The file transport uses `Mail::send_with_key` with a
random key stored in the job. It publishes a single complete `.eml` per key
while the file remains in the same mailbox. This requires hard links. Use
a shared persistent `MAIL_MAILBOX` across file workers. A crash can leave a
hidden temporary file. SMTP may deliver twice if the relay accepted mail
before a worker lost its acknowledgement. Use an idempotent delivery service
where duplicate mail is unacceptable. A backup can contain already delivered
jobs. Check pending mail before starting workers on a restored database.

**Storage.** Configure the same [private bucket](#private-uploads) or shared
persistent directory on every replica. Keep the signing key, SQL database
and storage location consistent when replacing instances.

### Reproduce the replica checks

The following commands require a release build, `redis-server`, `redis-cli`
and Python 3.9 or later. Leave `SMOKE_PORT` unset. The second command also
requires PostgreSQL tools including `psql`. The scripts create disposable
databases and use Redis over a private Unix socket.

```sh
python3 scripts/reference-app-replicas.py target/release/reference-app
python3 scripts/reference-app-replicas.py target/release/reference-app --postgres-bin "$(pg_config --bindir)"
```

The test starts three instances simultaneously against a fresh database.
It then kills a publisher with a committed welcome job. It makes the
mailbox unavailable, verifies that the job is released for retry and kills
the first worker. It then starts three instances and checks a Redis hit
across processes, invalidation after writes, SQL fallback during an outage
and automatic reconnection. Replaying the pending job from a restored
database must leave a single message in the same mailbox.

## Private uploads

Send the owner's bearer token with both requests. Use multipart field
`file` on `POST /upload`. A successful request returns 201 with `id`,
`filename`, `path` and `storage_url`. Use the returned URL for downloads.
Each upload has a unique key under `uploads/<user_id>/<uuid>`. Reusing a
filename leaves the old file intact.

```sh
curl --fail-with-body -H "Authorization: Bearer $TOKEN" \
  -F "file=@report.pdf" http://127.0.0.1:3000/upload
# Use the storage_url from the preceding response.
curl --fail -H "Authorization: Bearer $TOKEN" \
  -o downloaded.pdf http://127.0.0.1:3000/storage/1
```

`GET /storage/{id}` returns a binary attachment with private, no-store
caching. A missing token returns 401. A missing file, another owner's file,
a pending upload or a different storage driver returns 404. The app buffers
up to 2 MiB per file, allows an additional 64 KiB for multipart framing and
limits simultaneous transfers to 16 per process. An oversized file returns
413. An invalid filename returns 422. A busy or unavailable store returns 503.

| Setting | Meaning |
| --- | --- |
| `RF_STORAGE_DISK` | `local` by default or `s3`. Unknown values stop startup. |
| `RF_STORAGE_ROOT` | Local directory, default `./storage/app`. Compose and Kubernetes use `/app/data/storage`. |
| `S3_BUCKET`, `S3_REGION` | Required for S3. Create a private bucket before starting the app. |
| `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY` | Required static key pair. Supply through the deployment's secret manager. |
| `S3_ENDPOINT` | Omit for AWS. For a compatible service supply its base URL. Use HTTPS outside isolated development. |
| `S3_PATH_STYLE` | `true` or `false`. Defaults to true for a custom endpoint and false otherwise. |

Allow the bucket check (`HeadBucket`) and object reads and writes under
`uploads/`. Grant delete access for the probe prefix `uploads/.rf-health/`.
Startup verifies a 16-byte write, read and deletion within ten seconds.
Routine readiness probes check directory access or the bucket within two
seconds. After a failed probe or storage I/O error, readiness also requires
another write, read and deletion. A process killed during this check can
leave a marker. Apply an expiry policy to the probe prefix where appropriate.
An S3 outage never redirects uploads to local storage.

**Upgrading an existing database.** Back up the database and files together.
Startup adds `user_id`, `disk` and `ready` to `files`. Legacy uploads have
no verified owner. They remain inaccessible even if the old path looks
like a valid key. New writes first reserve a row and set `ready = 1` after
the object write succeeds. These are separate operations. An interruption
can leave a private row with or without bytes.

Stop writers before reconciling `SELECT id, path, user_id, disk FROM files
WHERE ready = 0`. Verify ownership and contents from a trusted source.
Re-upload confirmed files as their owners, verify the new downloads and
retain backups until reconciliation is complete. There is no automatic
cleanup or data migration between disks. Changing the bucket or root
without copying the corresponding keys can make existing files unavailable.

To test both databases, use SeaweedFS 4.57, curl with `--aws-sigv4`, Python
3.9+ and the release build. Leave `SMOKE_PORT` unset. The second command
also requires the PostgreSQL server tools. The test starts a private
loopback service with temporary credentials and storage.

```sh
python3 scripts/reference-app-storage.py target/release/reference-app --weed "$(command -v weed)" --test-facade
python3 scripts/reference-app-storage.py target/release/reference-app --weed "$(command -v weed)" --postgres-bin "$(pg_config --bindir)"
```

The [test](../../scripts/reference-app-storage.py) exchanges files between
two instances, restarts an instance, stops the storage service and verifies
recovery without an app restart. The optional Rust test also checks signed
downloads, listing, synchronous access and the two await styles.

## Concurrency and recovery

After the smoke build, run the following commands from the checkout. Use
Python 3.9 or later. The optional PostgreSQL run needs `initdb`, `pg_ctl`,
`createdb`, `pg_dump` and `pg_restore` from the same installation. Run it
as an ordinary user. It creates a private cluster on a free loopback port
and shuts it down on exit. It ignores `DATABASE_URL` and `RF_PG_TEST_URL`.

```sh
python3 scripts/reference-app-load.py target/release/reference-app --clients 8 --rounds 10
python3 scripts/reference-app-load.py target/release/reference-app --clients 8 --rounds 10 \
  --postgres-bin "$(pg_config --bindir)"
```

For a custom Cargo target directory, substitute its release binary path.
The [test script](../../scripts/reference-app-load.py) races two requests
for each account. One registration must return 201, the other 409, and
only one message per account may arrive. Each client owns a distinct post.
Each round performs ten requests including authenticated reads, unauthorized
access, invalid input, a rejected edit by another account, a successful
edit and a check of the cached list. The script fails on unexpected HTTP
statuses, data mismatches or an unclean shutdown. During startup and
reconnection it waits up to `SMOKE_WAIT` seconds (default 60) for readiness.
During the measured rounds every readiness check must return 200.

It reports requests per second and nearest-rank p50, p95 and p99 in
milliseconds. The measurements include loopback HTTP and response parsing.
They exclude setup, login, backup and recovery. Pass `--max-p95-ms N`
to enforce a chosen limit for a controlled test machine.

The SQLite run uses the online backup API and checks the copy's integrity.
The PostgreSQL run dumps the database, stops its own server, verifies
readiness and liveness, restarts PostgreSQL and restores into a new database.
Both runs verify that the restored users can log in, the rows match the
snapshot and a new post can be inserted independently in each database.
This covers database contents. Uploads and the file mailbox require their
own backup plans.

### Rehearse a driver upgrade

Keep a copy of the previous reference executable before rebuilding. It
must implement the same registration, login and posts API. Add
`--from-binary` to either command above. For example, use this command
when both builds have the SQLite driver.

```sh
python3 scripts/reference-app-load.py target/release/reference-app \
  --from-binary /path/to/previous/reference-app
```

The previous version creates accounts, posts and a backup on disposable
databases. Its requests supply the timing sample. The candidate opens
both the restored copy and the source, checks existing logins and tokens,
writes independent posts, restarts and checks both datasets again. This
does not exercise a downgrade or change any deployment database.

## Container deployment

Run `bash scripts/reference-container-smoke.sh` with a running Docker daemon
to build and test the runtime image. To check an existing local image, pass
its tag or ID, for example `bash scripts/reference-container-smoke.sh my-api:rc`.
The probe creates a disposable Docker volume and disables external networking. It checks
the non-root user, readiness, liveness, registration, duplicate rejection,
an unauthorized upload, an authenticated upload and download, one local
welcome message, the empty post list and a clean exit after SIGTERM. It then
replaces the container and verifies login, the saved file and mailbox on
the same volume before removing both the container and the test volume.

To test the PostgreSQL-only image with local uploads, run the following
commands from the repository root. Use BuildKit for both image profiles.

```sh
docker build --build-arg RF_BUILD=postgres-local -f examples/reference-app/Dockerfile -t rf-api:postgres-local .
bash scripts/reference-container-smoke.sh --postgres rf-api:postgres-local
```

The script can also build the image when you omit its tag. It starts a
temporary PostgreSQL 16 container on a private internal network. Neither
container publishes a host port. Both checks verify the metrics endpoint.

From the repository root, run
`docker compose -f examples/reference-app/docker-compose.yml up --build`.
Compose publishes all development ports on `127.0.0.1`, including optional
services. It uses a persistent SQLite volume by default. To use its Postgres
service, set `DATABASE_URL` to
`postgres://referenceapp:referenceapp_secret@postgres:5432/referenceapp`
with the credentials configured for that service.

To use the included Redis service, export `RF_POSTS_REDIS_URL=redis://redis:6379/`
before starting Compose. Without this value the app uses a local list cache.

Compose writes welcome messages as `.eml` files in the mailbox volume.
The optional MailHog service accepts plain SMTP traffic from local clients.
The optional `minio` profile starts a
separate object store. Set `MINIO_IMAGE` to a tested image. Start the store,
create a private bucket and configure the [S3 settings](#private-uploads)
with `S3_ENDPOINT=http://minio:9000` for the Compose network.

### SMTP delivery

Set `SMTP_HOST` and an approved sender in `MAIL_FROM`. Production SMTP
requires an explicit sender. Configure `SMTP_USER` and `SMTP_PASS` together
for authentication. Omit both for an unauthenticated relay. The client uses
implicit TLS on `SMTP_PORT`, which defaults to 465. Changing the port does
not enable STARTTLS. For a private certificate authority, mount its root
certificate as a read-only DER file and set `SMTP_CA_DER` to its path inside
the container. This adds trust for this SMTP client only. Hostname checks
remain enabled. Each worker needs the same delivery configuration.

Invalid ports, incomplete credentials and malformed trust roots stop startup.
The first delivery tests relay connectivity. To test the release binary
against a disposable loopback relay with Python 3.9+ and OpenSSL, run
`python3 scripts/reference-app-smtp.py target/release/reference-app`.
The test uses a temporary CA, records the envelope and body in memory,
interrupts the worker before acknowledgement and checks for redelivery.

The image name in the Kubernetes manifest is a local build tag. Replace it
with the digest of your own tested image before deploying. Supply the
deployment configuration and secrets separately.

The Kubernetes example uses one replica with a ReadWriteOnce volume for
SQLite, local uploads and the file mailbox at `/app/data/mailbox`. Back up
any existing temporary mailbox before replacing an older pod. Include
all three directories or files when planning capacity and backups.
An update replaces the pod, with a short interruption while the new pod starts.
For multiple replicas, configure a shared Postgres database, use shared
storage for uploads and file mail, and choose a rolling update strategy.
