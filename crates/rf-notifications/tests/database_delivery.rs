#![cfg(feature = "database")]

use rf_notifications::{
    entities::notification::{
        self, MIGRATION_SQL, MIGRATION_SQL_POSTGRES, MIGRATION_SQL_POSTGRES_LEGACY,
    },
    Channel, DatabaseChannel, DatabaseNotification, Notifiable, NotifiableExt, Notification,
    NotificationError, NotifierBuilder,
};
use sea_orm::{ActiveValue::Set, ConnectionTrait, DatabaseConnection, EntityTrait};
use std::future::Future;
use uuid::Uuid;

mod support;
use support::{apply_sql, postgres, postgres_config, sqlite, Scratch};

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
        Some(
            DatabaseNotification::new()
                .title("Rechnung bezahlt")
                .message("Zahlung bestätigt")
                .data(serde_json::json!({"invoice": self.0, "paid": true, "tag": "Élodie"})),
        )
    }
}

async fn exercise_database_delivery<F, Fut>(open: F, migration: &str)
where
    F: Fn() -> Fut,
    Fut: Future<Output = DatabaseConnection>,
{
    let db = open().await;
    apply_sql(&db, migration).await;
    apply_sql(&db, migration).await;
    let alice = User(41);
    let bob = User(42);
    let notifier = NotifierBuilder::new().database(db.clone()).build();
    for id in [101, 102, 103] {
        alice.notify(InvoicePaid(id), &notifier).await.unwrap();
    }
    bob.notify(InvoicePaid(104), &notifier).await.unwrap();

    // An unrelated recipient category with the same numeric ID must be isolated too.
    let group_notification = Uuid::new_v4();
    notification::Entity::insert(notification::ActiveModel {
        id: Set(group_notification),
        r#type: Set("group.message".into()),
        notifiable_id: Set(alice.0),
        notifiable_type: Set("Group".into()),
        data: Set(serde_json::json!({"message": "group's inbox"})),
        read_at: Set(None),
        created_at: Set(time::OffsetDateTime::now_utc()),
    })
    .exec_without_returning(&db)
    .await
    .unwrap();
    drop(notifier);
    db.close().await.unwrap();

    let db = open().await;
    let inbox = DatabaseChannel::new(db.clone());
    let alice_rows = inbox.get_unread_notifications(alice.0).await.unwrap();
    assert_eq!(alice_rows.len(), 3);
    assert!(alice_rows
        .windows(2)
        .all(|pair| pair[0].created_at >= pair[1].created_at));
    assert_eq!(alice_rows[0].r#type, "billing.invoice-paid");
    assert_eq!(alice_rows[0].data["title"], "Rechnung bezahlt");
    assert_eq!(alice_rows[0].data["message"], "Zahlung bestätigt");
    assert_eq!(alice_rows[0].data["data"]["tag"], "Élodie");
    assert_eq!(
        inbox.get_read_notifications(alice.0).await.unwrap().len(),
        0
    );
    let bob_rows = inbox.get_notifications(bob.0).await.unwrap();
    assert_eq!(bob_rows.len(), 1);
    assert_eq!(bob_rows[0].data["data"]["invoice"], 104);
    assert!(inbox.get_notifications(43).await.unwrap().is_empty());

    let bob_id = bob_rows[0].id;
    for id in [bob_id, group_notification, Uuid::new_v4()] {
        assert!(matches!(inbox.mark_as_read_for(alice.0, id).await,
            Err(NotificationError::SendError(message)) if message == "Notification not found"));
        assert!(!inbox.delete_for(alice.0, id).await.unwrap());
    }
    let id = alice_rows[0].id;
    let (first, second) = tokio::join!(
        inbox.mark_as_read_for(alice.0, id),
        inbox.mark_as_read_for(alice.0, id),
    );
    let read_at = first.unwrap().read_at.unwrap();
    assert_eq!(second.unwrap().read_at, Some(read_at));
    assert_eq!(inbox.unread_count(alice.0).await.unwrap(), 2);
    assert_eq!(inbox.unread_count(bob.0).await.unwrap(), 1);
    inbox.mark_all_as_read(alice.0).await.unwrap();
    inbox.mark_all_as_read(alice.0).await.unwrap();
    assert_eq!(inbox.unread_count(alice.0).await.unwrap(), 0);
    let all_read = inbox.get_read_notifications(alice.0).await.unwrap();
    assert_eq!(all_read.len(), 3);
    assert_eq!(all_read[0].read_at, Some(read_at));
    assert!(all_read[1].read_at.is_some());
    assert_eq!(all_read[1].read_at, all_read[2].read_at);
    assert_eq!(inbox.unread_count(bob.0).await.unwrap(), 1);
    assert!(notification::Entity::find_by_id(group_notification)
        .one(&db)
        .await
        .unwrap()
        .unwrap()
        .read_at
        .is_none());
    assert!(inbox.delete_for(alice.0, all_read[1].id).await.unwrap());
    assert!(!inbox.delete_for(alice.0, all_read[1].id).await.unwrap());
    drop(inbox);
    db.close().await.unwrap();

    let db = open().await;
    let inbox = DatabaseChannel::new(db.clone());
    let retained = inbox.get_read_notifications(alice.0).await.unwrap();
    assert_eq!(retained.len(), 2);
    assert_eq!(retained[0].read_at, Some(read_at));
    assert_eq!(inbox.unread_count(bob.0).await.unwrap(), 1);
    inbox.delete_all(alice.0).await.unwrap();
    assert!(inbox.get_notifications(alice.0).await.unwrap().is_empty());
    assert_eq!(inbox.get_notifications(bob.0).await.unwrap().len(), 1);
    assert!(notification::Entity::find_by_id(group_notification)
        .one(&db)
        .await
        .unwrap()
        .is_some());
    drop(inbox);
    db.close().await.unwrap();
}

#[tokio::test]
async fn sqlite_database_delivery_and_recipient_isolation_survive_reopen() {
    let scratch = Scratch::new();
    let path = scratch.0.join("mailbox.sqlite");
    exercise_database_delivery(|| sqlite(&path), MIGRATION_SQL).await;
}

#[tokio::test]
#[ignore = "requires a disposable loopback PostgreSQL server in RF_NOTIFICATIONS_TEST_POSTGRES_URL"]
async fn postgres_database_delivery_and_recipient_isolation_survive_reopen_required() {
    let config = postgres_config();
    let admin = postgres(config.clone()).await;
    let schema = format!("rf_notifications_{}", Uuid::new_v4().simple());
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let options = config.clone().options([
        ("search_path", schema.as_str()),
        ("TimeZone", "Pacific/Auckland"),
    ]);
    exercise_database_delivery(|| postgres(options.clone()), MIGRATION_SQL_POSTGRES).await;

    let legacy = format!("{schema}_legacy");
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {legacy}"))
        .await
        .unwrap();
    let db = postgres(config.options([
        ("search_path", legacy.as_str()),
        ("TimeZone", "Pacific/Auckland"),
    ]))
    .await;
    apply_sql(&db, MIGRATION_SQL).await;
    db.execute_unprepared(
        r#"INSERT INTO notifications (id, type, notifiable_id, notifiable_type, data, read_at, created_at)
           VALUES ('e320083c-0102-0304-0506-070809102030', 'legacy.event', 17, 'User',
                   '{"title":"Preserved","data":{"id":3}}', '2025-01-10 10:00:00', '2025-01-09 10:00:00')"#
    ).await.unwrap();
    apply_sql(&db, MIGRATION_SQL_POSTGRES_LEGACY).await;
    let inbox = DatabaseChannel::new(db.clone());
    let rows = inbox.get_read_notifications(17).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].data["data"]["id"], 3);
    assert_eq!(
        rows[0].created_at.unix_timestamp(),
        time::macros::datetime!(2025-01-09 10:00 UTC).unix_timestamp()
    );
    assert_eq!(
        rows[0].read_at.unwrap().unix_timestamp(),
        time::macros::datetime!(2025-01-10 10:00 UTC).unix_timestamp()
    );
    drop(inbox);
    db.close().await.unwrap();
    admin
        .execute_unprepared(&format!("DROP SCHEMA {schema}, {legacy} CASCADE"))
        .await
        .unwrap();
    admin.close().await.unwrap();
}

#[cfg(feature = "mail")]
#[tokio::test]
async fn notifier_delivers_database_and_file_mail_with_explicit_recipients() {
    use rf_notifications::MailMessage;
    use std::sync::Arc;

    struct InvoiceReady;

    #[async_trait::async_trait]
    impl Notification for InvoiceReady {
        fn via(&self) -> Vec<Channel> {
            vec![Channel::Database, Channel::Mail]
        }

        async fn to_database(&self) -> Option<DatabaseNotification> {
            Some(DatabaseNotification::new().title("Invoice ready"))
        }

        async fn to_mail(&self) -> Option<MailMessage> {
            Some(
                MailMessage::new()
                    .subject("Invoice ready")
                    .greeting("Hello!")
                    .line("Invoice & proof")
                    .action("Open invoice", "https://example.test/invoices/24")
                    .to("first@example.test")
                    .to("second@example.test"),
            )
        }
    }

    let scratch = Scratch::new();
    let db = sqlite(&scratch.0.join("mailbox.sqlite")).await;
    apply_sql(&db, MIGRATION_SQL).await;
    let mailbox = scratch.0.join("outbox");
    let notifier = NotifierBuilder::new()
        .database(db.clone())
        .mail(
            Arc::new(rf_mail::FileMailer::new(&mailbox)),
            "sender@example.test",
        )
        .build();
    let report = notifier.send_report(&InvoiceReady, &User(52)).await;
    assert_eq!(report.delivered, [Channel::Database, Channel::Mail]);
    assert!(report.failed.is_empty(), "{report:?}");
    let rows = DatabaseChannel::new(db.clone())
        .get_unread_notifications(52)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].r#type, std::any::type_name::<InvoiceReady>());
    assert_eq!(rows[0].data["title"], "Invoice ready");

    let files = std::fs::read_dir(mailbox)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(files.len(), 1);
    let eml = std::fs::read_to_string(files[0].path()).unwrap();
    assert!(eml.contains("Subject: Invoice ready"));
    assert!(eml.contains("From: sender@example.test"));
    assert!(eml.contains("To: first@example.test, second@example.test"));
    assert!(eml.contains("multipart/alternative"));
    assert!(eml.contains("Invoice &amp; proof"));
    drop(notifier);
    db.close().await.unwrap();
}
