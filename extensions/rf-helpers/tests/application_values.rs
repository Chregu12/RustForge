use rf_helpers::{
    class_uses_recursive, cookie, fake, faker, literal, report, trait_uses_recursive, uses_traits,
    value, Arr,
};
use serde_json::json;

trait Read {}
trait Edit: Read {}
trait Publish: Read {}
struct Article;
impl Read for Article {}
impl Edit for Article {}
impl Publish for Article {}
uses_traits!(dyn Read => []);
uses_traits!(dyn Edit => [Read]);
uses_traits!(dyn Publish => [Read]);
uses_traits!(Article => [Edit, Publish]);

#[test]
fn trait_graph_is_ordered_and_deduplicates_the_shared_capability() {
    let names = class_uses_recursive::<Article>();
    assert_eq!(names.len(), 3);
    assert!(names[0].ends_with("::Edit"));
    assert!(names[1].ends_with("::Read"));
    assert!(names[2].ends_with("::Publish"));
    assert_eq!(trait_uses_recursive::<dyn Edit>(), vec![names[1]]);
    assert!(trait_uses_recursive::<dyn Read>().is_empty());
}

#[test]
fn fixture_providers_and_literal_values_preserve_types() {
    let email: String = fake(faker::internet::en::SafeEmail());
    let mut calls = 0;
    let output = value(|| {
        calls += 1;
        literal([
            ("email", json!(email)),
            ("ids", json!([1, 2])),
            ("deleted", json!(null)),
        ])
    });
    assert_eq!(calls, 1);
    assert!(email.contains('@'));
    assert_eq!(output, json!({"email":email,"ids":[1,2],"deleted":null}));
    let mut reported = vec![];
    report("lost", |event| reported.push(event.to_owned()));
    assert_eq!(Arr::head(&reported).unwrap(), "lost");
    assert!(Arr::head::<i32>(&[]).is_none());
}

#[test]
fn cookie_builder_preserves_one_secure_host_only_cookie() {
    let cookie_header = cookie("__Host-login", "v2_ab==").unwrap();
    assert!(cookie_header.domain().is_none());
    assert_eq!(cookie_header.path(), Some("/"));
    assert_eq!(cookie_header.secure(), Some(true));
    assert_eq!(cookie_header.http_only(), Some(true));
    assert_eq!(cookie_header.same_site().unwrap().to_string(), "Lax");
    assert!(cookie("name", "").is_ok());
    for bad in ["", "a=b", "a,b", "a b", "a;domain=x", "a\r\nb", "🥨"] {
        assert!(cookie(bad, "data").is_err());
    }
    for bad in [
        "a;b",
        "a,b",
        "a b",
        "\\",
        "\"",
        "café",
        "x\r\nSet-Cookie: a=b",
    ] {
        assert!(cookie("example", bad).is_err());
    }
}
