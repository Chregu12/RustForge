//! RustForge showcase: Accept-Language-negotiated localized API endpoints.
//!
//! Demonstrates the `rf-i18n` axum integration:
//!
//! - [`rf_i18n::AcceptLanguage`] negotiates against the available catalogs,
//!   honors a supported `?locale=` override, and selects the configured default
//!   when no preference matches.
//! - The response includes `Content-Language` and `Vary: Accept-Language`.
//! - An immutable shared catalog supplies a lightweight translation view per request.
//! - Plural-sensitive translations via `I18n::t_plural()` cover the German
//!   `one / other` rule and the English `zero / one / other` rule out of the box.
//!
//! Routes (served on http://127.0.0.1:3009):
//!   GET /greet           — {"locale":"de","message":"Willkommen!"}
//!   GET /items?count=N   — {"locale":"de","count":3,"summary":"3 Artikel"}
//!
//! Run:
//!   cargo run -p i18n-localized-api
//!   curl -H 'Accept-Language: de' http://127.0.0.1:3009/greet
//!   curl -H 'Accept-Language: fr' 'http://127.0.0.1:3009/items?count=5'
//!   curl 'http://127.0.0.1:3009/greet?locale=de'

use std::sync::Arc;

use axum::{
    extract::{Extension, Query},
    http::HeaderMap,
    routing::get,
    Json, Router,
};
use rf_i18n::{AcceptLanguage, I18n, TranslationCatalog};
use serde::Deserialize;

// ---------------------------------------------------------------------------
// I18n setup
// ---------------------------------------------------------------------------

/// Build a shared `I18n` instance with English, German, and French catalogs.
fn build_i18n() -> Arc<I18n> {
    let en = TranslationCatalog::new("en")
        .add("greeting", serde_json::Value::String("Welcome!".into()))
        .add(
            "items",
            serde_json::json!({
                "zero":  "No items",
                "one":   "1 item",
                "other": "{{count}} items"
            }),
        );

    let de = TranslationCatalog::new("de")
        .add("greeting", serde_json::Value::String("Willkommen!".into()))
        .add(
            "items",
            serde_json::json!({
                "one":   "1 Artikel",
                "other": "{{count}} Artikel"
            }),
        );

    let fr = TranslationCatalog::new("fr")
        .add("greeting", serde_json::Value::String("Bienvenue !".into()))
        .add(
            "items",
            serde_json::json!({
                "one":   "{{count}} article",
                "other": "{{count}} articles"
            }),
        );

    Arc::new(
        I18n::new("en")
            .fallback("en")
            .add_catalog(en)
            .add_catalog(de)
            .add_catalog(fr),
    )
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// GET /greet — returns a locale-aware greeting.
///
/// `AcceptLanguage` resolves the locale from `?locale=` or `Accept-Language`.
/// `Extension(i18n)` is the shared catalog injected at router-build time.
async fn greet(
    language: AcceptLanguage,
    Extension(i18n): Extension<Arc<I18n>>,
) -> (HeaderMap, Json<serde_json::Value>) {
    let local = i18n.for_locale(&language.0);
    let message = local
        .t("greeting", None)
        .unwrap_or_else(|_| "Welcome!".into());
    (
        language.response_headers(),
        Json(serde_json::json!({ "locale": language.0, "message": message })),
    )
}

/// Query params for `/items`.
#[derive(Deserialize)]
struct ItemsQuery {
    count: Option<i64>,
}

/// GET /items?count=N — returns a locale-aware, plural-sensitive item summary.
async fn items(
    language: AcceptLanguage,
    Extension(i18n): Extension<Arc<I18n>>,
    Query(params): Query<ItemsQuery>,
) -> (HeaderMap, Json<serde_json::Value>) {
    let count = params.count.unwrap_or(0);
    let local = i18n.for_locale(&language.0);
    let summary = local
        .t_plural("items", count)
        .unwrap_or_else(|_| format!("{count} items"));
    (
        language.response_headers(),
        Json(serde_json::json!({ "locale": language.0, "count": count, "summary": summary })),
    )
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

/// Build the axum app.  The `Arc<I18n>` is shared across all requests via an
/// axum `Extension` layer — no `State<…>` wrapper needed for this pattern.
fn build_app(i18n: Arc<I18n>) -> Router {
    Router::new()
        .route("/greet", get(greet))
        .route("/items", get(items))
        .layer(Extension(i18n))
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    let i18n = build_i18n();
    let app = build_app(i18n);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:3009")
        .await
        .expect("bind");
    println!("i18n-localized-api listening on http://127.0.0.1:3009");
    axum::serve(listener, app).await.expect("serve");
}

// ---------------------------------------------------------------------------
// Tests — drive the real axum router via tower's `oneshot`
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt; // for `.oneshot()`

    /// Send `req` through a fresh app; return (status, parsed JSON body).
    async fn call(req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let resp = build_app(build_i18n()).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    // -- /greet ---------------------------------------------------------------

    /// No header and no query param → falls back to English.
    #[tokio::test]
    async fn greet_defaults_to_english() {
        let req = Request::builder()
            .uri("/greet")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["locale"], "en");
        assert_eq!(body["message"], "Welcome!");
    }

    /// `Accept-Language: de-DE,de;q=0.9,en;q=0.8` → primary tag "de".
    #[tokio::test]
    async fn greet_german_via_accept_language() {
        let req = Request::builder()
            .uri("/greet")
            .header("accept-language", "de-DE,de;q=0.9,en;q=0.8")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["locale"], "de");
        assert_eq!(body["message"], "Willkommen!");
    }

    /// French greeting via `Accept-Language`.
    #[tokio::test]
    async fn greet_french_via_accept_language() {
        let req = Request::builder()
            .uri("/greet")
            .header("accept-language", "fr")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["locale"], "fr");
        assert_eq!(body["message"], "Bienvenue !");
    }

    /// `?locale=fr` overrides `Accept-Language: de`.
    #[tokio::test]
    async fn greet_locale_query_param_overrides_header() {
        let req = Request::builder()
            .uri("/greet?locale=fr")
            .header("accept-language", "de")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["locale"], "fr");
        assert_eq!(body["message"], "Bienvenue !");
    }

    // -- /items ---------------------------------------------------------------

    /// English plural: singular "1 item".
    #[tokio::test]
    async fn items_singular_english() {
        let req = Request::builder()
            .uri("/items?count=1")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["summary"], "1 item");
        assert_eq!(body["count"], 1);
    }

    /// English plural: multiple "5 items".
    #[tokio::test]
    async fn items_plural_english() {
        let req = Request::builder()
            .uri("/items?count=5")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["summary"], "5 items");
    }

    /// English plural: zero uses "zero" catalog key → "No items".
    #[tokio::test]
    async fn items_zero_english() {
        let req = Request::builder()
            .uri("/items?count=0")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["summary"], "No items");
    }

    /// German plural (one/other rules) with count=3 → "3 Artikel".
    #[tokio::test]
    async fn items_plural_german() {
        let req = Request::builder()
            .uri("/items?count=3")
            .header("accept-language", "de")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["locale"], "de");
        assert_eq!(body["summary"], "3 Artikel");
    }

    /// German singular: count=1 → "1 Artikel".
    #[tokio::test]
    async fn items_singular_german() {
        let req = Request::builder()
            .uri("/items?count=1")
            .header("accept-language", "de")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["summary"], "1 Artikel");
    }

    /// Unknown locale falls back to English translations.
    #[tokio::test]
    async fn greet_unknown_locale_falls_back_to_english() {
        let req = Request::builder()
            .uri("/greet")
            .header("accept-language", "xx")
            .body(Body::empty())
            .unwrap();
        let (status, body) = call(req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["locale"], "en");
        assert_eq!(body["message"], "Welcome!");
    }
}

#[cfg(test)]
mod loopback_tests {
    use super::*;
    use serde_json::{json, Value};
    use std::{collections::HashMap, net::SocketAddr, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::Barrier,
    };

    struct Reply {
        headers: HashMap<String, String>,
        body: Value,
    }

    async fn request(addr: SocketAddr, path: &str, languages: &[&str]) -> Reply {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let headers: String = languages
                .iter()
                .map(|value| format!("Accept-Language: {value}\r\n"))
                .collect();
            let wire = format!(
                "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{headers}\r\n"
            );
            stream.write_all(wire.as_bytes()).await.unwrap();
            let mut reply = Vec::new();
            stream.read_to_end(&mut reply).await.unwrap();
            let separator = reply
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .unwrap();
            let mut head = std::str::from_utf8(&reply[..separator]).unwrap().lines();
            assert!(head.next().unwrap().starts_with("HTTP/1.1 200 "));
            let headers = head
                .map(|line| {
                    let (name, value) = line.split_once(':').unwrap();
                    (name.to_ascii_lowercase(), value.trim().to_owned())
                })
                .collect();
            let body = serde_json::from_slice(&reply[separator + 4..]).unwrap();
            Reply { headers, body }
        })
        .await
        .expect("local HTTP request completed")
    }

    async fn serve(app: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (addr, task)
    }

    fn extended_catalog() -> Arc<I18n> {
        let base = build_i18n();
        Arc::new(
            (*base).clone()
                .add_catalog(TranslationCatalog::new("de_CH").add("greeting", json!("Grüezi!")))
                .add_catalog(TranslationCatalog::new("zh-Hant").add("greeting", json!("你好！")))
                .add_catalog(
                    TranslationCatalog::new("ru")
                        .add("items", json!({"one":"{{count}} товар","few":"{{count}} товара","many":"{{count}} товаров"})),
                )
                .add_catalog(TranslationCatalog::new("ar")
                    .add("greeting", json!("مرحبًا!"))
                    .add("items", json!({"zero":"صفر","one":"واحد","two":"اثنان","few":"قليل","many":"كثير","other":"آخر"}))),

        )
    }

    #[tokio::test]
    async fn negotiated_http_respects_available_variants_weights_and_wildcards() {
        let (addr, task) = serve(build_app(extended_catalog())).await;
        let cases: &[(&str, &[&str], &str, &str)] = &[
            ("/greet", &[], "en", "Welcome!"),
            (
                "/greet",
                &["ru;q=0.9, fr;q=0.8", "de-CH;q=0.95"],
                "de-ch",
                "Grüezi!",
            ),
            ("/greet", &["zh-Hant-TW;q=1, en;q=0.7"], "zh-hant", "你好！"),
            ("/greet", &["de-AT;q=0.9, fr;q=0.6"], "de", "Willkommen!"),
            ("/greet", &["fr;q=0.5, de;q=0.5"], "fr", "Bienvenue !"),
            (
                "/greet",
                &["fr;q=NaN, fr;q=1.001, de;q=0.7"],
                "de",
                "Willkommen!",
            ),
            ("/greet", &["de-CH;q=0, de;q=0.9"], "de", "Willkommen!"),
            ("/greet", &["de;q=0, de;q=1, fr;q=0.7"], "fr", "Bienvenue !"),
            ("/greet", &["de;q=0, de-CH;q=1"], "de-ch", "Grüezi!"),
            ("/greet", &["en;q=0, *;q=0.8, fr;q=0.7"], "ar", "مرحبًا!"),
            ("/greet", &["*;q=0, de-CH;q=0.7"], "de-ch", "Grüezi!"),
            ("/greet", &["xx;q=1, fr;q=0.8"], "fr", "Bienvenue !"),
            ("/greet?locale=de%5FCH", &["en;q=1"], "de-ch", "Grüezi!"),
            ("/greet?locale=xx", &["fr"], "fr", "Bienvenue !"),
        ];
        for (path, preferences, locale, message) in cases {
            let reply = request(addr, path, preferences).await;
            assert_eq!(reply.body["locale"], *locale, "{path} {preferences:?}");
            assert_eq!(reply.body["message"], *message, "{path} {preferences:?}");
            assert_eq!(reply.headers["content-language"], *locale);
            assert_eq!(reply.headers["vary"], "Accept-Language");
        }
        task.abort();

        let mut configured = (*extended_catalog()).clone();
        configured.set_locale("fr");
        let (addr, configured_task) = serve(build_app(Arc::new(configured))).await;
        let reply = request(addr, "/greet?locale=unknown", &["en;q=0, *;q=0"]).await;
        assert_eq!(reply.body["locale"], "fr");
        assert_eq!(reply.headers["content-language"], "fr");
        assert_eq!(reply.body["message"], "Bienvenue !");
        configured_task.abort();
    }

    #[tokio::test]
    async fn plural_http_uses_parent_and_actual_fallback_catalog_rules() {
        let (addr, task) = serve(build_app(extended_catalog())).await;
        for (language, count, expected) in [
            ("de-CH", 3, "3 Artikel"),
            ("ru-RU", 21, "21 товар"),
            ("ru-RU", 22, "22 товара"),
            ("ru-RU", 12, "12 товаров"),
            ("ar-EG", 2, "اثنان"),
            ("ar-EG", 11, "كثير"),
            ("fr-CA", 0, "0 article"),
            ("zh-Hant-TW", 0, "No items"),
        ] {
            let reply = request(addr, &format!("/items?count={count}"), &[language]).await;
            assert_eq!(reply.body["summary"], expected, "{language} at {count}");
        }
        task.abort();
    }

    async fn overlap(
        language: AcceptLanguage,
        Extension(shared): Extension<Arc<I18n>>,
        Extension(barrier): Extension<Arc<Barrier>>,
    ) -> (HeaderMap, Json<Value>) {
        let local = shared.for_locale(&language.0);
        barrier.wait().await;
        let parameters = json!({"name":"élodie", "literal":"<tag>", "count": 999});
        let message = local.t("handlebars", Some(parameters.clone())).unwrap();
        let string_key = local.trans("A greeting.", Some(parameters.clone()));
        let interval = local.trans_choice("quantity", 4, Some(parameters));
        (
            language.response_headers(),
            Json(json!({
                "locale": local.locale(), "default": shared.locale(), "message": message,
                "string_key": string_key, "interval": interval,
            })),
        )
    }

    #[tokio::test]
    async fn overlapping_http_requests_keep_locale_and_template_values_separate() {
        let localizer = Arc::new(
            I18n::new("en")
                .add_catalog(
                    TranslationCatalog::new("en")
                        .add("handlebars", json!("Hello {{literal}} {{missing}}"))
                        .add("A greeting.", json!("Hello :Name (:NAME)"))
                        .add("quantity", json!("{0} None|[1,4] :count books|[5,*] Many")),
                )
                .add_catalog(
                    TranslationCatalog::new("fr")
                        .add("handlebars", json!("Bonjour {{literal}} {{missing}}"))
                        .add("A greeting.", json!("Bonjour :Name (:NAME)"))
                        .add(
                            "quantity",
                            json!("{0} Aucun|[1,4] :count livres|[5,*] Nombreux"),
                        ),
                ),
        );
        let router = Router::new()
            .route("/overlap", get(overlap))
            .layer(Extension(Arc::new(Barrier::new(2))))
            .layer(Extension(localizer.clone()));
        let (addr, task) = serve(router).await;

        let (fr, en) = tokio::join!(
            request(addr, "/overlap", &["fr-CA"]),
            request(addr, "/overlap", &["en-US"])
        );
        assert_eq!(
            fr.body,
            json!({
                "locale":"fr","default":"en","message":"Bonjour &lt;tag&gt; ",
                "string_key":"Bonjour Élodie (ÉLODIE)","interval":"4 livres",
            })
        );
        assert_eq!(
            en.body,
            json!({
                "locale":"en","default":"en","message":"Hello &lt;tag&gt; ",
                "string_key":"Hello Élodie (ÉLODIE)","interval":"4 books",
            })
        );
        assert_eq!(localizer.locale(), "en");
        task.abort();
    }
}
