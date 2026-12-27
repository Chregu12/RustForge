# External integration checks

The [CI workflow](../.github/workflows/ci.yml) uses disposable Redis, PostgreSQL,
Memcached, MinIO, ElasticMQ and MailHog services for routine tests. A separate
`live-cloud` job calls external providers. It only runs when a maintainer selects
a service from **Actions → CI → Run workflow → cloud**. Use a trusted revision
and dedicated test accounts. The default `none` leaves the job skipped.
A local integration pass provides no evidence of a cloud connection.

The choices are `redis`, `s3`, `smtp` and `all`. Missing settings, a failed
request or a skipped test fail the selected job. The scripts check for exactly
one matching test. Store values in GitHub Actions secrets and keep them out of
the repository, logs and command history.

| Selection | Required secrets | Effect |
| --- | --- | --- |
| `redis` | `REDIS_URL` | Publishes to an isolated random channel, checks exact and pattern subscribers and waits for receiver cleanup. Allow publish, subscribe, psubscribe and PUBSUB NUMSUB. |
| `s3` | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION`, `S3_TEST_BUCKET` | Puts, reads, checks and deletes a small object under a unique `rf_live_test/` prefix. Use an existing test bucket with a short lifecycle policy for interrupted runs. |
| `smtp` | `RF_SMTP_TEST_ADDR`, `RF_SMTP_TEST_USERNAME`, `RF_SMTP_TEST_PASSWORD`, `RF_SMTP_TEST_FROM`, `RF_SMTP_TEST_RECIPIENT` | Submits one real message to the designated test mailbox. This verifies relay acceptance. Inbox delivery and bounce processing require independent observation. |

SMTP accepts `hostname:port`. Submission on 587, 2587 or 25 requires STARTTLS.
Other ports, including 465, use implicit TLS. Use an authorized test sender and
a test-only destination. The local MailHog test accepts loopback addresses only.
Use a `rediss://` URL for remote Redis. The cloud job enables `rf-cache/redis-tls`
and verifies the server name and certificate with the runner's trust store.
An insecure TLS URL is rejected. Use `redis://` only on an isolated network.

## Local equivalents

Start the services from [the test Compose file](../docker-compose.test.yml)
with [the CI override](../docker-compose.ci.yml) on a development host. The
workflow creates a bucket called `test-bucket` with the MinIO client.
With the services ready, run the following from the workspace root.

```bash
RF_CACHE_TEST_REDIS_URL=redis://127.0.0.1:6379 \
  bash scripts/run-required-test.sh --lib -p rf-cache --features redis-backend \
    -- --ignored --exact pubsub::tests::test_pubsub_publish_subscribe_roundtrip

RF_S3_TEST_ADDR=127.0.0.1:9000 \
  bash scripts/run-required-test.sh --lib -p rf-storage \
    -- --ignored --exact s3::tests::test_s3_operations

RF_SMTP_TEST_ADDR=127.0.0.1:1025 \
  bash scripts/run-required-test.sh --lib -p rf-mail \
    -- --ignored --exact backends::smtp::tests::test_smtp_send_via_mailhog
```

With the base Compose file alone, supply the configured MinIO password as
`RF_S3_TEST_PASSWORD`. Use an isolated service for all tests. The local S3
check creates its own key prefix, requests one result per page, verifies the
object contents and metadata, then deletes its own objects.

On Linux, `bash scripts/test-redis-tls.sh` creates an ephemeral Redis container
with just its encrypted listener enabled. It checks cache operations, Pub/Sub
and rejection of the server after the temporary CA is removed. The private
key stays inside the temporary test directory.
