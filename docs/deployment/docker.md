# Run the reference app with Docker

Run `docker build -t rf-api:local .` from the repository root to build the
reference JSON API. The [root Dockerfile](../../Dockerfile) and [Compose
Dockerfile](../../examples/reference-app/Dockerfile) are identical. Both use
the [workspace build context](../../.dockerignore). The Dockerfile uses BuildKit cache mounts, runs as
the non-root `appuser` and checks `/health/ready` on port 3000 by default.

## Local Compose stack

```sh
docker compose -f examples/reference-app/docker-compose.yml up --build
curl -fsS http://localhost:3000/health/ready
```

The [Compose file](../../examples/reference-app/docker-compose.yml) starts
the app, PostgreSQL and Redis. All published ports, including those of
optional MinIO and MailHog services, bind to `127.0.0.1`. Keep the example
credentials local. The app defaults to a persistent SQLite
file and uses a separate volume for local welcome messages. It creates
its schema at startup. Set `DATABASE_URL` to a PostgreSQL URL pointing
to the Compose service `postgres:5432` to use that database. Set
`RF_POSTS_REDIS_URL=redis://redis:6379/` to share the post list cache.
See the [container configuration](../../examples/reference-app/README.md#container-deployment)
for credentials and the optional object-storage and mail services.

Use `docker compose -f examples/reference-app/docker-compose.yml logs app`
to inspect startup failures. `docker compose -f examples/reference-app/docker-compose.yml down`
stops the stack and retains its volumes. Adding `-v` removes persisted data.

## Build and verify an image

```sh
docker build --build-arg RF_BUILD=postgres-local \
  -f examples/reference-app/Dockerfile -t rf-api:postgres-local .
bash scripts/reference-container-smoke.sh --postgres rf-api:postgres-local
```

The [container smoke test](../../scripts/reference-container-smoke.sh) starts
a temporary PostgreSQL server on an internal Docker network for this profile.
See the [app's container notes](../../examples/reference-app/README.md#container-deployment)
to test the default SQLite-enabled image.

## Kubernetes

The [Kubernetes example](../../examples/reference-app/k8s) uses one replica
and a persistent volume for SQLite. Set the image and supply a
deployment-specific JWT key through a Secret. See the
[deployment guide](guide.md) for probes and shared state when deploying with
PostgreSQL.
