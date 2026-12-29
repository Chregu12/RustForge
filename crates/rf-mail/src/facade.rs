//! # rf-mail-facade
//!
//! Laravel-style Mail facade for RustForge
//!
//! ## Features
//!
//! - **Static Mail API**: Use `Mail::send()`, `Mail::to()`, etc. - no `.await` needed!
//! - **Global Mailer**: Thread-safe global mail state
//! - **Laravel-Compatible**: Familiar API for Laravel developers
//!
//! ## Quick Start
//!
//! ```rust,no_run
//! use rf_mail::facade::Mail;
//!
//! # fn example() -> Result<(), Box<dyn std::error::Error>> {
//! // Send mail to specific address
//! let mailer = Mail::to("user@example.com");
//! # Ok(())
//! # }
//! ```

use crate::backends::file::DeliveryKey;
use crate::bridge::BridgedSmtpMailer;
use crate::{
    Address, FileMailer, Mail as MailMessage, MailBuilder, MailResult, Mailable, MemoryMailer,
    SmtpConfig,
};
use once_cell::sync::Lazy;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

/// Global in-memory mailer instance (kept for backwards-compatible inspection).
///
/// Uses `std::sync::RwLock` for synchronous access (no `.await` needed).
pub static GLOBAL_MAILER: Lazy<RwLock<MemoryMailer>> =
    Lazy::new(|| RwLock::new(MemoryMailer::new()));

/// Default mailbox directory used by the file transport when `MAIL_MAILBOX`
/// is not set.
fn default_mailbox() -> PathBuf {
    if let Ok(dir) = std::env::var("MAIL_MAILBOX") {
        PathBuf::from(dir)
    } else {
        std::env::temp_dir().join("rustforge-mailbox")
    }
}

/// Global filesystem transport backing the synchronous `Mail` facade.
///
/// This is the real default transport: `Mail::to(..).send(..)` writes each
/// message to disk as an `.eml` file. Delivery is fully synchronous, so it works
/// with or without a Tokio runtime.
pub static GLOBAL_FILE_MAILER: Lazy<RwLock<FileMailer>> =
    Lazy::new(|| RwLock::new(FileMailer::new(default_mailbox())));

/// Optional real SMTP transport backing the synchronous `Mail` facade.
///
/// `None` by default — the facade delivers via [`GLOBAL_FILE_MAILER`] until an
/// SMTP transport is configured with [`Mail::smtp`]. When set, every subsequent
/// `Mail::to(..).send(..)` is delivered over real SMTP (lettre's async transport)
/// through the deadlock-safe [`crate::bridge::AsyncBridge`], so the sync facade
/// works with or without an ambient Tokio runtime.
pub static GLOBAL_SMTP_MAILER: Lazy<RwLock<Option<BridgedSmtpMailer>>> =
    Lazy::new(|| RwLock::new(None));

/// Default `From` address used by the convenience one-liners ([`Mail::raw`],
/// [`Mail::to`]`(..).subject(..).text(..).send()`) when the caller does not set
/// one explicitly. Initialized from the `MAIL_FROM` environment variable, falling
/// back to `noreply@rustforge.local`, and reconfigurable at runtime via
/// [`Mail::from`].
pub static GLOBAL_MAIL_FROM: Lazy<RwLock<String>> = Lazy::new(|| {
    RwLock::new(
        std::env::var("MAIL_FROM").unwrap_or_else(|_| "noreply@rustforge.local".to_string()),
    )
});

/// Read the current default sender address.
fn default_from() -> String {
    GLOBAL_MAIL_FROM
        .read()
        .expect("rf-mail default-from lock poisoned")
        .clone()
}

pub struct Mail;

impl Mail {
    /// Record sends and queue requests globally. Use [`Self::with_fake`] for
    /// tests that can run concurrently, and [`Self::restore`] to stop recording.
    pub fn fake() -> std::sync::Arc<crate::testing::MailFake> {
        crate::testing::fake()
    }

    /// Stop global recording. An active task-local recorder remains active.
    pub fn restore() {
        crate::testing::restore();
    }

    /// Isolate this test's mail from other concurrent users of the facade.
    pub async fn with_fake<F: std::future::Future>(
        run: impl FnOnce(std::sync::Arc<crate::testing::MailFake>) -> F,
    ) -> F::Output {
        crate::testing::with_fake(run).await
    }

    /// Send a mailable
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// use crate::Mail;
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// // Mail::send(my_mailable)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn send<M: Mailable>(mailable: M) -> MailResult<()> {
        deliver(mailable, None, None)
    }

    /// Send a mailable with a stable delivery key shared by its retry attempts.
    ///
    /// The file transport publishes at most one `.eml` per key in the configured
    /// mailbox while that file remains in place. The filesystem must support hard
    /// links. Fake and SMTP transports deliver normally on each call.
    ///
    /// Keys must be 1–96 ASCII letters, digits, underscores, or hyphens. Use a
    /// different key for each distinct message.
    pub fn send_with_key<M: Mailable>(mailable: M, key: &str) -> MailResult<()> {
        let key = DeliveryKey::parse(key)?;
        deliver(mailable, None, Some(&key))
    }

    /// Send a mailable using the current asynchronous transport. Await SMTP
    /// in the caller's task so cancellation can stop an in-progress exchange.
    /// Cancellation cannot recall a message already accepted by the relay.
    pub async fn send_async(mailable: impl Mailable) -> MailResult<()> {
        deliver_mail_async(build_mail(&mailable, None)?).await
    }

    /// Send asynchronously with the same file-delivery key contract as
    /// [Self::send_with_key]. A cancelled caller may leave a file containing
    /// the complete message. Retrying the same key preserves that delivery.
    pub async fn send_async_with_key(mailable: impl Mailable, key: &str) -> MailResult<()> {
        let key = DeliveryKey::parse(key)?;
        deliver_mail_async_with_key(build_mail(&mailable, None)?, Some(key)).await
    }

    /// Queue a mailable on its configured connection. Configure the queue and
    /// register `SendMailJob` on a worker before accepting traffic.
    #[cfg(feature = "queue")]
    pub async fn queue(mailable: impl Mailable) -> MailResult<()> {
        Self::later(std::time::Duration::ZERO, mailable).await
    }

    /// Schedule a mailable for delivery after the given delay.
    #[cfg(feature = "queue")]
    pub async fn later(delay: std::time::Duration, mailable: impl Mailable) -> MailResult<()> {
        enqueue(mailable, None, delay).await
    }

    /// Create a mailer for a specific recipient
    ///
    /// # Examples
    ///
    /// ```rust
    /// use rf_mail::facade::Mail;
    ///
    /// let mailer = Mail::to("user@example.com");
    /// ```
    pub fn to(address: impl Into<String>) -> Mailer {
        Mailer::new(address.into())
    }

    /// Send a one-off plain-text email in a single call — no `Mailable` struct to
    /// define.
    ///
    /// This is the ergonomic counterpart to the [`Mailable`] trait path for a
    /// trivial text notification. It builds a real [`Mail`](crate::Mail) with the
    /// configured default sender (see [`Mail::from`]) and delivers it through the
    /// exact same transport as every other facade send (fake ➜ SMTP ➜ the default
    /// `.eml`-on-disk [`FileMailer`]).
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_mail::facade::Mail;
    ///
    /// # fn example() -> rf_mail::MailResult<()> {
    /// Mail::raw("user@example.com", "Upload complete", "Your file finished processing.")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn raw(
        to: impl Into<String>,
        subject: impl Into<String>,
        body: impl Into<String>,
    ) -> MailResult<()> {
        Mailer::new(to.into()).subject(subject).text(body).send()
    }

    /// Configure the default `From` address used by the convenience one-liners
    /// ([`Mail::raw`] and the [`Mail::to`]`(..).subject(..).text(..).send()`
    /// builder) when a message does not set its own sender.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_mail::facade::Mail;
    ///
    /// Mail::from("hello@myapp.test");
    /// ```
    pub fn from(address: impl Into<String>) {
        *GLOBAL_MAIL_FROM
            .write()
            .expect("rf-mail default-from lock poisoned") = address.into();
    }

    /// Get the configured sender for use in a custom `Mailable`.
    pub fn default_from() -> String {
        default_from()
    }

    /// Configure the mailbox directory used by the default file transport.
    ///
    /// Every subsequent `Mail::to(..).send(..)` writes `.eml` files here.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_mail::facade::Mail;
    ///
    /// Mail::mailbox("/var/mail/rustforge");
    /// ```
    pub fn mailbox(dir: impl Into<PathBuf>) {
        *GLOBAL_FILE_MAILER.write().unwrap() = FileMailer::new(dir.into());
    }

    /// Get the current mailbox directory used by the default file transport.
    pub fn mailbox_path() -> PathBuf {
        GLOBAL_FILE_MAILER.read().unwrap().mailbox().to_path_buf()
    }

    /// Route the synchronous facade through a **real SMTP transport** (lettre's
    /// async `AsyncSmtpTransport`), driven behind a deadlock-safe bridge.
    ///
    /// After this call every `Mail::to(..).send(..)` connects to the configured
    /// SMTP server and delivers over the wire. Building the transport is cheap and
    /// offline — lettre connects lazily on the first actual send — so this returns
    /// `Ok` even without a reachable server; a *live* SMTP server is only required
    /// to complete an end-to-end delivery. Call [`Mail::use_file_transport`] to
    /// revert to the default `.eml`-on-disk transport.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_mail::{facade::Mail, SmtpConfig};
    ///
    /// # fn example() -> rf_mail::MailResult<()> {
    /// Mail::smtp(SmtpConfig {
    ///     host: "smtp.example.com".into(),
    ///     port: 465,
    ///     username: "user".into(),
    ///     password: "secret".into(),
    ///     from_address: "noreply@example.com".into(),
    ///     from_name: Some("MyApp".into()),
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn smtp(config: SmtpConfig) -> MailResult<()> {
        let mailer = BridgedSmtpMailer::connect_smtp(config)?;
        *GLOBAL_SMTP_MAILER.write().unwrap() = Some(mailer);
        Ok(())
    }

    /// Install an already configured SMTP transport, for example a private
    /// relay built with [`crate::SmtpMailer::with_private_roots`].
    pub fn use_smtp_transport(transport: crate::SmtpMailer) {
        let mailer = BridgedSmtpMailer::new(transport);
        *GLOBAL_SMTP_MAILER.write().unwrap() = Some(mailer);
    }

    /// Revert the synchronous facade to the default filesystem transport,
    /// tearing down any SMTP transport previously set with [`Mail::smtp`].
    pub fn use_file_transport() {
        *GLOBAL_SMTP_MAILER.write().unwrap() = None;
    }
}

/// A mailable's explicit sender and recipients take precedence over facade defaults.
fn build_mail(mailable: &impl Mailable, recipient: Option<&str>) -> MailResult<MailMessage> {
    mailable
        .build()
        .facade_defaults(default_from, recipient)
        .build()
}

fn deliver(
    mailable: impl Mailable,
    recipient: Option<&str>,
    key: Option<&DeliveryKey>,
) -> MailResult<()> {
    deliver_mail_with_key(build_mail(&mailable, recipient)?, key)
}

#[cfg(feature = "queue")]
async fn enqueue(
    mailable: impl Mailable,
    recipient: Option<&str>,
    delay: std::time::Duration,
) -> MailResult<()> {
    let mail = build_mail(&mailable, recipient)?;
    crate::MailQueue::enqueue_global(mail, mailable.queue_name(), delay).await
}

/// Route an already-built [`Mail`](crate::Mail) through the real facade transport
/// chain: mail-fake recorder (if enabled) ➜ configured SMTP ➜ the default
/// `.eml`-on-disk [`FileMailer`]. Shared by the [`Mailable`] path (`deliver`)
/// and the convenience one-liners ([`Mail::raw`] / [`DraftMail::send`]).
///
/// Exposed publicly so the background queue worker ([`crate::queue::SendMailJob`])
/// delivers a queued message through the **exact same** real transport as a
/// synchronous `Mail::send` — a queued email lands as a real `.eml` (or over the
/// configured SMTP), never swallowed by the in-memory [`crate::MemoryMailer`].
pub fn deliver_mail(mail: MailMessage) -> MailResult<()> {
    deliver_mail_with_key(mail, None)
}

fn deliver_mail_with_key(mail: MailMessage, key: Option<&DeliveryKey>) -> MailResult<()> {
    if let Some(fake) = crate::testing::get_fake() {
        fake.record(mail);
        return Ok(());
    }

    // Prefer a configured real SMTP transport (delivered over the deadlock-safe
    // bridge), falling back to the default `.eml`-on-disk file transport.
    let transport = GLOBAL_SMTP_MAILER.read().unwrap().clone();
    if let Some(smtp) = transport {
        return smtp.deliver(mail);
    }

    let mailer = GLOBAL_FILE_MAILER.read().unwrap();
    match key {
        Some(key) => mailer.deliver_once(&mail, key),
        None => mailer.deliver(&mail).map(|_| ()),
    }
}

/// Send a built message without blocking the async executor on SMTP. The
/// transport is selected once, before any await point. No configuration lock
/// is held across I/O. The file transport publishes on a blocking thread.
pub async fn deliver_mail_async(mail: MailMessage) -> MailResult<()> {
    deliver_mail_async_with_key(mail, None).await
}

async fn deliver_mail_async_with_key(
    mail: MailMessage,
    key: Option<DeliveryKey>,
) -> MailResult<()> {
    use crate::Mailer as _;

    if let Some(fake) = crate::testing::get_fake() {
        fake.record(mail);
        return Ok(());
    }
    let smtp = GLOBAL_SMTP_MAILER
        .read()
        .map_err(|_| crate::MailError::ConfigError("SMTP configuration unavailable".into()))?
        .as_ref()
        .map(|bridge| bridge.inner().clone());
    if let Some(mailer) = smtp {
        return mailer.send(mail).await;
    }
    let mailer = GLOBAL_FILE_MAILER
        .read()
        .map_err(|_| crate::MailError::ConfigError("Mailbox configuration unavailable".into()))?
        .clone();
    match key {
        Some(key) => mailer.send_once(mail, key).await,
        None => mailer.send(mail).await,
    }
}

pub struct Mailer {
    pub to: String,
}

impl Mailer {
    pub fn new(to: String) -> Self {
        Self { to }
    }

    /// Send a mailable to this recipient
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// use crate::Mail;
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// // Mail::to("user@example.com").send(my_mailable)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn send<M: Mailable>(self, mailable: M) -> MailResult<()> {
        deliver(mailable, Some(&self.to), None)
    }

    /// Send to this recipient through the same transport as [Mail::send_async].
    pub async fn send_async(self, mailable: impl Mailable) -> MailResult<()> {
        deliver_mail_async(build_mail(&mailable, Some(&self.to))?).await
    }

    /// Queue a mailable on its configured connection. Configure the queue and
    /// register `SendMailJob` on a worker before accepting traffic.
    #[cfg(feature = "queue")]
    pub async fn queue(self, mailable: impl Mailable) -> MailResult<()> {
        self.later(std::time::Duration::ZERO, mailable).await
    }

    /// Schedule a mailable for delivery after the given delay.
    #[cfg(feature = "queue")]
    pub async fn later(
        self,
        delay: std::time::Duration,
        mailable: impl Mailable,
    ) -> MailResult<()> {
        enqueue(mailable, Some(&self.to), delay).await
    }

    /// Begin a fluent one-off text/HTML message to this recipient by setting its
    /// subject. Returns a [`DraftMail`] whose `.text(..)` / `.html(..)` set the
    /// body and whose `.send()` delivers it — no `Mailable` struct required:
    ///
    /// ```rust,no_run
    /// use rf_mail::facade::Mail;
    ///
    /// # fn example() -> rf_mail::MailResult<()> {
    /// Mail::to("user@example.com")
    ///     .subject("Upload complete")
    ///     .text("Your file finished processing.")
    ///     .send()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn subject(self, subject: impl Into<String>) -> DraftMail {
        DraftMail::new(self.to).subject(subject)
    }

    /// Set the sender for this message only.
    pub fn from(self, address: impl Into<String>) -> DraftMail {
        DraftMail::new(self.to).from(address)
    }

    /// Begin a fluent one-off message to this recipient by setting a plain-text
    /// body (see [`Mailer::subject`]).
    pub fn text(self, body: impl Into<String>) -> DraftMail {
        DraftMail::new(self.to).text(body)
    }

    /// Begin a fluent one-off message to this recipient by setting an HTML body
    /// (see [`Mailer::subject`]).
    pub fn html(self, body: impl Into<String>) -> DraftMail {
        DraftMail::new(self.to).html(body)
    }
}

/// A one-off message under construction, produced by [`Mail::to`]`(..).subject(..)`
/// (or `.text(..)`/`.html(..)`). Build it with content and attachments, then
/// send it through the facade or enqueue it for background delivery.
pub struct DraftMail {
    builder: MailBuilder,
}

impl DraftMail {
    fn new(to: String) -> Self {
        Self {
            builder: MailBuilder::new().to(Address::new(to)),
        }
    }

    /// Set the subject line.
    pub fn subject(mut self, subject: impl Into<String>) -> Self {
        self.builder = self.builder.subject(subject);
        self
    }

    /// Set the plain-text body.
    pub fn text(mut self, body: impl Into<String>) -> Self {
        self.builder = self.builder.text(body);
        self
    }

    /// Set the HTML body.
    pub fn html(mut self, body: impl Into<String>) -> Self {
        self.builder = self.builder.html(body);
        self
    }

    /// Render a registered template as HTML. An existing plain-text body
    /// remains available as a multipart alternative.
    pub fn template(mut self, name: impl AsRef<str>, data: impl Serialize) -> MailResult<Self> {
        self.builder = self.builder.view(name.as_ref(), data)?;
        Ok(self)
    }

    /// Read a local attachment into the draft, using the basename as its MIME
    /// filename. Repeat this call to add more files.
    pub fn attach(mut self, path: impl AsRef<Path>) -> MailResult<Self> {
        self.builder = self.builder.attach(path)?;
        Ok(self)
    }

    /// Override the sender for this message (defaults to [`Mail::from`]).
    pub fn from(mut self, address: impl Into<String>) -> Self {
        self.builder = self.builder.from(Address::new(address));
        self
    }

    /// Build the real [`Mail`](crate::Mail) and deliver it through the facade's
    /// transport chain (fake ➜ SMTP ➜ default file transport).
    pub fn send(self) -> MailResult<()> {
        deliver_mail(self.build()?)
    }

    /// Deliver this draft without blocking on the synchronous SMTP bridge.
    pub async fn send_async(self) -> MailResult<()> {
        deliver_mail_async(self.build()?).await
    }

    /// Submit the built mail to the background queue. A mail fake records it
    /// as queued. Builds without the `queue` feature return a configuration
    /// error when no fake is active.
    pub async fn queue(self) -> MailResult<()> {
        crate::MailQueue::push_global(self.build()?).await
    }

    fn build(self) -> MailResult<MailMessage> {
        self.builder
            .facade_defaults(default_from, None)
            .build_draft()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Address, MailBody, MailBuilder};

    /// A minimal real `Mailable` used to exercise the facade's build path.
    struct SmokeMail {
        to: String,
        subject: String,
        body: String,
    }

    impl Mailable for SmokeMail {
        fn build(&self) -> MailBuilder {
            MailBuilder::new()
                .from(Address::new("noreply@rustforge.test"))
                .to(Address::new(&self.to))
                .subject(&self.subject)
                .text(&self.body)
        }
    }

    #[test]
    fn test_mail_to() {
        let mailer = Mail::to("test@example.com");
        assert_eq!(mailer.to, "test@example.com");
    }

    #[test]
    fn test_facade_mailable_builds_expected_fields() {
        // The facade delivers via `mailable.build().build()`; assert that path
        // yields a Mail carrying exactly the fields the builder was given.
        let mail = SmokeMail {
            to: "user@example.com".into(),
            subject: "Hello".into(),
            body: "Body text".into(),
        }
        .build()
        .build()
        .expect("mailable should build a valid Mail");

        assert_eq!(mail.to.len(), 1);
        assert_eq!(mail.to[0].email, "user@example.com");
        assert_eq!(mail.from.email, "noreply@rustforge.test");
        assert_eq!(mail.subject, "Hello");
        match &mail.body {
            MailBody::Text(text) => assert_eq!(text, "Body text"),
            other => panic!("expected text body, got {other:?}"),
        }
    }

    #[test]
    fn test_facade_html_and_text_produce_multipart_body() {
        // Supplying both html and text should yield a multipart Both body.
        let mail = MailBuilder::new()
            .from(Address::new("noreply@rustforge.test"))
            .to(Address::new("user@example.com"))
            .subject("Multipart")
            .html("<p>Hi</p>")
            .text("Hi")
            .build()
            .expect("builder with html+text should succeed");

        match &mail.body {
            MailBody::Both { html, text } => {
                assert_eq!(html, "<p>Hi</p>");
                assert_eq!(text, "Hi");
            }
            other => panic!("expected multipart body, got {other:?}"),
        }
    }

    #[test]
    fn test_facade_mailbox_configuration_roundtrip() {
        // `Mail::mailbox` reconfigures the default file transport; the path must
        // round-trip through `Mail::mailbox_path`.
        let dir = std::env::temp_dir().join(format!("rf-mail-facade-box-{}", uuid::Uuid::new_v4()));
        Mail::mailbox(&dir);
        assert_eq!(Mail::mailbox_path(), dir);
    }

    #[tokio::test]
    async fn test_raw_and_builder_one_liners_build_and_deliver() {
        // `Mail::raw` and the `Mail::to(..).subject(..).text(..).send()` builder
        // must build a real Mail (correct sender/recipient/subject/body) and route
        // it through the SAME facade transport chain as the Mailable path — with no
        // Mailable struct defined. The mail fake records the actual built Mail, so
        // asserting through it proves the message content without racing the
        // process-global file-transport dir.
        Mail::with_fake(|_| async {
            Mail::from("sender@rustforge.test");

            // (1) The `raw` one-liner.
            Mail::raw(
                "recipient@example.com",
                "Upload complete",
                "Your file is ready.",
            )
            .expect("Mail::raw should deliver a message");
            crate::testing::assert_sent(|m| {
                m.subject == "Upload complete"
                    && m.from.email == "sender@rustforge.test"
                    && m.to.iter().any(|a| a.email == "recipient@example.com")
                    && m.text() == Some("Your file is ready.")
            });

            // (2) The fluent builder, with a per-message sender override.
            Mail::to("builder@example.com")
                .subject("Hi there")
                .text("builder body")
                .from("other@rustforge.test")
                .send()
                .expect("builder send should succeed");
            crate::testing::assert_sent(|m| {
                m.subject == "Hi there"
                    && m.from.email == "other@rustforge.test"
                    && m.to.iter().any(|a| a.email == "builder@example.com")
                    && m.text() == Some("builder body")
            });
        })
        .await;
    }

    #[test]
    fn test_facade_file_transport_writes_eml() {
        // The default facade transport is the real on-disk FileMailer. Deliver a
        // builder-produced Mail through it and assert a well-formed .eml lands on
        // disk. Uses a unique temp dir so it never touches the repo and never
        // races the process-global facade state.
        let dir = std::env::temp_dir().join(format!("rf-mail-facade-eml-{}", uuid::Uuid::new_v4()));
        let mailer = FileMailer::new(&dir);

        let mail = MailBuilder::new()
            .from(Address::new("noreply@rustforge.test"))
            .to(Address::new("recipient@example.com"))
            .subject("Smoke Subject")
            .text("smoke body")
            .build()
            .expect("mail should build");

        let path = mailer.deliver(&mail).expect("delivery should write a file");
        assert!(path.exists(), "an .eml file should be written to disk");
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("eml"));

        let eml = std::fs::read_to_string(&path).expect("written .eml should be readable");
        assert!(
            eml.contains("Subject: Smoke Subject"),
            "eml missing subject: {eml}"
        );
        assert!(
            eml.contains("recipient@example.com"),
            "eml missing recipient: {eml}"
        );
        assert!(eml.contains("smoke body"), "eml missing body: {eml}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
