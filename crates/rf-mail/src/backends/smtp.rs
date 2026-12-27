//! SMTP mailer backend

use crate::{Encryption, Mail, MailError, Mailer, SmtpEnvConfig};
use async_trait::async_trait;
use lettre::{
    transport::smtp::{
        authentication::Credentials,
        client::{Certificate, CertificateStore, Tls, TlsParameters, TlsVersion},
    },
    AsyncSmtpTransport, AsyncTransport, Tokio1Executor,
};
use serde::{Deserialize, Serialize};

/// Backend-level SMTP transport configuration — the struct to pass to
/// [`crate::facade::Mail::smtp`] and [`crate::SmtpMailer::new`].
///
/// Supply both `username` and `password` for authenticated SMTP. Leave both
/// strings empty for a relay without authentication. Port 465 uses implicit
/// TLS. Ports 25, 587 and 2587 require STARTTLS.
/// Each mailable still sets its own sender address.
///
/// **Do not confuse this with [`crate::SmtpEnvConfig`]** (from
/// `rf_mail::config`), which is the application-level, environment-variable
/// friendly config used with `MailConfig::smtp()` and has optional auth fields.
///
/// | Struct | Required by | Auth fields |
/// |--------|-------------|-------------|
/// | `SmtpConfig` (this) | `Mail::smtp()` / `SmtpMailer::new()` | non-optional |
/// | `SmtpEnvConfig` | `MailConfig::smtp()` | `Option<String>` |
///
/// # Example
///
/// ```rust,no_run
/// use rf_mail::{facade::Mail, SmtpConfig};
///
/// # fn example() -> rf_mail::MailResult<()> {
/// Mail::smtp(SmtpConfig {
///     host: "smtp.example.com".into(),
///     port: 465,
///     username: "user@example.com".into(),
///     password: "secret".into(),
///     from_address: "noreply@example.com".into(),
///     from_name: Some("MyApp".into()),
/// })?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Serialize, Deserialize)]
pub struct SmtpConfig {
    /// SMTP server host
    pub host: String,

    /// SMTP server port
    pub port: u16,

    /// Username for authentication
    pub username: String,

    /// Password for authentication
    pub password: String,

    /// Default from address
    pub from_address: String,

    /// Default from name
    pub from_name: Option<String>,
}

impl std::fmt::Debug for SmtpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmtpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

/// SMTP mailer backend
///
/// # Example
///
/// ```no_run
/// use rf_mail::{SmtpMailer, SmtpConfig, Mailer, MessageBuilder, Address};
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let config = SmtpConfig {
///     host: "smtp.gmail.com".into(),
///     port: 465,
///     username: "user@gmail.com".into(),
///     password: "app_password".into(),
///     from_address: "noreply@example.com".into(),
///     from_name: Some("MyApp".into()),
/// };
///
/// let mailer = SmtpMailer::new(config).await?;
///
/// let message = MessageBuilder::new()
///     .from(Address::with_name("noreply@example.com", "MyApp"))
///     .to(Address::new("recipient@example.com"))
///     .subject("Hello")
///     .text("Hello, World!")
///     .build()?;
///
/// mailer.send(message.into()).await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct SmtpMailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    timeout: Option<std::time::Duration>,
}

impl SmtpMailer {
    /// Choose the default submission security policy for a relay port.
    pub fn encryption_for_port(port: u16) -> Encryption {
        match port {
            25 | 587 | 2587 => Encryption::StartTls,
            _ => Encryption::Tls,
        }
    }

    /// Use required STARTTLS on ports 25, 587 and 2587. Other ports use
    /// implicit TLS, including port 465. Override for a custom submission port
    /// with [`Self::with_encryption`].
    pub async fn new(config: SmtpConfig) -> Result<Self, MailError> {
        let encryption = Self::encryption_for_port(config.port);
        Self::with_encryption(config, encryption)
    }

    /// Configure an authenticated transport. Plaintext authentication is rejected.
    pub fn with_encryption(config: SmtpConfig, encryption: Encryption) -> Result<Self, MailError> {
        Self::build(config, encryption, None)
    }

    /// Trust only the supplied PEM root certificates for this SMTP relay.
    /// The server must still present a valid certificate for `config.host`.
    /// Use the private CA bundle from your deployment configuration.
    pub fn with_private_roots(
        config: SmtpConfig,
        encryption: Encryption,
        pem: &[u8],
    ) -> Result<Self, MailError> {
        Self::build(config, encryption, Some(Certificate::from_pem(pem)?))
    }

    /// Configure an SMTP submission relay from application-level settings.
    /// Authentication is optional. If configured, both credentials are required.
    /// TLS, including mandatory STARTTLS, always uses pure ML-KEM768.
    pub fn from_env_config(config: SmtpEnvConfig) -> Result<Self, MailError> {
        Self::from_application_config(config, None)
    }

    /// Build an application-configured SMTP relay with private TLS trust roots.
    pub fn from_env_config_with_roots(
        config: SmtpEnvConfig,
        pem: &[u8],
    ) -> Result<Self, MailError> {
        Self::from_application_config(config, Some(Certificate::from_pem(pem)?))
    }

    fn from_application_config(
        config: SmtpEnvConfig,
        roots: Option<Certificate>,
    ) -> Result<Self, MailError> {
        let credentials = match (config.username, config.password) {
            (None, None) => None,
            (Some(username), Some(password)) if !username.is_empty() && !password.is_empty() => {
                Some(Credentials::new(username, password))
            }
            _ => {
                return Err(MailError::ConfigError(
                    "SMTP credentials require a username and password".into(),
                ))
            }
        };
        let encryption = match (config.encryption, config.starttls) {
            (Encryption::Tls, true) => {
                return Err(MailError::ConfigError(
                    "SMTP implicit TLS and STARTTLS are mutually exclusive".into(),
                ));
            }
            (_, true) => Encryption::StartTls,
            (encryption, false) => encryption,
        };
        if config.timeout.is_zero() {
            return Err(MailError::ConfigError(
                "SMTP timeout must be positive".into(),
            ));
        }
        Self::transport(
            config.host,
            config.port,
            encryption,
            roots,
            credentials,
            Some(config.timeout),
        )
    }

    fn build(
        config: SmtpConfig,
        encryption: Encryption,
        roots: Option<Certificate>,
    ) -> Result<Self, MailError> {
        config.from_address.parse::<lettre::Address>()?;
        let credentials = match (config.username.is_empty(), config.password.is_empty()) {
            (true, true) => None,
            (false, false) => Some(Credentials::new(config.username, config.password)),
            _ => {
                return Err(MailError::ConfigError(
                    "SMTP credentials require a username and password".into(),
                ))
            }
        };
        Self::transport(
            config.host,
            config.port,
            encryption,
            roots,
            credentials,
            None,
        )
    }

    fn transport(
        host: String,
        port: u16,
        encryption: Encryption,
        roots: Option<Certificate>,
        credentials: Option<Credentials>,
        timeout: Option<std::time::Duration>,
    ) -> Result<Self, MailError> {
        let tls = if matches!(encryption, Encryption::None) {
            if credentials.is_some() || roots.is_some() || !rf_tls::is_loopback_host(&host) {
                return Err(MailError::ConfigError(
                    "Plaintext SMTP is reserved for unauthenticated loopback relays".into(),
                ));
            }
            Tls::None
        } else {
            rf_tls::install_default_provider().map_err(|_| {
                MailError::ConfigError("Could not install pure ML-KEM SMTP policy".into())
            })?;
            let mut params =
                TlsParameters::builder(host.clone()).set_min_tls_version(TlsVersion::Tlsv13);
            if let Some(roots) = roots {
                params = params
                    .certificate_store(CertificateStore::None)
                    .add_root_certificate(roots);
            }
            let params = params.build_rustls()?;
            if matches!(encryption, Encryption::StartTls) {
                Tls::Required(params)
            } else {
                Tls::Wrapper(params)
            }
        };
        let mut builder = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&host)
            .tls(tls)
            .port(port);
        if let Some(credentials) = credentials {
            builder = builder.credentials(credentials);
        }
        if let Some(timeout) = timeout {
            builder = builder.timeout(Some(timeout));
        }
        Ok(Self {
            transport: builder.build(),
            timeout,
        })
    }
}

#[async_trait]
impl Mailer for SmtpMailer {
    async fn send(&self, mail: Mail) -> Result<(), MailError> {
        let lettre_message = crate::mime::render(&mail, false)?;

        let delivery = self.transport.send(lettre_message);
        if let Some(timeout) = self.timeout {
            tokio::time::timeout(timeout, delivery)
                .await
                .map_err(|_| MailError::SendFailed("SMTP submission timed out".into()))??;
        } else {
            delivery.await?;
        }

        tracing::info!(recipients = mail.recipient_count(), "Email sent via SMTP");

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Address, Mail, MessageBuilder};

    #[test]
    fn smtp_rejects_partial_authentication_bad_senders_and_invalid_roots() {
        let mut config = SmtpConfig {
            host: "localhost".into(),
            port: 465,
            username: String::new(),
            password: String::new(),
            from_address: "sender@example.org".into(),
            from_name: None,
        };
        assert!(SmtpMailer::with_encryption(config.clone(), Encryption::Tls).is_ok());
        assert!(
            SmtpMailer::with_private_roots(config.clone(), Encryption::Tls, b"invalid").is_err()
        );
        config.username = "private-login".into();
        assert!(SmtpMailer::with_encryption(config.clone(), Encryption::Tls).is_err());
        config.password = "private-password".into();
        assert!(!format!("{config:?}").contains("private-"));
        assert!(SmtpMailer::with_encryption(config.clone(), Encryption::Tls).is_ok());
        config.username.clear();
        assert!(SmtpMailer::with_encryption(config.clone(), Encryption::Tls).is_err());
        config.password.clear();
        config.from_address = "invalid".into();
        assert!(SmtpMailer::with_encryption(config, Encryption::Tls).is_err());
    }

    /// Prove that `SmtpConfig` (the backend-facing struct) is the correct type to
    /// construct for `Mail::smtp()` / `SmtpMailer::new()`, and that it is distinct
    /// from `SmtpEnvConfig` (the application-level env-var config).
    ///
    /// This test closes the gap flagged in the cycle-6 audit: previously two
    /// structs with confusingly similar names were both re-exported from rf-mail
    /// with no guidance on which to use.
    #[test]
    fn test_smtp_config_is_the_facade_config_not_smtp_env_config() {
        // `SmtpConfig` has non-optional username/password/from_address fields —
        // correct for `SmtpMailer::new()` and `Mail::smtp()`.
        let cfg = SmtpConfig {
            host: "smtp.example.com".into(),
            port: 587,
            username: "user@example.com".into(),
            password: "s3cr3t".into(),
            from_address: "noreply@example.com".into(),
            from_name: Some("MyApp".into()),
        };
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("s3cr3t"));
        assert!(!debug.contains("user@example.com"));
        assert!(SmtpMailer::with_encryption(cfg.clone(), Encryption::None).is_err());
        for pem in [b"" as &[u8], b"invalid configuration"] {
            assert!(SmtpMailer::with_private_roots(cfg.clone(), Encryption::Tls, pem).is_err());
        }
        assert_eq!(cfg.host, "smtp.example.com");
        assert_eq!(cfg.username, "user@example.com");
        assert_eq!(cfg.from_address, "noreply@example.com");

        // `SmtpEnvConfig` has optional auth fields and is for `MailConfig::smtp()`.
        let env_cfg = crate::config::SmtpEnvConfig::new("smtp.example.com", 587)
            .with_credentials("user@example.com", "s3cr3t");
        assert_eq!(env_cfg.host, "smtp.example.com");
        assert_eq!(env_cfg.username, Some("user@example.com".into()));
        // SmtpEnvConfig does NOT have `from_address` — it's application config, not transport config.
    }

    #[test]
    fn test_convert_to_lettre() {
        let message = MessageBuilder::new()
            .from(Address::with_name("sender@example.com", "Sender"))
            .to(Address::with_name("recipient@example.com", "Recipient"))
            .subject("Test")
            .text("Hello")
            .build()
            .unwrap();

        let mail: Mail = message.into();
        let lettre_msg = crate::mime::render(&mail, false);
        assert!(lettre_msg.is_ok());
    }

    #[test]
    fn test_convert_multipart() {
        let message = MessageBuilder::new()
            .from(Address::new("sender@example.com"))
            .to(Address::new("recipient@example.com"))
            .subject("Test")
            .html("<h1>Hello</h1>")
            .text("Hello")
            .build()
            .unwrap();

        let mail: Mail = message.into();
        let lettre_msg = crate::mime::render(&mail, false);
        assert!(lettre_msg.is_ok());
    }

    #[tokio::test]
    async fn required_starttls_refuses_an_unencrypted_server_before_authentication() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream
                .write_all(b"220 localhost test server\r\n")
                .await
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut command = String::new();
            reader.read_line(&mut command).await.unwrap();
            assert!(command.starts_with("EHLO "));
            reader
                .get_mut()
                .write_all(b"250-localhost\r\n250 AUTH PLAIN LOGIN\r\n")
                .await
                .unwrap();
            command.clear();
            reader.read_line(&mut command).await.unwrap();
            assert!(command.is_empty() || command.starts_with("QUIT"));
        });
        let config = SmtpConfig {
            host: "127.0.0.1".into(),
            port,
            username: "fixture".into(),
            password: "fixture".into(),
            from_address: "noreply@example.com".into(),
            from_name: None,
        };
        let mailer = SmtpMailer::with_encryption(config, Encryption::StartTls).unwrap();
        let message = MessageBuilder::new()
            .from(Address::new("noreply@example.com"))
            .to(Address::new("recipient@example.com"))
            .subject("Test")
            .text("Test")
            .build()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            assert!(mailer.send(message.into()).await.is_err());
            server.await.unwrap();
        })
        .await
        .expect("expected a prompt SMTP refusal");
    }

    #[tokio::test]
    #[ignore = "requires a local SMTP test sink at RF_SMTP_TEST_ADDR"]
    async fn test_smtp_send_via_mailhog() {
        let addr: std::net::SocketAddr = std::env::var("RF_SMTP_TEST_ADDR")
            .unwrap_or_else(|_| "127.0.0.1:1025".into())
            .parse()
            .expect("RF_SMTP_TEST_ADDR must be a loopback IP address and port");
        assert!(
            addr.ip().is_loopback(),
            "use a local test sink for plaintext SMTP"
        );
        let (host, port) = (addr.ip().to_string(), addr.port());
        let mailer = SmtpMailer::from_env_config(SmtpEnvConfig::new(host, port)).unwrap();

        let message = MessageBuilder::new()
            .from(Address::new("noreply@example.com"))
            .to(Address::new("recipient@example.com"))
            .subject("RustForge live SMTP test")
            .text("Hello from the RustForge live SMTP test")
            .build()
            .unwrap();

        let result = mailer.send(message.into()).await;
        assert!(
            result.is_ok(),
            "live SMTP send to MailHog must succeed: {result:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires explicit credentials and a dedicated SMTP test inbox"]
    async fn test_authenticated_smtp_submission() {
        let required = |key| {
            std::env::var(key)
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| panic!("set {key} to run the SMTP submission test"))
        };
        let addr = required("RF_SMTP_TEST_ADDR");
        let (host, port) = addr.rsplit_once(':').expect("supply hostname:port");
        let from = required("RF_SMTP_TEST_FROM");
        let recipient = required("RF_SMTP_TEST_RECIPIENT");
        let mailer = SmtpMailer::new(SmtpConfig {
            host: host.to_owned(),
            port: port.parse().expect("numeric SMTP port"),
            username: required("RF_SMTP_TEST_USERNAME"),
            password: required("RF_SMTP_TEST_PASSWORD"),
            from_address: from.clone(),
            from_name: None,
        })
        .await
        .expect("configure SMTP");
        let message = MessageBuilder::new()
            .from(Address::new(from))
            .to(Address::new(recipient))
            .subject("RustForge SMTP integration")
            .text("RustForge authenticated submission test")
            .build()
            .unwrap();
        mailer
            .send(message.into())
            .await
            .expect("relay rejected SMTP submission");
    }
}

#[cfg(test)]
mod loopback {
    use super::*;
    use crate::{Address, FileMailer, MailBuilder};
    use std::time::Duration;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    #[tokio::test]
    async fn application_smtp_settings_reject_insecure_auth_and_bound_a_stalled_local_relay() {
        let local = SmtpEnvConfig::new("127.0.0.1", 1025);
        assert!(
            SmtpMailer::from_env_config(local.clone().with_credentials("fixture", "fixture"))
                .is_err()
        );
        assert!(
            SmtpMailer::from_env_config(SmtpEnvConfig::new("remote.example.test", 1025)).is_err()
        );
        assert!(SmtpMailer::from_env_config(
            local.with_encryption(Encryption::Tls).with_starttls()
        )
        .is_err());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let relay = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let mailer = SmtpMailer::from_env_config(
            SmtpEnvConfig::new("127.0.0.1", port).with_timeout(Duration::from_millis(50)),
        )
        .unwrap();
        let mail = MailBuilder::new()
            .from(Address::new("sender@example.test"))
            .to("recipient@example.test")
            .subject("Timeout fixture")
            .text("Local fixture")
            .build()
            .unwrap();
        let delivery = tokio::time::timeout(Duration::from_secs(2), mailer.send(mail)).await;
        relay.abort();
        assert!(delivery
            .expect("configured SMTP timeout should expire first")
            .is_err());
    }

    #[tokio::test]
    async fn smtp_and_file_roundtrip_unicode_multipart_attachment_and_envelopes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket
                .write_all(b"220 loopback mail fixture\r\n")
                .await
                .unwrap();
            let mut socket = BufReader::new(socket);
            let mut envelope = Vec::new();
            let mut eml = Vec::new();
            loop {
                let mut command = String::new();
                if socket.read_line(&mut command).await.unwrap() == 0 {
                    break;
                }
                let reply: &[u8] = match command.split_ascii_whitespace().next().unwrap() {
                    "EHLO" => b"250 localhost\r\n",
                    "MAIL" | "RCPT" => {
                        envelope.push(command.trim_end().to_owned());
                        b"250 OK\r\n"
                    }
                    "DATA" => {
                        socket
                            .get_mut()
                            .write_all(b"354 End at a dot\r\n")
                            .await
                            .unwrap();
                        let mut line = Vec::new();
                        loop {
                            line.clear();
                            assert!(socket.read_until(b'\n', &mut line).await.unwrap() > 0);
                            if line == b".\r\n" {
                                break;
                            }
                            eml.extend_from_slice(if line.starts_with(b"..") {
                                &line[1..]
                            } else {
                                &line
                            });
                        }
                        b"250 Queued\r\n"
                    }
                    "QUIT" => {
                        socket
                            .get_mut()
                            .write_all(b"221 Closing\r\n")
                            .await
                            .unwrap();
                        break;
                    }
                    _ => panic!("unexpected SMTP fixture command: {command}"),
                };
                socket.get_mut().write_all(reply).await.unwrap();
            }
            (envelope, eml)
        });

        let mail = MailBuilder::new()
            .from(Address::with_name("sender@example.test", "Jörg, Zürich"))
            .to(Address::with_name("recipient@example.test", "Élodie"))
            .cc("copy@example.test")
            .bcc("blind@example.test")
            .reply_to("reply@example.test")
            .subject("Rechnung für Élodie 🍀")
            .text("Hallo Élodie!\n.Eigene Zeile.")
            .html("<p>Grüezi, Élodie! 🍀</p>")
            .attach_data(
                vec![0, 255, 1, 254],
                "Übersicht.bin",
                "application/octet-stream",
            )
            .build()
            .unwrap();

        let work = tempfile::tempdir().unwrap();
        let file = FileMailer::new(work.path()).deliver(&mail).unwrap();
        let file_bytes = tokio::fs::read(file).await.unwrap();
        let mailer = SmtpMailer::from_env_config(
            SmtpEnvConfig::new("127.0.0.1", port).with_timeout(Duration::from_secs(5)),
        )
        .unwrap();

        let (envelope, smtp_bytes) = tokio::time::timeout(Duration::from_secs(8), async {
            mailer.send(mail).await.unwrap();
            server.await.unwrap()
        })
        .await
        .expect("loopback SMTP exchange completed");

        // The local verification runner can also decode both actual artifacts
        // with Python's independent RFC-aware MIME parser.
        if let Some(path) = std::env::var_os("RF_MAIL_WIRE_FIXTURES") {
            let path = std::path::PathBuf::from(path);
            tokio::fs::write(path.join("file.eml"), &file_bytes)
                .await
                .unwrap();
            tokio::fs::write(path.join("smtp.eml"), &smtp_bytes)
                .await
                .unwrap();
        }

        assert!(envelope
            .iter()
            .any(|line| line.starts_with("MAIL FROM:<sender@example.test>")));
        for address in [
            "recipient@example.test",
            "copy@example.test",
            "blind@example.test",
        ] {
            assert!(envelope
                .iter()
                .any(|line| line.starts_with(&format!("RCPT TO:<{address}>"))));
        }

        for bytes in [&file_bytes, &smtp_bytes] {
            let eml = std::str::from_utf8(bytes).unwrap();
            assert!(eml.is_ascii());
            assert!(eml.contains("multipart/mixed"));
            assert!(eml.contains("multipart/alternative"));
            assert!(eml.contains("text/plain; charset=utf-8"));
            assert!(eml.contains("text/html; charset=utf-8"));
            assert!(eml.contains("Content-Disposition: attachment;"));
            assert!(eml
                .to_ascii_lowercase()
                .lines()
                .any(|line| line.contains("filename*") && line.contains("%c3%9cbersicht.bin")));
            assert!(eml.contains("AP8B/g=="));
            assert!(eml.contains("Reply-To: reply@example.test\r\n"));
            assert!(eml.lines().any(|line| line.starts_with("Subject: ")
                && line.to_ascii_lowercase().contains("=?utf-8?")));
            assert!(!eml.replace("\r\n", "").contains(['\n', '\r']));
        }
        assert!(std::str::from_utf8(&file_bytes)
            .unwrap()
            .contains("Bcc: blind@example.test"));
        assert!(!std::str::from_utf8(&smtp_bytes)
            .unwrap()
            .contains("blind@example.test"));
    }
}
