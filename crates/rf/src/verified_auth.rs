use axum::{
    extract::Request,
    http::{request::Parts, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use std::{future::Future, pin::Pin};

type VerifiedAuthFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

/// Expose an explicitly verified account through the request's `Auth` facade.
///
/// Put this middleware inside the trusted layer that verifies credentials or
/// resolves a server-side session. The loader sees request parts and may read
/// the active session. Return only an account already verified by that layer
/// or by the loader itself, using a projection suitable for application
/// handlers. Never derive identity from a client-asserted ID or role.
///
/// A loader error short-circuits the request. A missing account leaves the
/// existing auth scope alone. A verified account is visible to downstream code
/// and the previous identity is restored afterward. This layer writes no
/// session values. The facade's numeric `Auth::id()` requires a numeric ID;
/// use `Auth::user()` for account projections with UUIDs.
///
/// With `rf-auth-scaffolding`, run this layer after its `RequireAuth` or
/// `OptionalAuth` middleware and project the verified `AuthenticatedUser`
/// extension. Use `Application::with_auth_scope` for that browser router so it
/// retains its own cookie and CSRF handling. JWT `require_auth` independently
/// projects its validated claims into the same request scope during its guard.
///
/// ```
/// use axum::{http::request::Parts, middleware, routing::get, Router};
/// use rf::{web::load_verified_auth, Application, Auth};
///
/// // Insert this private type only in server-side authentication middleware.
/// #[derive(Clone, serde::Serialize)]
/// struct VerifiedAccount { id: u64 }
///
/// let routes = Router::new()
///     .route("/", get(|| async { axum::Json(Auth::id()) }))
///     .route_layer(middleware::from_fn(load_verified_auth(|parts: Parts| async move {
///         Ok(parts.extensions.get::<VerifiedAccount>().cloned())
///     })));
/// let _app = Application::from_router(routes).with_auth_scope().into_router();
/// ```
pub fn load_verified_auth<T, Load, Loaded>(
    load: Load,
) -> impl Fn(Request, Next) -> VerifiedAuthFuture + Clone
where
    T: Serialize + Send + 'static,
    Load: Fn(Parts) -> Loaded + Clone + Send + Sync + 'static,
    Loaded: Future<Output = Result<Option<T>, StatusCode>> + Send + 'static,
{
    move |request, next| {
        let load = load.clone();
        Box::pin(rf_auth::middleware::with_request_auth_scope(
            request,
            move |request| async move {
                let (parts, body) = request.into_parts();
                let user = match load(parts.clone()).await {
                    Ok(user) => user,
                    Err(status) => return status.into_response(),
                };
                let request = Request::from_parts(parts, body);
                match user {
                    Some(user) => match serde_json::to_value(user) {
                        Ok(user) => {
                            rf_auth::auth_manager::with_verified_auth_user(user, next.run(request))
                                .await
                        }
                        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                    },
                    None => next.run(request).await,
                }
            },
        ))
    }
}
