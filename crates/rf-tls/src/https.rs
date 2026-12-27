use crate::{server_config, TlsKeyExchange};
use std::{ffi::OsString, io, path::Path, sync::Arc, time::Duration};
use tokio::net::TcpStream;
use tokio_rustls::{server::TlsStream, TlsAcceptor};

/// Certificate and immutable handshake policy shared by all HTTP workers.
/// No tickets, early data or fallback to a classical/hybrid group.
#[derive(Clone)]
pub struct Https(TlsAcceptor);

impl Https {
    /// Load a PEM chain (leaf first) and its matching private key.
    pub fn new(cert: impl AsRef<Path>, key: impl AsRef<Path>) -> io::Result<Self> {
        Self::with_group(cert, key, TlsKeyExchange::default())
    }

    /// Choose a different pure ML-KEM group for every connection.
    pub fn with_group(
        cert: impl AsRef<Path>,
        key: impl AsRef<Path>,
        policy: TlsKeyExchange,
    ) -> io::Result<Self> {
        let mut config = server_config(policy, cert, key)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Self(TlsAcceptor::from(Arc::new(config))))
    }

    /// HTTP remains available when both variables are absent, e.g. on loopback.
    /// An incomplete configuration or a bad key prevents the server from starting.
    pub fn from_env() -> io::Result<Option<Self>> {
        Self::from_pair(
            std::env::var_os("RF_TLS_CERT_FILE"),
            std::env::var_os("RF_TLS_KEY_FILE"),
        )
    }

    fn from_pair(cert: Option<OsString>, key: Option<OsString>) -> io::Result<Option<Self>> {
        match (cert, key) {
            (None, None) => Ok(None),
            (Some(cert), Some(key)) if !cert.is_empty() && !key.is_empty() => {
                Self::new(cert, key).map(Some)
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "HTTPS requires both RF_TLS_CERT_FILE and RF_TLS_KEY_FILE",
            )),
        }
    }

    /// Complete one HTTP TLS handshake within a bounded interval.
    pub async fn accept(
        &self,
        stream: TcpStream,
        timeout: Duration,
    ) -> io::Result<TlsStream<TcpStream>> {
        tokio::time::timeout(timeout, self.0.accept(stream)).await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_tls_configuration_never_selects_plain_http() {
        assert!(Https::from_pair(None, None).unwrap().is_none());
        let p = || Some(OsString::from("fixture-missing"));
        for (cert, key) in [
            (p(), None),
            (None, p()),
            (p(), p()),
            (Some(OsString::new()), Some(OsString::new())),
        ] {
            assert!(Https::from_pair(cert, key).is_err());
        }
    }
}
