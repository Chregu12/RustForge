//! Public origin normalization for a trusted reverse proxy.

use crate::url_generation::ApplicationOrigin;
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{
        header,
        uri::{Authority, Scheme},
        HeaderMap, HeaderValue, StatusCode, Uri,
    },
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use thiserror::Error;

const HOST: &str = "x-forwarded-host";
const PROTO: &str = "x-forwarded-proto";
const FORWARDED: &str = "forwarded";
const PORT: &str = "x-forwarded-port";

#[derive(Debug, Error)]
pub enum IngressConfigError {
    #[error("invalid public HTTP(S) origin: {0}")]
    InvalidOrigin(String),
    #[error("configure at least one trusted proxy IP and one public origin")]
    EmptyConfiguration,
}

/// Allow an explicitly trusted transport peer to set the effective scheme
/// and authority. Each proxy must overwrite `X-Forwarded-Host` and
/// `X-Forwarded-Proto` with one value. Include a nondefault port in the host.
/// Use Axum's `into_make_service_with_connect_info::<SocketAddr>()` to expose
/// the authenticated-by-transport peer address to the layer.
#[derive(Clone)]
pub struct TrustedIngress {
    policy: Arc<IngressPolicy>,
}

struct IngressPolicy {
    origins: Vec<ApplicationOrigin>,
    proxies: HashSet<IpAddr>,
}

impl TrustedIngress {
    pub fn new(
        public_origins: impl IntoIterator<Item = impl AsRef<str>>,
        trusted_peers: impl IntoIterator<Item = IpAddr>,
    ) -> Result<Self, IngressConfigError> {
        let origins = public_origins
            .into_iter()
            .map(|origin| {
                let origin = origin.as_ref();
                ApplicationOrigin::parse(origin)
                    .ok_or_else(|| IngressConfigError::InvalidOrigin(origin.to_owned()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let proxies: HashSet<_> = trusted_peers
            .into_iter()
            .map(|addr| addr.to_canonical())
            .collect();
        if origins.is_empty() || proxies.is_empty() {
            return Err(IngressConfigError::EmptyConfiguration);
        }
        Ok(Self {
            policy: Arc::new(IngressPolicy { origins, proxies }),
        })
    }

    fn normalize(&self, request: &mut Request) -> Option<()> {
        let trusted = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .is_some_and(|ConnectInfo(peer)| {
                self.policy.proxies.contains(&peer.ip().to_canonical())
            });
        if trusted {
            // Axum requests delivered by the reverse proxy are origin form.
            // Reject absolute-form requests to avoid dual authority sources.
            if request.uri().scheme().is_some() || request.uri().authority().is_some() {
                return None;
            }
            let headers = request.headers();
            let host = one_header(headers, HOST)?.parse::<Authority>().ok()?;
            let scheme = match one_header(headers, PROTO)? {
                "http" => Scheme::HTTP,
                "https" => Scheme::HTTPS,
                _ => return None,
            };
            if !self
                .policy
                .origins
                .iter()
                .any(|origin| origin.accepts(&scheme, &host))
            {
                return None;
            }
            let public_host = HeaderValue::from_str(host.as_str()).ok()?;
            let uri = Uri::builder()
                .scheme(scheme)
                .authority(host)
                .path_and_query(request.uri().path_and_query()?.clone())
                .build()
                .ok()?;
            *request.uri_mut() = uri;
            request.headers_mut().insert(header::HOST, public_host);
        }
        let headers = request.headers_mut();
        for name in [HOST, PROTO, FORWARDED, PORT] {
            headers.remove(name);
        }
        Some(())
    }
}

fn one_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut headers = headers.get_all(name).iter();
    let first = headers.next()?.to_str().ok()?;
    (headers.next().is_none() && !first.contains(',')).then_some(first)
}

/// Mount this Axum middleware outside domain dispatch and signed-route
/// validation. Requests from other peers retain their transport authority and
/// their forwarding metadata cannot affect origin resolution.
pub async fn trusted_ingress(
    State(policy): State<TrustedIngress>,
    mut request: Request,
    next: Next,
) -> Response {
    if policy.normalize(&mut request).is_none() {
        return (StatusCode::BAD_REQUEST, "Invalid public origin").into_response();
    }
    next.run(request).await
}
