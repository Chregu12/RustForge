use rf_helpers::{uri, Uri, UriError};

#[test]
fn immutable_uri_updates_keep_repeated_query_values_and_encode_unicode() {
    let base = uri("https://example.test/posts/?n=1&n=2&p=1#new").unwrap();
    let next = base
        .with_query([("p", "2")])
        .with_query_if_missing([("n", "lost"), ("q", "ü +")])
        .push_onto_query([("extra", "x"), ("extra", "y")])
        .without_query(&["extra"])
        .with_fragment("reading");
    assert_eq!(base.fragment(), Some("new"));
    assert_eq!(
        next.value(),
        "https://example.test/posts/?n=1&n=2&p=2&q=%C3%BC+%2B#reading"
    );
    assert_eq!(next.path_segments().collect::<Vec<_>>(), ["posts"]);
    assert_eq!(next.query().len(), 4);
    assert_eq!(next.query()[3].1, "ü +");
    let rewritten = next
        .without_fragment()
        .with_host("files.test")
        .unwrap()
        .with_port(Some(8443))
        .unwrap()
        .with_path("files/one two")
        .unwrap()
        .replace_query([("tag", "&"), ("x", "1")]);
    assert_eq!(rewritten.authority(), "files.test:8443");
    assert_eq!(
        rewritten.value(),
        "https://files.test:8443/files/one%20two?tag=%26&x=1"
    );
    assert!(rewritten.to_html().contains("&amp;x=1"));
    assert_eq!(serde_json::to_value(&rewritten).unwrap(), rewritten.value());
    assert!(!format!("{rewritten:?}").contains("tag"));
}

#[test]
fn redirect_and_path_operations_keep_a_local_origin() {
    for url in [
        "javascript:alert(1)",
        "file:///etc/path",
        "//outside.test",
        "https://me:pass@example.com",
        "https://shop.example/bad\r\nheader",
        "/\\outside.test",
        "/%2e%2e//outside.test",
    ] {
        assert!(Uri::of(url).is_err(), "{url}");
    }
    assert!(Uri::to("https://other.test/x").is_err());
    let local = Uri::to("path?q=a").unwrap();
    assert!(local.redirect().is_ok());
    for host in ["other.example/x", "a@example.com", "s:22", "x\\other.test"] {
        assert!(local.with_host(host).is_err());
    }
    assert!(local.with_path("//a").is_err());
    assert!(matches!(
        local.with_host("outside.test").unwrap().redirect(),
        Err(UriError::External)
    ));
    assert!(local.with_scheme("file").is_err());
    assert!(local.with_port(Some(0)).is_err());
    assert_eq!(local.with_host("[::1]").unwrap().host(), "[::1]");
}
