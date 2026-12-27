# Linux staging for RustForge

For the isolated Debian guest on port 28443, use the
[VM commands](LINUX_VM_STAGING.md). The following instructions apply to
the separate Docker Compose environment on port 18443.

Run the release API behind nginx with PostgreSQL 18, a durable upload volume
and a local Mailpit inbox. The [Compose project](../examples/reference-app/staging/compose.yml)
publishes only the nginx port on `127.0.0.1`. It sends no email to real
recipients. Store synthetic data only. Authentication checks create test
accounts, posts, uploads and revoked tokens in this environment.

## Prepare the host

Use a local Linux Docker engine with Compose v2 and Buildx. Docker Desktop
with Linux containers also works for a rehearsal. The CLI rejects remote
Docker contexts. Install the pinned Rust toolchain, Python 3.11 or later and
an OpenSSL CLI with TLS 1.3, ML-KEM, ML-DSA and CMS KEM recipients. Use
OpenSSL 3.6 or later for backup and recovery. CI builds a private
[OpenSSL CLI](../scripts/setup-staging-openssl.sh) without replacing system
libraries. Run commands from the workspace root.

```sh
docker compose version
docker buildx version
openssl version
openssl list -tls-groups -tls1_3
openssl list -signature-algorithms
cargo staging up --port 18443
cargo staging status
cargo staging posts
```

For an image already in the local engine, use
`cargo staging up --image rustforge/reference-app:local` on first creation.
The CLI stores the resolved content ID. Subsequent `up` commands reuse it.
Use `upgrade` for changes. The initial port is also retained.
`cargo staging down` stops the project and retains both data volumes,
credentials and the image selection. Run `cargo staging up` to resume it.

The local entry point is `https://127.0.0.1:18443/posts` with the default
port. `cargo staging posts` uses the matching, verified Rust TLS client.
For a curl build linked against a compatible OpenSSL version, use

```sh
curl -q --noproxy '*' --tlsv1.3 --curves MLKEM768 \
  --cacert .rustforge/staging/secrets/ca.pem \
  --fail --silent --show-error https://127.0.0.1:18443/posts
```

The client must offer pure ML-KEM-768 and accept the ML-DSA-65 chain.
A client offering only X25519 or X25519MLKEM768 will fail during negotiation.
A browser might lack this combination. Changing the trust store cannot add a
missing key exchange. Keep the staging CA scoped to this project.

## What crosses each boundary

| Path | Policy |
| --- | --- |
| Client to nginx | Verified TLS 1.3, ML-KEM-768 and a private ML-DSA-65 server certificate. The [ingress allowlist](../examples/reference-app/staging/nginx.conf) excludes health and metrics. |
| nginx to RustForge | Separate verified HTTPS connection to `app`. The app runs as UID 10001. |
| RustForge to PostgreSQL | Application role `rf_app`, SCRAM, `sslmode=verify-full` and a mounted CA. PostgreSQL requires TLS 1.3 and restricts `ssl_groups` to `MLKEM768`. Administration runs over a socket inside the database container. |
| Worker to SMTP | Required STARTTLS before authentication. The ML-KEM relay hands messages to the test inbox over loopback in the same network namespace. The inbox and its admin listener have no host ports. |
| Backup data | CMS with an ML-KEM-768 recipient and AES-256-GCM. HMAC-SHA-256 authenticates the manifest. The recipient private key and manifest key are separate from the encrypted archive. |

The transport policy covers key establishment. Identity signatures, password
hashing, bearer-token authentication and symmetric data protection have their
own algorithms. See [RustForge TLS](../crates/rf-tls/README.md),
[NIST FIPS 203](https://csrc.nist.gov/pubs/fips/203/final) and the
[IANA TLS supported groups](https://www.iana.org/assignments/tls-parameters/tls-parameters.xhtml#tls-parameters-8).

## Exercise the release

```sh
cargo staging test
cargo staging load --profile mixed --clients 12 --requests 1200 --max-p95-ms 1000
cargo staging backup
cargo staging verify-backup --backup-id "$BACKUP_ID"
cargo staging drill
```

Use the exact `backup` value from the backup report as `BACKUP_ID`. The
[checks](../scripts/staging_checks.py) validate origin exposure, registration,
login, authorization, cross-account isolation, private downloads, delivery,
revocation and the active database connection. Independent OpenSSL probes
check four TLS endpoints and require both negative handshakes to fail.
The mixed profile exercises authenticated and anonymous reads, including
expected denials. A local percentile measures the current machine and
concurrency. Set acceptance thresholds from the real deployment's objectives.

Backup, drill and upgrade briefly stop the application and its worker for a
consistent database dump and file capture. Allow for a maintenance window.
Verification restores the dump and uploads into a new, randomly named
Compose project. It compares hashes of every row in six application tables
and every uploaded file with the authenticated manifest, runs the HTTP
checks and removes the temporary project. The drill also exercises a restart,
a database outage, recovery and the previous image when available.

## Restore into a second, persistent deployment

To keep a recovered copy available for inspection, select a new instance
name and an unused loopback port. Use the same source checkout and the
exact application image recorded in the authenticated backup.

```sh
cargo staging restore --backup-id "$BACKUP_ID" --instance recovery1 --port 19443
cargo staging status --instance recovery1
cargo staging posts --instance recovery1
cargo staging down --instance recovery1
cargo staging up --instance recovery1
```

This operation checks the source project, image ID, manifest and payloads,
then provisions a fresh CA, database credentials, mail password and JWT
signing key. Existing accounts must sign in again on the restored copy.
It compares every restored row and upload hash and verifies the TLS
endpoints before marking the instance active. The primary selection,
volumes and signing key remain unchanged. An interrupted recovery reserves
the name. Keep the slot's `restore-plan.json` for investigation. Use a
different name for a fresh attempt.

By default recovery reads `.rustforge/staging/`. For a host-loss rehearsal,
use `--from-dir /absolute/private/source` pointing to the recovered
`active.json`, `backups-pq/` and `recovery-pq/` under a single owner-only
directory. Stage recovery keys separately from backups in long-term
storage. Load the matching application image into the local engine first.
No source TLS private keys or original database passwords are required.
The restored instance has its own settings and backups under
`.rustforge/staging/restored/stage-recovery1/` in this example.
Use `--instance recovery1` for all commands that should act on the new
copy. Traffic cutover and purging retained data are separate operator
decisions.

## Upgrade, rollback and credentials

```sh
cargo staging upgrade --image "$LOCAL_CANDIDATE"
cargo staging status
cargo staging test
cargo staging rollback
```

The last command is for a deliberate rollback exercise. Upgrade rehearses
the candidate against a restored copy first. For compatible migrations the
old image must read data written by the candidate. Keep both images in the
local engine. An application rollback leaves the database and files in
place. Assess schema reversibility before changing a live deployment.

When crossing an authentication boundary such as the move from untyped
JWTs, use `upgrade --invalidate-sessions --image "$LOCAL_CANDIDATE"`. The
preview requires old tokens to fail and a new login to succeed. That
operation removes the automatic downgrade target. Changing `JWT_SECRET`
also forces users to log in again. Reissue links created with the former
URL signing format.

Run `cargo staging renew-tls` before the 30-day leaf certificates expire.
It replaces the local CA and all four leaf pairs, recreates the services and
checks the handshakes. Clients using copied trust files must refresh them.
If verification fails, the operator tool restores the previous certificates
and starts the services again.

## State, migration and release boundaries

The ignored `.rustforge/staging/` tree contains private settings, credentials,
reports, `backups-pq/` and `recovery-pq/`. Keep directories owner-only. On a
Windows host enforce equivalent ACLs on the parent directory. Do not publish
this tree, include it in an image, or copy secret values to tickets or logs.
For disaster recovery retain an independently protected copy of the recovery
keys, the matching encrypted archives, the recorded image and the deployment
metadata. Losing the recovery keys makes backups unreadable. A copy on the
same host alone cannot protect against host loss.

Legacy PostgreSQL 16 volumes must stay on their original major version.
Use a logical dump under the original server, transfer uploads while writers
are stopped, and import into fresh PostgreSQL 18 volumes with the provisioned
application role. Keep the original project, credentials and recovery media
offline until the new inventory and a restore have been verified. The backup
CLI refuses legacy recipients and project mismatches.

A public deployment still requires the target DNS, ingress, CA chain,
customer client compatibility, provider endpoints, resource limits, external
backup storage and observability to be verified. This rehearsal runs a single
app instance. For Kubernetes, follow the
[deployment and probe guide](../examples/reference-app/k8s/README.md).
