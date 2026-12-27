//! Signature verification and normalization for SES notifications delivered by SNS.

use super::{
    mailbox, BounceDisposition, BounceError, BounceEvent, BounceKind, BounceStore, FUTURE_SKEW_SECS,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use rf_tls::rustls::{
    pki_types::{pem::PemObject, CertificateDer, ServerName, UnixTime},
    RootCertStore,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const MAX_ENVELOPE: usize = 1024 * 1024;
const MAX_CERTIFICATES: usize = 32 * 1024;
const CACHE_SIZE: usize = 8;
const CACHE_AGE: Duration = Duration::from_secs(3600);

/// An SNS-delivered SES event endpoint scoped to a single trusted SNS topic.
pub struct SesBounceHandler {
    topic: String,
    aws_host: String,
    max_age: Duration,
    store: Arc<dyn BounceStore>,
    certificates: CertificateSource,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SesBounceReport {
    pub recorded: usize,
    pub duplicate: usize,
    pub ignored: usize,
}

impl SesBounceHandler {
    /// Fetch signing certificates from the regional SNS host using verified
    /// TLS 1.3 with pure ML-KEM. SNS must be configured for SignatureVersion 2.
    pub fn new(
        topic: impl Into<String>,
        max_age: Duration,
        store: Arc<dyn BounceStore>,
    ) -> Result<Self, BounceError> {
        Self::build(topic.into(), max_age, store, None, rf_tls::webpki_roots())
    }

    /// Fetch the public signing-certificate chain from a configured HTTPS
    /// origin. It must serve the regional SNS certificate filename at its root.
    /// The chain still needs to be valid for the regional Amazon SNS hostname.
    /// A private transport CA can be supplied for the mirror itself.
    pub fn with_certificate_mirror(
        topic: impl Into<String>,
        max_age: Duration,
        store: Arc<dyn BounceStore>,
        mirror: &str,
        transport_ca_pem: Option<&[u8]>,
    ) -> Result<Self, BounceError> {
        let mirror = reqwest::Url::parse(mirror).map_err(|_| BounceError::Configuration)?;
        if mirror.scheme() != "https"
            || mirror.host_str().is_none()
            || !mirror.username().is_empty()
            || mirror.password().is_some()
            || mirror.query().is_some()
            || mirror.fragment().is_some()
            || mirror.path() != "/"
        {
            return Err(BounceError::Configuration);
        }
        let roots = match transport_ca_pem {
            Some(pem) => rf_tls::roots_from_pem(pem).map_err(|_| BounceError::Configuration)?,
            None => rf_tls::webpki_roots(),
        };
        Self::build(topic.into(), max_age, store, Some(mirror), roots)
    }

    fn build(
        topic: String,
        max_age: Duration,
        store: Arc<dyn BounceStore>,
        mirror: Option<reqwest::Url>,
        transport_roots: RootCertStore,
    ) -> Result<Self, BounceError> {
        let aws_host = regional_host(&topic).ok_or(BounceError::Configuration)?;
        if max_age.is_zero() || max_age.as_secs() > i64::MAX as u64 {
            return Err(BounceError::Configuration);
        }
        let client = rf_tls::http_client_builder_with_roots(transport_roots)
            .map_err(|_| BounceError::Configuration)?
            .https_only(true)
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| BounceError::Configuration)?;
        Ok(Self {
            topic,
            aws_host,
            max_age,
            store,
            certificates: CertificateSource {
                client,
                mirror,
                signing_roots: rf_tls::webpki_roots(),
                cache: Mutex::new(BTreeMap::new()),
            },
        })
    }

    /// Verify the SNS JSON envelope before interpreting its embedded SES message.
    /// Verified subscription control messages are acknowledged without making an
    /// outbound request to their confirmation URLs.
    pub async fn handle(&self, body: &[u8]) -> Result<SesBounceReport, BounceError> {
        if body.len() > MAX_ENVELOPE {
            return Err(BounceError::InvalidPayload);
        }
        let envelope: Envelope<'_> =
            serde_json::from_slice(body).map_err(|_| BounceError::InvalidPayload)?;
        if envelope.topic_arn != self.topic || envelope.signature_version != "2" {
            return Err(BounceError::Authentication);
        }
        let message_id =
            uuid::Uuid::parse_str(&envelope.message_id).map_err(|_| BounceError::InvalidPayload)?;
        let timestamp = parse_timestamp(&envelope.timestamp)?;
        let age = chrono::Utc::now()
            .timestamp()
            .saturating_sub(timestamp.timestamp());
        if age < -FUTURE_SKEW_SECS || age > self.max_age.as_secs() as i64 {
            return Err(BounceError::Timestamp);
        }
        let canonical = envelope.canonical()?;
        let signature = STANDARD
            .decode(&*envelope.signature)
            .ok()
            .filter(|value| (256..=1024).contains(&value.len()))
            .ok_or(BounceError::Authentication)?;
        self.certificates
            .verify(
                &self.aws_host,
                &envelope.signing_cert_url,
                canonical.as_bytes(),
                &signature,
            )
            .await?;

        if envelope.message_type != "Notification" {
            return Ok(SesBounceReport {
                ignored: 1,
                ..SesBounceReport::default()
            });
        }
        let events = self.normalize(&envelope.message)?;
        let mut report = SesBounceReport::default();
        if events.is_empty() {
            report.ignored = 1;
        }
        for event in events.into_values() {
            let receipt = digest(&(&self.topic, message_id, &event.recipient))?;
            let payload = digest(&event)?;
            match self.store.record(&receipt, &payload, Some(&event)).await? {
                BounceDisposition::Recorded => report.recorded += 1,
                BounceDisposition::Duplicate => report.duplicate += 1,
                BounceDisposition::Ignored => report.ignored += 1,
            }
        }
        Ok(report)
    }

    fn normalize(&self, message: &str) -> Result<BTreeMap<String, BounceEvent>, BounceError> {
        let event: SesEvent =
            serde_json::from_str(message).map_err(|_| BounceError::InvalidPayload)?;
        let (kind, reason, feedback_id, timestamp, recipients) = match event.event_type.as_str() {
            "Bounce" => {
                let bounce = event.bounce.ok_or(BounceError::InvalidPayload)?;
                let (kind, reason) = match bounce.bounce_type.as_str() {
                    "Permanent"
                        if bounce.bounce_sub_type.as_deref() == Some("UnsubscribedRecipient") =>
                    {
                        (BounceKind::Permanent, "ses-unsubscribed")
                    }
                    "Permanent" => (BounceKind::Permanent, "bounce"),
                    _ => (BounceKind::Temporary, "ses-soft-bounce"),
                };
                (
                    kind,
                    reason,
                    bounce.feedback_id,
                    bounce.timestamp,
                    bounce.bounced_recipients,
                )
            }
            "Complaint" => {
                let complaint = event.complaint.ok_or(BounceError::InvalidPayload)?;
                if matches!(
                    complaint.complaint_feedback_type.as_deref(),
                    Some("not-spam" | "auth-failure")
                ) {
                    return Ok(BTreeMap::new());
                }
                (
                    BounceKind::Complaint,
                    "complaint",
                    complaint.feedback_id,
                    complaint.timestamp,
                    complaint.complained_recipients,
                )
            }
            _ => return Ok(BTreeMap::new()),
        };
        if !valid_identifier(&feedback_id)
            || !valid_identifier(&event.mail.message_id)
            || recipients.is_empty()
        {
            return Err(BounceError::InvalidPayload);
        }
        let timestamp = parse_timestamp(&timestamp)?;
        let timestamp =
            timestamp.timestamp() as f64 + f64::from(timestamp.timestamp_subsec_nanos()) / 1e9;
        let mut events = BTreeMap::new();
        for record in recipients {
            let recipient = mailbox(&record.email_address).ok_or(BounceError::InvalidPayload)?;
            let smtp_code = record
                .status
                .as_deref()
                .and_then(|status| status.parse::<u16>().ok())
                .filter(|status| (400..600).contains(status));
            let id = format!("ses:{}", digest(&(&self.topic, &feedback_id, &recipient))?);
            events
                .entry(recipient.clone())
                .or_insert_with(|| BounceEvent {
                    id,
                    timestamp,
                    recipient,
                    kind,
                    message_id: Some(event.mail.message_id.clone()),
                    smtp_code,
                    reason: Some(reason.into()),
                });
        }
        Ok(events)
    }
}

impl BounceError {
    /// SNS retries HTTP 429 and server errors. Invalid messages receive 4xx.
    pub fn sns_status(&self) -> u16 {
        match self {
            Self::Storage | Self::Configuration => 503,
            Self::Authentication => 403,
            Self::ReplayedToken => 409,
            Self::Timestamp | Self::InvalidPayload => 400,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Envelope<'a> {
    #[serde(rename = "Type")]
    message_type: std::borrow::Cow<'a, str>,
    #[serde(borrow)]
    message: std::borrow::Cow<'a, str>,
    message_id: std::borrow::Cow<'a, str>,
    subject: Option<std::borrow::Cow<'a, str>>,
    timestamp: std::borrow::Cow<'a, str>,
    topic_arn: std::borrow::Cow<'a, str>,
    #[serde(rename = "SigningCertURL")]
    signing_cert_url: std::borrow::Cow<'a, str>,
    signature_version: std::borrow::Cow<'a, str>,
    signature: std::borrow::Cow<'a, str>,
    #[serde(rename = "SubscribeURL")]
    subscribe_url: Option<std::borrow::Cow<'a, str>>,
    token: Option<std::borrow::Cow<'a, str>>,
}

impl Envelope<'_> {
    fn canonical(&self) -> Result<String, BounceError> {
        let mut out = String::new();
        let mut field = |name: &str, value: &str| {
            out.push_str(name);
            out.push('\n');
            out.push_str(value);
            out.push('\n');
        };
        field("Message", &self.message);
        field("MessageId", &self.message_id);
        match self.message_type.as_ref() {
            "Notification" => {
                if let Some(subject) = &self.subject {
                    field("Subject", subject);
                }
                field("Timestamp", &self.timestamp);
            }
            "SubscriptionConfirmation" | "UnsubscribeConfirmation" => {
                field(
                    "SubscribeURL",
                    self.subscribe_url
                        .as_deref()
                        .ok_or(BounceError::InvalidPayload)?,
                );
                field("Timestamp", &self.timestamp);
                field(
                    "Token",
                    self.token.as_deref().ok_or(BounceError::InvalidPayload)?,
                );
            }
            _ => return Err(BounceError::InvalidPayload),
        }
        field("TopicArn", &self.topic_arn);
        field("Type", &self.message_type);
        Ok(out)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SesEvent {
    #[serde(alias = "notificationType")]
    event_type: String,
    mail: SesMail,
    bounce: Option<SesBounce>,
    complaint: Option<SesComplaint>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SesMail {
    message_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SesBounce {
    bounce_type: String,
    bounce_sub_type: Option<String>,
    feedback_id: String,
    timestamp: String,
    bounced_recipients: Vec<Recipient>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SesComplaint {
    complaint_feedback_type: Option<String>,
    feedback_id: String,
    timestamp: String,
    complained_recipients: Vec<Recipient>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recipient {
    email_address: String,
    status: Option<String>,
}

type CertificateChain = Vec<CertificateDer<'static>>;

struct CertificateSource {
    client: reqwest::Client,
    mirror: Option<reqwest::Url>,
    signing_roots: RootCertStore,
    cache: Mutex<BTreeMap<String, (Instant, CertificateChain)>>,
}

impl CertificateSource {
    async fn verify(
        &self,
        aws_host: &str,
        signing_url: &str,
        canonical: &[u8],
        signature: &[u8],
    ) -> Result<(), BounceError> {
        let url = certificate_url(aws_host, signing_url)?;
        let path = url.path().to_owned();
        let mut cache = self.cache.lock().await;
        cache.retain(|_, (inserted, _)| inserted.elapsed() < CACHE_AGE);
        if let Some((_, chain)) = cache.get(&path) {
            return self.verify_chain_signature(aws_host, chain, canonical, signature);
        }

        let download_url = self.mirror.as_ref().map_or_else(
            || url.clone(),
            |mirror| {
                let mut url = mirror.clone();
                url.set_path(&path);
                url
            },
        );
        let mut response = self
            .client
            .get(download_url)
            .send()
            .await
            .map_err(|_| BounceError::Storage)?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(BounceError::Authentication);
        }
        if !response.status().is_success() {
            return Err(BounceError::Storage);
        }
        let mut pem = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| BounceError::Storage)? {
            if chunk.len() > MAX_CERTIFICATES - pem.len() {
                return Err(BounceError::Authentication);
            }
            pem.extend_from_slice(&chunk);
        }
        let chain = CertificateDer::pem_slice_iter(&pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| BounceError::Authentication)?;
        self.verify_chain_signature(aws_host, &chain, canonical, signature)?;
        if cache.len() >= CACHE_SIZE {
            if let Some(key) = cache
                .iter()
                .min_by_key(|(_, (added, _))| added)
                .map(|(key, _)| key.clone())
            {
                cache.remove(&key);
            }
        }
        cache.insert(path, (Instant::now(), chain));
        Ok(())
    }

    fn verify_chain_signature(
        &self,
        aws_host: &str,
        chain: &[CertificateDer<'_>],
        canonical: &[u8],
        signature: &[u8],
    ) -> Result<(), BounceError> {
        let (leaf, intermediates) = chain.split_first().ok_or(BounceError::Authentication)?;
        let certificate =
            sns_webpki::EndEntityCert::try_from(leaf).map_err(|_| BounceError::Authentication)?;
        let name = ServerName::try_from(aws_host).map_err(|_| BounceError::Configuration)?;
        certificate
            .verify_is_valid_for_subject_name(&name)
            .map_err(|_| BounceError::Authentication)?;
        certificate
            .verify_for_usage(
                rf_tls::pure_crypto_provider(rf_tls::TlsKeyExchange::default())
                    .signature_verification_algorithms
                    .all,
                &self.signing_roots.roots,
                intermediates,
                UnixTime::now(),
                sns_webpki::KeyUsage::server_auth(),
                None,
                None,
            )
            .map_err(|_| BounceError::Authentication)?;
        certificate
            .verify_signature(
                sns_webpki::aws_lc_rs::RSA_PKCS1_2048_8192_SHA256,
                canonical,
                signature,
            )
            .map_err(|_| BounceError::Authentication)
    }
}

fn certificate_url(host: &str, signing_url: &str) -> Result<reqwest::Url, BounceError> {
    if signing_url.len() > 256 {
        return Err(BounceError::Authentication);
    }
    let url = reqwest::Url::parse(signing_url).map_err(|_| BounceError::Authentication)?;
    let serial = url
        .path()
        .strip_prefix("/SimpleNotificationService-")
        .and_then(|path| path.strip_suffix(".pem"))
        .ok_or(BounceError::Authentication)?;
    if serial.is_empty()
        || !serial.bytes().all(|byte| byte.is_ascii_hexdigit())
        || signing_url != format!("https://{host}{}", url.path())
    {
        return Err(BounceError::Authentication);
    }
    Ok(url)
}

fn regional_host(topic: &str) -> Option<String> {
    let parts: Vec<_> = topic.split(':').collect();
    let ["arn", partition, "sns", region, account, name] = parts.as_slice() else {
        return None;
    };
    let suffix = match *partition {
        "aws" | "aws-us-gov" => "amazonaws.com",
        "aws-cn" => "amazonaws.com.cn",
        _ => return None,
    };
    if region.is_empty()
        || region.len() > 32
        || region.starts_with('-')
        || region.ends_with('-')
        || !region
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        || account.len() != 12
        || !account.bytes().all(|byte| byte.is_ascii_digit())
        || name.is_empty()
        || name.len() > 256
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    Some(format!("sns.{region}.{suffix}"))
}

fn parse_timestamp(value: &str) -> Result<chrono::DateTime<chrono::FixedOffset>, BounceError> {
    chrono::DateTime::parse_from_rfc3339(value).map_err(|_| BounceError::InvalidPayload)
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 512 && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn digest(value: &impl serde::Serialize) -> Result<String, BounceError> {
    let bytes = serde_json::to_vec(value).map_err(|_| BounceError::InvalidPayload)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

#[cfg(all(test, feature = "bounce-sql"))]
mod tests;
