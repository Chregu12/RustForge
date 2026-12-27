//! This executable owns its transport so other facade tests can run in parallel.
use rf_mail::{facade::Mail, Address, Encryption, MailBuilder, Mailable, SmtpConfig, SmtpMailer};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};

struct Receipt(Option<&'static str>);

impl Mailable for Receipt {
    fn build(&self) -> MailBuilder {
        let builder = MailBuilder::new().subject("Receipt").text("Delivered");
        match self.0 {
            Some(to) => builder.to(Address::new(to)),
            None => builder,
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn async_delivery_keeps_fakes_and_closes_stalled_smtp_when_the_handler_is_dropped() {
    let mailbox = tempfile::tempdir().unwrap();
    Mail::mailbox(mailbox.path());
    Mail::from("sender@example.test");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = SmtpConfig {
        host: "127.0.0.1".to_owned(),
        port: listener.local_addr().unwrap().port(),
        username: "test".to_owned(),
        password: "fixture-only".to_owned(),
        from_address: "sender@example.test".to_owned(),
        from_name: None,
    };
    Mail::use_smtp_transport(SmtpMailer::with_encryption(config, Encryption::StartTls).unwrap());

    Mail::with_fake(|fake| async move {
        Mail::to("recipient@example.test")
            .send_async(Receipt(None))
            .await
            .unwrap();
        Mail::send_async(Receipt(Some("second@example.test")))
            .await
            .unwrap();
        assert!(Mail::to("third@example.test")
            .text("Missing subject")
            .send_async()
            .await
            .is_err());
        Mail::to("third@example.test")
            .subject("Receipt")
            .text("Draft")
            .send_async()
            .await
            .unwrap();
        assert!(Mail::send_async(Receipt(None)).await.is_err());
        fake.assert_sent_count(3);
        let recorded = fake.sent_messages();
        assert_eq!(recorded[0].to, [Address::new("recipient@example.test")]);
        assert_eq!(recorded[0].from, Address::new("sender@example.test"));
    })
    .await;

    // Leave the SMTP greeting unanswered after the client's EHLO. Dropping
    // the handler must release the socket even on a single-threaded runtime.
    let mut send = Box::pin(Mail::send_async(Receipt(Some("recipient@example.test"))));
    let relay = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        stream.write_all(b"220 localhost ESMTP\r\n").await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut request = String::new();
        stream.read_line(&mut request).await.unwrap();
        assert!(request.starts_with("EHLO "));
        stream
    };
    let mut connection = tokio::select! {
        result = &mut send => panic!("Send finished before SMTP negotiation: {result:?}"),
        stream = timeout(Duration::from_secs(10), relay) => stream.expect("SMTP greeting timed out"),
    };
    drop(send);
    let mut next = String::new();
    let read = timeout(Duration::from_secs(5), connection.read_line(&mut next))
        .await
        .expect("cancelled SMTP operation still owns its connection");
    match read {
        Ok(0) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        _ => panic!("expected connection close without further client commands"),
    }
    assert_eq!(std::fs::read_dir(mailbox.path()).unwrap().count(), 0);
    Mail::use_file_transport();
    Mail::send_async(Receipt(Some("recipient@example.test")))
        .await
        .unwrap();
    assert_eq!(std::fs::read_dir(mailbox.path()).unwrap().count(), 1);
}
