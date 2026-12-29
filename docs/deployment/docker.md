# Run the reference app with Docker

Use a local Docker engine with Compose v2 and Linux containers. The CLI and
Compose use the [root Dockerfile](../../Dockerfile) and the
[workspace build context](../../.dockerignore). The image runs as UID 10001
and checks readiness on port 3000.

## Local Compose stack

Run these commands from the workspace root. The stack needs Python 3.11 or
later and an OpenSSL CLI with ML-KEM and ML-DSA support. Choose a new private
directory for the test credentials.

```sh
export RF_REFERENCE_DIR="$HOME/.rustforge-reference-secrets"
python3 -B scripts/reference-compose.py init
docker compose -f examples/reference-app/docker-compose.yml up --build --wait
cargo run --locked -p rf-transport -- get --ca "$RF_REFERENCE_DIR/ca.pem" --peer 127.0.0.1:3000
```

The [Compose stack](../../examples/reference-app/docker-compose.yml) runs the
reference API and PostgreSQL 18. The API publishes HTTPS on host loopback and
uses a verified TLS connection to the database over a private network. Keep
the credentials and both named volumes across restarts. See the
[container configuration](../../examples/reference-app/README.md#container-deployment)
for certificate renewal and database upgrades.

Use `docker compose -f examples/reference-app/docker-compose.yml logs app`
to inspect startup failures. Stop the stack with
`docker compose -f examples/reference-app/docker-compose.yml down`. This
retains both named volumes.

## Build and verify an image

```sh
docker build -t rf-api:local .
bash scripts/reference-container-smoke.sh rf-api:local
```

The [container smoke test](../../scripts/reference-container-smoke.sh) starts a
disposable Compose project and verifies ML-KEM HTTPS and PostgreSQL, upload
persistence, restart, graceful shutdown, backup and restore. The test needs
`jq` and uses host loopback port 3838 by default. Set `SMOKE_PORT` to a free
port if needed. Run the script without an image argument to build a fresh
test image.

## Kubernetes

The [Kubernetes example](../../examples/reference-app/k8s) uses external
PostgreSQL and a persistent volume for uploads. Set the image and supply the
deployment credentials and TLS identity through a Secret. Follow the
[Kubernetes checklist](../../examples/reference-app/k8s/README.md) for the
database and certificate requirements.
