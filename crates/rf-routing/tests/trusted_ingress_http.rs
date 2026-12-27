use axum::{extract::Request, http::Uri, middleware, Router};
use rf_routing::{
    require_signed_route, route_params, trusted_ingress, GlobalRouter, NamedRoute, RouteFacade,
    SignedRouteVerifier, TrustedIngress, UrlGenerator,
};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

const HOST: &str = "downloads.example.test";
const ORIGIN: &str = "https://downloads.example.test:8443";
const SECRET: &str = "ingress test signing key";

struct Server {
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(app: Router) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap()
        });
        Self { address, task }
    }

    async fn get(&self, path: &str, headers: &[(&str, &str)]) -> (u16, String) {
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut stream = TcpStream::connect(self.address).await.unwrap();
            let mut request = format!("GET {path} HTTP/1.1\r\nConnection: close\r\n");
            for (name, value) in headers {
                request.push_str(&format!("{name}: {value}\r\n"));
            }
            request.push_str("\r\n");
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            (
                headers.split_whitespace().nth(1).unwrap().parse().unwrap(),
                body.to_owned(),
            )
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

fn app(generator: Arc<UrlGenerator>, proxy: IpAddr) -> Router {
    let routes = GlobalRouter::new();
    routes.register_route(
        RouteFacade::get("/downloads/{file}", "download")
            .domain(HOST)
            .middleware("verified")
            .into_route(),
    );
    routes.bind("download", |request: Request| async move {
        assert!(!request.headers().contains_key("x-forwarded-host"));
        assert_eq!(request.uri().scheme_str(), Some("https"));
        assert_eq!(
            request.uri().authority().unwrap().as_str(),
            format!("{HOST}:8443")
        );
        "signed download"
    });
    routes.bind_middleware_layer(
        "verified",
        middleware::from_fn_with_state(
            SignedRouteVerifier::absolute(generator).ignore_query(["theme"]),
            require_signed_route,
        ),
    );
    let ingress = TrustedIngress::new([ORIGIN], [proxy]).unwrap();
    Router::new()
        .nest("/en", routes.try_build_router().unwrap())
        .layer(middleware::from_fn_with_state(ingress, trusted_ingress))
}

#[tokio::test]
async fn selected_transport_proxy_controls_domain_routing_and_signature_origin() {
    let mut urls = UrlGenerator::new(ORIGIN, SECRET);
    urls.default_parameter("locale", "en");
    urls.register(NamedRoute::new("download", "/{locale}/downloads/{file}"));
    let urls = Arc::new(urls);
    let trusted = Server::start(app(urls.clone(), IpAddr::V4(Ipv4Addr::LOCALHOST))).await;
    let direct = Server::start(app(urls.clone(), "192.0.2.10".parse().unwrap())).await;

    let params = route_params!("file" => "team plan.txt", "format" => "original", "page" => 2);
    let url = urls
        .signed_route("download", params.clone(), Some(1))
        .unwrap()
        .to_string();
    assert!(url.starts_with(&format!(
        "{ORIGIN}/en/downloads/team%20plan.txt?format=original&page=2&expires="
    )));
    let uri: Uri = url.parse().unwrap();
    let target = uri.path_and_query().unwrap().as_str();
    let forwarded = [
        ("Host", "private.internal:3000"),
        ("X-Forwarded-Host", "downloads.example.test:8443"),
        ("X-Forwarded-Proto", "https"),
    ];
    assert_eq!(
        trusted.get(target, &forwarded).await,
        (200, "signed download".into())
    );
    assert_eq!(
        trusted
            .get(&format!("{target}&theme=dark"), &forwarded)
            .await
            .0,
        200
    );
    assert_eq!(
        trusted
            .get(&target.replace("page=2", "page=3"), &forwarded)
            .await
            .0,
        403
    );
    assert_eq!(
        trusted
            .get(&format!("{target}&unknown=1"), &forwarded)
            .await
            .0,
        403
    );
    assert_eq!(direct.get(target, &forwarded).await.0, 404);

    for headers in [
        vec![
            ("Host", "private.internal"),
            ("X-Forwarded-Host", "downloads.example.test"),
            ("X-Forwarded-Proto", "https"),
        ],
        vec![
            ("Host", "private.internal"),
            ("X-Forwarded-Host", "downloads.example.test:8443"),
            ("X-Forwarded-Proto", "http"),
        ],
        vec![
            ("Host", "private.internal"),
            (
                "X-Forwarded-Host",
                "downloads.example.test:8443, other.example",
            ),
            ("X-Forwarded-Proto", "https"),
        ],
        vec![
            forwarded[0],
            forwarded[1],
            forwarded[2],
            ("X-Forwarded-Proto", "https"),
        ],
    ] {
        assert_eq!(trusted.get(target, &headers).await.0, 400);
    }

    let relative = urls
        .relative_signed_route("download", params, None)
        .unwrap()
        .to_string();
    let relative_uri = format!("https://elsewhere.test{relative}").parse().unwrap();
    assert!(urls.verify_relative_signed_request(&relative_uri));
    assert_eq!(trusted.get(&relative, &forwarded).await.0, 403);
}

#[test]
fn accepts_a_standard_hmac_signed_link_and_previous_keys() {
    // HMAC-SHA256 for /invite?expires=4102444800&plan=team using the previous key,
    // independently generated by Python's standard hmac module.
    let uri: Uri = "/invite?expires=4102444800&plan=team&signature=cc1c424f0ed018834a993b9f2eb837d18c02914f5193262d04d2f9458f409a41".parse().unwrap();
    let mut urls = UrlGenerator::new("https://example.test", "current key");
    assert!(!urls.verify_relative_signed_request(&uri));
    urls.add_previous_signing_key("previous key");
    assert!(urls.verify_relative_signed_request(&uri));
    let changed: Uri = uri
        .to_string()
        .replace("plan=team", "plan=solo")
        .parse()
        .unwrap();
    assert!(!urls.verify_relative_signed_request(&changed));
    let ambiguous: Uri = format!("{uri}&%65xpires=4102444800").parse().unwrap();
    assert!(!urls.verify_relative_signed_request(&ambiguous));
}

#[tokio::test]
async fn path_constraints_validate_decoded_values_before_middleware() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let routes = GlobalRouter::new();
    routes.set_parameter_pattern("id", "[0-9]+").unwrap();
    assert!(routes.set_parameter_pattern("id", "[").is_err());
    routes.register_route(
        RouteFacade::get("/global/{id?}", "fixture")
            .middleware("observed")
            .into_route(),
    );
    routes.register_route(
        RouteFacade::get("/override/{id}", "fixture")
            .where_alpha("id")
            .into_route(),
    );
    routes.register_route(
        RouteFacade::get("/specified/{num}/{term}", "fixture")
            .where_number("num")
            .where_alphanumeric("term")
            .into_route(),
    );
    routes.register_route(
        RouteFacade::get("/uuid/{value}", "fixture")
            .where_uuid("value")
            .into_route(),
    );
    routes.register_route(
        RouteFacade::get("/ulid/{value}", "fixture")
            .where_ulid("value")
            .into_route(),
    );
    routes.register_route(
        RouteFacade::get("/literal/{value}", "fixture")
            .where_in("value", ["Alpha", "literal.*"])
            .into_route(),
    );
    routes.register_route(
        RouteFacade::get("/empty/{value}", "fixture")
            .where_in("value", [] as [&str; 0])
            .into_route(),
    );
    routes.add_get("/direct/{id}", || async { "accepted" });
    routes.bind("fixture", || async { "accepted" });
    let entered = Arc::new(AtomicUsize::new(0));
    routes.bind_middleware("observed", {
        let entered = entered.clone();
        move |request: Request, next: middleware::Next| {
            let entered = entered.clone();
            async move {
                entered.fetch_add(1, Ordering::SeqCst);
                next.run(request).await
            }
        }
    });
    let server = Server::start(routes.try_build_router().unwrap()).await;
    for (path, expected) in [
        ("/global", 200),
        ("/global/%34", 200),
        ("/global/x", 404),
        ("/override/x", 200),
        ("/override/4", 404),
        ("/specified/0/X1", 200),
        ("/specified/-1/X1", 404),
        ("/uuid/2be710d4-2004-4655-9273-533F4D1A8631", 200),
        ("/uuid/2be710d4-2004-4655", 404),
        ("/ulid/01ARZ3NDEKTSV4RRFFQ69G5FAV", 200),
        ("/ulid/81ARZ3NDEKTSV4RRFFQ69G5FAV", 404),
        ("/literal/literal.*", 200),
        ("/literal/literalMore", 404),
        ("/empty/value", 404),
        ("/direct/42", 200),
        ("/direct/alpha", 404),
    ] {
        assert_eq!(
            server.get(path, &[("Host", "localhost")]).await.0,
            expected,
            "{path}"
        );
    }
    assert_eq!(entered.load(Ordering::SeqCst), 2);
}
