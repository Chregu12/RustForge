//! Options that belong to a connection pool and apply to every request it sends.

use crate::ClientError;
use p12_keystore::{KeyStore, KeyStoreEntry, Pkcs12ImportPolicy};
use reqwest::{redirect::Policy, ClientBuilder, Proxy, Url};
use rf_tls::rustls::{
    self,
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
pub use rf_tls::TlsKeyExchange;
use std::sync::Arc;
use std::time::Duration;

/// Proxy selection for a transport. Invalid URLs are reported without exposing credentials.
#[derive(Clone, Default)]
#[non_exhaustive]
pub enum ProxyMode {
    /// Use the environment and operating-system proxy configuration.
    System,
    #[default]
    Direct,
    /// Use this proxy for both HTTP and HTTPS.
    All(String),
}

/// Select the protocol versions negotiated by this connection pool.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum HttpVersion {
    #[default]
    Auto,
    Http1,
    Http2PriorKnowledge,
}

/// Reqwest transport settings. Redirects are opt-in.
/// Choose a single set of options at client construction to reuse its connections.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct TransportOptions {
    /// Connect timeout for DNS, TCP, and TLS.
    pub connect_timeout: Option<Duration>,
    /// Total read inactivity timeout, reset after each successful read.
    pub read_timeout: Option<Duration>,
    /// Maximum number of consecutive redirects. Zero disables following.
    pub max_redirects: usize,
    /// Follow cross-origin redirects. Use only with requests whose custom
    /// headers and bodies are safe to send to another origin.
    pub allow_cross_origin_redirects: bool,
    /// Use only HTTPS requests, including redirects.
    pub https_only: bool,
    /// Permit explicit plaintext HTTP requests to non-loopback addresses.
    pub allow_remote_cleartext: bool,
    pub proxy: ProxyMode,
    pub version: HttpVersion,
    pub key_exchange: TlsKeyExchange,
    /// Share an in-memory cookie jar among requests in this client.
    pub cookies: bool,
    /// Disable built-in gzip decoding.
    pub disable_gzip: bool,
    pub pool_idle_timeout: Option<Duration>,
    pub pool_max_idle_per_host: Option<usize>,
    root_certificates: Vec<CertificateDer<'static>>,
    custom_roots_only: bool,
    client_identity: Option<(Url, Arc<ClientIdentity>)>,
}

struct ClientIdentity {
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

impl TransportOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add trusted roots from PEM while leaving platform verification enabled.
    pub fn add_root_certificates_pem(&mut self, pem: &[u8]) -> Result<(), ClientError> {
        let certificates = CertificateDer::pem_slice_iter(pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ClientError::ClientConfiguration)?;
        if certificates.is_empty() {
            return Err(ClientError::ClientConfiguration);
        }
        self.root_certificates.extend(certificates);
        Ok(())
    }

    /// Trust only the CA roots explicitly added to this transport.
    pub fn use_custom_roots_only(&mut self) {
        self.custom_roots_only = true;
    }

    /// Install a PEM certificate chain and a PKCS#8 private key for one HTTPS origin.
    pub fn set_client_identity_pem(
        &mut self,
        origin: &str,
        certificate: &[u8],
        private_key: &[u8],
    ) -> Result<(), ClientError> {
        let chain = CertificateDer::pem_slice_iter(certificate)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ClientError::ClientConfiguration)?;
        let key = PrivatePkcs8KeyDer::from_pem_slice(private_key)
            .map_err(|_| ClientError::ClientConfiguration)?;
        self.set_client_identity(origin, chain, key.into())
    }

    /// Install a password-protected PKCS#12 identity for one HTTPS origin.
    pub fn set_client_identity_pkcs12(
        &mut self,
        origin: &str,
        archive: &[u8],
        password: &str,
    ) -> Result<(), ClientError> {
        let store = KeyStore::from_pkcs12(archive, password, Pkcs12ImportPolicy::default())
            .map_err(|_| ClientError::ClientConfiguration)?;
        let mut identities = store.entries().filter_map(|(_, entry)| match entry {
            KeyStoreEntry::PrivateKeyChain(chain) => Some(chain),
            _ => None,
        });
        let chain = identities.next().ok_or(ClientError::ClientConfiguration)?;
        if identities.next().is_some() {
            return Err(ClientError::ClientConfiguration);
        }
        self.set_client_identity(
            origin,
            chain
                .certs()
                .iter()
                .map(|cert| cert.as_der().to_vec().into())
                .collect(),
            PrivatePkcs8KeyDer::from(chain.key().as_der().to_vec()).into(),
        )
    }

    fn set_client_identity(
        &mut self,
        origin: &str,
        chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> Result<(), ClientError> {
        let origin = Url::parse(origin).map_err(|_| ClientError::ClientConfiguration)?;
        if chain.is_empty()
            || origin.scheme() != "https"
            || origin.host_str().is_none()
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
        {
            return Err(ClientError::ClientConfiguration);
        }
        self.client_identity = Some((origin, Arc::new(ClientIdentity { chain, key })));
        Ok(())
    }

    pub(crate) fn client_identity_origin(&self) -> Option<Url> {
        self.client_identity
            .as_ref()
            .map(|(origin, _)| origin.clone())
    }

    pub(crate) fn load_roots(&self) -> Result<rustls::RootCertStore, ClientError> {
        let mut roots = rustls::RootCertStore::empty();
        if !self.custom_roots_only {
            let native = rustls_native_certs::load_native_certs();
            roots.add_parsable_certificates(native.certs);
        }
        for certificate in &self.root_certificates {
            roots
                .add(certificate.clone())
                .map_err(|_| ClientError::ClientConfiguration)?;
        }
        Ok(roots)
    }

    pub(crate) fn apply(
        &self,
        mut builder: ClientBuilder,
        fake: bool,
        present_identity: bool,
        raw: bool,
        roots: &rustls::RootCertStore,
    ) -> Result<ClientBuilder, ClientError> {
        if self.custom_roots_only && self.root_certificates.is_empty() {
            return Err(ClientError::ClientConfiguration);
        }
        let redirect_limit = self.max_redirects;
        let allow_cross_origin_redirects = self.allow_cross_origin_redirects;
        let origin = self.client_identity_origin();
        let allow_remote = self.allow_remote_cleartext;
        let https_only = self.https_only || origin.is_some() || (raw && !allow_remote);

        let redirects = if redirect_limit == 0 {
            Policy::none()
        } else {
            Policy::custom(move |attempt| {
                let downgrade = attempt.url().scheme() != "https"
                    && attempt
                        .previous()
                        .last()
                        .is_some_and(|url| url.scheme() == "https");
                let outside_origin = origin
                    .as_ref()
                    .is_some_and(|url| url.origin() != attempt.url().origin());
                let remote_cleartext = !fake && !allow_remote && is_remote_cleartext(attempt.url());
                let crosses_origin = attempt
                    .previous()
                    .last()
                    .is_some_and(|url| url.origin() != attempt.url().origin());
                if downgrade
                    || outside_origin
                    || remote_cleartext
                    || (crosses_origin && !allow_cross_origin_redirects)
                {
                    attempt.stop()
                } else {
                    Policy::limited(redirect_limit).redirect(attempt)
                }
            })
        };
        builder = builder
            .https_only(https_only)
            .redirect(redirects)
            .referer(false);
        if let Some(timeout) = self.connect_timeout {
            builder = builder.connect_timeout(timeout);
        }
        if let Some(timeout) = self.read_timeout {
            builder = builder.read_timeout(timeout);
        }
        if let Some(timeout) = self.pool_idle_timeout {
            builder = builder.pool_idle_timeout(timeout);
        }
        if let Some(limit) = self.pool_max_idle_per_host {
            builder = builder.pool_max_idle_per_host(limit);
        }
        if self.disable_gzip {
            builder = builder.no_gzip();
        }
        if fake {
            return Ok(builder);
        }

        builder = match (
            &self.proxy,
            self.client_identity.is_some() && present_identity,
        ) {
            (ProxyMode::System, false) => builder,
            (ProxyMode::System | ProxyMode::Direct, _) => builder.no_proxy(),
            (ProxyMode::All(url), mtls) => {
                if mtls && Url::parse(url).map_or(true, |url| url.scheme() != "http") {
                    return Err(ClientError::ClientConfiguration);
                }
                builder.proxy(Proxy::all(url).map_err(|_| ClientError::ClientConfiguration)?)
            }
        };
        builder = match self.version {
            HttpVersion::Auto => builder,
            HttpVersion::Http1 => builder.http1_only(),
            HttpVersion::Http2PriorKnowledge => builder.http2_prior_knowledge(),
        };
        if self.cookies {
            builder = builder.cookie_store(true);
        }

        let tls_builder = rf_tls::client_config_builder(self.key_exchange)
            .map_err(|_| ClientError::ClientConfiguration)?
            .with_root_certificates(roots.clone());
        let mut tls = match (&self.client_identity, present_identity) {
            (Some((_, identity)), true) => tls_builder
                .with_client_auth_cert(identity.chain.clone(), identity.key.clone_key())
                .map_err(|_| ClientError::ClientConfiguration)?,
            _ => tls_builder.with_no_client_auth(),
        };
        tls.resumption = rustls::client::Resumption::disabled();
        tls.alpn_protocols = match self.version {
            HttpVersion::Auto => vec![b"h2".to_vec(), b"http/1.1".to_vec()],
            HttpVersion::Http1 => vec![b"http/1.1".to_vec()],
            HttpVersion::Http2PriorKnowledge => vec![b"h2".to_vec()],
        };
        Ok(builder.use_preconfigured_tls(tls))
    }
}

pub(crate) fn is_remote_cleartext(url: &Url) -> bool {
    url.scheme() == "http"
        && url
            .host_str()
            .is_none_or(|host| !rf_tls::is_loopback_host(host))
}
