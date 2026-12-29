use crate::{DuskError, DuskResult};
use bytes::Bytes;
use http::{Request, Response};
use std::{
    net::{Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use thirtyfour::{
    error::{WebDriverError, WebDriverResult},
    session::http::{Body, HttpClient},
};

pub(crate) struct DriverTransport {
    endpoint: reqwest::Url,
    client: reqwest::Client,
    timeout: Duration,
}

impl DriverTransport {
    pub(crate) fn connect(endpoint: &str) -> DuskResult<Self> {
        let mut endpoint = reqwest::Url::parse(endpoint).map_err(|_| endpoint_error())?;
        if !rf_tls::allows_http_endpoint(&endpoint)
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.fragment().is_some()
            || endpoint.query().is_some()
        {
            return Err(endpoint_error());
        }
        // WebDriver resolves commands relative to its server URL. A grid endpoint
        // such as /wd/hub is a directory even without the final slash.
        if !endpoint.path().ends_with('/') {
            endpoint
                .path_segments_mut()
                .map_err(|_| endpoint_error())?
                .push("");
        }
        Self::new_client(endpoint, Duration::from_secs(120)).map_err(|_| {
            DuskError::WebDriverError("Could not configure WebDriver transport".into())
        })
    }

    pub(crate) fn base_url(&self) -> &str {
        self.endpoint.as_str()
    }

    fn new_client(endpoint: reqwest::Url, timeout: Duration) -> Result<Self, rf_tls::Error> {
        let client = rf_tls::http_client_builder_for(&endpoint)?
            .no_proxy()
            .resolve_to_addrs(
                "localhost",
                &[
                    SocketAddr::from(([127, 0, 0, 1], 0)),
                    SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
                ],
            )
            .timeout(timeout)
            .build()
            .map_err(rf_tls::Error::Http)?;
        Ok(Self {
            client,
            endpoint,
            timeout,
        })
    }
}

fn endpoint_error() -> DuskError {
    DuskError::WebDriverError("WebDriver requires HTTPS or a loopback HTTP URL without credentials, a query, or a fragment".into())
}

fn request_failed() -> WebDriverError {
    WebDriverError::RequestFailed("WebDriver transport request failed".into())
}

#[async_trait::async_trait]
impl HttpClient for DriverTransport {
    async fn send(&self, request: Request<Body<'_>>) -> WebDriverResult<Response<Bytes>> {
        let (parts, body) = request.into_parts();
        let url = reqwest::Url::parse(&parts.uri.to_string()).map_err(|_| request_failed())?;
        if url.origin() != self.endpoint.origin() {
            return Err(request_failed());
        }
        let mut request = self
            .client
            .request(parts.method, url)
            .headers(parts.headers);
        if let Body::Json(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|_| request_failed())?;
        if response.status().is_redirection() {
            return Err(WebDriverError::RequestFailed(
                "WebDriver redirect refused".into(),
            ));
        }
        let mut output = Response::builder().status(response.status());
        if let Some(headers) = output.headers_mut() {
            *headers = response.headers().clone();
        }
        output
            .body(response.bytes().await.map_err(|_| request_failed())?)
            .map_err(|_| request_failed())
    }

    async fn new(&self) -> Arc<dyn HttpClient> {
        match Self::new_client(self.endpoint.clone(), self.timeout) {
            Ok(transport) => Arc::new(transport),
            Err(_) => Arc::new(UnavailableTransport),
        }
    }
}

struct UnavailableTransport;

#[async_trait::async_trait]
impl HttpClient for UnavailableTransport {
    async fn send(&self, _: Request<Body<'_>>) -> WebDriverResult<Response<Bytes>> {
        Err(request_failed())
    }

    async fn new(&self) -> Arc<dyn HttpClient> {
        Arc::new(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn refuses_plaintext_and_credentials_for_remote_drivers() {
        assert!(DriverTransport::connect("http://grid.example.test:4444").is_err());
        assert!(DriverTransport::connect("https://user:pass@grid.example.test").is_err());
        assert!(DriverTransport::connect("https://grid.example.test/wd/hub").is_ok());
    }

    #[tokio::test]
    async fn webdriver_command_redirect_is_never_replayed() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let authority = listener.local_addr().unwrap();
        let fixture = tokio::spawn(async move {
            let (mut connection, _) = listener.accept().await.unwrap();
            let mut input = Vec::new();
            while !input.ends_with(b"\r\n\r\n") {
                input.push(connection.read_u8().await.unwrap());
            }
            connection
                .write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /unexpected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(150), listener.accept())
                    .await
                    .is_err()
            );
        });
        let endpoint = format!("http://{authority}/session");
        let transport = DriverTransport::connect(&endpoint).unwrap();
        let request = Request::post(endpoint).body(Body::Empty).unwrap();
        assert!(transport.send(request).await.is_err());
        fixture.await.unwrap();
    }
}
