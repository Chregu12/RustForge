//! Testing utilities for email

use crate::{Mail, MailError, Mailer};
use async_trait::async_trait;
use parking_lot::Mutex;
use std::sync::Arc;

/// Global mail fake instance
static MAIL_FAKE: Mutex<Option<Arc<MailFake>>> = Mutex::new(None);

tokio::task_local! {
    static SCOPED_FAKE: Arc<MailFake>;
}

/// Run a test with its own mail recorder. Nested scopes restore the outer
/// recorder on completion or cancellation. Spawned tasks need their own scope.
pub async fn with_fake<F: std::future::Future>(run: impl FnOnce(Arc<MailFake>) -> F) -> F::Output {
    let recorder = Arc::new(MailFake::new());
    SCOPED_FAKE
        .scope(recorder.clone(), async move { run(recorder).await })
        .await
}

/// Enable mail faking for testing
///
/// After calling this, all emails will be captured instead of sent.
///
/// # Example
///
/// ```no_run
/// use rf_mail::testing::{fake, restore, assert_sent};
///
/// fake();
///
/// // Send emails...
///
/// assert_sent(|mail| mail.subject.contains("Welcome"));
///
/// restore();
/// ```
pub fn fake() -> Arc<MailFake> {
    let fake = Arc::new(MailFake::new());
    *MAIL_FAKE.lock() = Some(fake.clone());
    fake
}

/// Restore normal mail sending (disable faking)
pub fn restore() {
    *MAIL_FAKE.lock() = None;
}

/// Get the current mail fake instance
pub fn get_fake() -> Option<Arc<MailFake>> {
    SCOPED_FAKE
        .try_with(Arc::clone)
        .ok()
        .or_else(|| MAIL_FAKE.lock().clone())
}

/// Assert that an email was sent matching the predicate
///
/// # Panics
///
/// Panics if no matching email was found.
pub fn assert_sent<F>(predicate: F)
where
    F: Fn(&Mail) -> bool,
{
    let fake = get_fake().expect("Mail fake not enabled. Call fake() first.");
    fake.assert_sent(predicate);
}

/// Assert that no email matching the predicate was sent
///
/// # Panics
///
/// Panics if a matching email was found.
pub fn assert_not_sent<F>(predicate: F)
where
    F: Fn(&Mail) -> bool,
{
    let fake = get_fake().expect("Mail fake not enabled. Call fake() first.");
    fake.assert_not_sent(predicate);
}

/// Assert the number of emails sent
///
/// # Panics
///
/// Panics if the count doesn't match.
pub fn assert_sent_count(count: usize) {
    let fake = get_fake().expect("Mail fake not enabled. Call fake() first.");
    fake.assert_sent_count(count);
}

/// Mail fake that captures sent emails
pub struct MailFake {
    sent: Arc<Mutex<Vec<Mail>>>,
    queued: Mutex<Vec<Mail>>,
}

impl MailFake {
    /// Create a new mail fake
    pub fn new() -> Self {
        Self {
            sent: Arc::new(Mutex::new(Vec::new())),
            queued: Mutex::new(Vec::new()),
        }
    }

    /// Get all sent messages
    pub fn sent_messages(&self) -> Vec<Mail> {
        self.sent.lock().clone()
    }

    /// Messages queued through the facade while this fake was active.
    pub fn queued_messages(&self) -> Vec<Mail> {
        self.queued.lock().clone()
    }

    pub(crate) fn record_queued(&self, mail: Mail) {
        self.queued.lock().push(mail);
    }

    /// Assert that a message was queued without sending it.
    pub fn assert_queued(&self, predicate: impl Fn(&Mail) -> bool) {
        assert!(
            self.queued_messages().iter().any(predicate),
            "No matching mail was queued"
        );
    }

    /// Assert that exactly this many messages were queued.
    pub fn assert_queued_count(&self, count: usize) {
        assert_eq!(
            self.queued.lock().len(),
            count,
            "Unexpected queued mail count"
        );
    }

    /// Record a message synchronously (used by the synchronous `Mail` facade).
    pub fn record(&self, mail: Mail) {
        self.sent.lock().push(mail);
    }

    /// Clear all sent messages
    pub fn clear(&self) {
        self.sent.lock().clear();
        self.queued.lock().clear();
    }

    /// Assert that an email was sent matching the predicate
    ///
    /// # Panics
    ///
    /// Panics if no matching email was found.
    pub fn assert_sent<F>(&self, predicate: F)
    where
        F: Fn(&Mail) -> bool,
    {
        let sent = self.sent.lock();
        let found = sent.iter().any(predicate);

        if !found {
            panic!(
                "Expected to find email matching predicate, but none found. Sent {} emails.",
                sent.len()
            );
        }
    }

    /// Assert that no email matching the predicate was sent
    ///
    /// # Panics
    ///
    /// Panics if a matching email was found.
    pub fn assert_not_sent<F>(&self, predicate: F)
    where
        F: Fn(&Mail) -> bool,
    {
        let sent = self.sent.lock();
        let found = sent.iter().any(predicate);

        if found {
            panic!("Expected not to find email matching predicate, but one was found.");
        }
    }

    /// Assert the number of emails sent
    ///
    /// # Panics
    ///
    /// Panics if the count doesn't match.
    pub fn assert_sent_count(&self, count: usize) {
        let sent = self.sent.lock();
        assert_eq!(
            sent.len(),
            count,
            "Expected {} emails to be sent, but {} were sent",
            count,
            sent.len()
        );
    }

    /// Assert that at least one email was sent
    ///
    /// # Panics
    ///
    /// Panics if no emails were sent.
    pub fn assert_sent_any(&self) {
        let sent = self.sent.lock();
        assert!(
            !sent.is_empty(),
            "Expected at least one email to be sent, but none were sent"
        );
    }

    /// Assert that no emails were sent
    ///
    /// # Panics
    ///
    /// Panics if any emails were sent.
    pub fn assert_nothing_sent(&self) {
        self.assert_sent_count(0);
    }

    /// Get emails sent to a specific address
    pub fn sent_to(&self, email: &str) -> Vec<Mail> {
        self.sent
            .lock()
            .iter()
            .filter(|msg| msg.to.iter().any(|addr| addr.email == email))
            .cloned()
            .collect()
    }

    /// Get emails with a specific subject
    pub fn with_subject(&self, subject: &str) -> Vec<Mail> {
        self.sent
            .lock()
            .iter()
            .filter(|msg| msg.subject.contains(subject))
            .cloned()
            .collect()
    }
}

impl Default for MailFake {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Mailer for MailFake {
    async fn send(&self, mail: Mail) -> Result<(), MailError> {
        self.sent.lock().push(mail.clone());
        Ok(())
    }
}

/// Fake mailer for use in Mail type conversion
pub struct FakeMailer {
    fake: Arc<MailFake>,
}

impl FakeMailer {
    /// Create a new fake mailer
    pub fn new(fake: Arc<MailFake>) -> Self {
        Self { fake }
    }

    /// Get the underlying fake
    pub fn fake(&self) -> &MailFake {
        &self.fake
    }
}

#[async_trait]
impl Mailer for FakeMailer {
    async fn send(&self, mail: Mail) -> Result<(), MailError> {
        self.fake.send(mail).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Address, Mail, MessageBuilder};

    #[tokio::test]
    async fn test_mail_fake() {
        let fake = MailFake::new();

        let message = MessageBuilder::new()
            .from(Address::new("sender@example.com"))
            .to(Address::new("recipient@example.com"))
            .subject("Test")
            .text("Hello")
            .build()
            .unwrap();

        let mail: Mail = message.into();
        fake.send(mail).await.unwrap();

        assert_eq!(fake.sent_messages().len(), 1);
        fake.assert_sent_count(1);
        fake.assert_sent(|msg| msg.subject == "Test");
    }

    #[tokio::test]
    async fn test_assert_sent() {
        let fake = MailFake::new();

        let message = MessageBuilder::new()
            .from(Address::new("sender@example.com"))
            .to(Address::new("recipient@example.com"))
            .subject("Welcome Email")
            .text("Hello")
            .build()
            .unwrap();

        let mail: Mail = message.into();
        fake.send(mail).await.unwrap();

        fake.assert_sent(|msg| msg.subject.contains("Welcome"));
        fake.assert_not_sent(|msg| msg.subject.contains("Password"));
    }

    #[tokio::test]
    async fn test_sent_to() {
        let fake = MailFake::new();

        let message = MessageBuilder::new()
            .from(Address::new("sender@example.com"))
            .to(Address::new("user@example.com"))
            .subject("Test")
            .text("Hello")
            .build()
            .unwrap();

        let mail: Mail = message.into();
        fake.send(mail).await.unwrap();

        let sent = fake.sent_to("user@example.com");
        assert_eq!(sent.len(), 1);

        let not_sent = fake.sent_to("other@example.com");
        assert_eq!(not_sent.len(), 0);
    }

    #[test]
    fn test_global_fake() {
        // Enable faking
        let _fake = fake();

        // Check it's enabled
        assert!(get_fake().is_some());

        // Restore
        restore();

        // Check it's disabled
        assert!(get_fake().is_none());
    }
}
