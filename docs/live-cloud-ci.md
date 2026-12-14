# Optional services in CI

The [CI workflow](../.github/workflows/ci.yml) has separate jobs for
disposable services, configured backends and the reference application.
A passing workflow alone tells you little about which external systems ran.
Check each step's log for a skip message and record the tested revision.

## Which job to inspect

| Job | What it runs | What you can conclude |
| --- | --- | --- |
| `live-backends` | Redis, MailHog, SeaweedFS and PostgreSQL via Compose | Tests the configured drivers against disposable services on the runner. |
| `live-cloud` | The optional tests below | A service without its settings prints a skip line. Configured tests must execute. |
| `reference-app-smoke` | The release server on loopback, including a private TLS SMTP server and temporary databases | Tests requests, recovery, mail redelivery and the worker lifecycle. |
| `reference-image` | The image built with the [reference Dockerfile](../examples/reference-app/Dockerfile) | Tests the container as a non-root user, including signup, delivery to a file and shutdown. |
| `staging-deploy` | The [hello smoke script](../scripts/deploy-smoke.sh) | Checks two HTTP endpoints on the CI runner. A deployment to staging still needs verification. |

## Configuring an optional service

Use repository or environment secrets in GitHub Actions. Use isolated test
resources with no production data. The [test runner](../scripts/test-live-backend.sh)
checks the number of executed tests and rejects a graceful skip after the
workflow selects a service. To reproduce a step locally, provide the
corresponding variables in your environment before running the command.

### Redis

Set `REDIS_URL` to an instance available from the runner. The
[Pub/Sub test](../crates/rf-cache/src/pubsub.rs) uses the Redis client to
parse the connection string. It subscribes, publishes a JSON message and
checks both the received channel and payload.

```sh
bash scripts/test-live-backend.sh redis
```

### AWS S3

Set all four secrets for the [S3 check](../crates/rf-storage/src/s3.rs).
If only some are set, the job fails before making a request.

| Secret | Purpose |
| --- | --- |
| `AWS_ACCESS_KEY_ID` | Access key for the test identity |
| `AWS_SECRET_ACCESS_KEY` | Corresponding secret key |
| `AWS_REGION` | Region of the bucket |
| `S3_TEST_BUCKET` | Existing dedicated test bucket |

The test uses `rf_live_test/<pid>/smoke.txt`. It deletes any old object
at that path, uploads a test file, checks its contents and size, deletes it
and verifies absence. Isolate test runs because process IDs can repeat
across machines. A failed run can leave data in the bucket.

```sh
bash scripts/test-live-backend.sh s3-aws
```

For local testing use the [SeaweedFS setup](PRODUCTION_BACKENDS.md#storage)
and `bash scripts/test-live-backend.sh s3-local`.

### SMTP capture service

Use `RF_SMTP_TEST_ADDR` only with a dedicated capture service such as MailHog
that accepts plaintext mail without authentication and does not forward it.
The [test](../crates/rf-mail/src/backends/smtp.rs) uses a fixed test envelope.
For example, with MailHog listening locally on port 1025, run

```sh
RF_SMTP_TEST_ADDR=127.0.0.1:1025 bash scripts/test-live-backend.sh mailhog
```

For authenticated SMTP, the [reference application test](../scripts/reference-app-smtp.py)
starts a separate loopback relay. It generates temporary certificates and
credentials and checks what happens if a worker dies after sending the body.
It needs Python 3.9 or later and OpenSSL. It does not contact a mail provider.

```sh
cargo build --locked --release -p reference-app
python3 scripts/reference-app-smtp.py target/release/reference-app
```

Verify the actual provider separately with the deployment's approved sender
and test inbox. See [SMTP configuration](../examples/reference-app/README.md#smtp-delivery)
and the [release report](PRODUCTION_READINESS.md).
