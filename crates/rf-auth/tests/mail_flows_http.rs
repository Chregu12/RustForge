#![cfg(feature = "mail")]

use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body},
    http::{
        header::{CACHE_CONTROL, CONTENT_TYPE, REFERRER_POLICY},
        Method, Request, StatusCode,
    },
    response::Response,
    Router,
};
use jiff::Timestamp;
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rf_auth::{
    password_reset::routes::password_reset_routes, verification::routes::verification_routes,
    AuthResult, EmailVerification, PasswordHasher, PasswordReset, Resettable, Verifiable,
    VerificationClaims,
};
use rf_mail::MemoryMailer;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

const ACCOUNT_ID: i64 = 42;
const EMAIL: &str = "mail-flow@example.com";
const BASE_URL: &str = "https://app.rustforge.test";
const SECRET: &str = "only-a-local-mail-flow-test-signing-key";
const NEW_PASSWORD: &str = "local replacement password";

struct FixtureAccount {
    verified: bool,
    password_hash: String,
}

#[async_trait]
impl Verifiable for FixtureAccount {
    fn verification_email(&self) -> &str {
        EMAIL
    }

    fn verification_user_id(&self) -> i64 {
        ACCOUNT_ID
    }

    fn is_verified(&self) -> bool {
        self.verified
    }

    async fn mark_verified(&mut self) -> AuthResult<()> {
        self.verified = true;
        Ok(())
    }
}

#[async_trait]
impl Resettable for FixtureAccount {
    fn reset_email(&self) -> &str {
        EMAIL
    }

    fn reset_user_id(&self) -> i64 {
        ACCOUNT_ID
    }

    async fn update_password(&mut self, new_password_hash: String) -> AuthResult<()> {
        self.password_hash = new_password_hash;
        Ok(())
    }
}

struct Fixture {
    app: Router,
    mailer: Arc<MemoryMailer>,
    verification: Arc<EmailVerification>,
    reset: Arc<PasswordReset>,
}

impl Fixture {
    fn new() -> Self {
        let verification = Arc::new(EmailVerification::with_default_ttl(SECRET.to_owned()));
        let reset = Arc::new(PasswordReset::with_default_ttl(SECRET.to_owned()));
        let mailer = Arc::new(MemoryMailer::new());
        let app = verification_routes(verification.clone(), mailer.clone(), format!("{BASE_URL}/"))
            .merge(password_reset_routes(
                reset.clone(),
                mailer.clone(),
                BASE_URL.to_owned(),
            ));

        Self {
            app,
            mailer,
            verification,
            reset,
        }
    }

    async fn issue(&self, route: &str, subject: &str) -> String {
        let count = self.mailer.sent_count();
        let response = self
            .post(route, json!({"user_id": ACCOUNT_ID, "email": EMAIL}))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(self.mailer.sent_count(), count + 1);

        self.last_mail_link(subject)
    }

    fn last_mail_link(&self, subject: &str) -> String {
        let mail = self
            .mailer
            .last_message()
            .expect("verification or reset mail");
        assert_eq!(mail.to[0].email, EMAIL);
        assert_eq!(mail.subject, subject);
        let (_, href) = mail.html().unwrap().split_once("href=\"").unwrap();
        let (url, _) = href.split_once('"').unwrap();
        url.strip_prefix(BASE_URL).unwrap().to_owned()
    }

    async fn get(&self, route: &str) -> Response {
        self.app
            .clone()
            .oneshot(Request::builder().uri(route).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn post(&self, route: &str, payload: Value) -> Response {
        self.app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(route)
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn submit_reset(&self, token: &str, password: &str) -> Response {
        self.post(
            "/password/reset",
            json!({"token": token, "new_password": password}),
        )
        .await
    }
}

async fn assert_account_claims(response: Response) {
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let payload: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["user_id"], ACCOUNT_ID);
    assert_eq!(payload["email"], EMAIL);
}

#[tokio::test]
async fn verification_mail_link_matches_route_and_verifies_fixture_account() {
    let fixture = Fixture::new();
    let link = fixture
        .issue("/email/verify/send", "Verify Your Email Address")
        .await;
    let token = link.strip_prefix("/email/verify?token=").unwrap();
    let response = fixture.get(&link).await;
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    assert_eq!(response.headers()[REFERRER_POLICY], "no-referrer");
    assert_account_claims(response).await;

    let mut account = FixtureAccount {
        verified: false,
        password_hash: String::new(),
    };
    account
        .verify_email(token, &fixture.verification)
        .await
        .unwrap();
    assert!(account.is_verified());
}

#[tokio::test]
async fn model_verification_mail_link_matches_bundled_route() {
    let fixture = Fixture::new();
    let account = FixtureAccount {
        verified: false,
        password_hash: String::new(),
    };
    account
        .send_verification_email(
            fixture.mailer.as_ref(),
            &fixture.verification,
            &format!("{BASE_URL}/"),
        )
        .await
        .unwrap();
    let link = fixture.last_mail_link("Verify Your Email Address");
    assert!(link.starts_with("/email/verify?token="));
    assert_account_claims(fixture.get(&link).await).await;
}

#[tokio::test]
async fn model_reset_mail_delivers_a_token_for_the_reset_form() {
    let fixture = Fixture::new();
    let account = FixtureAccount {
        verified: true,
        password_hash: String::new(),
    };
    account
        .send_password_reset(
            fixture.mailer.as_ref(),
            &fixture.reset,
            &format!("{BASE_URL}/"),
        )
        .await
        .unwrap();
    let link = fixture.last_mail_link("Reset Your Password");
    let token = link.strip_prefix("/reset-password?token=").unwrap();
    assert_account_claims(fixture.submit_reset(token, NEW_PASSWORD).await).await;
}

#[tokio::test]
async fn mail_links_are_rejected_at_expiry() {
    let fixture = Fixture::new();
    let expired_verification = EmailVerification::new(SECRET.to_owned(), Duration::ZERO);
    let expired_reset = PasswordReset::new(SECRET.to_owned(), Duration::ZERO);
    let verification_token = expired_verification
        .generate_token(ACCOUNT_ID, EMAIL)
        .unwrap();
    let reset_token = expired_reset.generate_token(ACCOUNT_ID, EMAIL).unwrap();

    assert_eq!(
        fixture
            .get(&format!("/email/verify?token={verification_token}"))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        fixture
            .submit_reset(&reset_token, NEW_PASSWORD)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
}

#[test]
fn unrepresentable_mail_expiry_returns_an_error() {
    let ttl = Duration::from_secs(1_000_000_000_000_000);
    let verification = EmailVerification::new(SECRET.to_owned(), ttl);
    let reset = PasswordReset::new(SECRET.to_owned(), ttl);
    assert!(verification.generate_token(ACCOUNT_ID, EMAIL).is_err());
    assert!(reset.generate_token(ACCOUNT_ID, EMAIL).is_err());
}

#[tokio::test]
async fn reset_mail_token_validates_and_fixture_account_stores_a_new_hash() {
    let fixture = Fixture::new();
    let link = fixture
        .issue("/password/reset/request", "Reset Your Password")
        .await;
    let token = link.strip_prefix("/reset-password?token=").unwrap();
    let weak_password = fixture.submit_reset(token, "short").await;
    assert_eq!(weak_password.status(), StatusCode::BAD_REQUEST);
    assert_account_claims(fixture.submit_reset(token, NEW_PASSWORD).await).await;

    let hasher = PasswordHasher::bcrypt(4).unwrap();
    let old_password = "original fixture password";
    let mut account = FixtureAccount {
        verified: true,
        password_hash: hasher.hash(old_password).unwrap(),
    };
    account
        .reset_password(token, NEW_PASSWORD, &hasher, &fixture.reset)
        .await
        .unwrap();
    assert!(hasher.verify(NEW_PASSWORD, &account.password_hash).unwrap());
    assert!(!hasher.verify(old_password, &account.password_hash).unwrap());
    assert_ne!(account.password_hash, NEW_PASSWORD);
}

#[tokio::test]
async fn shared_key_mail_routes_reject_other_purposes_and_legacy_links() {
    let fixture = Fixture::new();
    let verification_link = fixture
        .issue("/email/verify/send", "Verify Your Email Address")
        .await;
    let verification_token = verification_link
        .strip_prefix("/email/verify?token=")
        .unwrap();
    let reset_link = fixture
        .issue("/password/reset/request", "Reset Your Password")
        .await;
    let reset_token = reset_link.strip_prefix("/reset-password?token=").unwrap();

    let now = Timestamp::now().as_second() as usize;
    let legacy_token = encode(
        &Header::new(Algorithm::HS256),
        &VerificationClaims {
            sub: ACCOUNT_ID,
            email: EMAIL.to_owned(),
            exp: now + 600,
            iat: now,
        },
        &EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap();

    for token in [reset_token, &legacy_token] {
        let response = fixture.get(&format!("/email/verify?token={token}")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    for token in [verification_token, &legacy_token] {
        let response = fixture.submit_reset(token, NEW_PASSWORD).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}
