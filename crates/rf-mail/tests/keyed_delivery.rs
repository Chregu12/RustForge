use std::{fs, sync::Barrier, thread};

use rf_mail::{testing, Address, MailBuilder, MailError, MailFacade, Mailable};

struct TestMail<'a>(&'a str);

impl Mailable for TestMail<'_> {
    fn build(&self) -> MailBuilder {
        MailBuilder::new()
            .from(Address::new("sender@example.com"))
            .to(Address::new("recipient@example.com"))
            .subject("Worker delivery")
            .text(self.0)
    }
}

#[tokio::test]
async fn concurrent_file_retries_publish_one_complete_message() {
    let mailbox = tempfile::tempdir().unwrap();
    MailFacade::mailbox(mailbox.path());

    const WORKERS: usize = 8;
    let start = Barrier::new(WORKERS);
    let body = "A complete message body.\n".repeat(10_000);
    thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                start.wait();
                MailFacade::send_with_key(TestMail(&body), "worker-A").unwrap();
            });
        }
    });

    let entries = fs::read_dir(mailbox.path())
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(entries.len(), 1);
    let message = entries[0].path();
    assert_eq!(message.extension().unwrap(), "eml");
    let eml = fs::read_to_string(&message).unwrap();
    assert!(eml.contains("Subject: Worker delivery\r\n"));
    assert!(eml.contains("To: recipient@example.com\r\n"));
    assert_eq!(eml.matches("A complete message body.\r\n").count(), 10_000);

    MailFacade::send_async_with_key(
        TestMail("Must not overwrite the first delivery"),
        "worker-A",
    )
    .await
    .unwrap();
    assert_eq!(fs::read_to_string(&message).unwrap(), eml);
    let (left, right) = tokio::join!(
        MailFacade::send_async_with_key(TestMail("Another message"), "worker-a"),
        MailFacade::send_async_with_key(TestMail("Retried message"), "worker-a")
    );
    left.unwrap();
    right.unwrap();
    assert_eq!(fs::read_dir(mailbox.path()).unwrap().count(), 2);

    let fake = testing::fake();
    MailFacade::send_with_key(TestMail("first fake"), "worker-A").unwrap();
    MailFacade::send_async_with_key(TestMail("second fake"), "worker-A")
        .await
        .unwrap();
    fake.assert_sent_count(2);
    testing::restore();
    assert_eq!(fs::read_dir(mailbox.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn invalid_keys_fail_before_building_or_delivering() {
    struct MustNotBuild;

    impl Mailable for MustNotBuild {
        fn build(&self) -> MailBuilder {
            panic!("an invalid key should reject the send before building the mail")
        }
    }

    let too_long = "x".repeat(97);
    for key in [
        "",
        "../escape",
        "with.backslash\\",
        "white space",
        "é",
        "line\nbreak",
        &too_long,
    ] {
        let error = MailFacade::send_with_key(MustNotBuild, key).unwrap_err();
        assert!(matches!(
            MailFacade::send_async_with_key(MustNotBuild, key).await,
            Err(MailError::InvalidMessage(_))
        ));
        assert!(
            matches!(error, MailError::InvalidMessage(_)),
            "key {key:?}: {error}"
        );
    }
}
