//! Filesystem transport - delivers each email as an `.eml` file on disk.
//!
//! This is the real default transport for RustForge's synchronous `Mail` facade.
//! Unlike [`MemoryMailer`](crate::MemoryMailer), which only records messages in
//! memory, the [`FileMailer`] actually *delivers* mail by writing a standard
//! RFC 5322 message to a mailbox directory. The resulting `.eml` files can be
//! opened directly by mail clients (Thunderbird, Outlook, Apple Mail) or
//! inspected in tests.
//!
//! Delivery uses **synchronous `std::fs`** so it can be driven from the sync
//! `Mail::to(..).send(..)` facade without spinning up (or blocking on) a Tokio
//! runtime. The async [`Mailer`] trait is also implemented for use alongside the
//! other backends.

use crate::{Mail, MailError, Mailer};
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::{fs, io, io::ErrorKind, io::Write};

pub(crate) struct DeliveryKey(String);

impl DeliveryKey {
    pub(crate) fn parse(key: &str) -> Result<Self, MailError> {
        if !(1..=96).contains(&key.len())
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(MailError::InvalidMessage(
                "delivery key must contain 1–96 ASCII letters, digits, underscores, or hyphens"
                    .into(),
            ));
        }

        // Hex encodes uppercase and lowercase keys distinctly even on a
        // case-insensitive filesystem. The longest filename is 200 bytes.
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut filename = String::with_capacity(8 + 2 * key.len());
        filename.push_str("key-");
        for byte in key.bytes() {
            filename.push(HEX[(byte >> 4) as usize] as char);
            filename.push(HEX[(byte & 0xf) as usize] as char);
        }
        filename.push_str(".eml");
        Ok(Self(filename))
    }
}

/// Mailer that writes each message to disk as an `.eml` file.
///
/// # Example
///
/// ```
/// use rf_mail::{FileMailer, MailBuilder, Address};
///
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let dir = std::env::temp_dir().join("rf-mail-doctest");
/// let mailer = FileMailer::new(&dir);
///
/// let mail = MailBuilder::new()
///     .from(Address::new("noreply@example.com"))
///     .to(Address::new("user@example.com"))
///     .subject("Hello")
///     .text("Hi there!")
///     .build()?;
///
/// let path = mailer.deliver(&mail)?;
/// assert!(path.exists());
///
/// let eml = std::fs::read_to_string(&path)?;
/// assert!(eml.contains("Subject: Hello"));
/// assert!(eml.contains("user@example.com"));
/// # let _ = std::fs::remove_file(path);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct FileMailer {
    mailbox: PathBuf,
}

impl FileMailer {
    /// Create a new file mailer writing to `mailbox`.
    ///
    /// The directory is created lazily on first delivery if it does not exist.
    pub fn new(mailbox: impl Into<PathBuf>) -> Self {
        Self {
            mailbox: mailbox.into(),
        }
    }

    /// The mailbox directory messages are written to.
    pub fn mailbox(&self) -> &Path {
        &self.mailbox
    }

    /// Deliver a message synchronously, writing it as an `.eml` file.
    ///
    /// Returns the path of the written file.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid message or if the file cannot be published.
    pub fn deliver(&self, mail: &Mail) -> Result<PathBuf, MailError> {
        let eml = crate::mime::render(mail, true)?.formatted();
        self.ensure_mailbox()?;

        let timestamp = jiff::Timestamp::now().strftime("%Y%m%dT%H%M%S%3f");
        let path = self
            .mailbox
            .join(format!("{timestamp}-{}.eml", uuid::Uuid::new_v4()));
        publish(&self.mailbox, &path, &eml)?;

        tracing::info!(
            recipients = mail.recipient_count(),
            "Email delivered to mailbox"
        );
        Ok(path)
    }

    fn ensure_mailbox(&self) -> io::Result<()> {
        let mut directory = fs::DirBuilder::new();
        directory.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            directory.mode(0o700);
        }
        directory.create(&self.mailbox)
    }

    pub(crate) async fn send_once(&self, mail: Mail, key: DeliveryKey) -> Result<(), MailError> {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let mailer = self.clone();
            runtime
                .spawn_blocking(move || mailer.deliver_once(&mail, &key))
                .await
                .map_err(|_| MailError::SendFailed("File delivery task failed".into()))?
        } else {
            self.deliver_once(&mail, &key)
        }
    }

    pub(crate) fn deliver_once(&self, mail: &Mail, key: &DeliveryKey) -> Result<(), MailError> {
        self.ensure_mailbox()?;
        let path = self.mailbox.join(&key.0);
        if existing_delivery(&path)? {
            return Ok(());
        }
        let eml = crate::mime::render(mail, true)?.formatted();
        match publish(&self.mailbox, &path, &eml) {
            Err(MailError::IoError(error))
                if error.kind() == ErrorKind::AlreadyExists && existing_delivery(&path)? =>
            {
                Ok(())
            }
            result => result,
        }
    }
}

fn existing_delivery(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "delivery key is occupied by a non-file mailbox entry",
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[async_trait]
impl Mailer for FileMailer {
    async fn send(&self, mail: Mail) -> Result<(), MailError> {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let mailer = self.clone();
            runtime
                .spawn_blocking(move || mailer.deliver(&mail))
                .await
                .map_err(|_| MailError::SendFailed("File delivery task failed".into()))??;
        } else {
            self.deliver(&mail)?;
        }
        Ok(())
    }
}

fn publish(mailbox: &Path, path: &Path, contents: &[u8]) -> Result<(), MailError> {
    let mut staged = tempfile::Builder::new()
        .prefix(".rf-mail-")
        .suffix(".tmp")
        .tempfile_in(mailbox)?;
    staged.write_all(contents)?;
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Address, MailBuilder};

    #[test]
    fn writes_eml_file_with_recipient_subject_body() {
        let dir = std::env::temp_dir().join(format!("rf-file-mailer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let mailer = FileMailer::new(&dir);

        let mail = MailBuilder::new()
            .from(Address::new("sender@example.com"))
            .to(Address::new("recipient@example.com"))
            .subject("Test Subject")
            .text("Hello, filesystem!")
            .build()
            .unwrap();

        let path = mailer.deliver(&mail).unwrap();
        assert!(path.exists());
        assert_eq!(path.extension().unwrap(), "eml");

        let eml = fs::read_to_string(&path).unwrap();
        assert!(eml.contains("Subject: Test Subject"), "eml:\n{eml}");
        assert!(eml.contains("To: recipient@example.com"), "eml:\n{eml}");
        assert!(eml.contains("From: sender@example.com"), "eml:\n{eml}");
        assert!(eml.contains("Hello, filesystem!"), "eml:\n{eml}");
        assert!(eml.contains("Content-Type: text/plain"), "eml:\n{eml}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multipart_body_uses_boundary() {
        let dir = std::env::temp_dir().join(format!("rf-file-mailer-mp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let mailer = FileMailer::new(&dir);
        let mail = MailBuilder::new()
            .from(Address::new("sender@example.com"))
            .to(Address::new("recipient@example.com"))
            .subject("Multipart")
            .html("<h1>Hi</h1>")
            .text("Hi")
            .build()
            .unwrap();

        let path = mailer.deliver(&mail).unwrap();
        let eml = fs::read_to_string(&path).unwrap();
        assert!(eml.contains("multipart/alternative"), "eml:\n{eml}");
        assert!(eml.contains("text/plain"), "eml:\n{eml}");
        assert!(eml.contains("text/html"), "eml:\n{eml}");
        assert!(eml.contains("<h1>Hi</h1>"), "eml:\n{eml}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_message_does_not_create_mailbox_and_publish_does_not_overwrite() {
        let root = tempfile::tempdir().unwrap();
        let mailbox = root.path().join("test mailbox ü");
        let mailer = FileMailer::new(&mailbox);
        let mut mail = MailBuilder::new()
            .from("sender@example.test")
            .to("recipient@example.test")
            .subject("private subject")
            .text("body")
            .build()
            .unwrap();
        mail.subject.push_str("\r\nBcc: injected@example.test");
        assert!(matches!(
            mailer.deliver(&mail),
            Err(MailError::InvalidMessage(_))
        ));
        assert!(!mailbox.exists());

        let destination = root.path().join("occupied.eml");
        fs::write(&destination, b"existing").unwrap();
        assert!(publish(root.path(), &destination, b"replacement").is_err());
        assert_eq!(fs::read(&destination).unwrap(), b"existing");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn same_mail_is_published_independently_from_concurrent_sends() {
        let root = tempfile::tempdir().unwrap();
        let mailbox = root.path().join("mailbox with spaces ü");
        let mailer = FileMailer::new(&mailbox);
        let mut mail = MailBuilder::new()
            .from("sender@example.test")
            .to("recipient@example.test")
            .subject("ASCII fixture")
            .html("<p>HTML only</p>")
            .build()
            .unwrap();
        mail.id = "../name too long/".repeat(40);
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..12 {
            let (mailer, mail) = (mailer.clone(), mail.clone());
            tasks.spawn(async move { mailer.send(mail).await.unwrap() });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
        let files: Vec<_> = fs::read_dir(&mailbox)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(files.len(), 12);
        for file in files {
            let path = file.path();
            assert_eq!(path.extension().unwrap(), "eml");
            assert!(path.file_name().unwrap().len() < 100);
            let contents = fs::read_to_string(&path).unwrap();
            assert!(contents.contains("Subject: ASCII fixture"));
            assert!(contents.contains("Content-Type: text/html; charset=utf-8"));
            assert!(!contents.contains("../name too long/"));
            assert!(contents.contains("<p>HTML only</p>"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0);
            }
        }
    }

    #[tokio::test]
    async fn async_send_also_delivers() {
        let dir = std::env::temp_dir().join(format!("rf-file-mailer-async-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let mailer = FileMailer::new(&dir);
        let mail = MailBuilder::new()
            .from(Address::new("a@example.com"))
            .to(Address::new("b@example.com"))
            .subject("Async")
            .text("body")
            .build()
            .unwrap();

        mailer.send(mail).await.unwrap();

        let count = fs::read_dir(&dir).unwrap().count();
        assert_eq!(count, 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
