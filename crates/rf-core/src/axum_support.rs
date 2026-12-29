//! Request-local exception rendering and reporting for Axum.
use crate::{current_trace_id, AppError, RequestContext};
use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use std::{future::Future, sync::Arc};

type Reporter = Arc<dyn Fn(&AppError, &RequestContext) + Send + Sync>;
type Renderer = Arc<dyn Fn(&AppError, &RequestContext) -> Option<Response> + Send + Sync>;
type Responder = Arc<dyn Fn(Response, &RequestContext) -> Response + Send + Sync>;

/// Application-owned exception policy. Reporters run before rendering. The
/// first renderer returning a response wins. Responders run in insertion order.
/// Callback authors must apply their own data minimization and redaction.
#[derive(Default, Clone)]
pub struct Exceptions {
    ignored: Vec<u16>,
    reporters: Vec<Reporter>,
    renderers: Vec<Renderer>,
    responders: Vec<Responder>,
    debug: bool,
}

tokio::task_local! {
    static EXCEPTIONS: (Exceptions, RequestContext);
}

impl Exceptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable verbose responses only in a development request context.
    pub fn debug(mut self, enabled: bool) -> Self {
        self.debug = enabled;
        self
    }

    /// Suppress reporting for this status while retaining the HTTP response.
    pub fn dont_report(mut self, status: u16) -> Self {
        self.ignored.push(status);
        self
    }

    pub fn report(
        mut self,
        callback: impl Fn(&AppError, &RequestContext) + Send + Sync + 'static,
    ) -> Self {
        self.reporters.push(Arc::new(callback));
        self
    }

    pub fn render(
        mut self,
        callback: impl Fn(&AppError, &RequestContext) -> Option<Response> + Send + Sync + 'static,
    ) -> Self {
        self.renderers.push(Arc::new(callback));
        self
    }

    pub fn respond(
        mut self,
        callback: impl Fn(Response, &RequestContext) -> Response + Send + Sync + 'static,
    ) -> Self {
        self.responders.push(Arc::new(callback));
        self
    }

    pub async fn scope<F: Future>(self, request: RequestContext, task: F) -> F::Output {
        EXCEPTIONS.scope((self, request), task).await
    }

    fn response(&self, error: &AppError, ctx: &RequestContext) -> Response {
        let status = error.status_code();
        if !self.ignored.contains(&status) {
            if self.reporters.is_empty() && status >= 500 {
                tracing::error!(status, trace_id = ctx.trace_id(), "Application error");
            }
            for reporter in &self.reporters {
                reporter(error, ctx);
            }
        }
        let mut response = self
            .renderers
            .iter()
            .find_map(|render| render(error, ctx))
            .unwrap_or_else(|| {
                let ctx = if self.debug {
                    ctx.clone()
                } else {
                    ctx.clone().suppress_debug()
                };
                let problem = error.to_problem_details(&ctx);
                let status = StatusCode::from_u16(problem.status)
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                (
                    status,
                    [(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/problem+json"),
                    )],
                    Json(problem),
                )
                    .into_response()
            });
        for respond in &self.responders {
            response = respond(response, ctx);
        }
        response
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        EXCEPTIONS
            .try_with(|(handler, request)| handler.response(&self, request))
            .unwrap_or_else(|_| {
                let request = match current_trace_id() {
                    Some(id) => {
                        RequestContext::with_trace_id("/unknown", "UNKNOWN", id.to_string())
                    }
                    None => RequestContext::new("/unknown", "UNKNOWN"),
                };
                Exceptions::new().response(&self, &request)
            })
    }
}
