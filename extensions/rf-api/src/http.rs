use crate::error::HttpError;
use crate::invocation::{CommandInvoker, FoundryInvoker};
use crate::upload;
use crate::AppJson;
use crate::InvocationRequest;
use anyhow::Result;
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderValue, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rf_application::ApplicationError;
use rf_domain::CommandDescriptor;
use rf_plugins::{
    AppError, CommandResult, CommandStatus, ValidationPort, ValidationReport, ValidationRules,
};
use rf_storage::service::FileService;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tracing::info;

const DEFAULT_MAX_BODY_SIZE: usize = 50 * 1024 * 1024;

pub type AppRouter = Router<AppState>;

#[derive(Clone)]
pub struct AppState {
    invoker: FoundryInvoker,
    file_service: Arc<FileService>,
    validation: Arc<dyn ValidationPort>,
}

impl AppState {
    pub fn new(invoker: FoundryInvoker) -> Self {
        let storage = invoker.app().storage();
        let file_service = Arc::new(FileService::new(storage));
        let validation = invoker.app().validation();

        Self {
            invoker,
            file_service,
            validation,
        }
    }

    pub fn invoker(&self) -> &FoundryInvoker {
        &self.invoker
    }

    pub fn file_service(&self) -> Arc<FileService> {
        self.file_service.clone()
    }

    pub fn validation(&self) -> Arc<dyn ValidationPort> {
        self.validation.clone()
    }

    pub async fn validate(
        &self,
        payload: Value,
        rules: ValidationRules,
    ) -> Result<ValidationReport, HttpError> {
        self.validation
            .validate(payload, rules)
            .await
            .map_err(|err| {
                let error = AppError::new("VALIDATION_SERVICE_ERROR", err.to_string())
                    .with_status(StatusCode::INTERNAL_SERVER_ERROR.as_u16());
                HttpError::from(error)
            })
    }

    pub async fn ensure_valid(
        &self,
        payload: Value,
        rules: ValidationRules,
    ) -> Result<ValidationReport, HttpError> {
        let report = self.validate(payload, rules).await?;
        if report.valid {
            return Ok(report);
        }

        let mut violations = report.errors.iter();
        let mut error = violations
            .next()
            .map(|violation| {
                let message = match &violation.code {
                    Some(code) => format!("{} ({code})", violation.message),
                    None => violation.message.clone(),
                };
                AppError::validation(&violation.field, message)
                    .with_status(StatusCode::UNPROCESSABLE_ENTITY.as_u16())
            })
            .unwrap_or_else(|| {
                AppError::validation("request", "Validation failed")
                    .with_status(StatusCode::UNPROCESSABLE_ENTITY.as_u16())
            });

        for violation in violations {
            let message = match &violation.code {
                Some(code) => format!("{} ({code})", violation.message),
                None => violation.message.clone(),
            };
            error = error.with_context(violation.field.clone(), message);
        }

        Err(HttpError::from(error))
    }
}

#[derive(Clone)]
pub struct HttpServer {
    state: AppState,
    router: AppRouter,
    max_body_size: usize,
}

impl HttpServer {
    pub fn new(invoker: FoundryInvoker) -> Self {
        let state = AppState::new(invoker);
        Self {
            router: Self::core_routes(),
            state,
            max_body_size: DEFAULT_MAX_BODY_SIZE,
        }
    }

    fn core_routes() -> AppRouter {
        Router::new().route("/health", get(health))
    }

    /// Add the privileged command and upload endpoints. Possession of this
    /// token authorizes administrative commands. Use a dedicated random token,
    /// restrict network access, and terminate TLS before any remote hop.
    /// Call this before adding additional router-wide middleware.
    pub fn with_management_token(self, token: &str) -> Result<Self> {
        anyhow::ensure!(
            token.len() >= 32 && token.bytes().all(|b| b.is_ascii_graphic()),
            "Foundry requires a dedicated management token of at least 32 printable ASCII bytes without spaces"
        );
        let expected: Arc<[u8]> = Arc::from(token.as_bytes());
        let routes = Router::new()
            .route("/commands", get(commands))
            .route("/invoke", post(invoke))
            .route("/upload", post(upload::upload_file))
            .route_layer(middleware::from_fn(
                move |mut request: axum::extract::Request, next: middleware::Next| {
                    let expected = expected.clone();
                    async move {
                        let mut values = request.headers().get_all(header::AUTHORIZATION).iter();
                        let supplied = values
                            .next()
                            .and_then(|value| value.to_str().ok())
                            .and_then(|value| value.split_once(' '));
                        let allowed = values.next().is_none()
                            && supplied.is_some_and(|(scheme, token)| {
                                scheme.eq_ignore_ascii_case("bearer")
                                    && bool::from(token.as_bytes().ct_eq(&expected))
                            });
                        let mut response: Response = if allowed {
                            request.headers_mut().remove(header::AUTHORIZATION);
                            next.run(request).await
                        } else {
                            (
                                StatusCode::UNAUTHORIZED,
                                [(header::WWW_AUTHENTICATE, "Bearer")],
                            )
                                .into_response()
                        };
                        response.headers_mut().insert(
                            header::CACHE_CONTROL,
                            HeaderValue::from_static("private, no-store"),
                        );
                        response
                    }
                },
            ));
        Ok(self.merge_router(routes))
    }

    pub fn into_router(self) -> Router {
        self.router
            .layer(DefaultBodyLimit::max(self.max_body_size))
            .with_state(self.state)
    }

    pub fn state(&self) -> &AppState {
        &self.state
    }

    pub fn cloned_state(&self) -> AppState {
        self.state.clone()
    }

    pub fn with_max_body_size(mut self, limit: usize) -> Self {
        self.max_body_size = limit;
        self
    }

    pub fn map_router<F>(mut self, builder: F) -> Self
    where
        F: FnOnce(AppRouter) -> AppRouter,
    {
        self.router = builder(self.router);
        self
    }

    pub fn merge_router(self, routes: AppRouter) -> Self {
        self.map_router(|router| router.merge(routes))
    }

    pub fn with_middleware<F, Fut, R>(self, middleware_fn: F) -> Self
    where
        F: Clone + Send + Sync + 'static,
        F: Fn(axum::http::Request<Body>, middleware::Next) -> Fut,
        Fut: std::future::Future<Output = R> + Send + 'static,
        R: axum::response::IntoResponse + 'static,
    {
        self.map_router(|router| router.layer(middleware::from_fn(middleware_fn)))
    }

    pub async fn serve(self, addr: SocketAddr) -> Result<()> {
        let router = self.into_router();
        let listener = TcpListener::bind(addr).await?;
        info!(addr = %listener.local_addr()?, "Foundry HTTP server started");
        axum::serve(listener, router.into_make_service())
            .with_graceful_shutdown(shutdown_signal())
            .await?;
        Ok(())
    }
}

pub fn app_router() -> AppRouter {
    Router::new()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HttpEnvelope {
    pub status: CommandStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<AppError>,
}

impl From<CommandResult> for HttpEnvelope {
    fn from(result: CommandResult) -> Self {
        Self {
            status: result.status,
            message: result.message,
            data: result.data,
            error: result.error,
        }
    }
}

impl From<&CommandResult> for HttpEnvelope {
    fn from(result: &CommandResult) -> Self {
        Self {
            status: result.status.clone(),
            message: result.message.clone(),
            data: result.data.clone(),
            error: result.error.clone(),
        }
    }
}

async fn health() -> StatusCode {
    StatusCode::OK
}

async fn commands(
    State(state): State<AppState>,
) -> Result<Json<Vec<CommandDescriptor>>, HttpError> {
    let descriptors = state.invoker.descriptors()?;
    Ok(Json(descriptors))
}

async fn invoke(
    State(state): State<AppState>,
    payload: AppJson<InvocationRequest>,
) -> Result<(StatusCode, Json<HttpEnvelope>), HttpError> {
    let rules = ValidationRules {
        rules: serde_json::json!({
            "required": ["command"],
            "fields": {
                "command": { "min_length": 1 }
            }
        }),
    };
    payload.validate(&state, rules).await?;
    let request = payload.into_inner();

    match state.invoker.invoke(request).await {
        Ok(result) => {
            let status = if let Some(error) = &result.error {
                error.status_code()
            } else {
                match result.status {
                    CommandStatus::Success | CommandStatus::Skipped => StatusCode::OK,
                    CommandStatus::Failure => StatusCode::UNPROCESSABLE_ENTITY,
                }
            };
            Ok((status, Json(HttpEnvelope::from(result))))
        }
        Err(err) => {
            let error = map_application_error(err);
            Err(HttpError::from(error))
        }
    }
}

fn map_application_error(err: ApplicationError) -> AppError {
    match err {
        ApplicationError::CommandNotFound(command) => AppError::new(
            "COMMAND_NOT_FOUND",
            format!("Command `{command}` wurde nicht gefunden"),
        )
        .with_status(StatusCode::NOT_FOUND.as_u16()),
        ApplicationError::CommandAlreadyRegistered(command) => AppError::new(
            "COMMAND_ALREADY_REGISTERED",
            format!("Command `{command}` ist bereits registriert"),
        )
        .with_status(StatusCode::CONFLICT.as_u16()),
        ApplicationError::CommandExecution(_)
        | ApplicationError::StorageError(_)
        | ApplicationError::RegistryCorrupted
        | ApplicationError::LockPoisoned(_) => {
            AppError::new("COMMAND_EXECUTION_ERROR", "Command execution failed")
                .with_status(StatusCode::INTERNAL_SERVER_ERROR.as_u16())
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    let alternate = async {
        if let Ok(mut terminate) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            terminate.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(windows)]
    let alternate = async {
        if let Ok(mut interrupt) = tokio::signal::windows::ctrl_break() {
            interrupt.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(any(unix, windows)))]
    let alternate = std::future::pending::<()>();
    tokio::select! {
        _ = alternate => {},
        _ = tokio::signal::ctrl_c() => {},
    }
    info!("Draining Foundry HTTP requests");
}
