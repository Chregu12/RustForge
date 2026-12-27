use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::{response::IntoResponse, Router};
use http::StatusCode;
use rf_view::{Folio, FolioError, Head, HeadLink};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};

struct Pages(PathBuf);

impl Pages {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rf-view-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("could not create isolated page root: {error}"),
            }
        }
    }

    fn write(&self, parts: &[&str], body: &str) {
        let path = parts
            .iter()
            .fold(self.0.clone(), |path, part| path.join(part));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server {
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(router: Router) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self { address, task }
    }

    async fn request(&self, method: &str, path: &str) -> (u16, String) {
        timeout(Duration::from_secs(5), async {
            let mut stream = TcpStream::connect(self.address).await.unwrap();
            stream
                .write_all(
                    format!(
                        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
            (status, body.to_string())
        })
        .await
        .unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn mounts_index_nested_parameter_and_catch_all_pages() {
    let pages = Pages::new();
    pages.write(&["index.tera"], "root");
    pages.write(&["guide", "index.html"], "guide");
    pages.write(&["guide", "setup", "install.tera"], "install");
    pages.write(&["index", "index.tera"], "nested index");
    pages.write(&["posts", "latest.tera"], "latest");
    pages.write(&["posts", "[slug].tera"], "post={{ params.slug }}");
    pages.write(
        &["teams", "[team]", "members", "[member].tera"],
        "{{ params.team }}:{{ params.member }}",
    );
    pages.write(&["assets", "[...path].tera"], "matched={{ params.path }}");
    pages.write(&["assets", "logo.tera"], "logo");
    pages.write(&["_parts", "header.tera"], "not a route");
    pages.write(&[".private", "secret.tera"], "not loaded");

    let site = Folio::load(&pages.0).unwrap();
    assert!(site
        .routes()
        .any(|route| route == ("/guide/setup/install", "guide/setup/install.tera")));
    let server = Server::start(Router::new().nest("/site", site.into_router())).await;

    for (path, body) in [
        ("/site", "root"),
        ("/site/guide", "guide"),
        ("/site/guide/setup/install", "install"),
        ("/site/index", "nested index"),
        ("/site/posts/latest", "latest"),
        ("/site/posts/caf%C3%A9", "post=café"),
        ("/site/teams/blue/members/anne", "blue:anne"),
        ("/site/assets/logo", "logo"),
        ("/site/assets/a%20b/c", "matched=a b&#x2F;c"),
    ] {
        assert_eq!(server.request("GET", path).await, (200, body.into()));
    }

    for path in [
        "/site/missing",
        "/site/_parts/header",
        "/site/.private/secret",
        "/site/assets",
    ] {
        assert_eq!(server.request("GET", path).await.0, 404);
    }
    assert_eq!(server.request("POST", "/site/guide").await.0, 405);
    assert_eq!(
        server.request("HEAD", "/site/guide").await,
        (200, String::new())
    );
}

#[tokio::test]
async fn rejects_unsafe_request_paths_and_escapes_parameters() {
    let pages = Pages::new();
    pages.write(&["files", "[...path].tera"], "{{ params.path }}");
    let server = Server::start(Folio::load(&pages.0).unwrap().into_router()).await;

    for path in [
        "/files/%2e%2e/secret",
        "/files/../secret",
        "/files/%2fsecret",
        "/files/a%5Cb",
        "/files/%00",
        "/files/%FF",
        "/files/%xq",
        "/files/a//b",
    ] {
        assert_eq!(server.request("GET", path).await.0, 400, "{path}");
    }
    assert_eq!(
        server.request("GET", "/files/%3Cb%3E%26").await,
        (200, "&lt;b&gt;&amp;".into())
    );
}

#[tokio::test]
async fn request_metadata_overlays_defaults_and_stays_isolated() {
    let pages = Pages::new();
    pages.write(
        &["_layouts", "page.tera"],
        "<head>{{ head_html | safe }}</head>{% block body %}{% endblock body %}",
    );
    pages.write(&["static.tera"], r#"{% extends "_layouts/page.tera" %}"#);
    pages.write(&["posts", "[slug].tera"], r#"{% extends "_layouts/page.tera" %}{% block body %}{{ params.slug }} {{ note }}{% endblock body %}"#);
    pages.write(&["broken.tera"], "{{ missing_value }}");
    let defaults = Head::new()
        .title("Default")
        .description("Shared description")
        .theme_color("#fff", None)
        .theme_color("#222", Some("(prefers-color-scheme: dark)"))
        .twitter_from_open_graph(true)
        .twitter("card", "summary_large_image")
        .unwrap()
        .link(
            "pwa",
            HeadLink::new("manifest", "/site.webmanifest").unwrap(),
        )
        .unwrap()
        .link("icon", HeadLink::new("icon", "/site.svg").unwrap())
        .unwrap()
        .canonical("https://example.test/?a=1&b=2")
        .unwrap()
        .open_graph("site_name", "Example")
        .unwrap()
        .open_graph("title", "Shared OG title")
        .unwrap()
        .json_ld("site", json!({"@type":"WebSite"}))
        .unwrap();
    let mut site = Folio::load(&pages.0).unwrap().with_defaults(defaults);
    site.set_page_head(
        "posts/[slug].tera",
        Head::new()
            .title("Route title")
            .remove_meta("description")
            .unwrap()
            .remove_theme_color(Some("(prefers-color-scheme: dark)"))
            .remove_link("icon")
            .unwrap()
            .robots("noindex")
            .open_graph("title", "Route OG title")
            .unwrap(),
    )
    .unwrap();
    site.set_page_handler("posts/[slug].tera", |request, mut data| async move {
        let slug = request.params.get("slug").unwrap();
        if slug == "hidden" {
            return Err(StatusCode::NOT_FOUND.into_response());
        }
        tokio::task::yield_now().await;
        data.context
            .insert("head_html", &"<script>untrusted context</script>");
        data.context.insert("note", &"<b>note</b>");
        data.head = data
            .head
            .title(slug)
            .clear_canonical()
            .open_graph("title", format!("\" onload=\"{slug}"))
            .unwrap()
            .json_ld(
                "site",
                json!({"name": slug, "text": "</ScRiPt><img src=x>"}),
            )
            .unwrap()
            .link(
                "font",
                HeadLink::new("preload", "/fonts/site.woff2")
                    .unwrap()
                    .attribute("as", "font")
                    .unwrap()
                    .attribute("crossorigin", "anonymous")
                    .unwrap(),
            )
            .unwrap();
        Ok(data)
    })
    .unwrap();
    let server = Server::start(site.into_router()).await;
    let (first, second, fallback) = tokio::join!(
        server.request("GET", "/posts/%3Cfirst%3E"),
        server.request("GET", "/posts/second"),
        server.request("GET", "/static")
    );
    assert_eq!((first.0, second.0, fallback.0), (200, 200, 200));
    assert!(first.1.contains("<title>&lt;first&gt;</title>"));
    assert!(first
        .1
        .contains("content=\"&quot; onload=&quot;&lt;first&gt;\""));
    assert!(first.1.contains("name=\"robots\" content=\"noindex\""));
    assert!(first.1.contains("og:site_name"));
    assert!(first
        .1
        .contains(r##"name="twitter:title" content="&quot; onload=&quot;&lt;first&gt;""##));
    assert!(first
        .1
        .contains(r##"name="twitter:card" content="summary_large_image""##));
    assert!(first.1.contains(r##"name="theme-color" content="#fff""##));
    assert!(!first.1.contains("prefers-color-scheme"));
    assert!(fallback.1.contains("prefers-color-scheme"));
    assert!(first.1.contains(r##"rel="manifest""##));
    assert!(first.1.contains(r##"as="font" crossorigin="anonymous""##));
    assert!(!first.1.contains(r##"rel="icon""##));
    assert!(fallback.1.contains(r##"rel="icon""##));
    assert!(!first.1.contains("Shared description"));
    assert!(!first.1.contains("canonical"));
    assert!(!first.1.contains("untrusted context"));
    assert!(!first.1.contains("<img"));
    assert!(first
        .1
        .contains("&lt;first&gt; &lt;b&gt;note&lt;&#x2F;b&gt;"));
    let script = first
        .1
        .split_once("<script type=\"application/ld+json\">")
        .unwrap()
        .1
        .split_once("</script>")
        .unwrap()
        .0;
    let json: Value = serde_json::from_str(script).unwrap();
    assert_eq!(
        json,
        json!({"name": "<first>", "text": "</ScRiPt><img src=x>"})
    );

    assert!(second.1.contains("<title>second</title>"));
    assert!(!second.1.contains("first"));
    assert!(fallback.1.contains("<title>Default</title>"));
    assert!(fallback.1.contains("content=\"Shared description\""));
    assert!(fallback
        .1
        .contains("https:&#x2F;&#x2F;example.test&#x2F;?a=1&amp;b=2"));
    assert!(fallback.1.contains("WebSite"));
    assert_eq!(server.request("GET", "/posts/hidden").await.0, 404);
    assert_eq!(
        server.request("GET", "/broken").await,
        (500, "Page rendering failed".into())
    );
}

#[test]
fn rejects_conflicting_or_unsupported_file_routes_at_startup() {
    for filenames in [
        vec![vec!["docs.html"], vec!["docs", "index.tera"]],
        vec![vec!["members", "[id].tera"], vec!["members", "[name].html"]],
        vec![
            vec!["files", "[...tail].tera"],
            vec!["files", "[name]", "nested.tera"],
        ],
    ] {
        let pages = Pages::new();
        for path in filenames {
            pages.write(&path, "test");
        }
        assert!(matches!(
            Folio::load(&pages.0),
            Err(FolioError::ConflictingPages { .. })
        ));
    }
    for path in [
        vec!["[...tail]", "nested.tera"],
        vec!["[id]", "[id].tera"],
        vec!["[bad-name].tera"],
    ] {
        let pages = Pages::new();
        pages.write(&path, "test");
        assert!(matches!(
            Folio::load(&pages.0),
            Err(FolioError::InvalidPage { .. })
        ));
    }
}

#[cfg(unix)]
#[test]
fn does_not_load_symlinked_files_or_directories() {
    use std::os::unix::fs::symlink;

    let outside = Pages::new();
    outside.write(&["outside.tera"], "outside");
    for directory in [false, true] {
        let pages = Pages::new();
        let (target, link) = if directory {
            (outside.0.clone(), pages.0.join("linked-dir"))
        } else {
            (outside.0.join("outside.tera"), pages.0.join("linked.tera"))
        };
        symlink(target, link).unwrap();
        assert!(matches!(
            Folio::load(&pages.0),
            Err(FolioError::LinkedPath(_))
        ));
    }
}

#[test]
fn validates_metadata_names_and_urls() {
    for url in [
        "javascript:alert(1)",
        "data:text/html,bad",
        "//elsewhere.test",
        "/relative",
        "https://user@example.test",
        "https://example.test/#fragment",
        "https://example.test\\bad",
    ] {
        assert!(Head::new().canonical(url).is_err(), "{url}");
        assert!(Head::new().open_graph("image", url).is_err(), "{url}");
    }
    assert!(Head::new().meta("title\" onclick=\"", "test").is_err());
    assert!(Head::new().open_graph("og:bad name", "test").is_err());
    assert!(Head::new().json_ld("site", json!("bad")).is_err());
    assert!(HeadLink::new("alternate", "//elsewhere.test/feed").is_err());
    assert!(HeadLink::new("icon", "data:text/html,bad").is_err());
    assert!(HeadLink::new("preload", "/fonts/site.woff2")
        .unwrap()
        .attribute("onload", "run")
        .is_err());
    assert!(Head::new().twitter("image", "/relative").is_err());
    let html = Head::new()
        .breadcrumbs(
            "nav",
            [
                ("First", "https://example.test/first"),
                ("</ScRiPt>", "https://example.test/second"),
            ],
        )
        .unwrap()
        .render();
    assert!(!html.contains("</ScRiPt>"));
    let script = html
        .split_once('>')
        .unwrap()
        .1
        .split_once("</script>")
        .unwrap()
        .0;
    let value: Value = serde_json::from_str(script).unwrap();
    assert_eq!(value["@type"], "BreadcrumbList");
    assert_eq!(value["itemListElement"][1]["position"], 2);
    assert_eq!(value["itemListElement"][1]["name"], "</ScRiPt>");
}

#[tokio::test]
async fn renders_legacy_helpers_in_nested_templates_with_html_and_url_escaping() {
    let pages = Pages::new();
    pages.write(
        &["_layouts", "main.tera"],
        r#"<main>{% block content %}{% endblock content %}</main>"#,
    );
    pages.write(
        &["index.tera"],
        r#"{% extends "_layouts/main.tera" %}{% block content %}{% include "_parts/card.tera" %}{% endblock content %}"#,
    );
    pages.write(
        &["_parts", "card.tera"],
        r#"<h1>{{ items.0 }}</h1><a href="/query?text={{ value | urlencode }}">loose</a><a href="/query?text={{ value | urlencode_strict }}">strict</a><time>{{ now | date(format="%Y-%m-%d %H:%M %Z %:z", timezone="America/New_York") }}</time><span>{{ title | slugify }} {{ size | filesizeformat(binary=true) }} {{ get_random(start=7, end=8) }}</span>"#,
    );
    let mut site = Folio::load(&pages.0).unwrap();
    site.set_page_handler("index.tera", |_, mut data| async move {
        data.context.insert("items", &["<img src=x>&"]);
        data.context.insert("value", &"a/b <x>&%");
        data.context.insert("now", &"2024-07-01T12:00:00Z");
        data.context.insert("title", &"Café Guide");
        data.context.insert("size", &1024usize);
        Ok(data)
    })
    .unwrap();
    let server = Server::start(site.into_router()).await;
    let (status, html) = server.request("GET", "/").await;
    assert_eq!(status, 200);
    assert!(html.starts_with("<main><h1>&lt;img src=x&gt;&amp;</h1>"));
    assert!(html.contains(r#"href="/query?text=a&#x2F;b%20%3Cx%3E%26%""#));
    assert!(html.contains(r#"href="/query?text=a%2Fb%20%3Cx%3E%26%25""#));
    assert!(html.contains("<time>2024-07-01 08:00 EDT -04:00</time>"));
    assert!(html.contains("<span>cafe-guide 1 KiB 7</span>"));
}

#[cfg(feature = "blade")]
#[tokio::test]
async fn renders_blade_pages_head_and_dynamic_components_over_http() {
    let pages = Pages::new();
    pages.write(
        &["layouts", "frame.blade.php"],
        r#"
        <!doctype html><head>{!! $head_html !!}</head>
        <main>@yield('content')</main>
    "#,
    );
    pages.write(
        &["components", "summary.blade.html"],
        r#"
        <article {{ $attributes }}>
            <h1>{{ $heading }}</h1>{{ $slot }}
        </article>
    "#,
    );
    pages.write(
        &["components", "compact.blade.php"],
        r#"<aside>{{ $slot }}</aside>"#,
    );
    pages.write(
        &["_parts", "status.blade.php"],
        r#"<em>{{ $params.slug }}</em>"#,
    );
    pages.write(
        &["items", "[slug].blade.php"],
        r#"
        @extends('layouts.frame')
        @section('content')
        <input type="checkbox" @checked($summary)>
        <select><option @selected($summary)>Summary</option></select>
        <input @readonly($summary) @required(!$summary) @disabled(!$summary)>
        <x-dynamic-component :component="$card" :title="$params.slug">
            <x-slot:heading>@if($summary && $params->slug != 'unknown')<strong>{{ $params->slug }}</strong>@else<strong>Item</strong>@endif</x-slot:heading>
            @include('_parts.status')
        </x-dynamic-component>
        @endsection
    "#,
    );
    pages.write(&["status.tera"], "<p>Tera also works</p>");
    pages.write(
        &["invalid.blade.php"],
        r#"<x-dynamic-component :component="$unknown" />"#,
    );
    let mut folio = Folio::load(&pages.0)
        .unwrap()
        .with_defaults(Head::new().title("Default"));
    folio
        .set_page_handler("items/[slug].blade.php", |request, mut data| async move {
            let slug = &request.params["slug"];
            if slug == "hidden" {
                return Err(StatusCode::NOT_FOUND.into_response());
            }
            data.head = Head::new().title(slug);
            data.context
                .insert("head_html", "<script>untrusted</script>");
            data.context.insert("summary", &(slug != "compact"));
            data.context.insert(
                "card",
                if slug == "compact" {
                    "compact"
                } else {
                    "summary"
                },
            );
            tokio::task::yield_now().await;
            Ok(data)
        })
        .unwrap();

    let server = Server::start(folio.into_router()).await;
    let (summary, compact) = tokio::join!(
        server.request("GET", "/items/%3Cfirst%3E"),
        server.request("GET", "/items/compact"),
    );
    assert_eq!(summary.0, 200);
    assert!(summary.1.contains("<title>&lt;first&gt;</title>"));
    assert!(summary.1.contains("<article title=\"&lt;first&gt;\">"));
    assert!(summary
        .1
        .contains("<h1><strong>&lt;first&gt;</strong></h1>"));
    assert!(summary.1.contains("<em>&lt;first&gt;</em>"));
    assert!(summary.1.contains("<input type=\"checkbox\" checked>"));
    assert!(summary.1.contains("<option selected>"));
    assert!(summary.1.contains("<input readonly  >"));
    assert!(!summary.1.contains("<script>"));
    assert!(!summary.1.contains("compact"));
    assert_eq!(compact.0, 200);
    assert!(compact.1.contains("<title>compact</title>"));
    assert!(compact.1.contains("<aside>"));
    assert!(compact.1.contains("<input type=\"checkbox\" >"));
    assert!(compact.1.contains("<input  required disabled>"));
    assert!(!compact.1.contains("first"));
    assert_eq!(server.request("GET", "/items/hidden").await.0, 404);
    assert_eq!(server.request("GET", "/components/summary").await.0, 404);
    assert_eq!(server.request("GET", "/layouts/frame").await.0, 404);
    assert_eq!(
        server.request("GET", "/invalid").await,
        (500, "Page rendering failed".into())
    );
    assert_eq!(
        server.request("HEAD", "/items/compact").await,
        (200, String::new())
    );
    assert_eq!(
        server.request("GET", "/status").await,
        (200, "<p>Tera also works</p>".into())
    );
}

#[cfg(feature = "blade")]
#[test]
fn finds_route_conflicts_across_blade_and_tera_and_rejects_invalid_blade_at_load() {
    let pages = Pages::new();
    pages.write(&["index.blade.html"], "Blade");
    pages.write(&["index.tera"], "Tera");
    assert!(matches!(
        Folio::load(&pages.0),
        Err(FolioError::ConflictingPages { .. })
    ));

    let invalid = Pages::new();
    invalid.write(&["broken.blade.php"], "<x-unclosed>");
    assert!(matches!(Folio::load(&invalid.0), Err(FolioError::Blade(_))));
}

#[tokio::test]
async fn binds_typed_models_before_the_page_render_hook() {
    let pages = Pages::new();
    pages.write(
        &["posts", "[post].tera"],
        "{{ post.title }} ({{ params.post }}) {{ hooked }}",
    );
    pages.write(&["archive", "[post].tera"], "{{ post.title }}");
    let mut folio = Folio::load(&pages.0).unwrap();
    assert_eq!(
        folio
            .bind_models("post", |id: u64, _extensions| async move {
                Ok((id == 42).then(|| json!({"title": "<Article>"})))
            })
            .unwrap(),
        2
    );
    assert!(folio
        .bind_models("post", |_: u64, _| async { Ok(None::<String>) })
        .is_err());
    folio
        .set_page_handler("posts/[post].tera", |_, mut data| async move {
            assert!(data.context.contains_key("post"));
            data.context.insert("hooked", "via hook");
            Ok(data)
        })
        .unwrap();
    let server = Server::start(folio.into_router()).await;
    assert_eq!(
        server.request("GET", "/posts/42").await,
        (200, "&lt;Article&gt; (42) via hook".into())
    );
    assert_eq!(
        server.request("GET", "/archive/42").await,
        (200, "&lt;Article&gt;".into())
    );
    assert_eq!(server.request("GET", "/posts/draft").await.0, 404);
    assert_eq!(server.request("GET", "/posts/43").await.0, 404);
}

#[tokio::test]
async fn named_folio_paths_round_trip_with_page_middleware() {
    let pages = Pages::new();
    pages.write(&["index.tera"], "welcome");
    pages.write(&["private", "[slug].tera"], "{{ auth }}:{{ params.slug }}");
    pages.write(&["files", "[...path].tera"], "file={{ params.path }}");
    let mut folio = Folio::load(&pages.0).unwrap();
    folio.name_page("index.tera", "home").unwrap();
    folio
        .name_page("private/[slug].tera", "private.show")
        .unwrap();
    folio
        .name_page("files/[...path].tera", "files.show")
        .unwrap();
    assert!(folio.name_page("index.tera", "private.show").is_err());

    assert_eq!(
        folio.layer_pages(
            |template| template.starts_with("private/"),
            |mut request, next| async move {
                if request.uri().path().ends_with("/deny") {
                    return StatusCode::FORBIDDEN.into_response();
                }
                request.extensions_mut().insert("authenticated");
                next.run(request).await
            }
        ),
        1
    );
    folio.layer_pages(
        |template| template == "private/[slug].tera",
        |request, next| async move {
            assert_eq!(request.extensions().get::<&str>(), Some(&"authenticated"));
            next.run(request).await
        },
    );
    folio
        .set_page_handler("private/[slug].tera", |request, mut data| async move {
            data.context
                .insert("auth", request.extensions.get::<&str>().unwrap());
            Ok(data)
        })
        .unwrap();

    assert!(folio.named_routes().with_mount("//example.test").is_err());
    assert!(folio.named_routes().with_mount("/site?bad").is_err());
    let links = folio.named_routes().with_mount("/site").unwrap();
    assert_eq!(links.path("home", &[]).unwrap(), "/site");
    assert!(links.path("unknown", &[]).is_err());
    assert!(links.path("private.show", &[]).is_err());
    assert!(links
        .path("private.show", &[("slug", "x"), ("slug", "y")])
        .is_err());
    assert!(links.path("private.show", &[("slug", "a/b")]).is_err());
    assert!(links.path("files.show", &[("path", "a/../b")]).is_err());

    let server = Server::start(Router::new().nest("/site", folio.into_router())).await;
    let pub_path = links.path("home", &[]).unwrap();
    let page_path = links.path("private.show", &[("slug", "café?")]).unwrap();
    let denied_path = links.path("private.show", &[("slug", "deny")]).unwrap();
    let file_path = links.path("files.show", &[("path", "a b/c")]).unwrap();
    assert_eq!(page_path, "/site/private/caf%C3%A9%3F");
    assert_eq!(
        server.request("GET", &pub_path).await,
        (200, "welcome".into())
    );
    assert_eq!(
        server.request("GET", &page_path).await,
        (200, "authenticated:café?".into())
    );
    assert_eq!(server.request("GET", &denied_path).await.0, 403);
    assert_eq!(
        server.request("GET", &file_path).await,
        (200, "file=a b&#x2F;c".into())
    );
}
