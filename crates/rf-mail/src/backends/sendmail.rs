//! Sendmail transport backend

use crate::{Mail, MailError, Mailer};
use async_trait::async_trait;
use lettre::transport::sendmail::SendmailTransport as LettreTransport;
use lettre::Transport;

/// Sendmail mailer that hands messages to a local process. The configured
/// executable owns any subsequent outbound transport.
pub struct SendmailMailer {
    transport: LettreTransport,
}

impl SendmailMailer {
    /// Create a new sendmail mailer with default path
    pub fn new() -> Result<Self, MailError> {
        let transport = LettreTransport::new();
        Ok(Self { transport })
    }

    /// Create a sendmail mailer with custom path
    pub fn with_path(path: impl Into<String>) -> Result<Self, MailError> {
        let transport = LettreTransport::new_with_command(path.into());
        Ok(Self { transport })
    }
}

impl Default for SendmailMailer {
    fn default() -> Self {
        Self::new().expect("Failed to create default sendmail mailer")
    }
}

#[async_trait]
impl Mailer for SendmailMailer {
    async fn send(&self, mail: Mail) -> Result<(), MailError> {
        let message = crate::mime::render(&mail, false)?;
        let transport = self.transport.clone();
        let deliver = move || transport.send_raw(message.envelope(), &message.formatted());
        let result = if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime
                .spawn_blocking(deliver)
                .await
                .map_err(|_| MailError::SendFailed("Local sendmail task stopped".into()))?
        } else {
            deliver()
        };
        result.map_err(|error| MailError::SendFailed(error.to_string()))?;

        tracing::info!(
            recipients = mail.recipient_count(),
            "Email sent via sendmail"
        );

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Address, MessageBuilder};

    #[test]
    fn test_convert_message() {
        let message = MessageBuilder::new()
            .from(Address::with_name("sender@example.com", "Sender"))
            .to(Address::new("recipient@example.com"))
            .subject("Test")
            .text("Hello")
            .build()
            .unwrap();

        let mail: Mail = message.into();
        let lettre_msg = crate::mime::render(&mail, false);
        assert!(lettre_msg.is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sendmail_passes_the_envelope_and_mime_to_the_configured_local_executable() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("sendmail-fixture");
        std::fs::write(&executable, "#!/bin/sh\nset -eu\ncd -- \"$(dirname -- \"$0\")\"\nprintf '%s\\n' \"$@\" > envelope.txt\ncat > mime.eml\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mailer = SendmailMailer::with_path(executable.to_str().unwrap()).unwrap();
        let mail = MessageBuilder::new()
            .from(Address::new("sender@example.test"))
            .to(Address::new("public@example.test"))
            .bcc(Address::new("private@example.test"))
            .subject("Fixture subject")
            .text("Independent local sendmail fixture")
            .build()
            .unwrap();
        mailer.send(mail.into()).await.unwrap();
        let envelope = std::fs::read_to_string(directory.path().join("envelope.txt")).unwrap();
        assert!(envelope.lines().any(|value| value == "public@example.test"));
        assert!(envelope
            .lines()
            .any(|value| value == "private@example.test"));
        let message = std::fs::read_to_string(directory.path().join("mime.eml")).unwrap();
        assert!(message.contains("Subject: Fixture subject"));
        assert!(!message.contains("private@example.test"));
    }
}
