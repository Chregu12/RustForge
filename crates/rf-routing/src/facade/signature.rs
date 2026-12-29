//! Axum middleware that guards named-route signatures.

use crate::UrlGenerator;
use axum::{
    extract::{OriginalUri, Request, State},
    http::{StatusCode, Uri},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;

/// Configuration for the [`require_signed_route`] middleware. Use the same
/// signature mode for link generation and validation.
#[derive(Clone)]
pub struct SignedRouteVerifier {
    generator: Arc<UrlGenerator>,
    absolute: bool,
    ignored_query: Arc<[String]>,
}

impl SignedRouteVerifier {
    pub fn absolute(generator: Arc<UrlGenerator>) -> Self {
        Self {
            generator,
            absolute: true,
            ignored_query: Arc::from([]),
        }
    }

    pub fn relative(generator: Arc<UrlGenerator>) -> Self {
        Self {
            absolute: false,
            ..Self::absolute(generator)
        }
    }

    /// Exclude selected presentation parameters from the signature. Keep
    /// identity, authorization, redirects and expiry signed.
    pub fn ignore_query(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.ignored_query = names.into_iter().map(Into::into).collect();
        self
    }

    pub fn verify(&self, request: &Request) -> bool {
        // A nested router strips its mount path. Keep the complete public path
        // but retain any authority normalized by TrustedIngress.
        let path = request
            .extensions()
            .get::<OriginalUri>()
            .and_then(|original| original.0.path_and_query())
            .or_else(|| request.uri().path_and_query())
            .cloned();
        let mut components = request.uri().clone().into_parts();
        components.path_and_query = path;
        let Ok(uri) = Uri::from_parts(components) else {
            return false;
        };
        let ignored: Vec<_> = self.ignored_query.iter().map(String::as_str).collect();
        if self.absolute {
            self.generator
                .verify_signed_request_ignoring(&uri, request.headers(), &ignored)
        } else {
            self.generator
                .verify_relative_signed_request_ignoring(&uri, &ignored)
        }
    }
}

/// Reject an invalid or expired named-route signature before the handler runs.
pub async fn require_signed_route(
    State(verifier): State<SignedRouteVerifier>,
    request: Request,
    next: Next,
) -> Response {
    if verifier.verify(&request) {
        next.run(request).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}
