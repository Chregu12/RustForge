#![cfg(feature = "queue")]

mod support;

use rf_mail::{FileMailer, Mail, MailError, Mailer};
use rf_notifications::{
    entities::notification::{MIGRATION_SQL, MIGRATION_SQL_POSTGRES},
    queue::{NOTIFICATION_DELIVERIES_MIGRATION_SQL, NOTIFICATION_QUEUE_NAME},
    Channel, DatabaseChannel, DatabaseNotification, MailMessage, Notifiable, Notification,
    NotificationQueue, QueueRecipient,
};
use rf_queue::{
    drivers::database::{get_migration_sql, get_reservation_migration_sql},
    DatabaseQueue, Queue,
};
use sea_orm::{ConnectionTrait, DatabaseConnection};
use std::{
    future::Future,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use support::{apply_sql, postgres, postgres_config, sqlite, Scratch};
use uuid::Uuid;

struct Recipient {
    user_id: i64,
    email: &'static str,
}

impl Notifiable for Recipient {
    fn route_notification_for_database(&self) -> Option<i64> {
        Some(self.user_id)
    }

    fn route_notification_for_mail(&self) -> Option<String> {
        Some(self.email.into())
    }
}

struct InvoicePaid {
    channels: Vec<Channel>,
}

#[async_trait::async_trait]
impl Notification for InvoicePaid {
    fn via(&self) -> Vec<Channel> {
        self.channels.clone()
    }

    fn database_type(&self) -> &str {
        "billing.invoice-paid"
    }

    async fn to_database(&self) -> Option<DatabaseNotification> {
        Some(
            DatabaseNotification::new()
                .title("Invoice paid")
                .data(serde_json::json!({"invoice":73})),
        )
    }

    async fn to_mail(&self) -> Option<MailMessage> {
        Some(
            MailMessage::new()
                .subject("Invoice paid")
                .line("Invoice 73 cleared."),
        )
    }
}

struct FixtureMailer {
    file: FileMailer,
    fail_alice_once: AtomicBool,
    successful_sends: AtomicUsize,
}

#[async_trait::async_trait]
impl Mailer for FixtureMailer {
    async fn send(&self, mail: Mail) -> Result<(), MailError> {
        if mail.to[0].email == "alice@example.test"
            && self.fail_alice_once.swap(false, Ordering::SeqCst)
        {
            return Err(MailError::SendFailed("temporary fixture failure".into()));
        }
        // Leave time for a second worker to observe the current mail claim.
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.file.send(mail).await?;
        self.successful_sends.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn queue(db: &DatabaseConnection) -> Arc<DatabaseQueue> {
    Arc::new(
        DatabaseQueue::new(db.clone(), "notification-test".into())
            .with_reservation_timeout(Duration::from_secs(2))
            .unwrap(),
    )
}

fn assert_mailbox(mailbox: &Path, expected: usize) -> Vec<String> {
    let messages: Vec<_> = std::fs::read_dir(mailbox)
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert_eq!(messages.len(), expected);
    messages
}

async fn exercise_worker<F, Fut>(open: F, database: &str, migration: &str, mailbox: &Path)
where
    F: Fn() -> Fut,
    Fut: Future<Output = DatabaseConnection>,
{
    let alice = Recipient {
        user_id: 1,
        email: "alice@example.test",
    };
    let bob = Recipient {
        user_id: 2,
        email: "bob@example.test",
    };
    let recipients = [
        QueueRecipient {
            delivery_id: Uuid::new_v4(),
            notifiable: &alice,
        },
        QueueRecipient {
            delivery_id: Uuid::new_v4(),
            notifiable: &bob,
        },
    ];
    let channels = InvoicePaid {
        channels: vec![
            Channel::Database,
            Channel::Mail,
            Channel::Database,
            Channel::Sms,
        ],
    };
    let db = open().await;
    apply_sql(&db, get_migration_sql(database)).await;
    apply_sql(&db, get_reservation_migration_sql()).await;
    apply_sql(&db, migration).await;
    apply_sql(&db, NOTIFICATION_DELIVERIES_MIGRATION_SQL).await;

    let backend = queue(&db);
    {
        let producer = NotificationQueue::new(backend.clone(), "sender@example.test");
        let report = producer.enqueue(&channels, &recipients).await;
        assert_eq!(report.len(), 6);
        assert_eq!(
            report
                .iter()
                .filter(|delivery| delivery.job_id.is_ok())
                .count(),
            4
        );
        assert!(report
            .iter()
            .all(|delivery| delivery.job_id.is_err() == (delivery.channel == Channel::Sms)));
        assert!(DatabaseChannel::new(db.clone())
            .get_notifications(alice.user_id)
            .await
            .unwrap()
            .is_empty());
        assert!(!mailbox.exists());
        assert_eq!(backend.size(NOTIFICATION_QUEUE_NAME).await.unwrap(), 4);
    }
    drop(backend);
    db.close().await.unwrap();

    let mailer = Arc::new(FixtureMailer {
        file: FileMailer::new(mailbox),
        fail_alice_once: AtomicBool::new(true),
        successful_sends: AtomicUsize::new(0),
    });
    let db = open().await;
    {
        let backend = queue(&db);
        let worker = NotificationQueue::new(backend.clone(), "sender@example.test")
            .worker(db.clone(), mailer.clone());
        // A temporary database failure must not leave a successful receipt.
        db.execute_unprepared("DROP TABLE notifications")
            .await
            .unwrap();
        assert!(worker.work_once().await.unwrap());
        apply_sql(&db, migration).await;
        assert!(worker.work_once().await.unwrap()); // Alice's database retry
        assert!(worker.work_once().await.unwrap()); // Alice's temporary mail failure
        assert!(!mailer.fail_alice_once.load(Ordering::SeqCst));
        assert!(!mailbox.exists());
        assert_eq!(backend.size(NOTIFICATION_QUEUE_NAME).await.unwrap(), 3);
        assert!(backend.get_failed_jobs().await.unwrap().is_empty());
    }
    db.close().await.unwrap();

    let db = open().await;
    let second_db = open().await;
    let backend = queue(&db);
    {
        let producer = NotificationQueue::new(backend.clone(), "sender@example.test");
        let report = producer.enqueue(&channels, &recipients).await;
        assert_eq!(
            report
                .iter()
                .filter(|delivery| delivery.job_id.is_ok())
                .count(),
            4
        );
        let worker = producer.worker(db.clone(), mailer.clone());
        let second_worker = NotificationQueue::new(queue(&second_db), "sender@example.test")
            .worker(second_db.clone(), mailer.clone());

        // A retry and duplicate jobs can be consumed by different workers.
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let (a, b) = tokio::join!(worker.work_once(), second_worker.work_once());
                if !a.unwrap() && !b.unwrap() {
                    break;
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(backend.size(NOTIFICATION_QUEUE_NAME).await.unwrap(), 0);
        assert!(backend.get_failed_jobs().await.unwrap().is_empty());
        assert_eq!(mailer.successful_sends.load(Ordering::SeqCst), 2);
        let messages = assert_mailbox(mailbox, 2);
        for recipient in &recipients {
            let address = recipient.notifiable.route_notification_for_mail().unwrap();
            let delivered = messages
                .iter()
                .filter(|eml| eml.contains(&format!("To: {address}")))
                .count();
            assert_eq!(delivered, 1);
        }

        let inbox = DatabaseChannel::new(db.clone());
        for (index, user) in [&alice, &bob].into_iter().enumerate() {
            let entries = inbox.get_unread_notifications(user.user_id).await.unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].id, recipients[index].delivery_id);
            assert_eq!(entries[0].data["data"]["invoice"], 73);
        }
        assert!(inbox
            .delete_for(alice.user_id, recipients[0].delivery_id)
            .await
            .unwrap());

        // The durable receipt suppresses an old job even if the user deleted
        // the inbox row after the first delivery.
        let report = producer.enqueue(&channels, &recipients[..1]).await;
        assert_eq!(
            report
                .iter()
                .filter(|delivery| delivery.job_id.is_ok())
                .count(),
            2
        );
        while worker.work_once().await.unwrap() {}
        assert!(inbox
            .get_notifications(alice.user_id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(mailer.successful_sends.load(Ordering::SeqCst), 2);

        // A caller cannot reuse a delivery identity to redirect a queued
        // notification or overwrite a different user's receipt.
        let changed = QueueRecipient {
            delivery_id: recipients[1].delivery_id,
            notifiable: &alice,
        };
        let report = producer.enqueue(&channels, &[changed]).await;
        assert_eq!(
            report
                .iter()
                .filter(|delivery| delivery.job_id.is_ok())
                .count(),
            2
        );
        let bounded_worker = worker.attempt_limit(1);
        while bounded_worker.work_once().await.unwrap() {}
        let failed = backend.get_failed_jobs().await.unwrap();
        assert_eq!(failed.len(), 2);
        assert!(failed
            .iter()
            .all(|job| job.exception.contains("reused with a different payload")));
        assert_eq!(mailer.successful_sends.load(Ordering::SeqCst), 2);
        assert!(inbox
            .get_notifications(alice.user_id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(inbox.get_notifications(bob.user_id).await.unwrap().len(), 1);
    }
    drop(backend);
    db.close().await.unwrap();
    second_db.close().await.unwrap();
}

#[tokio::test]
async fn sqlite_queued_delivery_retries_deduplicates_and_survives_worker_restart() {
    let scratch = Scratch::new();
    let path = scratch.0.join("queue sqlite.db");
    exercise_worker(
        || sqlite(&path),
        "sqlite",
        MIGRATION_SQL,
        &scratch.0.join("mailbox"),
    )
    .await;
}

#[tokio::test]
#[ignore = "requires a disposable loopback PostgreSQL server in RF_NOTIFICATIONS_TEST_POSTGRES_URL"]
async fn postgres_queued_delivery_retries_deduplicates_and_survives_worker_restart_required() {
    let scratch = Scratch::new();
    let config = postgres_config();
    let admin = postgres(config.clone()).await;
    let schema = format!("rf_notifications_queue_{}", Uuid::new_v4().simple());
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let options = config.options([("search_path", schema.as_str())]);
    exercise_worker(
        || postgres(options.clone()),
        "postgres",
        MIGRATION_SQL_POSTGRES,
        &scratch.0.join("mailbox"),
    )
    .await;
    admin
        .execute_unprepared(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    admin.close().await.unwrap();
}

#[tokio::test]
async fn sqlite_aborted_worker_recovers_expired_mail_claim() {
    struct BlockBeforeSend(tokio::sync::Notify);

    #[async_trait::async_trait]
    impl Mailer for BlockBeforeSend {
        async fn send(&self, _: Mail) -> Result<(), MailError> {
            self.0.notify_one();
            std::future::pending().await
        }
    }

    let scratch = Scratch::new();
    let path = scratch.0.join("abandoned queue.sqlite");
    let mailbox = scratch.0.join("mailbox");
    let db = sqlite(&path).await;
    apply_sql(&db, get_migration_sql("sqlite")).await;
    apply_sql(&db, get_reservation_migration_sql()).await;
    apply_sql(&db, NOTIFICATION_DELIVERIES_MIGRATION_SQL).await;

    let bob = Recipient {
        user_id: 7,
        email: "bob@example.test",
    };
    let request = InvoicePaid {
        channels: vec![Channel::Mail],
    };
    let recipient = QueueRecipient {
        delivery_id: Uuid::new_v4(),
        notifiable: &bob,
    };
    let backend = queue(&db);
    let producer = NotificationQueue::new(backend.clone(), "sender@example.test");
    let report = producer.enqueue(&request, &[recipient]).await;
    assert!(report[0].job_id.is_ok());

    let blocked = Arc::new(BlockBeforeSend(tokio::sync::Notify::new()));
    let worker = producer.worker(db.clone(), blocked.clone());
    let task = tokio::spawn(async move { worker.work_once().await });
    tokio::time::timeout(Duration::from_secs(5), blocked.0.notified())
        .await
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(!mailbox.exists());

    // Advance the two persisted deadlines in this private fixture instead of
    // waiting for their normal wall-clock timeouts.
    let job_lease = db
        .execute_unprepared(
            "UPDATE jobs SET reservation_expires_at_ms = 0 WHERE reservation_token IS NOT NULL",
        )
        .await
        .unwrap();
    assert_eq!(job_lease.rows_affected(), 1);
    let mail_claim = db
        .execute_unprepared(
            "UPDATE notification_deliveries SET lease_until_ms = 0 WHERE claim_token IS NOT NULL",
        )
        .await
        .unwrap();
    assert_eq!(mail_claim.rows_affected(), 1);
    drop(producer);
    drop(backend);
    db.close().await.unwrap();

    let db = sqlite(&path).await;
    let backend = queue(&db);
    let worker = NotificationQueue::new(backend.clone(), "sender@example.test")
        .worker(db.clone(), Arc::new(FileMailer::new(&mailbox)));
    assert!(worker.work_once().await.unwrap());
    assert!(!worker.work_once().await.unwrap());
    assert!(backend.get_failed_jobs().await.unwrap().is_empty());
    assert!(assert_mailbox(&mailbox, 1)[0].contains("To: bob@example.test"));
    drop(worker);
    drop(backend);
    db.close().await.unwrap();
}

#[tokio::test]
async fn suppressed_mail_is_terminal_and_does_not_create_a_success_receipt() {
    struct SuppressedMailbox;

    #[async_trait::async_trait]
    impl Mailer for SuppressedMailbox {
        async fn send(&self, _: Mail) -> Result<(), MailError> {
            Err(MailError::RecipientsSuppressed)
        }
    }

    let scratch = Scratch::new();
    let db = sqlite(&scratch.0.join("suppression.sqlite")).await;
    apply_sql(&db, get_migration_sql("sqlite")).await;
    apply_sql(&db, get_reservation_migration_sql()).await;
    apply_sql(&db, NOTIFICATION_DELIVERIES_MIGRATION_SQL).await;

    let backend = queue(&db);
    let producer = NotificationQueue::new(backend.clone(), "sender@example.test");
    let notification = InvoicePaid {
        channels: vec![Channel::Mail],
    };
    let recipient = Recipient {
        user_id: 1,
        email: "suppressed@example.test",
    };
    let results = producer
        .enqueue(
            &notification,
            &[QueueRecipient {
                delivery_id: Uuid::new_v4(),
                notifiable: &recipient,
            }],
        )
        .await;
    assert!(results[0].job_id.is_ok());

    let worker = producer.worker(db.clone(), Arc::new(SuppressedMailbox));
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(rf_queue::WorkOutcome::Failed)
    );
    assert!(worker.work_once_outcome().await.unwrap().is_none());
    let failed = backend
        .list_failed(Some(NOTIFICATION_QUEUE_NAME))
        .await
        .unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(
        backend.delayed_size(NOTIFICATION_QUEUE_NAME).await.unwrap(),
        0
    );
    assert!(failed[0].exception.contains("suppressed"));

    let receipt = db
        .query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DbBackend::Sqlite,
            "SELECT completed, claim_token FROM notification_deliveries",
        ))
        .await
        .unwrap()
        .unwrap();
    assert!(!receipt.try_get::<bool>("", "completed").unwrap());
    assert!(receipt
        .try_get::<Option<Uuid>>("", "claim_token")
        .unwrap()
        .is_none());
    db.close().await.unwrap();
}
