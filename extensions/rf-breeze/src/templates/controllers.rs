//! Generated modules for starter customization. AuthService owns mutations.

pub const LOGIN_CONTROLLER: &str = "pub use rf_auth_scaffolding::handlers::LoginForm;\n";
pub const REGISTER_CONTROLLER: &str = "pub use rf_auth_scaffolding::handlers::RegisterForm;\n";
pub const PASSWORD_RESET_CONTROLLER: &str =
    "pub use rf_auth_scaffolding::handlers::{ForgotPasswordForm, ResetPasswordForm};\n";
pub const EMAIL_VERIFICATION_CONTROLLER: &str =
    "pub use rf_auth_scaffolding::{Notice, NotificationSink};\n";

pub const DASHBOARD_CONTROLLER: &str = r###"use axum::{http::{header, HeaderValue}, response::{Html, Response}, Extension};
use rf_auth_scaffolding::AuthenticatedUser;
use std::sync::Arc;

#[derive(Clone)]
pub struct FrontendTags(pub(crate) Arc<str>);

fn page(title: &str, content: &str, frontend: Option<Extension<FrontendTags>>) -> Html<String> {
    let tags = frontend.as_ref().map_or("", |Extension(tags)| tags.0.as_ref());
    Html(format!(r##"<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>{tags}</head><body class="breeze-page">{content}</body></html>"##))
}

pub async fn show_dashboard(frontend: Option<Extension<FrontendTags>>) -> Html<String> {
    page("Dashboard", r##"<h1>Dashboard</h1>
<a href="/profile">Profile</a><form action="/logout" method="post"><button>Sign out</button></form>"##, frontend)
}

pub async fn show_profile(
    Extension(user): Extension<AuthenticatedUser>,
    frontend: Option<Extension<FrontendTags>>,
) -> Html<String> {
    let escape = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;")
        .replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;");
    let name = escape(&user.name);
    let email = escape(&user.email);
    let verification = if user.email_verified { "Verified" } else { "Unverified" };
    page("Profile", &format!(r##"<h1>Profile</h1>
<dl><dt>Name</dt><dd>{name}</dd><dt>Email</dt><dd>{email}</dd><dt>Verification</dt><dd>{verification}</dd></dl>
<h2>Update profile</h2><form action="/user/profile-information" method="post">
<label>Name <input name="name" value="{name}" required></label>
<label>Email <input name="email" type="email" value="{email}" required></label>
<label>Current password <input name="current_password" type="password" autocomplete="current-password" required></label>
<label>Second factor code (if enrolled) <input name="code" autocomplete="one-time-code"></label>
<button>Update profile</button></form>
<h2>Change password</h2><form action="/user/password" method="post">
<label>Current password <input name="current_password" type="password" autocomplete="current-password" required></label>
<label>New password <input name="password" type="password" autocomplete="new-password" required></label>
<label>Confirm password <input name="password_confirmation" type="password" autocomplete="new-password" required></label>
<label>Second factor code (if enrolled) <input name="code" autocomplete="one-time-code"></label>
<button>Change password</button></form>
<h2>Sessions</h2><form action="/user/logout-other-sessions" method="post">
<label>Current password <input name="current_password" type="password" autocomplete="current-password" required></label>
<label>Second factor code (if enrolled) <input name="code" autocomplete="one-time-code"></label>
<button>Sign out other sessions</button></form><a href="/dashboard">Dashboard</a>"##), frontend)
}

pub async fn private_response(
    frontend: Option<Extension<FrontendTags>>,
    mut response: Response,
) -> Response {
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(if frontend.is_some() {
            "default-src 'none'; script-src 'self'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"
        } else {
            "default-src 'none'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"
        }),
    );
    response
}
"###;
