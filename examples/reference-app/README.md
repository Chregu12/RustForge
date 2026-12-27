# RustForge reference API

The reference app combines the `rf` facade with an Axum router, JWT authentication,
PostgreSQL or SQLite, and private local uploads. The Go-live profile runs one
application instance with PostgreSQL 18 and a persistent volume for uploads.

## Run locally

From the repository root, run `cargo run --locked -p reference-app`.
The API listens on `http://127.0.0.1:3000` and uses an in-memory SQLite database.
Set `DATABASE_URL=./reference.sqlite3` for a local database that survives restarts.
Development welcome emails go to a local mailbox. Set `MAIL_MAILBOX` to choose its directory.

| Route | Behavior |
| --- | --- |
| `POST /auth/register` | Accepts JSON `email` and `password`. New passwords require 12 characters and a maximum of 72 bytes. |
| `POST /auth/login` | Returns a bearer token valid for one hour. |
| `POST /auth/logout` | Revokes the current bearer token. |
| `GET /me` | Returns the authenticated account. |
| `GET /posts?after=0` | Lists up to 100 public posts after a post ID. Pass the last ID to read the next page. |
| `GET /posts/{id}` | Reads a public post. |
| `POST /posts` | Creates a post from JSON `title` and `body` for the bearer account. |
| `PUT /posts/{id}`, `DELETE /posts/{id}` | Changes a post owned by the bearer account. |
| `POST /upload` | Accepts an authenticated multipart upload with a `file` field, up to 2 MiB including multipart framing. Returns a private storage key. |
| `GET /files/{id}` | Downloads a private upload for its owner. Other accounts receive 404. |
| `GET /health/live`, `GET /health/ready`, `GET /metrics` | Process liveness, database readiness and Prometheus metrics. |

## Linux staging

Follow the [staging runbook](../../docs/LINUX_STAGING.md) for the persistent
deployment with nginx, PostgreSQL 18, Mailpit, encrypted backups, outage
drills, certificate rotation and rollback. Use `cargo staging posts` with the
local RustForge client. The ingress requires TLS 1.3 and pure ML-KEM-768.
Clients limited to hybrid or classical groups cannot connect.

For an isolated app and PostgreSQL pair, use an empty, private directory
outside the repository for the Compose credentials. Install OpenSSL 3.5 or
later with ML-DSA-65. The parent of `RF_REFERENCE_DIR` must already exist.

```bash
export RF_REFERENCE_DIR="$HOME/.rustforge-reference-secrets"
python3 -B scripts/reference-compose.py init
docker compose -f examples/reference-app/docker-compose.yml up --build --wait
cargo run --locked -p rf-transport -- get --ca "$RF_REFERENCE_DIR/ca.pem" --peer 127.0.0.1:3000
```

Keep `RF_REFERENCE_DIR` for future starts. The services use file-backed
credentials, the `rf_app` database role and private, verified HTTPS. The API
port is bound to host loopback. Keep the named volumes for both PostgreSQL
and uploads. Before the 30-day certificates expire, stop this Compose project
with `docker compose -f examples/reference-app/docker-compose.yml down`, run
`python3 -B scripts/reference-compose.py renew` and start it again. Refresh
any separately copied CA file. Keep legacy PostgreSQL 16 volumes separate
and migrate with a logical dump before switching database versions.

For Kubernetes, use the [deployment checklist](k8s/README.md). For public
ingress restrict authentication attempts and keep probes and metrics on
trusted networks. The app adds a shared limit on registration and login.
A listener outside loopback requires `RF_TLS_CERT_FILE` and
`RF_TLS_KEY_FILE`. Its certificate must cover its callers' DNS names and
the local health probe at `127.0.0.1`. Set `RF_TLS_CA_FILE` for the image
health check if the CA is mounted outside `/run/secrets/ca`.

Production mode requires `DATABASE_URL`, a randomly generated 64-character hex
`JWT_SECRET` and an absolute writable `RF_STORAGE_ROOT`. Use the same JWT secret
when restarting the service, so existing tokens remain valid. For mounted secrets
use `DATABASE_URL_FILE`, `JWT_SECRET_FILE` and `SMTP_PASS_FILE` instead of the
corresponding inline variables. Each secret is a single non-empty line. Welcome mail is
optional. To enable it, set `SMTP_HOST` to the relay hostname and supply
`MAIL_FROM`, `SMTP_USER` and `SMTP_PASS`. Supply the password through your
secret manager. Set `SMTP_ENCRYPTION=tls` for implicit TLS (default port 465)
or `SMTP_ENCRYPTION=starttls` for required STARTTLS (default port 587).
`SMTP_PORT` overrides the port for either mode. If you omit `SMTP_ENCRYPTION`,
ports 25, 587 and 2587 use required STARTTLS and other ports use implicit TLS.
The worker authenticates only after establishing and verifying TLS.

If an existing deployment sets `SMTP_HOST` but omits `SMTP_USER` or
`SMTP_PASS`, provide both credentials before upgrading. Previously the app
started and attempted SMTP AUTH with an empty value for the omitted field.
The app now rejects the incomplete configuration at startup.

For a private relay, set `SMTP_CA_FILE` to the path of a readable PEM bundle
containing its trusted CA certificates. This replaces the default root store
for SMTP. The relay's certificate must still be valid for `SMTP_HOST`.
Both `SMTP_CA_FILE` and `SMTP_ENCRYPTION` require `SMTP_HOST`. A missing or
invalid CA file prevents startup. A relay that fails TLS verification or
does not support required STARTTLS leaves the job eligible for a retry.

Without SMTP, production registration creates no welcome job. For local
development, `MAIL_MAILBOX` selects the directory for the file transport.

### Welcome mail and restarts

With mail enabled, PostgreSQL and file-backed SQLite save the account and
the `reference-welcome` job together in one transaction. The job contains
the account ID. The worker looks up the current email address at delivery
time. The in-memory SQLite development mode also keeps its queue in memory.

The app creates `jobs` and `failed_jobs` in a fresh database. Use a dedicated
database or schema. An existing jobs table must support [reservation
leases](../../crates/rf-queue/README.md#retry-timing-and-database-reservations).
Drain legacy consumers and apply the documented lease migration before
starting this version. Back up both queue tables with the application data.

The persistent worker uses a separate pool for queue operations and the
recipient lookup. PostgreSQL enforces a five-second `statement_timeout`
on this pool. This limits lock waits. Network failure still needs a
connection timeout. SMTP runs inside the timed job.

The worker allows 90 seconds for a reservation. It finishes claimed work
during normal shutdown and retries transient queue failures. After a crash a
replacement worker can reclaim expired reservations. Delivery is at least
once. If a relay accepts mail before the process records its acknowledgement,
recovery can send another message. Check `failed_jobs` and the age of pending
jobs before replaying or restoring a backup. Keep SMTP disabled on restored
test copies.

## Release checks

```bash
bash scripts/reference-app-smoke.sh
SMOKE_CONTAINER=1 bash scripts/reference-app-smoke.sh
cargo audit
```

The smoke tests exercise real HTTP requests, account isolation, uploads and
persistence across a restart. The SQLite test rejects a queue insert, checks
account rollback and delivers a pending job from a replacement process.
The PostgreSQL test also exercises the file transport in a separate development
process. The Compose variant stops PostgreSQL, checks that readiness returns
503 while liveness stays at 200, and verifies recovery. Each authenticated
request checks the user and session revocation record. During a database outage
the middleware returns 503 for signed, unexpired tokens before a handler can
read or write protected data. After recovery, a revoked login returns 401
while other valid logins for the same account still work.
It then restores a PostgreSQL dump and upload archive to a separate database and
storage root and checks login, restored posts and upload bytes.

On macOS or Linux, run the native recovery check with Python 3.8+ and the
PostgreSQL server tools `initdb` and `pg_ctl`. Omit `--postgres-bin` when both
tools are on `PATH`. Run as a regular user that can start PostgreSQL.

```bash
cargo build --locked --release -p reference-app
python3 scripts/reference-app-recovery.py --binary target/release/reference-app \
  --postgres-bin "$(pg_config --bindir)"
```

The check creates its own temporary PostgreSQL cluster on a random loopback
port, independent of any database configured for the smoke tests. It runs three
concurrent account journeys, checks that each user can only change their own
posts, and compares upload paths and bytes. The same app process must stay live
while PostgreSQL is stopped and become ready again when it returns. A final app
restart checks the data and previously issued tokens. The posts are public reads
by design. This is a functional check with a fixed number of users.
PostgreSQL and the temporary data are removed when the check exits normally.

Linux CI runs the SQLite executable and PostgreSQL 16 container tests on
native AMD64 and ARM64 runners. The Compose test verifies the architecture
of the running image. [Linux workflow](../../.github/workflows/ci.yml).

With Python 3 and OpenSSL on `PATH`, run the signup-to-SMTP test against a
compiled reference app:

```bash
python3 scripts/reference-app-e2e.py --binary target/release/reference-app --smtp
```

This mode creates its own short-lived test CA, synthetic credentials and
SQLite databases, and binds HTTP and SMTP to random loopback ports. It
ignores ambient SMTP settings, `SMOKE_DATABASE_URL` and `SMOKE_PORT`.
`SMOKE_WAIT` can increase the app startup timeout. It checks authenticated
delivery over implicit TLS and required STARTTLS, rejection of an untrusted
root or incorrect certificate identity, and refusal to send when the relay
does not advertise STARTTLS.

On Windows x64, build and test the native MSVC executable from PowerShell.

```powershell
cargo build --locked --release -p reference-app
py -3 scripts/reference-app-e2e.py --binary target/release/reference-app.exe
```

The portable script defaults to a temporary SQLite database. Set
`SMOKE_DATABASE_URL` to a disposable PostgreSQL database to test that backend.
The [Windows workflow](../../.github/workflows/windows.yml) selects the runner's
native PostgreSQL service using the installed client version. Check the
[verification record](../../docs/RELEASE_VERIFICATION.md) for the results
available for this checkout.

Use `cargo e2e-check --postgres` at the workspace root to build both release
binaries, start temporary clusters and test the reference and generated APIs
with SQLite and PostgreSQL. Run `cargo e2e-check --list --postgres` to see the
plan. Add `--compose` on a host with Bash and Docker Compose.

The production container uses PostgreSQL. Its build statically links SQLite
3.55.0 from a checksum-verified upstream archive and checks the resulting
binary's SQLite source ID. In this checkout, the bundled source in
`libsqlite3-sys 0.40.0` is SQLite 3.54.1. A system-linked build depends on the
host library. Check the runtime source ID when changing the toolchain. [RustSec advisory](https://rustsec.org/advisories/RUSTSEC-2026-0459.html).

Before opening traffic, run the same image digest in the target environment,
verify proxy limits and TLS, and repeat the PostgreSQL and upload restore with
the target backup service. Keep the previous image digest available for rollback.
For a failed deployment with compatible schema, redeploy that image against the
same volumes. For a schema change, use its tested database rollback procedure.
