# rf-notifications

Deliver application notifications through a `Notifier`. The optional
`database` channel persists the recipient ID, notification type, JSON
payload, creation time, and read time. This follows Laravel's database
inbox workflow. [Laravel 13 database notifications](https://laravel.com/docs/13.x/notifications#database-notifications)

## Database inbox

Enable the `database` feature. Apply `entities::notification::MIGRATION_SQL`
on SQLite or `MIGRATION_SQL_POSTGRES` on PostgreSQL in your application
migrations. PostgreSQL uses JSONB and timezone-aware timestamps.

```rust
use rf_notifications::{
    Channel, DatabaseChannel, DatabaseNotification, Notifiable, NotifiableExt,
    Notification, NotificationResult, NotifierBuilder,
};
use sea_orm::DatabaseConnection;

struct User(i64);

impl Notifiable for User {
    fn route_notification_for_database(&self) -> Option<i64> {
        Some(self.0)
    }
}

struct InvoicePaid(i64);

#[async_trait::async_trait]
impl Notification for InvoicePaid {
    fn via(&self) -> Vec<Channel> {
        vec![Channel::Database]
    }

    fn database_type(&self) -> &str {
        "billing.invoice-paid"
    }

    async fn to_database(&self) -> Option<DatabaseNotification> {
        Some(DatabaseNotification::new()
            .title("Invoice paid")
            .message("Your payment cleared.")
            .data(serde_json::json!({ "invoice_id": self.0 })))
    }
}

async fn notify_example(db: DatabaseConnection, authenticated_user_id: i64)
    -> NotificationResult<()>
{
    let user = User(authenticated_user_id);
    let notifier = NotifierBuilder::new().database(db.clone()).build();
    user.notify(InvoicePaid(104), &notifier).await?;

    let inbox = DatabaseChannel::new(db);
    if let Some(notification) = inbox.get_unread_notifications(user.0).await?.first() {
        inbox.mark_as_read_for(user.0, notification.id).await?;
    }

    let _read = inbox.get_read_notifications(user.0).await?;
    inbox.mark_all_as_read(user.0).await
}
```

The inbox returns newest notifications first. `mark_as_read_for` preserves
the first read timestamp and rejects foreign IDs like missing IDs.
`mark_all_as_read` updates the recipient's unread rows in one statement.
Pass the authenticated user ID to these methods and to `delete_for`.
The built-in routing uses the `User` recipient category and expects unique
numeric user IDs within the database. The original `mark_as_read(id)` and
`delete(id)` are administrative operations that accept a notification ID
without recipient scoping.

Override `database_type` with an application-defined name if clients depend
on it. The default identifies the concrete Rust type. Existing rows retain
their stored type.

On PostgreSQL, apply `MIGRATION_SQL_POSTGRES_LEGACY` once in a transaction
if the table still uses the previous `TIMESTAMP` columns. It converts both
prior `TEXT` and `JSONB` payloads to JSONB and interprets previous timestamps
as UTC. The migration fails if it encounters invalid JSON. If your
application stored local times, use the corresponding timezone in your
migration.

## File mail and delivery reports

Enable the `mail` feature and register a local channel with
`NotifierBuilder::mail(Arc::new(rf_mail::FileMailer::new("outbox")), from)`.
A notification's explicit `MailMessage::to` addresses take precedence over
`Notifiable::route_notification_for_mail`. Use `MemoryMailer` to inspect
messages in process.

`Notifier::send_report` records each channel's outcome. Channel deliveries
are independent, so a partial failure can leave a notification in the
database or an EML file in the mailbox. Direct dispatch awaits each channel.
The `should_queue` flag remains advisory.

## Background notifications

Enable the `queue` feature for Database and Mail jobs. Set up a durable
`rf_queue` backend. For `DatabaseQueue`, run its job and reservation
migrations, then enable `with_reservation_timeout` so another worker can
reclaim interrupted jobs. Apply `queue::NOTIFICATION_DELIVERIES_MIGRATION_SQL`
along with the inbox migration to the worker's notification database.

Create a `NotificationQueue` with that backend and the default sender.
Call `enqueue(&notification, &[QueueRecipient { delivery_id, notifiable: &user }])`
after the application transaction commits. Each recipient and requested
supported channel gets an independent job. The returned records identify
queued jobs and failures individually. Keep one application-assigned UUID
for each logical recipient delivery. If enqueue fails or its outcome is
uncertain, reuse that UUID with the same destinations and content.

On a worker process, build the same queue configuration and run
`queue.worker(notification_database, mailer).start().await`. Pass the intended
transport explicitly, for example a local `FileMailer` for development.
The producer resolves routing and renders payloads before enqueue. Messages,
addresses, and payload data remain in pending or failed jobs, so protect the
queue database and apply your retention policy to those records.

Database jobs commit the inbox row and the success receipt in one transaction.
A replay can complete without recreating a deleted notification while its
receipt remains. Mail jobs acquire a bounded delivery claim, release it on a
transport error, and record success before acknowledging the job. A stopped
worker's claim expires. If a transport accepts mail and the success receipt
cannot be saved, a retry may send it again. Keep receipts for the period in
which the jobs can be replayed. Workers that share leases need synchronized
clocks. Each mail send uses a 15-second transport deadline. The default
60-second job timeout leaves room to wait for a competing claim.

The database and mail channels have separate receipts. A repeated UUID with
a different payload for the same channel fails in the worker. Use a new UUID
for a new delivery. A multi-recipient enqueue is independent of application
database transactions and may be partially accepted.
[Laravel 13 queued notifications](https://laravel.com/docs/13.x/notifications#queueing-notifications)

## Verification

```sh
cargo test --locked -p rf-notifications --features database,mail
RF_NOTIFICATIONS_TEST_POSTGRES_URL='postgres://postgres@127.0.0.1:5432/rf_notifications_test' \
  cargo test --locked -p rf-notifications --features database,mail \
  --test database_delivery postgres_database_delivery_and_recipient_isolation_survive_reopen_required \
  -- --ignored --exact
```

The PostgreSQL test needs a disposable database on loopback with permission to
create schemas. The SQLite and FileMailer tests use private temporary
directories and do not contact an external service.


The opt-in queue tests exercise real `DatabaseQueue` workers and the local
EML transport. On PostgreSQL, set the same loopback test URL.

```sh
cargo test --locked -p rf-notifications --features queue
cargo test --locked -p rf-notifications --features queue --test queued_delivery \
  postgres_queued_delivery_retries_deduplicates_and_survives_worker_restart_required -- --ignored --exact
```

To apply Mailgun bounce suppression to notification delivery, wrap the mail
transport in `rf_mail::bounce::SuppressionMailer` and pass it to `MailChannel`
or `NotificationQueue::worker`. An address that is suppressed is reported as a
terminal queue failure rather than consuming retries or generating a success
receipt.


## TLS transport

Built-in Slack and Twilio HTTPS clients use verified TLS 1.3 with pure
ML-KEM768. A webhook on a local loopback service may explicitly use HTTP
for tests. A user-supplied `SmsProvider` is responsible for its own transport.
