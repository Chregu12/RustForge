use rf_mail::{
    facade::{DraftMail, Mail},
    templates::register_template,
    MailError, MailResult,
};
use serde::{Serialize, Serializer};
use serde_json::json;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const TEMPLATE: &str = "draft_delivery_report";
const BINARY: &[u8] = &[0, 1, 255, 0, 128];

struct Fixture {
    directory: TempDir,
    binary: PathBuf,
    text: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        register_template(TEMPLATE, "<p>Hello, {{name}}!</p>").unwrap();
        let directory = tempfile::tempdir().unwrap();
        let files = directory.path().join("private");
        std::fs::create_dir(&files).unwrap();
        let binary = files.join("bytes.bin");
        let text = files.join("notes.txt");
        std::fs::write(&binary, BINARY).unwrap();
        std::fs::write(&text, b"local notes").unwrap();
        Self {
            directory,
            binary,
            text,
        }
    }

    fn draft(&self) -> MailResult<DraftMail> {
        Mail::to("recipient@example.test")
            .subject("Draft report")
            .from("sender@example.test")
            .text("Plain alternative")
            .template(TEMPLATE, json!({"name": "<viewer>"}))?
            .attach(&self.binary)?
            .attach(&self.text)
    }
}

fn assert_report(mail: &rf_mail::Mail) {
    assert_eq!(mail.to[0].email, "recipient@example.test");
    assert_eq!(mail.from.email, "sender@example.test");
    assert_eq!(mail.subject, "Draft report");
    assert_eq!(mail.text(), Some("Plain alternative"));
    assert_eq!(mail.html(), Some("<p>Hello, &lt;viewer&gt;!</p>"));
    assert_eq!(mail.attachments.len(), 2);
    assert_eq!(mail.attachments[0].filename, "bytes.bin");
    assert_eq!(mail.attachments[0].data, BINARY);
    assert_eq!(mail.attachments[1].filename, "notes.txt");
    assert_eq!(mail.attachments[1].content_type, "text/plain");
    assert_eq!(mail.attachments[1].data, b"local notes");
}

#[tokio::test]
async fn drafts_preserve_alternative_bodies_and_attachments_in_send_and_queue_fakes() {
    let fixture = Fixture::new();
    Mail::with_fake(|fake| async move {
        fixture.draft().unwrap().send().unwrap();
        fixture.draft().unwrap().queue().await.unwrap();
        fake.assert_sent_count(1);
        fake.assert_queued_count(1);
        assert_report(&fake.sent_messages()[0]);
        assert_report(&fake.queued_messages()[0]);
    })
    .await;
}

struct InvalidData;

impl Serialize for InvalidData {
    fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("fixture serialization failure"))
    }
}

#[tokio::test]
async fn draft_errors_are_reported_before_delivery() {
    let fixture = Fixture::new();
    Mail::with_fake(|fake| async move {
        let draft = || Mail::to("recipient@example.test").subject("No delivery");
        assert!(matches!(
            draft().template("draft_delivery_missing", ()),
            Err(MailError::TemplateRenderError(_))
        ));
        assert!(matches!(
            draft().template(TEMPLATE, InvalidData),
            Err(MailError::TemplateRenderError(_))
        ));
        let missing = fixture.directory.path().join("does-not-exist.bin");
        assert!(matches!(
            draft().attach(missing),
            Err(MailError::IoError(_))
        ));
        let invalid = Mail::to("invalid")
            .subject("No delivery")
            .text("Invalid envelope");
        assert!(matches!(
            invalid.queue().await,
            Err(MailError::InvalidMessage(_))
        ));
        fake.assert_nothing_sent();
        fake.assert_queued_count(0);
    })
    .await;
}

fn mailbox_files(path: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

#[tokio::test]
async fn draft_writes_real_mime_with_attachment_basenames_and_binary_content() {
    let fixture = Fixture::new();
    let mailbox = fixture.directory.path().join("mailbox");
    Mail::mailbox(&mailbox);
    Mail::use_file_transport();
    fixture.draft().unwrap().send().unwrap();
    let files = mailbox_files(&mailbox);
    assert_eq!(files.len(), 1);
    let message = std::fs::read_to_string(&files[0]).unwrap();
    for expected in [
        "multipart/mixed",
        "multipart/alternative",
        "bytes.bin",
        "notes.txt",
        "AAH/AIA=",
    ] {
        assert!(
            message.contains(expected),
            "Missing MIME fragment {expected:?}"
        );
    }
    assert!(!message.contains(fixture.directory.path().to_str().unwrap()));

    #[cfg(not(feature = "queue"))]
    {
        assert!(matches!(
            fixture.draft().unwrap().queue().await,
            Err(MailError::ConfigError(_))
        ));
        assert_eq!(mailbox_files(&mailbox), files);
    }
}

#[cfg(feature = "queue")]
#[tokio::test]
async fn draft_queue_routes_to_a_real_backend_and_worker_delivers_the_same_message() {
    use rf_mail::queue::SendMailJob;
    use rf_queue::{Jobs, MemoryQueue, Queue, WorkOutcome, Worker};
    use std::sync::Arc;

    let fixture = Fixture::new();
    let backend = Arc::new(MemoryQueue::new());
    Jobs::register_connection("draft-delivery", backend.clone()).unwrap();
    Jobs::route_connection::<SendMailJob>("draft-delivery").unwrap();

    fixture.draft().unwrap().queue().await.unwrap();
    assert_eq!(backend.size("mail").await.unwrap(), 1);
    let worker = Worker::new(backend.clone())
        .queues(vec!["mail".into()])
        .register::<SendMailJob>();
    Mail::with_fake(|fake| async move {
        assert_eq!(
            worker.work_once_outcome().await.unwrap(),
            Some(WorkOutcome::Completed)
        );
        fake.assert_sent_count(1);
        fake.assert_queued_count(0);
        assert_report(&fake.sent_messages()[0]);
    })
    .await;
    assert_eq!(backend.size("mail").await.unwrap(), 0);
}
