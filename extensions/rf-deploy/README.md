# rf-deploy

The [Forge CLI](../../crates/forge-cli/README.md) uses this library to generate
a Dockerfile, a Dockerfile-specific ignore file, a Compose project and optional
Kubernetes manifests. The command writes files locally and refuses to replace
existing ones. It does not publish an image or contact a cluster.

## Generate a deployment

Run the following in a new application created with the current
`forge new --template api --framework-path /path/to/RustForge`. Review and
commit the generated lockfile. Keep a clean checkout of RustForge at the
matching revision for the build.

```sh
cargo test
forge deploy generate my-api --port 8000 --postgres 16-bookworm --redis \
    --kubernetes --image registry.example.test/team/my-api:v1
```

The positional name or `--name` sets the service name. The executable comes
from the Cargo package's `default-run` or `name` field. The generated
Dockerfile builds that binary with Rust 1.96 and `--locked`. Its Linux runtime
uses UID and GID 10001 and runs the application from `/app`. Keep configuration
and migration SQL free of credentials. The starter copies `config/app.json`
and `src/migrations` into the runtime. Rebuild the image after editing them.

For checkout dependencies, export `RUSTFORGE_PATH` pointing to the matching
RustForge checkout. Compose supplies this path as a
[separate build context](https://docs.docker.com/reference/compose-file/build/#additional_contexts).
Keep the generated `rf` and `rf-cache` dependencies on single lines with
`path` before `features`. The container build rewrites the paths in its copy.
A direct BuildKit build uses
`docker buildx build --load --build-context rustforge="$RUSTFORGE_PATH" -t my-api:v1 .`.
Git-tag starters need access to the pinned repository instead.

## Run locally with Compose

Generic applications generated with `forge deploy generate` receive the same
bundled PostgreSQL and Redis transport configuration as Forge starters. Compose
sets `DATABASE_URL` and `REDIS_URL` for services selected by the application.
Generic projects keep their existing application entry point and run migrations
through their own deployment workflow.

- The API requires `JWT_SECRET`, a unique secret of 32 random bytes encoded as
  64 hex characters. Provision it through your secret manager.
- With `--postgres`, export a random URL-unreserved `POSTGRES_PASSWORD`
  such as a 48-character hex string. Compose supplies the generated
  `DATABASE_URL` to the app and the migration task. PostgreSQL initializes
  credentials on a new data volume only.
- `--postgres 18-trixie` pins the PostgreSQL image and starts a one-time
  certificate service. The server accepts TLS 1.3 connections with
  `MLKEM768` and an ML-DSA-65 certificate. App and migration services mount
  only the readonly public CA. The private server key stays in the
  PostgreSQL volume. The CA signing key exists only during initialization.
  Replace the certificate volumes together before the server certificate
  expires, then recreate the project services. Retain the PostgreSQL data
  volume during certificate replacement.
- Other PostgreSQL tags use a shared Unix socket with SCRAM authentication.
  The server runs without a network interface or TCP listener. Upgrade
  PostgreSQL data separately before changing major versions.
- Omit `--postgres` for a single-replica SQLite setup. A named volume at
  `/app/database` holds the database. Both setups persist `/app/storage`.
- `--redis` starts Redis with its TCP listener disabled and gives the app a
  dedicated Unix socket volume.
  The starter uses its database queue until you configure a different driver.

```sh
docker compose config --quiet
docker compose up --build -d
docker compose ps --all
curl -f http://127.0.0.1:8000/health/ready
```

The migration service runs `--forge-migrate run --force` before application
startup. Back up existing databases first. Compose binds the HTTP port to
loopback. Terminate TLS at a trusted proxy. Do not print expanded Compose
configuration to build logs. Use `docker compose down` to stop the project.
Adding `--volumes` would also destroy the database and reports.

Install queue tables explicitly when the application needs a worker.

```sh
docker compose exec -T my-api /usr/local/bin/forge-app --forge-console queue install
docker compose exec -T my-api /usr/local/bin/forge-app --forge-console queue work --once
```

For long-running workers, use the same image and database configuration in a
separate supervised service. Share the storage volume if the worker writes
files consumed by the web process.

## Kubernetes

The generator writes `k8s/deployment.yaml` and `k8s/service.yaml`. Configure
a real image reference, ideally a digest, and provision the required keys in
`<service>-secrets` in the deployment namespace. The API reads `JWT_SECRET`.
The migration containers only need the database configuration.

- PostgreSQL requires an external database that supports pure ML-KEM-768
  over TLS 1.3. Set `DATABASE_URL` in the Secret using the DNS name on the
  server certificate and `sslmode=verify-full`.
  For a private CA, store only the public CA PEM bundle under
  `POSTGRES_CA_PEM` in `<service>-secrets`. The Deployment and migration
  Job project that one key as the read-only file
  `/run/forge-postgres-ca/ca.pem`. Append
  `&sslrootcert=/run/forge-postgres-ca/ca.pem` to the URL.
  A missing or malformed file fails configuration. A private certificate
  chain must validate against the provided CA or another root trusted by
  the driver. Hostname verification remains required. If the server uses
  a public CA already trusted by the driver, omit both
  `POSTGRES_CA_PEM` and `sslrootcert`. Keep `sslmode=verify-full`.
  The migration Job receives the database URL and optional CA, and does
  not receive `JWT_SECRET`. Run `k8s/migrate.yaml` as a one-off Job and
  wait for success before deployment. Use a new Job name for subsequent
  images or retire the completed Job before creating the next one.
- SQLite uses one replica, the Recreate strategy, a migration init container
  and a PersistentVolumeClaim for the database. The cluster needs a
  compatible storage class. Application storage outside that claim is
  ephemeral. Configure durable storage separately for uploads and reports.
- The Service uses `ClusterIP`. Configure ingress, TLS, resources, network
  policy and backups for the target cluster. The generated probes use
  `/health/live` and `/health/ready`. Custom paths require corresponding
  application routes. `--redis` only provisions Redis in Compose.

## Verification

```sh
cargo test --locked -p rf-deploy
cargo test --locked -p forge-cli --test deploy
cargo fetch --locked
cargo build --locked -p forge-cli
python3 scripts/forge-starter-e2e.py --forge target/debug/forge --compose --postgres
```

Set `RF_FORGE_TEST_COMPOSE_IMAGE` to an existing local `sha256:…` image ID
to run the smoke test with the same prebuilt starter image for the app and
migration services. This mode skips Compose builds and leaves the supplied
image in the local image store.

The PostgreSQL smoke defaults to `18-trixie` and checks for an active TLS 1.3
application connection. Set `RF_FORGE_TEST_COMPOSE_POSTGRES_TAG=16-bookworm`
to verify the Unix socket and SCRAM deployment instead.

Run these commands at the RustForge root. The last step builds an image and
creates a uniquely named local Compose project. It verifies startup,
authorization, a database job, clean shutdown and retention of posts and
reports after replacing the HTTP container. The test removes its own
services, private volumes and generated images. It needs a local Docker
engine, Compose with additional contexts, and network access to fetch build
dependencies. Run without `--postgres` to exercise SQLite.

For direct library use, opt into the starter contract with
`DockerfileBuilder::forge_starter`, `DockerComposeBuilder::forge_starter`
and `KubernetesBuilder::forge_starter`. Generic builders cannot infer
application-specific migration commands or authentication requirements.
