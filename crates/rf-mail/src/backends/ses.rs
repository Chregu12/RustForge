//! AWS SES (Simple Email Service) backend
//!
//! Enterprise-grade email service with AWS integration.
//!
//! # Features
//! - High deliverability
//! - Configuration sets
//! - Email templates
//! - Reputation dashboard
//! - Bounce/complaint handling
//! - IAM integration
//!
//! # Configuration
//!
//! ```toml
//! [mail.ses]
//! region = "us-east-1"
//! access_key_id = "your-access-key"
//! secret_access_key = "your-secret-key"
//! configuration_set = "my-config-set"
//! ```
//!
//! # Usage
//!
//! ```no_run
//! use rf_mail::{SesMailer, SesConfig, Mailer, MailBuilder, Address};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let config = SesConfig {
//!     region: "us-east-1".to_string(),
//!     access_key_id: "your-access-key".to_string(),
//!     secret_access_key: "your-secret-key".to_string(),
//!     ..Default::default()
//! };
//!
//! let mailer = SesMailer::new(config);
//!
//! let mail = MailBuilder::new()
//!     .from(Address::new("sender@example.com"))
//!     .to(Address::new("recipient@example.com"))
//!     .subject("Test Email")
//!     .text("Hello from AWS SES!")
//!     .build()?;
//!
//! mailer.send(mail).await?;
//! # Ok(())
//! # }
//! ```

use crate::{
    error::{MailError, MailResult},
    Mail, Mailer,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// AWS SES mailer configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SesConfig {
    /// AWS region (e.g., "us-east-1", "eu-west-1")
    pub region: String,

    /// AWS access key ID
    pub access_key_id: String,

    /// AWS secret access key
    pub secret_access_key: String,

    /// Optional session token (for temporary credentials)
    pub session_token: Option<String>,

    /// Configuration set name
    pub configuration_set: Option<String>,

    /// Tags for categorizing emails
    #[serde(default)]
    pub tags: HashMap<String, String>,

    /// Use raw email format (allows more control)
    #[serde(default)]
    pub use_raw: bool,
}

impl Default for SesConfig {
    fn default() -> Self {
        Self {
            region: "us-east-1".to_string(),
            access_key_id: String::new(),
            secret_access_key: String::new(),
            session_token: None,
            configuration_set: None,
            tags: HashMap::new(),
            use_raw: false,
        }
    }
}

/// AWS SES email backend
pub struct SesMailer {
    config: SesConfig,
    client: reqwest::Client,
}

impl SesMailer {
    /// Create a new SES mailer
    pub fn new(config: SesConfig) -> Self {
        let client = rf_tls::http_client_builder()
            .expect("initialize mail HTTPS policy")
            .https_only(true)
            .no_proxy()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("initialize mail HTTPS transport");
        Self { config, client }
    }

    /// Get SES endpoint URL
    fn endpoint_url(&self) -> String {
        format!("https://email.{}.amazonaws.com", self.config.region)
    }

    /// Send using AWS SES API (SendEmail action)
    async fn send_via_api(&self, mail: &Mail) -> MailResult<SesResponse> {
        let from = &mail.from;

        if from.email.is_empty() {
            return Err(MailError::InvalidMessage(
                "Missing 'from' address".to_string(),
            ));
        }

        let mut params = self.form_params(mail)?;
        params.insert("Version".into(), "2010-12-01".into());
        if let Some(config_set) = &self.config.configuration_set {
            params.insert("ConfigurationSetName".into(), config_set.clone());
        }
        for (i, (key, value)) in self.config.tags.iter().enumerate() {
            params.insert(format!("Tags.member.{}.Name", i + 1), key.clone());
            params.insert(format!("Tags.member.{}.Value", i + 1), value.clone());
        }
        let body = params
            .iter()
            .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        let request =
            self.signed_request(&self.endpoint_url(), &body, std::time::SystemTime::now())?;
        let response = self
            .client
            .execute(request)
            .await
            .map_err(|_| MailError::SendFailed("SES request failed".into()))?;
        self.parse_response(&super::read_api_response("AWS SES", response).await?)
    }

    fn form_params(&self, mail: &Mail) -> MailResult<HashMap<String, String>> {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let from = &mail.from;
        if self.config.use_raw {
            let message = crate::mime::render(mail, false)?;
            let mut raw = HashMap::from([
                ("Action".into(), "SendRawEmail".into()),
                (
                    "RawMessage.Data".into(),
                    STANDARD.encode(message.formatted()),
                ),
            ]);
            for (index, address) in mail.to.iter().chain(&mail.cc).chain(&mail.bcc).enumerate() {
                raw.insert(
                    format!("Destinations.member.{}", index + 1),
                    address.email.clone(),
                );
            }
            return Ok(raw);
        }

        // Build form data for AWS SES
        let mut params: HashMap<String, String> = HashMap::new();

        params.insert("Action".to_string(), "SendEmail".to_string());

        // From address
        let from_address = if let Some(name) = &from.name {
            format!("{} <{}>", name, from.email)
        } else {
            from.email.clone()
        };
        params.insert("Source".to_string(), from_address);

        // To addresses
        for (i, to) in mail.to.iter().enumerate() {
            params.insert(
                format!("Destination.ToAddresses.member.{}", i + 1),
                to.email.clone(),
            );
        }

        // CC addresses
        for (i, cc) in mail.cc.iter().enumerate() {
            params.insert(
                format!("Destination.CcAddresses.member.{}", i + 1),
                cc.email.clone(),
            );
        }

        // BCC addresses
        for (i, bcc) in mail.bcc.iter().enumerate() {
            params.insert(
                format!("Destination.BccAddresses.member.{}", i + 1),
                bcc.email.clone(),
            );
        }

        // Reply-to
        if let Some(reply_to) = &mail.reply_to {
            params.insert(
                "ReplyToAddresses.member.1".to_string(),
                reply_to.email.clone(),
            );
        }

        // Subject
        params.insert("Message.Subject.Data".to_string(), mail.subject.clone());
        params.insert("Message.Subject.Charset".to_string(), "UTF-8".to_string());

        // Body content
        match &mail.body {
            crate::MailBody::Text(text) => {
                params.insert("Message.Body.Text.Data".to_string(), text.clone());
                params.insert("Message.Body.Text.Charset".to_string(), "UTF-8".to_string());
            }
            crate::MailBody::Html(html) => {
                params.insert("Message.Body.Html.Data".to_string(), html.clone());
                params.insert("Message.Body.Html.Charset".to_string(), "UTF-8".to_string());
            }
            crate::MailBody::Both { text, html } => {
                params.insert("Message.Body.Text.Data".to_string(), text.clone());
                params.insert("Message.Body.Text.Charset".to_string(), "UTF-8".to_string());
                params.insert("Message.Body.Html.Data".to_string(), html.clone());
                params.insert("Message.Body.Html.Charset".to_string(), "UTF-8".to_string());
            }
        }

        Ok(params)
    }

    fn signed_request(
        &self,
        endpoint: &str,
        body: &str,
        time: std::time::SystemTime,
    ) -> MailResult<reqwest::Request> {
        use aws_credential_types::Credentials;
        use aws_sigv4::{
            http_request::{sign, SignableBody, SignableRequest, SigningSettings},
            sign::v4,
        };

        let region = &self.config.region;
        if region.is_empty()
            || region.len() > 32
            || !region
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            || self.config.access_key_id.is_empty()
            || self.config.secret_access_key.is_empty()
        {
            return Err(MailError::ConfigError(
                "Invalid SES region or credentials".into(),
            ));
        }
        let invalid = || MailError::SendFailed("Could not sign SES request".into());
        let identity = Credentials::new(
            &self.config.access_key_id,
            &self.config.secret_access_key,
            self.config.session_token.clone(),
            None,
            "rustforge-ses",
        )
        .into();
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(region)
            .name("ses")
            .time(time)
            .settings(SigningSettings::default())
            .build()
            .map_err(|_| invalid())?
            .into();
        const CONTENT_TYPE: &str = "application/x-www-form-urlencoded";
        let input = SignableRequest::new(
            "POST",
            endpoint,
            [("content-type", CONTENT_TYPE)].into_iter(),
            SignableBody::Bytes(body.as_bytes()),
        )
        .map_err(|_| invalid())?;
        let (instructions, _) = sign(input, &params).map_err(|_| invalid())?.into_parts();
        let mut request = self
            .client
            .post(endpoint)
            .header("content-type", CONTENT_TYPE)
            .body(body.to_owned());
        for (name, value) in instructions.headers() {
            let mut value = reqwest::header::HeaderValue::from_str(value).map_err(|_| invalid())?;
            value.set_sensitive(matches!(name, "authorization" | "x-amz-security-token"));
            request = request.header(name, value);
        }
        request.build().map_err(|_| invalid())
    }

    /// Parse SES XML response
    fn parse_response(&self, xml: &str) -> MailResult<SesResponse> {
        // Simple XML parsing (in production use quick-xml or similar)
        if xml.contains("<MessageId>") {
            let message_id = xml
                .split("<MessageId>")
                .nth(1)
                .and_then(|s| s.split("</MessageId>").next())
                .unwrap_or("")
                .to_string();

            Ok(SesResponse { message_id })
        } else {
            Err(MailError::SendFailed(
                "Failed to parse SES response".to_string(),
            ))
        }
    }
}

#[async_trait]
impl Mailer for SesMailer {
    async fn send(&self, mail: Mail) -> MailResult<()> {
        // Check for attachments - SES SendEmail doesn't support attachments
        // Must use SendRawEmail for attachments
        if !mail.attachments.is_empty() && !self.config.use_raw {
            return Err(MailError::SendFailed(
                "SES SendEmail does not support attachments. Use use_raw=true for attachments"
                    .to_string(),
            ));
        }

        let response = self.send_via_api(&mail).await?;

        tracing::info!(
            "Email sent via AWS SES - MessageID: {}",
            response.message_id
        );

        Ok(())
    }
}

/// AWS SES API response
#[derive(Debug)]
pub struct SesResponse {
    /// SES message ID
    pub message_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Address, MailBuilder};

    #[test]
    fn test_ses_config() {
        let mut tags = HashMap::new();
        tags.insert("campaign".to_string(), "welcome".to_string());

        let config = SesConfig {
            region: "eu-west-1".to_string(),
            access_key_id: "test-key".to_string(),
            secret_access_key: "test-secret".to_string(),
            session_token: Some("test-token".to_string()),
            configuration_set: Some("my-config".to_string()),
            tags,
            use_raw: true,
        };

        assert_eq!(config.region, "eu-west-1");
        assert_eq!(config.access_key_id, "test-key");
        assert_eq!(config.secret_access_key, "test-secret");
        assert_eq!(config.session_token, Some("test-token".to_string()));
        assert_eq!(config.configuration_set, Some("my-config".to_string()));
        assert!(config.use_raw);
    }

    #[test]
    fn test_ses_endpoint() {
        let config = SesConfig {
            region: "us-west-2".to_string(),
            ..Default::default()
        };

        let mailer = SesMailer::new(config);
        assert_eq!(
            mailer.endpoint_url(),
            "https://email.us-west-2.amazonaws.com"
        );
    }

    #[test]
    fn test_ses_mailer_creation() {
        let config = SesConfig {
            region: "us-east-1".to_string(),
            access_key_id: "test-key".to_string(),
            secret_access_key: "test-secret".to_string(),
            ..Default::default()
        };

        let mailer = SesMailer::new(config);
        assert_eq!(mailer.config.region, "us-east-1");
        assert_eq!(mailer.config.access_key_id, "test-key");
    }

    #[tokio::test]
    async fn test_build_mail() {
        let mail = MailBuilder::new()
            .from(Address::new("sender@example.com"))
            .to(Address::new("recipient@example.com"))
            .subject("Test")
            .text("Body")
            .build()
            .unwrap();

        assert_eq!(mail.subject, "Test");
        assert_eq!(mail.to.len(), 1);
    }
}

#[cfg(test)]
mod wire_contract {
    use super::*;
    use crate::{Address, MailBuilder};
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn ses_signs_the_payload_and_session_token_and_keeps_bcc_in_the_envelope() {
        let mailer = SesMailer::new(SesConfig {
            access_key_id: "fixture-key".into(),
            secret_access_key: "fixture-secret".into(),
            session_token: Some("fixture-token".into()),
            use_raw: true,
            ..SesConfig::default()
        });
        let email = MailBuilder::new()
            .from(Address::new("sender@example.test"))
            .to("visible@example.test")
            .bcc("hidden@example.test")
            .subject("Fixture")
            .text("mail")
            .attach_data(vec![1, 2, 3], "part.bin", "application/octet-stream")
            .build()
            .unwrap();
        let params = mailer.form_params(&email).unwrap();
        assert_eq!(params["Action"], "SendRawEmail");
        assert_eq!(params["Destinations.member.2"], "hidden@example.test");
        let mime = String::from_utf8(STANDARD.decode(&params["RawMessage.Data"]).unwrap()).unwrap();
        assert!(mime.contains("part.bin"));
        assert!(!mime.contains("hidden@example.test"));

        let endpoint = mailer.endpoint_url();
        let time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let first = mailer
            .signed_request(&endpoint, "Action=SendEmail&Source=first", time)
            .unwrap();
        let second = mailer
            .signed_request(&endpoint, "Action=SendEmail&Source=second", time)
            .unwrap();
        let headers = first.headers();
        assert_eq!(headers["x-amz-date"], "20231114T221320Z");
        assert_eq!(headers["x-amz-security-token"], "fixture-token");
        assert!(headers["authorization"].is_sensitive());
        assert!(headers["x-amz-security-token"].is_sensitive());
        assert_ne!(headers["authorization"], second.headers()["authorization"]);
    }
}
