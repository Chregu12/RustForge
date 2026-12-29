//! Email Sending for Authentication
//!
//! Handles sending authentication-related emails

use crate::AuthConfig;
use lettre::{
    message::header::ContentType,
    transport::smtp::{
        authentication::Credentials,
        client::{Certificate, CertificateStore, Tls, TlsParameters, TlsVersion},
    },
    Message, SmtpTransport, Transport,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EmailError {
    #[error("Failed to build email: {0}")]
    BuildError(#[from] lettre::error::Error),

    #[error("Failed to send email: {0}")]
    SendError(#[from] lettre::transport::smtp::Error),

    #[error("Could not configure pure ML-KEM SMTP")]
    TlsPolicy,

    #[error("Invalid email address: {0}")]
    AddressError(#[from] lettre::address::AddressError),
}

pub type EmailResult<T> = Result<T, EmailError>;

/// Email Service
#[derive(Clone)]
pub struct EmailService {
    config: AuthConfig,
    smtp_host: String,
    smtp_username: String,
    smtp_password: String,
    smtp_port: u16,
    smtp_private_roots: Option<Certificate>,
}

impl EmailService {
    pub fn new(
        config: AuthConfig,
        smtp_host: String,
        smtp_username: String,
        smtp_password: String,
    ) -> Self {
        Self {
            config,
            smtp_host,
            smtp_username,
            smtp_password,
            smtp_port: 465,
            smtp_private_roots: None,
        }
    }

    /// Send password reset email
    pub fn send_password_reset(&self, to: &str, token: &str) -> EmailResult<()> {
        let reset_url = format!(
            "{}/password/reset?token={}&email={}",
            self.config.app_url.trim_end_matches('/'),
            token,
            urlencoding::encode(to)
        );

        let body = format!(
            r#"Hello,

You are receiving this email because we received a password reset request for your account.

Click here to reset your password: {}

This password reset link will expire in {} hour(s).

If you did not request a password reset, no further action is required.

Regards,
{}"#,
            reset_url,
            self.config.password_reset_lifetime / 3600,
            self.config.app_name
        );

        self.send_email(to, "Reset Password", &body)
    }

    /// Send email verification
    pub fn send_email_verification(&self, to: &str, token: &str) -> EmailResult<()> {
        let verification_url = format!(
            "{}/email/verify/{}",
            self.config.app_url.trim_end_matches('/'),
            token
        );

        let body = format!(
            r#"Hello,

Please click the link below to verify your email address:

{}

This link will expire in {} hour(s).

If you did not create an account, no further action is required.

Regards,
{}"#,
            verification_url,
            self.config.email_verification_lifetime / 3600,
            self.config.app_name
        );

        self.send_email(to, "Verify Email Address", &body)
    }

    /// Send welcome email
    pub fn send_welcome(&self, to: &str, name: &str) -> EmailResult<()> {
        let body = format!(
            r#"Hello {},

Welcome to {}!

Your account has been created successfully.

Regards,
{}"#,
            name, self.config.app_name, self.config.app_name
        );

        self.send_email(to, &format!("Welcome to {}", self.config.app_name), &body)
    }

    /// Use an explicit port for an implicit-TLS relay.
    pub fn with_smtp_port(mut self, port: u16) -> Self {
        self.smtp_port = port;
        self
    }

    /// Trust a private CA for this relay while verifying the configured host.
    pub fn with_smtp_private_roots(mut self, pem: &[u8]) -> EmailResult<Self> {
        self.smtp_private_roots = Some(Certificate::from_pem(pem)?);
        Ok(self)
    }

    fn send_email(&self, to: &str, subject: &str, body: &str) -> EmailResult<()> {
        let email = Message::builder()
            .from(self.config.from_email.parse()?)
            .to(to.parse()?)
            .subject(subject)
            .header(ContentType::TEXT_PLAIN)
            .body(body.to_string())?;

        let creds = Credentials::new(self.smtp_username.clone(), self.smtp_password.clone());

        rf_tls::install_default_provider().map_err(|_| EmailError::TlsPolicy)?;
        let mut tls =
            TlsParameters::builder(self.smtp_host.clone()).set_min_tls_version(TlsVersion::Tlsv13);
        if let Some(roots) = &self.smtp_private_roots {
            tls = tls
                .certificate_store(CertificateStore::None)
                .add_root_certificate(roots.clone());
        }
        let mailer = SmtpTransport::builder_dangerous(&self.smtp_host)
            .port(self.smtp_port)
            .tls(Tls::Wrapper(tls.build_rustls()?))
            .credentials(creds)
            .build();

        mailer.send(&email)?;

        Ok(())
    }
}
