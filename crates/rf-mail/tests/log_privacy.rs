use rf_mail::{FileMailer, MailBuilder};

#[test]
fn file_delivery_does_not_log_subject_addresses_or_body() {
    use std::{
        fmt,
        sync::{Arc, Mutex},
    };
    use tracing::{
        field::{Field, Visit},
        metadata::LevelFilter,
        span::{Attributes, Id, Record},
        subscriber::Interest,
        Event, Metadata, Subscriber,
    };

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<String>>);

    impl Visit for Capture {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            use fmt::Write;
            writeln!(self.0.lock().unwrap(), "{}: {:?}", field.name(), value).unwrap();
        }
    }

    impl Subscriber for Capture {
        fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
            Interest::always()
        }
        fn max_level_hint(&self) -> Option<LevelFilter> {
            Some(LevelFilter::TRACE)
        }
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn event(&self, event: &Event<'_>) {
            event.record(&mut self.clone());
        }
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    let capture = Capture::default();
    let root = tempfile::tempdir().unwrap();
    let mail = MailBuilder::new()
        .from("private-sender@example.test")
        .to("private-recipient@example.test")
        .subject("private-subject-marker")
        .text("private-body-marker")
        .build()
        .unwrap();
    // This test has its own integration-test process, so it can capture all
    // deliveries without depending on thread-local tracing callsite state.
    tracing::subscriber::set_global_default(capture.clone()).unwrap();
    FileMailer::new(root.path()).deliver(&mail).unwrap();
    let logged = capture.0.lock().unwrap();
    assert!(logged.contains("Email delivered to mailbox"), "{logged:?}");
    let debug = format!("{mail:?}");
    for marker in [
        "private-sender",
        "private-recipient",
        "private-subject-marker",
        "private-body-marker",
    ] {
        assert!(!logged.contains(marker));
        assert!(!debug.contains(marker));
    }
}
