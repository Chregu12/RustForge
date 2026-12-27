//! Explicit DNS and credential resolvers. Constructing these rules performs no I/O.

use crate::{
    rules::EmailRule,
    validator::{Rule, RuleResult},
};
use async_trait::async_trait;
use serde_json::Value;
use std::{collections::HashMap, sync::Arc};
use url::{Host, Url};

/// The DNS mail exchange state, including an explicit RFC 7505 null MX.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailExchange {
    AcceptsMail,
    NoRecord,
    RejectsMail,
}

#[async_trait]
pub trait ValidationDns: Send + Sync {
    async fn has_address(&self, domain: &str) -> Result<bool, String>;
    async fn mail_exchange(&self, domain: &str) -> Result<MailExchange, String>;
}

/// A URL is active when its domain has an A or AAAA record. Never fetches the URL.
pub struct ActiveUrlRule {
    resolver: Arc<dyn ValidationDns>,
}

impl ActiveUrlRule {
    pub fn new(resolver: Arc<dyn ValidationDns>) -> Self {
        Self { resolver }
    }
}

#[async_trait]
impl Rule for ActiveUrlRule {
    fn name(&self) -> &str {
        "active_url"
    }

    async fn validate(&self, value: &Value, _: &HashMap<String, Value>) -> RuleResult {
        let url = value
            .as_str()
            .and_then(|value| Url::parse(value).ok())
            .ok_or_else(|| self.message())?;
        let Some(Host::Domain(domain)) = url.host() else {
            return Err(self.message());
        };
        let domain = absolute_domain(domain).ok_or_else(|| self.message())?;
        if self.resolver.has_address(&domain).await == Ok(true) {
            Ok(())
        } else {
            Err(self.message())
        }
    }

    async fn validate_field(
        &self,
        _: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        match value {
            Some(value) => self.validate(value, data).await,
            None => Ok(()),
        }
    }

    fn message(&self) -> String {
        "The URL domain could not be validated".to_owned()
    }
}

/// Validate email syntax and check whether DNS advertises mail service.
pub struct DnsEmailRule {
    resolver: Arc<dyn ValidationDns>,
    allow_address_fallback: bool,
}

impl DnsEmailRule {
    pub fn new(resolver: Arc<dyn ValidationDns>) -> Self {
        Self {
            resolver,
            allow_address_fallback: true,
        }
    }

    pub fn require_mx(mut self) -> Self {
        self.allow_address_fallback = false;
        self
    }
}

#[async_trait]
impl Rule for DnsEmailRule {
    fn name(&self) -> &str {
        "email"
    }

    async fn validate(&self, value: &Value, data: &HashMap<String, Value>) -> RuleResult {
        EmailRule.validate(value, data).await?;
        let domain = value
            .as_str()
            .and_then(|text| text.rsplit_once('@'))
            .and_then(|(_, domain)| absolute_domain(domain))
            .ok_or_else(|| self.message())?;
        let valid = match self.resolver.mail_exchange(&domain).await {
            Ok(MailExchange::AcceptsMail) => true,
            Ok(MailExchange::NoRecord) if self.allow_address_fallback => {
                self.resolver.has_address(&domain).await == Ok(true)
            }
            _ => false,
        };
        valid.then_some(()).ok_or_else(|| self.message())
    }

    async fn validate_field(
        &self,
        _: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        match value {
            Some(value) => self.validate(value, data).await,
            None => Ok(()),
        }
    }

    fn message(&self) -> String {
        "The email domain could not be validated".to_owned()
    }
}

fn absolute_domain(domain: &str) -> Option<String> {
    let Host::Domain(domain) = Host::parse(domain).ok()? else {
        return None;
    };
    let domain = domain.strip_suffix('.').unwrap_or(&domain);
    (domain.len() <= 253
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        }))
    .then(|| format!("{domain}."))
}

/// Implement this using the authenticated principal's existing password verifier.
/// Bind the principal in trusted request context before adding this rule.
#[async_trait]
pub trait CurrentCredential: Send + Sync {
    async fn verify(&self, candidate: &str) -> Result<bool, String>;
}

pub struct CurrentPasswordRule {
    credential: Arc<dyn CurrentCredential>,
}

impl CurrentPasswordRule {
    pub fn new(credential: Arc<dyn CurrentCredential>) -> Self {
        Self { credential }
    }
}

#[async_trait]
impl Rule for CurrentPasswordRule {
    fn name(&self) -> &str {
        "current_password"
    }

    async fn validate(&self, value: &Value, _: &HashMap<String, Value>) -> RuleResult {
        if let Some(candidate) = value.as_str().filter(|candidate| !candidate.is_empty()) {
            if self.credential.verify(candidate).await == Ok(true) {
                return Ok(());
            }
        }
        Err(self.message())
    }

    fn message(&self) -> String {
        "The current password could not be verified".to_owned()
    }

    fn runs_in_precognition(&self) -> bool {
        false
    }
}

/// Hickory DNS adapter for an explicitly configured local DNS service.
/// Applications with approved remote DNS transports can implement `ValidationDns`.
#[cfg(feature = "dns")]
pub struct LoopbackValidationDns(hickory_resolver::TokioResolver);

#[cfg(feature = "dns")]
impl LoopbackValidationDns {
    pub fn new(endpoint: std::net::SocketAddr) -> Result<Self, String> {
        use hickory_resolver::{
            config::{NameServerConfig, ResolveHosts, ResolverConfig},
            net::runtime::TokioRuntimeProvider,
            Resolver,
        };
        if !endpoint.ip().is_loopback() || endpoint.port() == 0 {
            return Err("DNS fixture endpoint must be a loopback IP and port".to_owned());
        }
        let mut server = NameServerConfig::udp_and_tcp(endpoint.ip());
        for connection in &mut server.connections {
            connection.port = endpoint.port();
        }
        let config = ResolverConfig::from_name_servers(vec![server]);
        let mut builder = Resolver::builder_with_config(config, TokioRuntimeProvider::default());
        let options = builder.options_mut();
        options.timeout = std::time::Duration::from_secs(2);
        options.attempts = 1;
        options.use_hosts_file = ResolveHosts::Never;
        builder.build().map(Self).map_err(|error| error.to_string())
    }
}

#[cfg(feature = "dns")]
#[async_trait]
impl ValidationDns for LoopbackValidationDns {
    async fn has_address(&self, domain: &str) -> Result<bool, String> {
        self.0
            .lookup_ip(domain)
            .await
            .map(|answers| answers.iter().next().is_some())
            .map_err(|error| error.to_string())
    }

    async fn mail_exchange(&self, domain: &str) -> Result<MailExchange, String> {
        use hickory_proto::rr::RData;
        let lookup = match self.0.mx_lookup(domain).await {
            Ok(answers) => answers,
            Err(error) if error.is_no_records_found() => return Ok(MailExchange::NoRecord),
            Err(error) => return Err(error.to_string()),
        };
        let mut null = false;
        for record in lookup.answers() {
            if let RData::MX(mx) = &record.data {
                if !mx.exchange.is_root() {
                    return Ok(MailExchange::AcceptsMail);
                }
                null = true;
            }
        }
        Ok(if null {
            MailExchange::RejectsMail
        } else {
            MailExchange::NoRecord
        })
    }
}
