# Laravel 13 service contracts

These are specific API and integration checks. The local fixtures use disposable
credentials and isolated services. The [transport runner](../scripts/test-service-transports.py)
describes how to reproduce the pure ML-KEM checks.

| Laravel 13 contract | RustForge API | Test evidence | Open boundaries |
| --- | --- | --- | --- |
| [Filesystem disks, bounded reads, temporary URLs](https://laravel.com/docs/13.x/filesystem) | `Storage`, `LocalStorage`, `ScopedStorage::read_only`, `ReadThroughStorage`, local and S3 `temporary_upload_url` | [Local storage](../crates/rf-storage/tests/local_backends.rs), S3 PUT presigning and [Rclone operations](../crates/rf-storage/src/s3.rs) | S3 issues the PUT grant and headers. Local signed uploads are create-only with an expiry. Read-through promotion requires conditional writes. [SFTP v3](../crates/rf-storage/README.md#sftp-over-mutual-tls) uses a dedicated pure ML-KEM endpoint. [Live subsystem test](../crates/rf-storage/tests/sftp_tls.rs) covers authorization, concurrent writes and path boundaries. |
| [Uploaded files](https://laravel.com/docs/13.x/filesystem#file-uploads) | `FileUpload`, `ImageProcessor`, `transform_image_bounded` with configured disks | [Multipart and disk](../extensions/rf-upload/tests/multipart_disk.rs), [image transformation and Axum route](../extensions/rf-upload/tests/storage_images.rs) | Image transformation is a RustForge extension. No arbitrary remote URLs. Remote sources use a configured S3 disk. The application chooses authentication, object keys and request concurrency. |
| [Localization and pluralization](https://laravel.com/docs/13.x/localization) | `rf-i18n` language catalogs, fallback, exact-locale presence, message selection and ICU plural rules | [Language-file tests](../crates/rf-i18n/tests/language_files.rs) and local comparison with Laravel's MessageSelector | PHP language files require migration to supported catalogs. Literal PHP execution and framework-specific validator translation integration are separate. |
| [HTTP client](https://laravel.com/docs/13.x/http-client) | `rf-http-client` typed options, pooling, fakes and mTLS | [Transport options](../extensions/rf-http-client/tests/transport_options.rs), [TLS policy](../extensions/rf-http-client/tests/tls_policy.rs) | Cross-origin redirects and network proxies require explicit configuration. Review custom credential headers before enabling cross-origin redirects. |
| [Cache](https://laravel.com/docs/13.x/cache) and [rate limits](https://laravel.com/docs/13.x/rate-limiting) | `FailoverCache`, bounded `MemoryCache`, `RedisCache::connect_cluster`, Redis rate limiter and `attempt` | [Cluster promotion](../crates/rf-cache/tests/cluster.rs), [atomic shared limits](../crates/rf-ratelimit/tests/redis_cluster.rs), [failover](../crates/rf-cache/tests/failover.rs) | Async Redis replication can lose recent writes after promotion. Eviction is deployment-specific. Remote Memcached requires an explicit local pure-ML-KEM sidecar. |
| [Mail](https://laravel.com/docs/13.x/mail) and [notifications](https://laravel.com/docs/13.x/notifications) | `MailManager` failover and round robin, SMTP, queued notifications, authenticated bounce handlers and SDK-signed SES delivery | [Transport pools](../crates/rf-mail/tests/transport_pool.rs), [SNS and SQLite](../crates/rf-mail/src/bounce/ses/tests.rs), [notification queue](../crates/rf-notifications/tests/queued_delivery.rs), [Slack redirect refusal](../crates/rf-notifications/src/channels/slack.rs) | Real hosted credentials and external delivery are outside the fixture. SNS requires signature v2 and a compatible certificate endpoint or configured HTTPS mirror. |
| [Queues](https://laravel.com/docs/13.x/queues) and [scheduling](https://laravel.com/docs/13.x/scheduling) | `BeanstalkdQueue`, FIFO routing, SQS oversized-payload cache, worker exception budget, opt-in `NullQueue`, `Scheduler::run_minute_until` and DST-aware `tasks_at` | [ElasticMQ Standard and FIFO](../crates/rf-queue/src/drivers/sqs.rs), [native Beanstalkd](../crates/rf-queue/tests/beanstalkd.rs), [worker exception budget](../crates/rf-queue/tests/exception_budget.rs), [explicit null dispatch and worker status](../crates/rf-queue/tests/null_queue.rs), [scheduler lifecycle and DST](../extensions/rf-scheduler/src/lib.rs) | Shared cache retention must cover SQS and DLQ replay. Cloud provider behavior and operational cron wiring depend on the deployment. Beanstalkd does not expose an atomic tube purge. |
| [Broadcasting](https://laravel.com/docs/13.x/broadcasting) | `PusherBroadcaster`, Rust Reverb with Redis, Rust Echo | [Reverb process and Sentinel checks](../crates/rf-broadcast/tests/scaled_reverb.rs), [Rust and official JavaScript Echo protocol](../extensions/rf-echo/tests/reverb_protocol.rs) | Hosted Pusher account behavior and provider-specific quotas are outside local verification. Redis Pub/Sub has no replay. |

Built-in service HTTP transports use verified TLS 1.3 with pure ML-KEM and
direct connections. Credential-bearing service requests do not follow
redirects. An explicit AWS loopback HTTP endpoint authorizes only its
configured host and port. Redis Cluster checks every connection, including
nodes learned from the topology or redirects. Plaintext Redis fixtures
are pinned to a literal loopback address. Use an explicitly selected TLS
endpoint for network Redis. Custom transports remain responsible for
their own policy.

Run the dedicated local Cluster fixture with
`python3 scripts/test-service-transports.py --suite redis-cluster`. It starts
six password-protected loopback nodes and verifies cache promotion and atomic
rate limits. The `redis`, `s3`, `sqs`, `echo`, and `smtp` suites use separate
loopback fixtures for TLS interoperability. The SQS fixture can use a local
ElasticMQ JAR and Java executable.
