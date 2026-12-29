use rf_mail::{
    facade::Mail, Address, MailBuilder, MailError, Mailable, MailableAsync, MemoryMailer,
};

/// A reusable message whose recipients normally come from the facade.
struct Report(Option<&'static str>);

impl Mailable for Report {
    fn build(&self) -> MailBuilder {
        let builder = MailBuilder::new()
            .subject("New report")
            .text("Plain text")
            .html("<b>HTML</b>")
            .cc("team@example.test")
            .bcc("audit@example.test")
            .reply_to(Address::with_name("support@example.test", "Support"))
            .attach_data(vec![0, 1, 255], "Zürich.bin", "application/octet-stream");
        if let Some(recipient) = self.0 {
            builder.from("author@example.test").to(recipient)
        } else {
            builder
        }
    }

    fn queue_name(&self) -> Option<&str> {
        Some("reports")
    }
}

struct AsyncReport(rf_mail::Mail);

#[async_trait::async_trait]
impl MailableAsync for AsyncReport {
    async fn build(&self) -> Result<rf_mail::Mail, MailError> {
        Ok(self.0.clone())
    }
}

fn check_envelope(message: &rf_mail::Mail) {
    assert_eq!(message.cc, [Address::new("team@example.test")]);
    assert_eq!(message.bcc, [Address::new("audit@example.test")]);
    assert_eq!(
        message.reply_to.as_ref().unwrap().name.as_deref(),
        Some("Support")
    );
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].data, &[0, 1, 255]);
    assert_eq!(message.text(), Some("Plain text"));
    assert_eq!(message.html(), Some("<b>HTML</b>"));
}

#[tokio::test]
async fn both_mailable_traits_preserve_headers_attachments_and_message_identity() {
    let transport = MemoryMailer::new();
    let source = Report(Some("viewer@example.test"));
    source.send(&transport).await.unwrap();
    let built = source.build().build().unwrap();
    let id = built.id.clone();
    AsyncReport(built).send(&transport).await.unwrap();
    let sent = transport.sent_messages();
    assert_eq!(sent.len(), 2);
    for message in &sent {
        check_envelope(message);
    }
    assert_eq!(sent[1].id, id);
}

#[tokio::test]
async fn defaults_precede_validation_and_concurrent_mail_recorders_are_isolated() {
    Mail::from("default@example.test");
    async fn request(to: &'static str) {
        Mail::with_fake(|recorder| async move {
            tokio::task::yield_now().await;
            Mail::to(to).send(Report(None)).unwrap();
            Mail::with_fake(|child| async move {
                Mail::to("unused@example.test")
                    .send(Report(Some(to)))
                    .unwrap();
                let explicit = child.sent_messages().pop().unwrap();
                assert_eq!(explicit.from, Address::new("author@example.test"));
                assert_eq!(explicit.to, [Address::new(to)]);
            })
            .await;
            assert!(Mail::to("invalid").send(Report(None)).is_err());
            assert!(Mail::send(Report(None)).is_err());
            recorder.assert_sent_count(1);
            let delivered = recorder.sent_messages().pop().unwrap();
            check_envelope(&delivered);
            assert_eq!(delivered.from, Address::new("default@example.test"));
            assert_eq!(delivered.to, [Address::new(to)]);
            assert!(rf_mail::testing::get_fake().is_some());
        })
        .await;
    }
    tokio::join!(request("alice@example.test"), request("bob@example.test"));
    assert!(rf_mail::testing::get_fake().is_none());
}

#[cfg(feature = "queue")]
#[tokio::test]
async fn queue_and_later_preserve_routing_and_do_not_send_from_fakes() {
    use rf_mail::queue::SendMailJob;
    use rf_queue::{Jobs, MemoryQueue, Queue, WorkOutcome, Worker};
    use std::{sync::Arc, time::Duration};

    let local = Arc::new(MemoryQueue::new());
    let remote = Arc::new(MemoryQueue::new());
    Jobs::set_queue(local.clone());
    Jobs::register_connection("background", remote.clone()).unwrap();
    Jobs::route_connection::<SendMailJob>("background").unwrap();
    Jobs::forward("reports", Some("exports"), None).unwrap();
    Mail::from("default@example.test");
    let later = Duration::from_secs(3_600);
    Mail::with_fake(|fake| async move {
        Mail::to("user@example.test")
            .queue(Report(None))
            .await
            .unwrap();
        Mail::later(later, Report(Some("account@example.test")))
            .await
            .unwrap();
        fake.assert_nothing_sent();
        fake.assert_queued_count(2);
        fake.assert_queued(|mail| mail.to[0].email == "user@example.test");
        fake.clear();
        fake.assert_queued_count(0);
    })
    .await;
    assert_eq!(remote.size("exports").await.unwrap(), 0);
    Mail::to("delayed@example.test")
        .later(later, Report(None))
        .await
        .unwrap();
    Mail::queue(Report(Some("author@example.test")))
        .await
        .unwrap();
    Report(Some("direct@example.test")).queue().await.unwrap();
    assert_eq!(local.size("exports").await.unwrap(), 0);
    assert_eq!(remote.size("mail").await.unwrap(), 0);
    assert_eq!(remote.size("exports").await.unwrap(), 3);
    let worker = Worker::new(remote.clone())
        .queues(vec!["exports".into()])
        .register::<SendMailJob>();
    Mail::with_fake(|fake| async move {
        for _ in 0..2 {
            assert_eq!(
                worker.work_once_outcome().await.unwrap(),
                Some(WorkOutcome::Completed)
            );
        }
        assert_eq!(worker.work_once_outcome().await.unwrap(), None);
        fake.assert_sent_count(2);
        fake.assert_queued_count(0);
        for message in fake.sent_messages() {
            check_envelope(&message);
            assert_ne!(message.to[0].email, "delayed@example.test");
        }
    })
    .await;
    assert_eq!(remote.size("exports").await.unwrap(), 1);
}

#[cfg(feature = "queue")]
#[tokio::test]
async fn reports_count_only_acknowledged_ready_jobs() {
    use rf_mail::MailQueue;
    use rf_queue::{MemoryQueue, Queue};
    use std::{sync::Arc, time::Duration};

    let backend = Arc::new(MemoryQueue::new());
    let mailer = Arc::new(MemoryMailer::new());
    let queue = MailQueue::new(backend.clone(), mailer.clone());
    let report = || Report(Some("user@example.test")).build().build().unwrap();
    queue
        .push_later(report(), Duration::from_secs(3_600))
        .await
        .unwrap();
    queue.push(report()).await.unwrap();
    let pass = queue.process_report().await.unwrap();
    assert_eq!((pass.delivered, pass.dead_lettered), (1, 0));
    let pass = queue.process_report().await.unwrap();
    assert_eq!((pass.delivered, pass.dead_lettered), (0, 0));
    assert_eq!(mailer.sent_count(), 1);
    assert_eq!(backend.size("mail").await.unwrap(), 1);
}
