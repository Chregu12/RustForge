//! TLS 1.3 with a single, pure ML-KEM key agreement group.
//!
//! Certificate validation still uses rustls and WebPKI. The selected key
//! agreement does not change the signature algorithms of the peer certificates.

#[cfg(feature = "server")]
mod https;
mod kem;
#[cfg(feature = "server")]
pub use https::Https;

pub use kem::{decapsulate, encapsulate, DecapsulationKey, Encapsulation, SharedSecret};
pub use rustls;
use rustls::crypto::{aws_lc_rs, CryptoProvider};
use rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    ClientConfig, ConfigBuilder, RootCertStore, ServerConfig, WantsVerifier,
};
use std::path::Path;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum TlsKeyExchange {
    #[default]
    PureMlKem768,
    PureMlKem1024,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("could not configure TLS 1.3")]
    Tls(#[from] rustls::Error),
    #[error("another rustls crypto provider is already installed")]
    ProviderAlreadyInstalled,
    #[error("invalid private TLS trust roots")]
    InvalidRoots,
    #[error("invalid endpoint or disallowed plaintext transport")]
    InvalidEndpoint,
    #[error("could not read PEM certificates or key")]
    Pem(#[from] rustls::pki_types::pem::Error),
    #[error("ML-KEM operation failed")]
    Kem,
    #[cfg(feature = "reqwest")]
    #[error("could not configure the HTTP transport")]
    Http(#[source] reqwest::Error),
}

/// A provider with only the requested pure ML-KEM key agreement group.
pub fn pure_crypto_provider(policy: TlsKeyExchange) -> CryptoProvider {
    let mut provider = aws_lc_rs::default_provider();
    provider
        .cipher_suites
        .retain(|suite| suite.version() == &rustls::version::TLS13);
    provider.kx_groups = vec![match policy {
        TlsKeyExchange::PureMlKem768 => aws_lc_rs::kx_group::MLKEM768,
        TlsKeyExchange::PureMlKem1024 => aws_lc_rs::kx_group::MLKEM1024,
    }];
    provider
}

/// Install the default pure ML-KEM provider before initializing any rustls
/// consumer using the process-wide provider. A preinstalled provider is an error.
/// Consumers supplying their own provider or a different TLS backend need
/// explicit configuration.
pub fn install_default_provider() -> Result<(), Error> {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    if *INSTALLED.get_or_init(|| {
        pure_crypto_provider(TlsKeyExchange::default())
            .install_default()
            .is_ok()
    }) {
        Ok(())
    } else {
        Err(Error::ProviderAlreadyInstalled)
    }
}

/// Negotiate only TLS 1.3 and the selected pure group. Configure server trust
/// and any client credentials through the rustls builder returned here.
pub fn client_config_builder(
    policy: TlsKeyExchange,
) -> Result<ConfigBuilder<ClientConfig, WantsVerifier>, Error> {
    Ok(
        ClientConfig::builder_with_provider(Arc::new(pure_crypto_provider(policy)))
            .with_protocol_versions(&[&rustls::version::TLS13])?,
    )
}

/// Negotiate only TLS 1.3 and the selected pure group. Configure client
/// verification and the server certificate through the rustls builder.
pub fn server_config_builder(
    policy: TlsKeyExchange,
) -> Result<ConfigBuilder<ServerConfig, WantsVerifier>, Error> {
    Ok(
        ServerConfig::builder_with_provider(Arc::new(pure_crypto_provider(policy)))
            .with_protocol_versions(&[&rustls::version::TLS13])?,
    )
}

/// Build a pure ML-KEM TLS 1.3 server using the supplied PEM chain and key.
/// For mutual TLS, use `server_config_builder` with a client verifier and
/// apply `disable_server_resumption` to the resulting configuration.
pub fn server_config(
    policy: TlsKeyExchange,
    certificates_path: impl AsRef<Path>,
    private_key_path: impl AsRef<Path>,
) -> Result<ServerConfig, Error> {
    let certificates =
        CertificateDer::pem_file_iter(certificates_path)?.collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_file(private_key_path)?;
    let mut config = server_config_builder(policy)?
        .with_no_client_auth()
        .with_single_cert(certificates, key)?;
    disable_server_resumption(&mut config);
    Ok(config)
}

/// Require each new connection to complete a full TLS handshake.
pub fn disable_server_resumption(config: &mut ServerConfig) {
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.ticketer = Arc::new(NoTickets);
    config.send_tls13_tickets = 0;
    config.max_early_data_size = 0;
}

#[derive(Debug)]
struct NoTickets;

impl rustls::server::ProducesTickets for NoTickets {
    fn enabled(&self) -> bool {
        false
    }

    fn lifetime(&self) -> u32 {
        0
    }

    fn encrypt(&self, _: &[u8]) -> Option<Vec<u8>> {
        None
    }

    fn decrypt(&self, _: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

pub fn webpki_roots() -> RootCertStore {
    RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}

/// A TLS 1.3 client configured with the Mozilla root set and no client identity.
/// Disable resumption so each new TLS connection negotiates an ML-KEM share.
pub fn client_config(policy: TlsKeyExchange, roots: RootCertStore) -> Result<ClientConfig, Error> {
    let mut config = client_config_builder(policy)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.resumption = rustls::client::Resumption::disabled();
    Ok(config)
}

/// A reqwest HTTP builder with strict certificate validation and pure ML-KEM.
/// By default reqwest redirects are disabled. To require HTTPS URLs throughout,
/// use `https_only(true)`. Explicit HTTP addresses are otherwise usable.
#[cfg(feature = "reqwest")]
pub fn http_client_builder() -> Result<reqwest::ClientBuilder, Error> {
    http_client_builder_with_roots(webpki_roots())
}

/// Build a pure ML-KEM transport using only the supplied trust roots.
#[cfg(feature = "reqwest")]
pub fn http_client_builder_with_roots(
    roots: RootCertStore,
) -> Result<reqwest::ClientBuilder, Error> {
    let mut config = client_config(TlsKeyExchange::default(), roots)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(reqwest::Client::builder()
        .use_preconfigured_tls(config)
        .redirect(reqwest::redirect::Policy::none()))
}

/// Configure a client for an HTTPS endpoint or a direct loopback HTTP fixture.
#[cfg(feature = "reqwest")]
pub fn http_client_builder_for(endpoint: &reqwest::Url) -> Result<reqwest::ClientBuilder, Error> {
    if !allows_http_endpoint(endpoint)
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(Error::InvalidEndpoint);
    }
    let builder = http_client_builder()?;
    Ok(if endpoint.scheme() == "https" {
        builder.https_only(true)
    } else {
        builder.no_proxy()
    })
}

#[cfg(feature = "reqwest")]
pub fn http_client() -> Result<reqwest::Client, Error> {
    http_client_builder()?.build().map_err(Error::Http)
}

/// AWS SDK connection pool configured through the stable Smithy API.
#[cfg(feature = "aws-smithy")]
pub mod aws;

/// Redis TLS settings for client constructors that rely on the global provider.
#[cfg(feature = "redis")]
pub mod redis;

/// Identify an explicitly local DNS name or IP literal.
pub fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Reject plaintext endpoints unless they explicitly name a local service.
#[cfg(feature = "reqwest")]
pub fn allows_http_endpoint(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        || (url.scheme() == "http" && url.host_str().is_some_and(is_loopback_host))
}

/// Build a private trust store from PEM-encoded CA certificates.
pub fn roots_from_pem(pem: &[u8]) -> Result<RootCertStore, Error> {
    use rustls::pki_types::{pem::PemObject, CertificateDer};

    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(pem) {
        roots
            .add(cert.map_err(|_| Error::InvalidRoots)?)
            .map_err(|_| Error::InvalidRoots)?;
    }
    if roots.is_empty() {
        return Err(Error::InvalidRoots);
    }
    Ok(roots)
}
