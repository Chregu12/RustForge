# Reference app on Kubernetes

Use the reference-app image built with both `reference-app` and
`rf-transport`. Set `deployment.yaml` to its verified registry digest. The
default image name is for local development. The ClusterIP Service exposes
HTTPS on port 443 and forwards to the pod's port 3000.

## Prepare database and credentials

Provision an external PostgreSQL 18 database for this application. Configure
the PostgreSQL listener with `ssl_min_protocol_version=TLSv1.3`,
`ssl_groups=MLKEM768` and a certificate whose DNS identity matches the
database hostname. The application login needs the privileges to run its
transactional startup migrations.

Provision the `reference-app-secrets` Secret in the application's namespace
through your secret manager. The checked-in Secret is an empty schema
template. The Deployment requires these keys before starting its container.

| Key | Contents |
| --- | --- |
| `jwt` | Random 32-byte JWT secret encoded as 64 hexadecimal characters |
| `db-url` | A one-line PostgreSQL URL with its password URL-encoded and with `sslmode=verify-full&sslrootcert=/run/reference-secrets/postgres-ca.pem` |
| `postgres-ca.pem` | CA bundle for the external PostgreSQL server |
| `tls.crt` | Reference-app leaf certificate followed by any intermediates, in PEM form |
| `tls.key` | Matching PEM private key |
| `app-ca.pem` | CA bundle used by the HTTPS health probes |

For example, the shape of the URL is
`postgres://app:ENCODED_PASSWORD@postgres.example.invalid:5432/reference?sslmode=verify-full&sslrootcert=/run/reference-secrets/postgres-ca.pem`.
Replace the reserved example host and placeholder credentials with the values
for the dedicated database.

The app serving certificate needs an IP SAN for `127.0.0.1` for in-container
probes and DNS SANs for client-facing names. Use an ML-DSA-65 chain when the
clients and issuer support it. Kubernetes projects the Secret read-only for
the non-root app. The app reads `JWT_SECRET_FILE` and `DATABASE_URL_FILE` and
loads `RF_TLS_CERT_FILE` and `RF_TLS_KEY_FILE` as a pair.

## Health, storage, and traffic

- Startup and liveness use `/health/live`. Readiness uses `/health/ready`
  to include the database check and remove an unhealthy pod from Service
  endpoints. Exec probes call `rf-transport get` so that each request
  verifies the CA and the loopback certificate identity and negotiates pure
  ML-KEM-768. Their timeout leaves room for the transport's own deadline.
- The single replica uses `Recreate` to coordinate the ReadWriteOnce uploads
  claim. Provision a compatible storage class, back up the claim and the
  database, and plan for an interruption during a rollout. Startup applies
  schema changes under a PostgreSQL transaction and advisory lock. The
  ConfigMap sets the staging statement and lock timeouts for PostgreSQL.
  The pod's writable temporary directory is an `emptyDir`. Welcome email
  remains disabled until the operator configures a verified SMTP relay.
- Use the ClusterIP directly with a compatible TLS client or configure your
  ingress implementation for TCP TLS passthrough on port 443. The app's
  certificate must cover the public DNS name used by the client. An HTTP
  terminating controller needs an independently verified pure ML-KEM TLS
  connection to the upstream if it re-encrypts. A generic Ingress resource
  cannot configure that property across controllers. Configure monitoring
  with a compatible HTTPS client and trust bundle.
- Rotate secrets and certificates by provisioning updated files, then
  rolling the Deployment so it reloads them. When changing a CA, use a
  temporary bundle containing both trust anchors, switch the server
  certificate, then remove the retired CA after consumers have moved.
  Rotating the JWT key invalidates tokens signed with the old key. For
  PostgreSQL credential rotation, keep the replacement login valid before
  updating the URL and retire the previous login after the new pod is ready.

[Kubernetes probe behavior](https://kubernetes.io/docs/tasks/configure-pod-container/configure-liveness-readiness-startup-probes/) ·
[Kubernetes Ingress](https://kubernetes.io/docs/concepts/services-networking/ingress/)

## Offline validation

Install Python 3, PyYAML and jsonschema 4.18 or newer. For a reproducible run,
`bash scripts/test-reference-k8s.sh` downloads the five Kubernetes 1.35.0
schemas to a temporary directory and verifies their pinned SHA-256 values.
For a fully offline run, use a previously verified local copy. Obtain the standalone strict schemas
from the desired version in the [Kubernetes JSON schema catalog](https://github.com/yannh/kubernetes-json-schema/tree/master/v1.35.0-standalone-strict).
Place `configmap-v1.json`, `deployment-apps-v1.json`,
`persistentvolumeclaim-v1.json`, `secret-v1.json`, and `service-v1.json`
in a local directory. The check uses those files with no kubeconfig or API
server. For CI, cache the versioned schemas and pass their local path.

```sh
python3 scripts/check-reference-k8s.py --schema-dir /path/to/local/schemas
```

Add `--database-url-file /path/to/db-url` to verify the operator's URL
structure and CA mount path without displaying the credential. The offline
check covers manifest schemas, selectors, projected files, the three
verified probes and regressions for unsafe settings. Cluster admission,
ingress behavior, storage provisioning and the external PostgreSQL handshake
require verification in the target environment.
