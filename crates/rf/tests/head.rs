use axum::{
    body::{to_bytes, Body},
    extract::Request,
    middleware,
    routing::get,
    Router,
};
use rf::{
    head::{capture_head, Image, Schema},
    prelude::*,
};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::Barrier;
use tower::ServiceExt;

async fn response(app: &Router, path: &str) -> String {
    let req = Request::builder()
        .uri(path)
        .header("host", "untrusted.invalid")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert!(response.status().is_success());
    let bytes = to_bytes(response.into_body(), 16384).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn rf_app_renders_directive_with_defaults_route_runtime_and_error_layers() {
    let dir = tempfile::tempdir().unwrap();
    let template = dir.path().join("page.blade.html");
    std::fs::write(&template, "<head>@head</head><p>{{ body }}</p>").unwrap();
    Route::get("/head/page", move || {
        let template = template.clone();
        async move {
            Head::title("My & your page").when(true, |head| head.hidden_from_robots());
            view(template.to_string_lossy(), json!({"body": "@head <hi>"}))
        }
    })
    .middleware(Head::route(|h| h.description("Group").theme_color("#123")))
    .middleware(Head::route(|h| h.title("Page").description("Route")));

    Route::get("/head/home", || async { Head::render() });
    Route::get("/head/missing", || async {
        Head::title("Runtime").searchable_by_robots();
        Head::status(404);
        Head::render()
    });

    let app = rf::app().layer(Head::defaults(|h| {
        h.title("Example")
            .suffix(" | Example")
            .description("Site")
            .canonical_current("https://example.org")
            .og("website")
            .og_image("/default.png")
            .error_defaults(|h| h.title("Error").robots("noindex, follow"))
            .on_error(404, |h| h.exact_title("Page not found"))
    }));
    let html = response(&app, "/head/page?secret=omit").await;
    assert!(html.starts_with("<head><title>My &amp; your page | Example</title>"));
    assert!(html.ends_with("</head><p>@head &lt;hi&gt;</p>"));
    assert!(html.contains(r#"<meta name="description" content="Route">"#));
    assert!(html.contains(r##"<meta name="theme-color" content="#123">"##));
    assert!(html.contains(r#"<meta name="robots" content="none">"#));
    assert!(html.contains(r#"<meta property="og:url" content="https://example.org/head/page">"#));
    assert!(!html.contains("secret"));
    assert!(!html.contains("untrusted.invalid"));

    let home = response(&app, "/head/home").await;
    assert!(home.starts_with("<title>Example</title>"));
    assert!(!home.contains("robots"));
    assert!(!home.contains("Route"));
    let missing = response(&app, "/head/missing").await;
    assert!(missing.starts_with("<title>Page not found</title>"));
    assert!(missing.contains(r#"<meta name="robots" content="noindex, follow">"#));
    assert_eq!(home, response(&app, "/head/home").await);
    assert!(Head::render().is_empty());
}

#[test]
#[should_panic(expected = "Head requires rf::app()")]
fn writes_outside_a_request_have_a_clear_diagnostic() {
    Head::title("No page");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_requests_and_apps_have_independent_state() {
    let barrier = Arc::new(Barrier::new(2));
    let router = Router::new()
        .route(
            "/{page}",
            get(move |req: Request| async move {
                Head::title(req.uri().path());
                barrier.wait().await;
                Head::render()
            }),
        )
        .layer(middleware::from_fn(capture_head));
    let a = router.clone().layer(Head::defaults(|h| h.suffix(" | A")));
    let b = router.layer(Head::defaults(|h| h.suffix(" | B")));
    let pair = tokio::join!(response(&a, "/one"), response(&b, "/two"));
    assert_eq!(pair.0, "<title>/one | A</title>");
    assert_eq!(pair.1, "<title>/two | B</title>");
    let pair = tokio::join!(response(&a, "/three"), response(&a, "/four"));
    assert_eq!(pair.0, "<title>/three | A</title>");
    assert_eq!(pair.1, "<title>/four | A</title>");
}

#[tokio::test]
async fn nested_scopes_restore_even_after_cancellation() {
    Head::scope(async {
        Head::title("Outer");
        Head::scope(async {
            assert_eq!(Head::render(), "");
            Head::title("Inner");
            tokio::task::yield_now().await;
            assert_eq!(Head::render(), "<title>Inner</title>");
        })
        .await;
        tokio::select! {
            biased;
            _ = Head::scope(async {
                Head::title("Cancelled");
                std::future::pending::<()>().await
            }) => unreachable!(),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(Head::render(), "<title>Outer</title>");
        assert!(tokio::spawn(async { Head::render() })
            .await
            .unwrap()
            .is_empty());
    })
    .await;
    assert!(Head::render().is_empty());
}

#[tokio::test]
async fn encoded_attributes_and_json_ld_round_trip_through_a_script_element() {
    Head::scope(async {
        let data =
            json!({"@type":"Article", "name":"</ScRiPt><img src=x>&'é", "url":"https://x.test/"});
        Head::title("A < B & C > D \"'")
            .meta("bad\"name", "\"><script>")
            .link("a\"b", "/x?a=1&b=\"")
            .link("stylesheet", "JaVascript:alert(1)")
            .canonical(" //untrusted.invalid")
            .canonical_current("https://user@example.org")
            .link("icon", "data:text/html,hello")
            .schema(data.clone())
            .schema(data.clone())
            .schema(json!(42));
        let html = Head::render();
        assert!(html.starts_with("<title>A &lt; B &amp; C &gt; D &quot;&#39;</title>"));
        assert!(html.contains(r#"<meta name="bad&quot;name" content="&quot;&gt;&lt;script&gt;">"#));
        assert!(html.contains(r#"<link rel="a&quot;b" href="/x?a=1&amp;b=&quot;">"#));
        assert_eq!(html.matches("<link ").count(), 1);
        assert_eq!(html.matches("<script").count(), 1);
        assert_eq!(html.to_ascii_lowercase().matches("</script>").count(), 1);
        let script = html
            .split_once(r#"<script type="application/ld+json">"#)
            .unwrap()
            .1
            .strip_suffix("</script>")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(script).unwrap(),
            data
        );
    })
    .await;
}

#[tokio::test]
async fn social_fallbacks_preserve_image_order_and_override_defaults() {
    let router = Router::new()
        .route(
            "/",
            get(|| async {
                Head::title("First title")
                    .og_image("/cover.jpg")
                    .og_image("/gallery.jpg");
                Head::title("Article")
                    .description("Intro")
                    .og_image(Image::from("/cover.jpg").alt("New").size(1200, 630))
                    .meta("twitter:title", "Short")
                    .canonical("/article")
                    .meta("og:url", "/share");
                let head = Head::to_array();
                assert_eq!(head.images.len(), 2);
                assert_eq!(head.images[0].size, Some((1200, 630)));
                assert_eq!(head.images[1].url, "/gallery.jpg");
                assert_eq!(head.meta["og:title"], "Article");
                assert_eq!(head.meta["og:url"], "/share");
                assert_eq!(head.meta["twitter:title"], "Short");
                assert_eq!(head.meta["twitter:description"], "Intro");
                assert_eq!(head.meta["twitter:image"], "/cover.jpg");
                assert_eq!(head.meta["twitter:image:alt"], "New");
                Head::render()
            }),
        )
        .layer(middleware::from_fn(capture_head))
        .layer(Head::defaults(|h| {
            h.og("website").og_image("/default.jpg").twitter("summary")
        }));
    let html = response(&router, "/").await;
    assert_eq!(html.matches(r#"property="og:image""#).count(), 2);
    assert!(!html.contains("/default.jpg"));
    assert!(!html.contains("First title"));
}

#[cfg(feature = "views")]
#[tokio::test]
async fn tera_function_renders_request_local_metadata() {
    use rf::web::views::{Context, ViewEngine};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("head.html"),
        "<head>{{ head() | safe }}</head>",
    )
    .unwrap();
    ViewEngine::init_from_dir(dir.path().to_str().unwrap()).unwrap();
    Head::register_tera().unwrap();
    Head::scope(async {
        Head::title("A&B");
        let html = ViewEngine::render("head.html", &Context::new()).unwrap();
        assert_eq!(html, "<head><title>A&amp;B</title></head>");
    })
    .await;
    assert_eq!(
        ViewEngine::render("head.html", &Context::new()).unwrap(),
        "<head></head>"
    );
}

#[tokio::test]
async fn structured_metadata_includes_schema_and_link_attributes() {
    Head::scope(async {
        Head::schema(Schema::breadcrumbs([("Home", "/"), ("Shop", "/shop")]))
            .schema(Schema::faq([("Free?", "Yes")]))
            .preload("/fonts/a.woff2", "font")
            .alternate("de", "/de")
            .alternate("de", "/de/new")
            .pwa("Site", "/manifest.webmanifest");
        let page = Head::to_array();
        assert_eq!(page.schemas[0]["itemListElement"][1]["position"], 2);
        assert_eq!(
            page.schemas[1]["mainEntity"][0]["acceptedAnswer"]["text"],
            "Yes"
        );
        assert_eq!(page.meta["application-name"], "Site");
        let html = Head::render();
        assert!(html.contains(r#"as="font" crossorigin="anonymous""#));
        assert_eq!(html.matches("hreflang=").count(), 1);
        assert!(html.contains(r#"href="/de/new""#));
    })
    .await;
}
