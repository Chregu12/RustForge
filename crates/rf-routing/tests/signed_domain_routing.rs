use axum::{
    body::{to_bytes, Body},
    extract::{Path, Request},
    http::{StatusCode, Uri},
    response::IntoResponse,
    Router,
};
use rf_routing::{
    route_params, GlobalRouter, NamedRoute, RouteFacade, SignedUrlBuilder, UrlGenerator,
};
use std::{collections::HashMap, sync::Arc};
use tower::ServiceExt;

const HOST: &str = "files.example.test";
const ORIGIN: &str = "https://files.example.test";
const NAME: &str = "documents.show";
const SECRET: &str = "fixture signing secret";
const SLUG: &str = "team α/plan #?";
const ENCODED_ROUTE: &str = "/documents/team%20%CE%B1%2Fplan%20%23%3F";

fn fixture(origin: &str) -> (Router, Arc<UrlGenerator>) {
    let registry = GlobalRouter::new();
    registry.register_route(
        RouteFacade::get("/documents/{slug}", "documents.domain")
            .domain(HOST)
            .name(NAME)
            .middleware("signed")
            .into_route(),
    );
    registry.register_route(
        RouteFacade::get("/documents/{slug}", "documents.fallback")
            .middleware("signed")
            .into_route(),
    );
    registry.register_route(
        RouteFacade::get("/domain-only", "documents.status")
            .domain(HOST)
            .into_route(),
    );

    assert_eq!(
        registry.url(NAME, &HashMap::from([("slug".into(), SLUG.into())])),
        Some(ENCODED_ROUTE.into())
    );
    let route = registry.get_route(NAME).unwrap();
    let mut generator = UrlGenerator::new(origin, SECRET);
    generator.register(NamedRoute::new(NAME, route.uri));
    let generator = Arc::new(generator);

    registry.bind("documents.domain", |Path(slug): Path<String>| async move {
        format!("domain: {slug}")
    });
    registry.bind("documents.fallback", || async { "guarded fallback" });
    registry.bind("documents.status", || async { "domain status" });
    registry.bind_middleware("signed", {
        let generator = generator.clone();
        move |request: Request, next: axum::middleware::Next| {
            let generator = generator.clone();
            async move {
                if generator.verify_signed_request(request.uri(), request.headers()) {
                    next.run(request).await
                } else {
                    StatusCode::FORBIDDEN.into_response()
                }
            }
        }
    });

    (registry.try_build_router().unwrap(), generator)
}

fn signed_uri(generator: &UrlGenerator, minutes: Option<i64>) -> Uri {
    generator
        .signed_route(NAME, route_params!("slug" => SLUG), minutes)
        .unwrap()
        .to_string()
        .parse()
        .unwrap()
}

async fn get(router: &Router, uri: &str, headers: &[(&str, &str)]) -> (StatusCode, String) {
    let mut request = Request::builder().uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }

    let response = router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn generated_link_round_trips_through_domain_and_typed_handler() {
    let (router, generator) = fixture(&format!("{ORIGIN}/"));
    let url = signed_uri(&generator, Some(10));
    assert_eq!(url.path(), ENCODED_ROUTE);
    assert_eq!(url.authority().unwrap().host(), HOST);
    let origin_form = url.path_and_query().unwrap().as_str();
    let expected = (StatusCode::OK, format!("domain: {SLUG}"));

    assert_eq!(
        get(&router, origin_form, &[("host", "FILES.EXAMPLE.TEST:443")]).await,
        expected
    );
    assert_eq!(get(&router, &url.to_string(), &[]).await, expected);
    assert_eq!(
        get(&router, "/domain-only", &[("host", HOST)]).await,
        (StatusCode::OK, "domain status".into())
    );
    assert_eq!(
        get(
            &router,
            "/domain-only",
            &[("host", "unrelated.example.test")]
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn signed_middleware_rejects_unrelated_or_ambiguous_request_origins() {
    let (router, generator) = fixture(ORIGIN);
    let url = signed_uri(&generator, None);
    let origin_form = url.path_and_query().unwrap().as_str();

    // A foreign Host selects the unconstrained route, where the signed
    // middleware must still enforce the configured application origin.
    for (scenario, headers) in [
        ("missing authority", vec![]),
        (
            "foreign host",
            vec![
                ("host", "unrelated.example.test"),
                ("x-forwarded-host", HOST),
                ("x-forwarded-proto", "https"),
            ],
        ),
        ("different port", vec![("host", "files.example.test:8443")]),
        ("invalid port", vec![("host", "files.example.test:invalid")]),
        ("duplicate host", vec![("host", HOST), ("host", HOST)]),
    ] {
        assert_eq!(
            get(&router, origin_form, &headers).await.0,
            StatusCode::FORBIDDEN,
            "{scenario}"
        );
    }
    assert_eq!(
        get(&router, &url.to_string(), &[("host", "other.example.test")])
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&router, &format!("http://{HOST}{origin_form}"), &[])
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn matching_origin_still_requires_a_signature_for_the_url_and_unexpired_link() {
    let (router, generator) = fixture(ORIGIN);
    let headers = [("host", HOST)];
    let expired = signed_uri(&generator, Some(-5));
    let expired = expired.path_and_query().unwrap().as_str();
    let valid = signed_uri(&generator, None);
    let valid = valid.path_and_query().unwrap().as_str();
    let different_path = valid.replacen(ENCODED_ROUTE, "/documents/another", 1);
    assert_eq!(
        get(&router, valid, &headers).await,
        (StatusCode::OK, format!("domain: {SLUG}"))
    );

    for uri in [expired, ENCODED_ROUTE, &different_path] {
        assert_eq!(get(&router, uri, &headers).await.0, StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn signed_query_round_trips_and_ambiguous_expiration_metadata_is_rejected() {
    let (router, _) = fixture(ORIGIN);
    let url = SignedUrlBuilder::new(
        format!("{ORIGIN}{ENCODED_ROUTE}?preview&label=a%20b&label=c"),
        SECRET,
    )
    .build()
    .to_string();
    let request_uri = url.strip_prefix(ORIGIN).unwrap();
    let headers = [("host", HOST)];
    assert_eq!(
        get(&router, request_uri, &headers).await,
        (StatusCode::OK, format!("domain: {SLUG}"))
    );

    for invalid_expiration in ["&expires=invalid", "&expires=9223372036854775807"] {
        let uri = format!("{request_uri}{invalid_expiration}");
        assert_eq!(get(&router, &uri, &headers).await.0, StatusCode::FORBIDDEN);
    }

    let expiring_url = SignedUrlBuilder::new(format!("{ORIGIN}{ENCODED_ROUTE}"), SECRET)
        .expires_in_minutes(10)
        .build();
    let duplicate_expiry = format!(
        "{}&expires={}",
        expiring_url,
        expiring_url.expires_at().unwrap().timestamp()
    );
    assert_eq!(
        get(
            &router,
            duplicate_expiry.strip_prefix(ORIGIN).unwrap(),
            &headers
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn origin_with_non_default_port_requires_that_port() {
    let (router, generator) = fixture("https://files.example.test:8443");
    let url = signed_uri(&generator, None);
    let origin_form = url.path_and_query().unwrap().as_str();
    assert_eq!(
        get(&router, origin_form, &[("host", "files.example.test:8443")]).await,
        (StatusCode::OK, format!("domain: {SLUG}"))
    );
    assert_eq!(
        get(&router, origin_form, &[("host", HOST)]).await.0,
        StatusCode::FORBIDDEN
    );
}
