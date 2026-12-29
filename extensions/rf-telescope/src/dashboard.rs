//! Web dashboard for Telescope monitoring

use crate::{EntryType, Telescope};
use axum::{
    extract::{OriginalUri, Path, Query, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

/// Dashboard state
#[derive(Clone)]
pub struct Dashboard {
    telescope: Telescope,
    allowed: Option<Vec<EntryType>>,
}

impl Dashboard {
    /// Create a new dashboard
    pub fn new(telescope: Telescope) -> Self {
        Self {
            telescope,
            allowed: None,
        }
    }

    /// Mount behind your own authentication and authorization middleware.
    pub fn router(self) -> Router {
        if !self.telescope.is_enabled() {
            return Router::new();
        }
        let state = Arc::new(self);

        Router::new()
            .route("/", get(index_handler))
            .route("/api/stats", get(stats_handler))
            .route("/api/entry/{id}", get(detail_handler))
            .route("/api/pulse", get(pulse_handler))
            .route(
                "/dashboard.js",
                get(|| async { javascript(include_str!("dashboard.js")) }),
            )
            .route(
                "/pulse-panel.js",
                get(|| async { javascript(include_str!("pulse/panel.js")) }),
            )
            .route("/api/{kind}", get(entries_handler))
            .layer(axum::middleware::map_response(no_cache))
            .with_state(state)
    }

    /// Mount an operator dashboard restricted to explicit watcher types. The
    /// same scope protects lists, totals, and direct links to individual entries.
    pub fn authorized_types(
        mut self,
        allowed: Vec<EntryType>,
        check: impl Fn(&Request) -> bool + Clone + Send + Sync + 'static,
    ) -> Router {
        self.allowed = Some(allowed);
        self.authorized(check)
    }

    fn allows(&self, kind: &EntryType) -> bool {
        self.allowed
            .as_ref()
            .is_none_or(|allowed| allowed.contains(kind))
    }

    /// Check the application's authenticated operator identity on every request.
    pub fn authorized(
        self,
        check: impl Fn(&Request) -> bool + Clone + Send + Sync + 'static,
    ) -> Router {
        if !self.telescope.is_enabled() {
            return Router::new();
        }
        authorize(self.router(), check)
    }
}

pub(crate) fn authorize(
    router: Router,
    check: impl Fn(&Request) -> bool + Clone + Send + Sync + 'static,
) -> Router {
    router.route_layer(middleware::from_fn(move |request: Request, next: Next| {
        let allowed = check(&request);
        async move {
            if allowed {
                next.run(request).await
            } else {
                no_cache(StatusCode::FORBIDDEN.into_response()).await
            }
        }
    }))
}

pub(crate) async fn no_cache(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

/// Query parameters for filtering entries
#[derive(Debug, Deserialize)]
struct EntryQuery {
    #[serde(default)]
    page: usize,
    #[serde(default = "default_per_page")]
    per_page: usize,
    tag: Option<String>,
}

fn default_per_page() -> usize {
    20
}

/// Start the dashboard server
pub async fn serve(telescope: Telescope, addr: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        telescope.is_enabled(),
        "Telescope is disabled in this environment"
    );
    let bind_addr = tokio::net::lookup_host(addr)
        .await?
        .find(|address| address.ip().is_loopback())
        .ok_or_else(|| {
            anyhow::anyhow!("The standalone Telescope dashboard requires a loopback address")
        })?;
    let dashboard = Dashboard::new(telescope);
    let app = dashboard.router();

    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    println!(
        "Telescope dashboard running on http://{}",
        listener.local_addr()?
    );

    axum::serve(listener, app).await?;
    Ok(())
}

/// Index page handler
async fn index_handler(
    State(dashboard): State<Arc<Dashboard>>,
    OriginalUri(uri): OriginalUri,
) -> impl IntoResponse {
    let options = EntryType::all_types()
        .iter()
        .filter(|kind| dashboard.allows(kind))
        .map(EntryType::section)
        .map(|section| format!("<option>{section}</option>"))
        .collect::<String>();
    let pulse = dashboard.allowed.is_none();
    let template = include_str!("dashboard.html")
        .replace("{{watcher-types}}", &options)
        .replace(
            "{{pulse-heading}}",
            if pulse { "<h2>Pulse</h2>" } else { "" },
        );
    dashboard_page_with_pulse(uri.path(), &template, pulse)
}

pub(crate) fn javascript(source: &'static str) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        source,
    )
}

#[cfg(feature = "distributed-pulse")]
pub(crate) fn dashboard_page(path: &str, template: &str) -> impl IntoResponse {
    dashboard_page_with_pulse(path, template, true)
}

fn dashboard_page_with_pulse(path: &str, template: &str, pulse: bool) -> impl IntoResponse {
    let path = path
        .trim_end_matches('/')
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let html = template
        .replace(
            "{{pulse-panel}}",
            if pulse {
                include_str!("pulse/panel.html")
            } else {
                ""
            },
        )
        .replace("./dashboard.js", &format!("{path}/dashboard.js"));
    (
        [(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
        )],
        Html(html),
    )
}

/// Return counts from one consistent snapshot, even while requests arrive.
async fn stats_handler(State(dashboard): State<Arc<Dashboard>>) -> impl IntoResponse {
    match dashboard
        .telescope
        .storage()
        .stats(dashboard.allowed.as_deref())
        .await
    {
        Ok(stats) => Json(stats).into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

/// Apply the same bounds to each tab and to the combined history.
async fn entries_handler(
    State(dashboard): State<Arc<Dashboard>>,
    Path(kind): Path<String>,
    Query(params): Query<EntryQuery>,
) -> Response {
    let entry_type = if kind == "entries" {
        None
    } else {
        let Some(entry_type) = EntryType::all_types()
            .into_iter()
            .find(|entry| entry.section() == kind)
        else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if !dashboard.allows(&entry_type) {
            return StatusCode::NOT_FOUND.into_response();
        }
        Some(entry_type)
    };
    let per_page = params.per_page.clamp(1, 200);
    if params.tag.as_ref().is_some_and(|tag| tag.len() > 128) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok((entries, total)) = dashboard
        .telescope
        .storage()
        .try_paginate_visible(
            entry_type,
            dashboard.allowed.as_deref(),
            params.tag.as_deref(),
            params.page,
            per_page,
        )
        .await
    else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    Json(json!({
        (kind): entries,
        "total": total,
        "page": params.page,
        "per_page": per_page,
    }))
    .into_response()
}

async fn detail_handler(
    State(dashboard): State<Arc<Dashboard>>,
    Path(id): Path<String>,
) -> Response {
    match dashboard.telescope.storage().try_get(&id).await {
        Ok(Some(entry)) if dashboard.allows(&entry.entry_type) => Json(entry).into_response(),
        Ok(_) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct PulseQuery {
    hours: Option<i64>,
}

impl PulseQuery {
    pub(crate) fn hours(self) -> Result<i64, StatusCode> {
        let hours = self.hours.unwrap_or(1);
        if !matches!(hours, 1 | 6 | 24 | 168) {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(hours)
    }
}

#[derive(Default, serde::Serialize)]
struct PulseGroup {
    count: u64,
    failures: u64,
    slow: u64,
    measured: u64,
    total_duration_ms: f64,
}

async fn pulse_handler(
    State(dashboard): State<Arc<Dashboard>>,
    Query(query): Query<PulseQuery>,
) -> Response {
    if dashboard.allowed.is_some() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let hours = match query.hours() {
        Ok(hours) => hours,
        Err(status) => return status.into_response(),
    };
    #[cfg(feature = "distributed-pulse")]
    if let Some(pulse) = &dashboard.telescope.pulse {
        return crate::pulse::dashboard::snapshot_response(pulse, hours).await;
    }
    let Ok((entries, _)) = dashboard
        .telescope
        .storage()
        .try_paginate(None, None, 0, 10_000)
        .await
    else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let since = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(hours);
    let mut groups = std::collections::BTreeMap::<&str, PulseGroup>::new();
    for entry in entries
        .into_iter()
        .take_while(|entry| entry.created_at >= since)
    {
        let kind = entry.entry_type.section();
        let group = groups.entry(kind).or_default();
        group.count += 1;
        let duration = entry.content["duration_ms"]
            .as_f64()
            .filter(|value| *value >= 0.0);
        let failed = entry.entry_type == EntryType::Exception
            || entry.content["status"]
                .as_u64()
                .is_some_and(|value| value >= 500)
            || entry.content["status"] == "failed";
        group.failures += u64::from(failed);
        if let Some(duration) = duration {
            group.measured += 1;
            group.total_duration_ms += duration;
            group.slow += u64::from(duration >= 1000.0 || entry.content["is_slow"] == true);
        }
    }
    Json(json!({"hours":hours, "groups":groups})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Entry;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::ServiceExt;

    async fn get(app: &Router, path: &str) -> Response {
        app.clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn json(app: &Router, path: &str) -> serde_json::Value {
        let response = get(app, path).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn paginates_all_tabs_and_reports_consistent_counts() {
        let telescope = Telescope::new().enabled_in_production(true);
        for i in 0..230 {
            telescope
                .storage()
                .store(Entry::new(EntryType::Request, json!({"i":i})))
                .await;
        }
        telescope
            .storage()
            .store(Entry::new(EntryType::Job, json!({})))
            .await;
        let app = Dashboard::new(telescope).router();

        let stats = json(&app, "/api/stats").await;
        assert_eq!(stats["total_entries"], 231);
        assert_eq!(stats["requests"], 230);
        assert_eq!(stats["jobs"], 1);
        let first = json(&app, "/api/requests?per_page=9999").await;
        assert_eq!(first["requests"].as_array().unwrap().len(), 200);
        assert_eq!(first["total"], 230);
        let last = json(&app, "/api/requests?per_page=200&page=1").await;
        assert_eq!(last["requests"].as_array().unwrap().len(), 30);
        let empty = json(
            &app,
            &format!("/api/entries?page={}&per_page=200", usize::MAX),
        )
        .await;
        assert_eq!(empty["entries"], json!([]));
        let one = json(&app, "/api/entries?per_page=0").await;
        assert_eq!(one["per_page"], 1);
        assert_eq!(one["entries"].as_array().unwrap().len(), 1);
        for kind in ["jobs", "mail", "exceptions", "queries", "cache"] {
            let section = json(&app, &format!("/api/{kind}")).await;
            assert_eq!(
                section[kind].as_array().unwrap().len(),
                usize::from(kind == "jobs")
            );
        }
        assert_eq!(
            get(&app, "/api/unknown").await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn production_requires_opt_in() {
        // Each environment is isolated from other parallel tests.
        const CHILD: &str = "RF_TELESCOPE_ENV_TEST";
        if std::env::var_os(CHILD).is_some() {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let telescope = Telescope::new().watch_requests();
                assert!(!telescope.is_enabled());
                let app = Dashboard::new(telescope.clone()).router();
                for path in ["/", "/api/stats", "/api/entries"] {
                    assert_eq!(get(&app, path).await.status(), StatusCode::NOT_FOUND);
                }
                assert!(telescope.clone().serve("127.0.0.1:0").await.is_err());
                let opted_in = telescope.enabled_in_production(true);
                assert!(opted_in.is_enabled());
                assert!(opted_in.clone().serve("0.0.0.0:0").await.is_err());
                assert_eq!(
                    get(&Dashboard::new(opted_in).router(), "/").await.status(),
                    StatusCode::OK
                );
            });
            println!("telescope-env-probe-passed");
            return;
        }
        for (app_env, rust_env) in [(" Production ", "testing"), ("local", "PROD")] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .env(CHILD, "1")
                .env("APP_ENV", app_env)
                .env("RUST_ENV", rust_env)
                .args([
                    "--exact",
                    "dashboard::tests::production_requires_opt_in",
                    "--nocapture",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("telescope-env-probe-passed"));
        }
    }
}
