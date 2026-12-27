//! Mountable billing dashboard for a billable loaded by authenticated application middleware.

use crate::{customer::secure_billing_url, subscription::SubscriptionStatus, Spark};
use axum::{
    extract::{DefaultBodyLimit, OriginalUri, State},
    http::{header, HeaderValue, StatusCode},
    middleware,
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
    Extension, Form, Router,
};
use rf_cashier::{
    paddle::{PaddleApi, PaddleBilling, PaddleCancellation, PaddleStatus},
    Billable, CashierError, CashierResult,
};
use rf_web::{csrf_field, current_csrf_token, CsrfLayer, SessionFacade};
use serde::Deserialize;
use std::{fmt::Write, sync::Arc};

/// Customer stored in the application account record.
#[derive(Clone)]
pub enum PortalCustomer {
    Stripe(String),
    Paddle(String),
}

/// Insert this extension into each request after authenticating the user and
/// authorizing access to the billable. Load all values from trusted storage.
#[derive(Clone)]
pub struct PortalAccount {
    pub id: i64,
    pub model: &'static str,
    pub customer: PortalCustomer,
}

impl PortalAccount {
    fn change_notice(&self) -> String {
        format!("rf_spark.portal.change.{}.{}", self.model, self.id)
    }
}

#[async_trait::async_trait]
impl Billable for PortalAccount {
    fn billable_id(&self) -> i64 {
        self.id
    }
    fn billable_type(&self) -> &'static str {
        self.model
    }
    fn billable_email(&self) -> &str {
        ""
    }
    fn stripe_id(&self) -> Option<&str> {
        None
    }
    async fn set_stripe_id(&mut self, _: &str) -> CashierResult<()> {
        Err(CashierError::ConfigError(
            "Portal cannot change customer binding".into(),
        ))
    }
    fn pm_type(&self) -> Option<&str> {
        None
    }
    fn pm_last_four(&self) -> Option<&str> {
        None
    }
    fn trial_ends_at(&self) -> Option<time::OffsetDateTime> {
        None
    }
}

#[derive(Clone)]
struct StripeBackend {
    spark: Arc<Spark>,
    return_url: String,
}

/// Provider connections for the dashboard. Start with a single provider or
/// register both when each authenticated billable selects its own provider.
#[derive(Default, Clone)]
pub struct BillingPortal {
    stripe: Option<StripeBackend>,
    paddle: Option<(PaddleBilling, PaddleApi)>,
}

impl BillingPortal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set a fixed application-owned HTTPS return URL for Stripe sessions.
    pub fn with_stripe(
        mut self,
        spark: Arc<Spark>,
        return_url: impl Into<String>,
    ) -> Result<Self, crate::SparkError> {
        let return_url = return_url.into();
        if !secure_billing_url(&return_url) {
            return Err(crate::SparkError::ConfigError(
                "Invalid billing portal return URL".into(),
            ));
        }
        self.stripe = Some(StripeBackend { spark, return_url });
        Ok(self)
    }

    pub fn with_paddle(mut self, billing: PaddleBilling, api: PaddleApi) -> Self {
        self.paddle = Some((billing, api));
        self
    }

    /// Nest under the desired billing URL. Install session and account-resolution
    /// middleware outside this router. All POST actions verify the session token.
    pub fn router(self) -> Router {
        Router::new()
            .route("/", get(page).post(action))
            .with_state(self)
            .layer(DefaultBodyLimit::max(4096))
            .layer(CsrfLayer::new().bind_to_session())
            .layer(middleware::map_response(private_response))
    }

    fn stripe(&self) -> Result<&StripeBackend, StatusCode> {
        self.stripe.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)
    }

    fn paddle(&self) -> Result<&(PaddleBilling, PaddleApi), StatusCode> {
        self.paddle.as_ref().ok_or(StatusCode::SERVICE_UNAVAILABLE)
    }
}

async fn private_response(mut response: Response) -> Response {
    let message = match response.status() {
        StatusCode::UNAUTHORIZED => Some("Sign in to open billing."),
        StatusCode::FORBIDDEN => Some("Your billing form expired. Reload the page and try again."),
        StatusCode::NOT_FOUND => Some("This billing item is unavailable for your account."),
        StatusCode::CONFLICT => Some("This subscription changed. Reload the billing page."),
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE => {
            Some("Billing is temporarily unavailable. Try again later.")
        }
        _ => None,
    };
    if let Some(message) = message {
        response = (response.status(), message).into_response();
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'none'; style-src 'unsafe-inline'; form-action 'self' https:; frame-ancestors 'none'; base-uri 'none'",
    ));
    response
}

struct SubscriptionRow {
    id: String,
    label: String,
    status: &'static str,
    ends_at: Option<String>,
    action: Option<(&'static str, &'static str)>,
}

struct InvoiceRow {
    id: String,
    label: String,
    downloadable: bool,
}

async fn page(
    State(portal): State<BillingPortal>,
    account: Option<Extension<PortalAccount>>,
) -> Result<Html<String>, StatusCode> {
    let Extension(account) = account.ok_or(StatusCode::UNAUTHORIZED)?;
    let token = current_csrf_token().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let (subscriptions, invoices): (Vec<_>, Vec<_>) = match &account.customer {
        PortalCustomer::Stripe(customer) => {
            let backend = portal.stripe()?;
            let context = backend.spark.customer(&account.id.to_string(), customer);
            let subscriptions = context.subscriptions().await.map_err(provider_error)?;
            let invoices = context.invoices().await.map_err(provider_error)?;
            let subscriptions = subscriptions
                .into_iter()
                .map(|row| {
                    let current = matches!(
                        row.stripe_status,
                        SubscriptionStatus::Active | SubscriptionStatus::Trialing
                    );
                    SubscriptionRow {
                        action: subscription_action(current, row.on_grace_period()),
                        status: stripe_status(row.stripe_status),
                        id: row.stripe_id,
                        label: row.name,
                        ends_at: row
                            .ends_at
                            .map(|date| date.strftime("%Y-%m-%d").to_string()),
                    }
                })
                .collect();
            let invoices = invoices
                .into_iter()
                .map(|row| InvoiceRow {
                    label: format!(
                        "{} · {}",
                        row.number.as_deref().unwrap_or(&row.id),
                        row.period_end.strftime("%Y-%m-%d")
                    ),
                    downloadable: row.pdf_url.as_deref().is_some_and(secure_billing_url),
                    id: row.id,
                })
                .collect();
            (subscriptions, invoices)
        }
        PortalCustomer::Paddle(customer) => {
            let (billing, _) = portal.paddle()?;
            let (subscriptions, invoices) = billing
                .customer_history(&account, customer)
                .await
                .map_err(paddle_error)?;
            let subscriptions = subscriptions
                .into_iter()
                .map(|row| {
                    let current = row.status.is_some_and(|status| {
                        matches!(status, PaddleStatus::Active | PaddleStatus::Trialing)
                    });
                    SubscriptionRow {
                        action: subscription_action(current, row.on_grace_period()),
                        status: paddle_status(row.status),
                        label: row.id.clone(),
                        id: row.id,
                        ends_at: row
                            .scheduled_cancellation_at
                            .map(|date| date.date().to_string()),
                    }
                })
                .collect();
            let invoices = invoices
                .into_iter()
                .map(|row| InvoiceRow {
                    label: format!("{} · {}", row.id, row.occurred_at.date()),
                    downloadable: true,
                    id: row.id,
                })
                .collect();
            (subscriptions, invoices)
        }
    };
    Ok(Html(render(
        &csrf_field(&token),
        &subscriptions,
        &invoices,
        SessionFacade::has(&account.change_notice()),
    )))
}

fn subscription_action(active: bool, scheduled: bool) -> Option<(&'static str, &'static str)> {
    if scheduled {
        Some(("resume", "Keep subscription"))
    } else {
        active.then_some(("cancel", "Cancel at period end"))
    }
}

fn stripe_status(status: SubscriptionStatus) -> &'static str {
    match status {
        SubscriptionStatus::Active => "Active",
        SubscriptionStatus::Trialing => "Trial",
        SubscriptionStatus::PastDue => "Past due",
        SubscriptionStatus::Canceled => "Canceled",
        SubscriptionStatus::Unpaid => "Unpaid",
        SubscriptionStatus::Incomplete | SubscriptionStatus::IncompleteExpired => "Incomplete",
        SubscriptionStatus::Paused => "Paused",
        SubscriptionStatus::Unknown => "Unknown",
    }
}

fn paddle_status(status: Option<PaddleStatus>) -> &'static str {
    match status {
        Some(PaddleStatus::Active) => "Active",
        Some(PaddleStatus::Trialing) => "Trial",
        Some(PaddleStatus::PastDue) => "Past due",
        Some(PaddleStatus::Paused) => "Paused",
        Some(PaddleStatus::Canceled) => "Canceled",
        None => "Pending provider confirmation",
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Portal,
    Invoice,
    Cancel,
    Resume,
}

#[derive(Deserialize)]
struct PortalForm {
    action: Action,
    #[serde(default)]
    id: String,
}

async fn action(
    State(portal): State<BillingPortal>,
    account: Option<Extension<PortalAccount>>,
    OriginalUri(uri): OriginalUri,
    Form(form): Form<PortalForm>,
) -> Result<Response, StatusCode> {
    let Extension(account) = account.ok_or(StatusCode::UNAUTHORIZED)?;
    let redirect = match &account.customer {
        PortalCustomer::Stripe(customer) => {
            let backend = portal.stripe()?;
            let context = backend.spark.customer(&account.id.to_string(), customer);
            match form.action {
                Action::Portal => Some(
                    context
                        .billing_portal_url(&backend.return_url)
                        .await
                        .map_err(provider_error)?,
                ),
                Action::Invoice => Some(
                    context
                        .download_invoice(&form.id)
                        .await
                        .map_err(stripe_resource_error)?,
                ),
                Action::Cancel | Action::Resume => {
                    crate::subscription::portal_cancellation(
                        backend.spark.stripe(),
                        customer,
                        &form.id,
                        matches!(form.action, Action::Cancel),
                    )
                    .await
                    .map_err(stripe_resource_error)?;
                    None
                }
            }
        }
        PortalCustomer::Paddle(customer) => {
            let (billing, api) = portal.paddle()?;
            match form.action {
                Action::Portal => Some(
                    billing
                        .portal_url(api, &account, customer)
                        .await
                        .map_err(paddle_error)?,
                ),
                Action::Invoice => {
                    billing
                        .transaction_for(account.model, account.id, &form.id)
                        .await
                        .map_err(paddle_error)?
                        .filter(|invoice| invoice.customer_id == *customer)
                        .ok_or(StatusCode::NOT_FOUND)?;
                    Some(
                        billing
                            .invoice_url(api, &account, &form.id)
                            .await
                            .map_err(paddle_error)?,
                    )
                }
                Action::Cancel | Action::Resume => {
                    let subscription = billing
                        .subscription_for(account.model, account.id, &form.id)
                        .await
                        .map_err(paddle_error)?
                        .filter(|subscription| subscription.customer_id == *customer)
                        .ok_or(StatusCode::NOT_FOUND)?;
                    if matches!(form.action, Action::Cancel) {
                        if subscription.scheduled_cancellation_at.is_some()
                            || !matches!(
                                subscription.status,
                                Some(PaddleStatus::Active | PaddleStatus::Trialing)
                            )
                        {
                            return Err(StatusCode::CONFLICT);
                        }
                        billing
                            .cancel_subscription(
                                api,
                                &account,
                                &form.id,
                                PaddleCancellation::NextBillingPeriod,
                            )
                            .await
                            .map_err(paddle_error)?;
                    } else {
                        if !subscription.on_grace_period() {
                            return Err(StatusCode::CONFLICT);
                        }
                        billing
                            .remove_scheduled_cancellation(api, &account, &form.id)
                            .await
                            .map_err(paddle_error)?;
                    }
                    None
                }
            }
        }
    };
    if let Some(url) = redirect.filter(|url| secure_billing_url(url)) {
        return Ok(Redirect::to(&url).into_response());
    }
    // Use a local absolute path even when the route is mounted behind a prefix.
    let path = uri.path();
    if path.starts_with("//") || path.contains('\\') {
        return Err(StatusCode::BAD_REQUEST);
    }
    SessionFacade::flash(account.change_notice(), true.into());
    Ok(Redirect::to(path).into_response())
}

fn provider_error(_: crate::SparkError) -> StatusCode {
    StatusCode::BAD_GATEWAY
}

fn stripe_resource_error(error: crate::SparkError) -> StatusCode {
    match error {
        crate::SparkError::InvalidRequest(_) => StatusCode::NOT_FOUND,
        _ => provider_error(error),
    }
}

fn paddle_error(error: CashierError) -> StatusCode {
    match error {
        CashierError::CustomerNotFound(_) | CashierError::SubscriptionNotFound(_) => {
            StatusCode::NOT_FOUND
        }
        _ => StatusCode::BAD_GATEWAY,
    }
}

fn escape(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            character => output.push(character),
        }
    }
    output
}

fn form(html: &mut String, csrf: &str, action: &str, id: &str, button: &str) {
    let _ = write!(html, "<form method=\"post\">{csrf}<input type=\"hidden\" name=\"action\" value=\"{action}\"><input type=\"hidden\" name=\"id\" value=\"{}\"><button type=\"submit\">{button}</button></form>", escape(id));
}

fn render(
    csrf: &str,
    subscriptions: &[SubscriptionRow],
    invoices: &[InvoiceRow],
    changed: bool,
) -> String {
    let mut page = String::from(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Billing</title>
<style>
  :root { color-scheme: light; font: 16px/1.55 system-ui, sans-serif; color: #1c292a; background: #f4f7f7; }
  body { margin: 0; }
  main { max-width: 50rem; margin-inline: auto; padding: clamp(1rem, 4vw, 3rem); }
  h1 { font-size: clamp(2rem, 5vw, 3rem); margin-block: 0 1rem; }
  h2 { margin-block: 2rem .5rem; font-size: 1.25rem; }
  ul { list-style: none; display: grid; gap: .5rem; padding: 0; margin: 0; }
  li { background: white; border: 1px solid #cfdcdb; border-radius: .5rem; padding: .75rem 1rem;
       display: flex; align-items: center; flex-wrap: wrap; gap: .5rem 1rem; overflow-wrap: anywhere; }
  li form { margin-left: auto; }
  li span, li time { color: #465e5e; }
  button { color: #fff; background: #285b59; font: inherit; font-weight: 600; cursor: pointer;
           border: 1px solid transparent; border-radius: .4rem; padding: .45rem .85rem; }
  li button { color: #184847; background: #eef5f5; border-color: #bdd0cf; }
  button:hover { filter: brightness(.92); }
  button:focus-visible { outline: 3px solid #086b8a; outline-offset: 2px; }
</style>
</head>
<body><main><h1>Billing</h1>"#,
    );
    if changed {
        page.push_str("<p role=\"status\">Your change was sent to the billing provider.</p>");
    }
    form(&mut page, csrf, "portal", "", "Manage payment details");
    page.push_str("<h2>Subscriptions</h2>");
    if subscriptions.is_empty() {
        page.push_str("<p>No subscriptions available.</p>");
    }
    page.push_str("<ul>");
    for row in subscriptions {
        let _ = write!(
            page,
            "<li><strong>{}</strong> <span>{}</span>",
            escape(&row.label),
            row.status
        );
        if let Some(date) = &row.ends_at {
            let _ = write!(page, " <time datetime=\"{date}\">{date}</time>");
        }
        if let Some((action, button)) = row.action {
            form(&mut page, csrf, action, &row.id, button);
        }
        page.push_str("</li>");
    }
    page.push_str("</ul><h2>Invoices</h2>");
    if invoices.is_empty() {
        page.push_str("<p>No invoices available.</p>");
    }
    page.push_str("<ul>");
    for row in invoices {
        let _ = write!(page, "<li>{}", escape(&row.label));
        if row.downloadable {
            form(&mut page, csrf, "invoice", &row.id, "Download invoice");
        }
        page.push_str("</li>");
    }
    page.push_str("</ul></main></body></html>");
    page
}

#[cfg(test)]
#[path = "portal_tests.rs"]
mod tests;
