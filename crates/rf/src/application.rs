use axum::{
    extract::{Request, State},
    http::{
        header::{self, HeaderValue},
        request::Parts,
        StatusCode,
    },
    middleware::{self, Next},
    response::Response,
    Router,
};
use rf_queue::deferred::DeferredExecutor;
use rf_web::{csrf::CsrfMiddleware, SessionMiddleware};
use serde::Serialize;
use std::{future::Future, io};
use tokio::net::TcpListener;

use crate::{Exceptions, GlobalRouter, LogChannels};

type VerifiedAuthLayer = Box<dyn FnOnce(Router) -> Router + Send + Sync>;

/// Bootstraps an HTTP application with request IDs, tracing, security headers,
/// and the standard web timeout. CORS can be configured on the supplied routes.
///
/// ```no_run
/// use rf::prelude::*;
///
/// #[tokio::main]
/// async fn main() -> std::io::Result<()> {
///     get("/hello", || async { json(input::<String>("name")) });
///     let listener = tokio::net::TcpListener::bind("127.0.0.1:3000").await?;
///     Application::from_routes(rf::global_router()).serve(listener).await
/// }
/// ```
pub struct Application {
    router: Router,
    navigation: rf_global_helpers::navigation::Navigation,
    exceptions: Exceptions,
    channels: Option<LogChannels>,
    auth_scope: bool,
    verified_auth: Option<VerifiedAuthLayer>,
    web_sessions: Option<(SessionMiddleware, CsrfMiddleware)>,
    method_override: Option<rf_web::MethodOverride>,
    #[cfg(feature = "localization")]
    localization: Option<std::sync::Arc<rf_i18n::I18n>>,
    #[cfg(feature = "packages")]
    packages: Option<rf_package_dev::Runtime>,
    #[cfg(feature = "providers")]
    providers: Option<std::sync::Arc<rf_providers::Application>>,
    #[cfg(feature = "feature-flags")]
    flags: Option<rf_feature_flags::FeatureFlags>,
}

impl Application {
    /// Build the facade routes and enable `input()`, `file()`, and `validate!`.
    pub fn from_routes(routes: &GlobalRouter) -> Self {
        let mut application = Self::from_router(
            routes
                .build_router()
                .layer(middleware::from_fn(rf_request::capture_request)),
        );
        application.navigation = application.navigation.routes(routes.named_route_snapshot());
        application
    }

    /// Set the canonical HTTP(S) origin for URL helpers. It is never inferred from Host.
    pub fn with_public_origin(mut self, origin: &str) -> Result<Self, &'static str> {
        self.navigation = self.navigation.public_origin(origin)?;
        Ok(self)
    }

    /// Use an existing Axum router, including its route-specific middleware.
    pub fn from_router(router: Router) -> Self {
        Self {
            router,
            navigation: Default::default(),
            exceptions: Exceptions::new(),
            channels: None,
            auth_scope: false,
            verified_auth: None,
            web_sessions: None,
            method_override: None,
            #[cfg(feature = "localization")]
            localization: None,
            #[cfg(feature = "packages")]
            packages: None,
            #[cfg(feature = "providers")]
            providers: None,
            #[cfg(feature = "feature-flags")]
            flags: None,
        }
    }

    /// Provide a translation catalogue for all routes. The language extractor,
    /// global translation helpers and validation share the request's language.
    /// An explicit Content-Language from a handler takes precedence.
    #[cfg(feature = "localization")]
    pub fn with_localization(mut self, catalog: impl Into<std::sync::Arc<rf_i18n::I18n>>) -> Self {
        self.localization = Some(catalog.into());
        self
    }

    /// Configure error callbacks for this application only.
    pub fn with_exceptions(mut self, exceptions: Exceptions) -> Self {
        self.exceptions = exceptions;
        self
    }

    /// Scope named log channels to this application's requests.
    pub fn with_log_channels(mut self, channels: LogChannels) -> Self {
        self.channels = Some(channels);
        self
    }

    /// Enable an isolated Auth facade scope on every route, including merges.
    ///
    /// This also works with a router that already owns browser authentication,
    /// sessions and CSRF. The scope starts as a guest. To expose a verified
    /// browser principal, add [`crate::web::load_verified_auth`] inside its guard.
    pub fn with_auth_scope(mut self) -> Self {
        self.auth_scope = true;
        self
    }

    /// Load a verified account for all application routes after starting the
    /// Auth scope and any configured web session and CSRF layers.
    ///
    /// Use this for an application-owned verifier, for example one that
    /// resolves the account from trusted server-side session data. When a
    /// route-specific authenticator supplies an extension, install
    /// [`crate::web::load_verified_auth`] inside that authenticator instead.
    pub fn with_verified_auth<T, Load, Loaded>(mut self, load: Load) -> Self
    where
        T: Serialize + Send + 'static,
        Load: Fn(Parts) -> Loaded + Clone + Send + Sync + 'static,
        Loaded: Future<Output = Result<Option<T>, StatusCode>> + Send + 'static,
    {
        self.verified_auth = Some(Box::new(move |router| {
            router.layer(middleware::from_fn(crate::web::load_verified_auth(load)))
        }));
        self.with_auth_scope()
    }

    /// Enable configured HTTP sessions, session-bound CSRF and the Auth facade.
    ///
    /// The stack wraps all routes after merging: session storage, CSRF, then
    /// the Auth scope. Use a `CsrfMiddleware` configured with an origin policy
    /// for browser origin verification and its token fallback (or origin-only
    /// behavior). With no origin policy, unsafe methods require a session token.
    /// Keep login and logout on protected unsafe methods and invalidate the
    /// session at each identity change. The application verifies credentials.
    ///
    /// Configure the public HTTPS origin even if a proxy terminates TLS.
    /// The supplied session middleware determines persistence, idle expiry
    /// and cookie flags. For SQLite-backed sessions, enable `session-sqlite`
    /// and use `SessionMiddleware::sqlite` with a durable file and namespace.
    ///
    /// This stack owns the HTTP session and CSRF layers. Use
    /// [`Self::with_auth_scope`] for routes with their own browser security stack.
    /// Stateful web responses use `Cache-Control: no-store`.
    ///
    /// See [Laravel's origin and token CSRF modes](https://laravel.com/docs/13.x/csrf#origin-verification)
    /// and [session rotation](https://laravel.com/docs/13.x/session#regenerating-the-session-id).
    ///
    /// ```
    /// use axum::Router;
    /// use rf::{Application, web::{
    ///     sessions::{SessionConfig, SessionMiddleware}, CsrfConfig, CsrfMiddleware,
    ///     CsrfOriginPolicy,
    /// }};
    /// use std::time::Duration;
    ///
    /// let sessions = SessionMiddleware::memory(
    ///     SessionConfig::new().cookie_name("__Host-session").secure(true),
    ///     Duration::from_secs(1800),
    /// ).unwrap();
    /// let csrf = CsrfMiddleware::with_config(CsrfConfig::new())
    ///     .with_origin_policy(CsrfOriginPolicy::new("https://app.example.com").unwrap());
    /// let _router = Application::from_router(Router::new())
    ///     .with_web_sessions(sessions, csrf)
    ///     .into_router();
    /// ```
    pub fn with_web_sessions(mut self, sessions: SessionMiddleware, csrf: CsrfMiddleware) -> Self {
        self.web_sessions = Some((sessions, csrf.bind_to_session()));
        self.with_auth_scope()
    }

    /// Read the hidden `_method` field in POST forms before route matching.
    /// The effective verb passes through session, CSRF and authorization layers.
    /// The outer request limits and error handling cover invalid forms too.
    pub fn with_method_override(mut self, config: rf_web::MethodOverride) -> Self {
        self.method_override = Some(config);
        self
    }

    /// Register and boot application services before serving HTTP. Each
    /// request receives a fresh scope across all routes, including merges.
    #[cfg(feature = "providers")]
    pub async fn with_providers(
        mut self,
        providers: rf_providers::Application,
    ) -> rf_providers::Result<Self> {
        self.providers = Some(std::sync::Arc::new(providers.boot().await?));
        Ok(self)
    }

    /// Make the application's feature store available to all HTTP handlers.
    /// This also covers routes added later with [Self::merge]. Independently
    /// spawned jobs must select their own store.
    #[cfg(feature = "feature-flags")]
    pub fn with_feature_flags(mut self, flags: rf_feature_flags::FeatureFlags) -> Self {
        self.flags = Some(flags);
        self
    }

    /// Merge a native Axum router, for example health or admin routes.
    pub fn merge(mut self, router: Router) -> Self {
        self.router = self.router.merge(router);
        self
    }

    /// Mount trusted package routes and expose an isolated package registry
    /// as an Axum extension on all routes of this application.
    #[cfg(feature = "packages")]
    pub fn with_packages(mut self, packages: rf_package_dev::Runtime) -> Self {
        self.packages = Some(packages);
        self
    }

    /// Apply the standard middleware and return the router for tests or embedding.
    pub fn into_router(self) -> Router {
        self.router_with_executor(DeferredExecutor::default())
    }

    fn router_with_executor(self, executor: DeferredExecutor) -> Router {
        let router = self.router;
        #[cfg(feature = "packages")]
        let router = match self.packages {
            Some(packages) => router
                .merge(packages.router())
                .layer(axum::Extension(packages)),
            None => router,
        };
        let router = router.layer(middleware::from_fn_with_state(
            self.navigation,
            rf_global_helpers::navigation::capture,
        ));
        #[cfg(feature = "providers")]
        let router = match self.providers {
            Some(providers) => router.layer(middleware::from_fn_with_state(
                providers,
                crate::service_scope::middleware,
            )),
            None => router,
        };
        let router = match self.verified_auth {
            Some(layer) => layer(router),
            None => router,
        };
        #[cfg(feature = "feature-flags")]
        let router = match self.flags {
            Some(flags) => router.layer(middleware::from_fn_with_state(
                flags,
                |State(store): State<rf_feature_flags::FeatureFlags>,
                 request: Request,
                 next: Next| {
                    crate::Feature::with_store(store, next.run(request))
                },
            )),
            None => router,
        };
        let router = if self.auth_scope {
            router.layer(middleware::from_fn(rf_auth::middleware::auth_scope))
        } else {
            router
        };
        let router = if let Some((sessions, csrf)) = self.web_sessions {
            router
                .layer(middleware::from_fn_with_state(csrf, protect_csrf))
                .layer(middleware::from_fn_with_state(sessions, web_session))
        } else {
            router
        };
        let router = match self.method_override {
            Some(config) => config.wrap(router),
            None => router,
        };
        let router = router.layer(middleware::from_fn_with_state(
            (self.exceptions, self.channels),
            application_errors,
        ));
        #[cfg(feature = "localization")]
        let router = match self.localization {
            Some(catalog) => router
                .layer(middleware::from_fn(localized_request))
                .layer(axum::Extension(catalog)),
            None => router,
        };
        rf_web::RouterBuilder::new()
            .merge(router)
            .with_cors(false)
            .build()
            .layer(rf_web::default_security_headers_layer())
            .layer(middleware::from_fn(crate::__macro_support::redirect_scope))
            .layer(middleware::from_fn_with_state(
                executor,
                crate::deferred_http::collect,
            ))
    }

    /// Serve HTTP, or HTTPS when RF_TLS_CERT_FILE and RF_TLS_KEY_FILE are set.
    /// Supplying only one file or an invalid key is a startup error. Drain on
    /// SIGINT/SIGTERM on Unix and Ctrl+C/Ctrl+Break on Windows by default.
    /// See [`shutdown_signal`] for parent-supervised processes.
    pub async fn serve(self, listener: TcpListener) -> io::Result<()> {
        self.serve_configured(listener, rf_tls::Https::from_env()?)
            .await
    }

    /// Use a transport validated before opening the database, starting workers
    /// or announcing the listener. Pass `None` only for an explicit HTTP listener.
    /// Like `serve`, this installs the native graceful-shutdown signal handlers.
    pub async fn serve_configured(
        self,
        listener: TcpListener,
        tls: Option<rf_tls::Https>,
    ) -> io::Result<()> {
        self.serve_until(listener, tls, shutdown_signal()?).await
    }

    /// Serve HTTPS with TLS 1.3, pure ML-KEM-768 and the given PEM credentials.
    pub async fn serve_tls(
        self,
        listener: TcpListener,
        cert: impl AsRef<std::path::Path>,
        key: impl AsRef<std::path::Path>,
    ) -> io::Result<()> {
        let tls = rf_tls::Https::new(cert, key)?;
        self.serve_configured(listener, Some(tls)).await
    }

    /// Serve with a caller-controlled termination signal and explicit transport.
    /// Use `Some(rf::tls::Https::new(cert, key)?)` for HTTPS.
    pub async fn serve_until(
        self,
        listener: TcpListener,
        tls: Option<rf_tls::Https>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        let executor = DeferredExecutor::default();
        let router = self.router_with_executor(executor.clone());
        let result = match tls {
            Some(config) => crate::https::serve(listener, config, router, shutdown).await,
            None => {
                axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .with_graceful_shutdown(shutdown)
                .await
            }
        };
        if tokio::time::timeout(std::time::Duration::from_secs(30), executor.drain())
            .await
            .is_err()
        {
            tracing::warn!("shutdown deadline reached while draining deferred jobs");
        }
        result
    }
    /// Build reusable application instances with a common deferred job drain.
    /// Each new or recycled worker invokes the supplied factory independently.
    #[cfg(feature = "octane")]
    pub async fn serve_workers<F, Fut>(
        listener: TcpListener,
        options: rf_octane::Options,
        control: Option<rf_octane::Control>,
        factory: F,
    ) -> rf_octane::Result<()>
    where
        F: Fn(rf_octane::Worker) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = rf_octane::Result<Application>> + Send + 'static,
    {
        let signal = shutdown_signal()?;
        let executor = DeferredExecutor::default();
        let workers = executor.clone();
        let grace = std::time::Duration::from_millis(options.drain_ms);
        let pool = rf_octane::Octane::boot(options, move |worker| {
            let build = factory(worker);
            let worker_executor = workers.clone();
            async move { Ok(build.await?.router_with_executor(worker_executor)) }
        })
        .await?;
        let serving = async {
            match control {
                Some(control) => pool.serve_managed(listener, control).await,
                None => pool.serve(listener).await,
            }
        };
        tokio::pin!(serving);
        let result = tokio::select! {
            outcome=&mut serving=>outcome,
            _=signal=>{
                pool.stop();
                serving.await
            }
        };
        tokio::time::timeout(grace, executor.drain())
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "deferred job drain deadline exceeded",
                )
            })?;
        result
    }
}

/// Register the process termination source before accepting work.
///
/// The default `RF_SHUTDOWN_MODE=signal` handles Ctrl+C on all platforms,
/// SIGTERM on Unix and Ctrl+Break on Windows. A supervisor without a console
/// can explicitly select `stdin` and pass a dedicated anonymous pipe as
/// standard input. Keep its write end open to run and close it to drain.
/// Do not share this pipe with interactive input or pass it to other children.
pub fn shutdown_signal() -> io::Result<impl Future<Output = ()> + Send> {
    let (signal, pipe) = match std::env::var_os("RF_SHUTDOWN_MODE").as_deref() {
        Some(mode) if mode == "stdin" => (None, Some(crate::supervisor::parent_pipe()?)),
        None => (Some(native_shutdown()?), None),
        Some(mode) if mode == "signal" => (Some(native_shutdown()?), None),
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "RF_SHUTDOWN_MODE must be signal or stdin",
            ))
        }
    };
    Ok(async move {
        if let Some(pipe) = pipe {
            crate::supervisor::wait(pipe).await;
        } else if let Some(signal) = signal {
            signal.await;
        }
    })
}

fn native_shutdown() -> io::Result<impl Future<Output = ()> + Send> {
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(windows)]
    let mut ctrl_break = tokio::signal::windows::ctrl_break()?;

    Ok(async move {
        #[cfg(unix)]
        tokio::select! {
            result = tokio::signal::ctrl_c() => log_signal_result(result),
            _ = terminate.recv() => {}
        }

        #[cfg(windows)]
        tokio::select! {
            result = tokio::signal::ctrl_c() => log_signal_result(result),
            _ = ctrl_break.recv() => {}
        }

        #[cfg(not(any(unix, windows)))]
        log_signal_result(tokio::signal::ctrl_c().await);
    })
}

#[cfg(feature = "localization")]
async fn localized_request(
    language: rf_i18n::AcceptLanguage,
    axum::Extension(catalog): axum::Extension<std::sync::Arc<rf_i18n::I18n>>,
    request: Request,
    next: Next,
) -> Response {
    crate::with_locale(catalog.for_locale(&language.0), async move {
        let mut response = next.run(request).await;
        let headers = response.headers_mut();
        let negotiated = rf_i18n::AcceptLanguage(crate::app_locale(None)).response_headers();
        if let Some(language) = negotiated.get(header::CONTENT_LANGUAGE) {
            headers
                .entry(header::CONTENT_LANGUAGE)
                .or_insert_with(|| language.clone());
        }
        // Preserve existing variants (for example CORS and content encoding).
        let covered = headers.get_all(header::VARY).iter().any(|value| {
            value.to_str().is_ok_and(|fields| {
                fields
                    .split(',')
                    .map(str::trim)
                    .any(|name| name == "*" || name.eq_ignore_ascii_case("accept-language"))
            })
        });
        if !covered {
            headers.append(header::VARY, HeaderValue::from_static("Accept-Language"));
        }
        response
    })
    .await
}

async fn protect_csrf(
    State(csrf): State<CsrfMiddleware>,
    request: Request,
    next: Next,
) -> Response {
    csrf.handle(request, next).await
}

async fn web_session(
    State(session): State<SessionMiddleware>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = rf_web::session_scope_with(State(session), request, next).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn log_signal_result(result: io::Result<()>) {
    if let Err(error) = result {
        tracing::error!(%error, "Could not listen for the shutdown signal");
    }
}

async fn application_errors(
    State((exceptions, channels)): State<(Exceptions, Option<LogChannels>)>,
    request: Request,
    next: Next,
) -> Response {
    use axum::{extract::MatchedPath, response::IntoResponse};
    use futures::FutureExt;
    use rf_core::{AppError, RequestContext};
    use std::panic::AssertUnwindSafe;

    // Use the route pattern. A path segment can itself be a private identifier.
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("/unknown", MatchedPath::as_str);
    let method = request.method().as_str();
    let ctx = match rf_core::current_trace_id() {
        Some(id) => RequestContext::with_trace_id(route, method, id.to_string()),
        None => RequestContext::new(route, method),
    };
    let handled = exceptions.scope(ctx, async {
        match AssertUnwindSafe(next.run(request)).catch_unwind().await {
            Ok(response) => response,
            Err(_) => AppError::from("Request handler panicked").into_response(),
        }
    });
    match channels {
        Some(channels) => channels.scope(handled).await,
        None => handled.await,
    }
}
