use crate::{features::FlagScope, Feature};
use axum::{
    extract::Request,
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::{future::Future, pin::Pin};

/// The identity selected by trusted server-side middleware after authentication.
/// Do not populate this extension from unverified client fields.
#[derive(Clone, Debug)]
pub enum FeatureSubject {
    /// Select an application-wide feature even for signed-out visitors.
    Global,
    /// A verified account ID.
    User(String),
    /// A group whose membership has been verified by the application.
    Group(String),
}

type GuardFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

/// Require every named flag before invoking the endpoint. Missing subjects
/// produce 401, inactive features 403 and store errors 503. Place this inside
/// the authentication and feature-store layers.
pub fn require_features<const N: usize>(
    names: [&'static str; N],
) -> impl Fn(Request, Next) -> GuardFuture + Clone {
    move |request, next| {
        Box::pin(async move {
            if names.is_empty() || names.iter().any(|name| name.trim().is_empty()) {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            let Some(subject) = request.extensions().get::<FeatureSubject>().cloned() else {
                return StatusCode::UNAUTHORIZED.into_response();
            };
            let viewer = match &subject {
                FeatureSubject::Global => FlagScope::Global,
                FeatureSubject::User(id) if !id.is_empty() => Feature::for_user(id),
                FeatureSubject::Group(id) if !id.is_empty() => Feature::for_group(id),
                _ => return StatusCode::UNAUTHORIZED.into_response(),
            };
            match viewer.all_active(&names).await {
                Ok(true) => next.run(request).await,
                Ok(false) => StatusCode::FORBIDDEN.into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        })
    }
}
