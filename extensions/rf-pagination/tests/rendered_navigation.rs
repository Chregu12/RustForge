use rf_pagination::{
    CursorPaginatedResponse, PaginationLinks, PaginationTheme, PaginationUrl, PaginationView,
    Paginator,
};

#[test]
fn numbered_navigation_preserves_filters_and_namespaces_and_escapes_html() {
    let paginator = Paginator::new(500, 10, 20).unwrap();
    let url = PaginationUrl::new(
        "/products?q=Z%C3%BCrich%26sports&users=2&products=20&products=99#results",
        "products",
    )
    .unwrap();
    let view = PaginationView {
        theme: PaginationTheme::Bootstrap5,
        label: "Search <results>",
        on_each_side: 1,
        ..Default::default()
    };
    let html = view.numbered(&paginator, &url);
    assert!(html.contains(r#"aria-label="Search &lt;results&gt;""#));
    assert!(html.contains(r#"class="page-item active""#));
    assert!(html.contains(r#"aria-current="page">20</span>"#));
    assert!(html.contains("q=Z%C3%BCrich%26sports&amp;users=2&amp;products=19#results"));
    assert!(html.contains(r#"rel="prev""#));
    assert!(html.contains(r#"rel="next""#));
    assert!(html.contains("…"));
    assert!(!html.contains("products=99"));
    assert_eq!(
        PaginationLinks::for_url(&url, &paginator).last.as_deref(),
        Some("/products?q=Z%C3%BCrich%26sports&users=2&products=50#results"),
    );
}

#[test]
fn cursor_navigation_preserves_opaque_values_and_rejects_active_urls() {
    let url = PaginationUrl::new("/orders?cursor=previous&filter=stay", "cursor").unwrap();
    let page = CursorPaginatedResponse::<()> {
        data: vec![],
        has_more: true,
        prev_cursor: None,
        next_cursor: Some("z+=/ü".into()),
    };
    let html = PaginationView::default().cursor(&page, &url);
    assert!(html.contains("filter=stay&amp;cursor=z%2B%3D%2F%C3%BC"));
    assert!(html.contains(r#"aria-disabled="true">Previous"#));
    assert!(!html.contains("cursor=previous"));
    assert!(PaginationView::default()
        .simple(1, true, &url)
        .contains("cursor=2"));
    for unsafe_url in [
        "javascript:alert(1)",
        "//example.com",
        "/a/..//example.com",
        "/\\example.com",
        "/a\n",
    ] {
        assert!(
            PaginationUrl::new(unsafe_url, "cursor").is_err(),
            "{unsafe_url}"
        );
    }
    assert_eq!(
        Paginator::new(i64::MAX, 2, 1).unwrap().last_page,
        4_611_686_018_427_387_904
    );
    assert!(PaginationView::default()
        .numbered(&Paginator::new(0, 10, 1).unwrap(), &url)
        .is_empty());
}

#[test]
fn bootstrap_three_uses_bootstrap_three_navigation_classes() {
    let paginator = Paginator::new(30, 10, 1).unwrap();
    let url = PaginationUrl::new("/records", "page").unwrap();
    let view = PaginationView {
        theme: PaginationTheme::Bootstrap3,
        ..Default::default()
    };
    let html = view.numbered(&paginator, &url);
    assert!(html.contains(r#"<li class="active"><span aria-current="page">1</span>"#));
    assert!(html.contains(r#"<li class="disabled"><span aria-disabled="true">Previous</span>"#));
    assert!(!html.contains("page-item"));
    assert!(view
        .simple(1, true, &url)
        .contains(r#"href="/records?page=2" rel="next""#));
}
