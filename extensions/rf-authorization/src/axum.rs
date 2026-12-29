//! Request-scoped authorization for Axum.
//!
//! A trusted authentication layer supplies the account, and resource routes
//! load the model once. Handlers consume the principal and model authorized by
//! the route layer.

use crate::{
    gates::Gate,
    policies::{inspect_policy, HasPolicy, PolicyAbility, PolicyRegistry, PolicyUser},
    AuthorizationError, AuthorizationResult, Decision,
};
use ::axum::{
    extract::{FromRequestParts, Path, Request},
    http::{request::Parts, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::de::DeserializeOwned;
use std::{future::Future, pin::Pin, sync::Arc};

/// An account established by server-side authentication middleware.
///
/// Insert this extension only after verifying credentials and resolving the
/// account and permissions in trusted application state.
pub struct Authenticated<U>(Arc<U>);

impl<U> Authenticated<U> {
    pub fn new(user: U) -> Self {
        Self(Arc::new(user))
    }

    pub fn user(&self) -> &U {
        &self.0
    }
}

impl<U> Clone for Authenticated<U> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<U, S> FromRequestParts<S> for Authenticated<U>
where
    U: Send + Sync + 'static,
    S: Send + Sync,
{
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Self>()
            .cloned()
            .ok_or(StatusCode::UNAUTHORIZED)
    }
}

/// The verified account and the named gate that authorized this request.
pub struct AuthorizedGate<U> {
    principal: Authenticated<U>,
    ability: Arc<str>,
}

impl<U> AuthorizedGate<U> {
    /// The authenticated account that passed the gate.
    pub fn user(&self) -> &U {
        self.principal.user()
    }
}

impl<U> Clone for AuthorizedGate<U> {
    fn clone(&self) -> Self {
        Self {
            principal: self.principal.clone(),
            ability: Arc::clone(&self.ability),
        }
    }
}

impl<U, S> FromRequestParts<S> for AuthorizedGate<U>
where
    U: Send + Sync + 'static,
    S: Send + Sync,
{
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let principal = request_principal(parts)?;
        parts
            .extensions
            .get::<Self>()
            .filter(|proof| Arc::ptr_eq(&proof.principal.0, &principal.0))
            .cloned()
            .ok_or(StatusCode::FORBIDDEN)
    }
}

fn request_principal<U: Send + Sync + 'static>(
    parts: &Parts,
) -> Result<&Authenticated<U>, StatusCode> {
    parts
        .extensions
        .get::<Authenticated<U>>()
        .ok_or(StatusCode::UNAUTHORIZED)
}

/// The exact account and resource approved by a model authorization layer.
pub struct AuthorizedModel<U, M> {
    principal: Authenticated<U>,
    model: Arc<M>,
    ability: PolicyAbility,
}

impl<U, M> AuthorizedModel<U, M> {
    pub fn user(&self) -> &U {
        self.principal.user()
    }

    pub fn model(&self) -> &M {
        &self.model
    }
}

impl<U, M> Clone for AuthorizedModel<U, M> {
    fn clone(&self) -> Self {
        Self {
            principal: self.principal.clone(),
            model: Arc::clone(&self.model),
            ability: self.ability,
        }
    }
}

impl<U, M, S> FromRequestParts<S> for AuthorizedModel<U, M>
where
    U: Send + Sync + 'static,
    M: Send + Sync + 'static,
    S: Send + Sync,
{
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let principal = request_principal(parts)?;
        parts
            .extensions
            .get::<Self>()
            .filter(|proof| Arc::ptr_eq(&proof.principal.0, &principal.0))
            .cloned()
            .ok_or(StatusCode::FORBIDDEN)
    }
}

impl IntoResponse for AuthorizationError {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Forbidden(_)
            | Self::PolicyNotFound(_)
            | Self::GateNotFound(_)
            | Self::InvalidAbility(_) => StatusCode::FORBIDDEN,
        }
        .into_response()
    }
}

type AuthorizationFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

/// Bind the authorization principal from a credential verified by an outer layer.
///
/// The outer authentication middleware supplies a typed request extension, such
/// as `rf_auth::Claims` from the JWT guard. The resolver loads the active user
/// and permissions from trusted application state. A missing credential or user
/// returns 401 before the policy can load a resource. Put this layer outside
/// route-level gates and policies.
pub fn bind_identity<C, U, Resolve, Resolved>(
    resolve: Resolve,
) -> impl Fn(Request, Next) -> AuthorizationFuture + Clone
where
    C: Clone + Send + Sync + 'static,
    U: Send + Sync + 'static,
    Resolve: Fn(C) -> Resolved + Clone,
    Resolved: Future<Output = Result<Option<U>, StatusCode>> + Send + 'static,
{
    move |mut request: Request, next: Next| {
        let identity = request.extensions().get::<C>().cloned().map(&resolve);
        Box::pin(async move {
            let Some(identity) = identity else {
                return StatusCode::UNAUTHORIZED.into_response();
            };
            match identity.await {
                Ok(Some(user)) => {
                    request.extensions_mut().insert(Authenticated::new(user));
                    next.run(request).await
                }
                Ok(None) => StatusCode::UNAUTHORIZED.into_response(),
                Err(status) => status.into_response(),
            }
        })
    }
}

/// Require a configured gate using Axum's `middleware::from_fn`.
/// The handler may extract [`AuthorizedGate`] to use the checked account and ability.
pub fn authorize_gate<U>(
    gate: Arc<Gate<U>>,
    ability: impl Into<String>,
) -> impl Fn(Authenticated<U>, Request, Next) -> AuthorizationFuture + Clone
where
    U: Send + Sync + 'static,
{
    let ability: Arc<str> = ability.into().into();
    move |principal: Authenticated<U>, mut request: Request, next: Next| -> AuthorizationFuture {
        let decision = gate.authorize(principal.user(), &ability);
        let ability = Arc::clone(&ability);
        Box::pin(async move {
            if let Err(error) = decision {
                return error.into_response();
            }
            request
                .extensions_mut()
                .insert(AuthorizedGate { principal, ability });
            next.run(request).await
        })
    }
}

/// Load a model by its typed route parameter and require its policy using
/// Axum's `middleware::from_fn`. The loader is called only after authenticating
/// and resolving the policy. Return `None` for an absent resource.
/// Protected handlers extract [`AuthorizedModel`] to act on the checked model.
pub fn authorize_model<U, M, Id, Load, Loaded>(
    registry: Arc<PolicyRegistry>,
    ability: PolicyAbility,
    load: Load,
) -> impl Fn(Authenticated<U>, Path<Id>, Request, Next) -> AuthorizationFuture + Clone
where
    U: Send + Sync + 'static,
    M: Send + Sync + 'static,
    Id: DeserializeOwned + Send + 'static,
    Load: Fn(Authenticated<U>, Id) -> Loaded + Clone,
    Loaded: Future<Output = Result<Option<M>, StatusCode>> + Send + 'static,
{
    let configured = Arc::clone(&registry);
    authorize_with_policy(
        ability,
        load,
        move || configured.has_for::<M, U>(),
        move |user, model| registry.inspect_ability(user, ability, Some(model)),
    )
}

/// Load and authorize a model using the policy declared by [`HasPolicy`].
///
/// Supply the configured policy instance when building the route. The
/// principal type comes from that policy, and the loader receives only the
/// verified account and route parameter. The registry is not consulted.
pub fn authorize_policy_model<M, Id, Load, Loaded>(
    policy: Arc<M::Policy>,
    ability: PolicyAbility,
    load: Load,
) -> impl Fn(Authenticated<PolicyUser<M>>, Path<Id>, Request, Next) -> AuthorizationFuture + Clone
where
    M: HasPolicy + Send + Sync,
    PolicyUser<M>: Send + Sync + 'static,
    Id: DeserializeOwned + Send + 'static,
    Load: Fn(Authenticated<PolicyUser<M>>, Id) -> Loaded + Clone,
    Loaded: Future<Output = Result<Option<M>, StatusCode>> + Send + 'static,
{
    authorize_with_policy(
        ability,
        load,
        || true,
        move |user, model| Ok(inspect_policy(policy.as_ref(), user, ability, Some(model))),
    )
}

fn authorize_with_policy<U, M, Id, Load, Loaded, Configured, Check>(
    ability: PolicyAbility,
    load: Load,
    configured: Configured,
    check: Check,
) -> impl Fn(Authenticated<U>, Path<Id>, Request, Next) -> AuthorizationFuture + Clone
where
    U: Send + Sync + 'static,
    M: Send + Sync + 'static,
    Id: DeserializeOwned + Send + 'static,
    Load: Fn(Authenticated<U>, Id) -> Loaded + Clone,
    Loaded: Future<Output = Result<Option<M>, StatusCode>> + Send + 'static,
    Configured: Fn() -> bool + Clone,
    Check: Fn(&U, &M) -> AuthorizationResult<Decision> + Clone + Send + 'static,
{
    move |principal: Authenticated<U>,
          Path(id),
          mut request: Request,
          next: Next|
          -> AuthorizationFuture {
        if !ability.requires_model() || !configured() {
            return Box::pin(async { StatusCode::FORBIDDEN.into_response() });
        }
        let check = check.clone();
        let loaded = load(principal.clone(), id);
        Box::pin(async move {
            let model = match loaded.await {
                Ok(Some(model)) => model,
                Ok(None) => return StatusCode::NOT_FOUND.into_response(),
                Err(error) => return error.into_response(),
            };
            let decision = check(principal.user(), &model);
            if let Err(error) = decision.and_then(|decision| decision.authorize(ability.as_str())) {
                return error.into_response();
            }
            request.extensions_mut().insert(AuthorizedModel {
                principal,
                model: Arc::new(model),
                ability,
            });
            next.run(request).await
        })
    }
}

#[doc(hidden)]
pub mod __authorize {
    use super::{AuthorizedGate, AuthorizedModel};
    use crate::policies::PolicyAbility;
    use ::axum::http::StatusCode;
    pub use ::axum::response::{IntoResponse, Response};

    pub fn gate<U>(proof: &AuthorizedGate<U>, expected: &str) -> Result<(), StatusCode> {
        if proof.ability.as_ref() == expected {
            Ok(())
        } else {
            Err(StatusCode::FORBIDDEN)
        }
    }

    pub fn policy<U, M>(
        proof: &AuthorizedModel<U, M>,
        expected: PolicyAbility,
    ) -> Result<(), StatusCode> {
        if proof.ability == expected {
            Ok(())
        } else {
            Err(StatusCode::FORBIDDEN)
        }
    }
}
