use rf_helpers::{path::mix_in, Arr, Number, NumberError, Str};
use serde_json::json;
use std::{fs, num::NonZeroUsize};

#[test]
fn array_paths_distinguish_absent_null_and_empty() {
    let mut messages =
        json!({"items":[{"body":null,"read":false},{"read":true,"body":"Hi"}],"stats":{"views":0}});
    assert!(Arr::has_all(&messages, &["items.0.body", "stats.views"]));
    assert!(!Arr::has(&messages, "items.8"));
    assert_eq!(Arr::integer(&messages, "stats.views"), Ok(0));
    assert!(Arr::boolean(&messages, "stats.views").is_err());
    assert_eq!(Arr::string(&messages, "items.1.body"), Ok("Hi"));
    Arr::data_fill(&mut messages, "items.*.count", 3).unwrap();
    Arr::data_fill(&mut messages, "items.*.count", 17).unwrap();
    assert_eq!(
        Arr::data_get(&messages, "items.*.count"),
        Some(json!([3, 3]))
    );
    Arr::add(&mut messages, "items.0.body", "Updated").unwrap();
    assert_eq!(
        Arr::pluck(Arr::array(&messages, "items").unwrap(), "body"),
        [json!("Updated"), json!("Hi")]
    );
    assert_eq!(
        Arr::pull(&mut messages, "items.0.read").unwrap(),
        Some(json!(false))
    );
    assert_eq!(Arr::pull(&mut messages, "items.0.read").unwrap(), None);
    assert_eq!(Arr::undot(&Arr::dot(&messages)).unwrap(), messages);
}
#[test]
fn arrays_preserve_types_and_encode_nested_query_values() {
    assert_eq!(
        Arr::query(&json!({"q":["a & b",true,null]})),
        "q%5B0%5D=a%20%26%20b&q%5B1%5D=1"
    );
    assert_eq!(Arr::map_spread([(1, 2), (3, 4)], |a, b| a + b), [3, 7]);
    assert!(Arr::sole(&[1, 2, 3], |x| *x > 1).is_err());
    assert_eq!(Arr::sole(&[1, 2, 3], |x| *x == 2), Ok(&2));
    assert_eq!(Arr::take(&[1, 2, 3], -2), [2, 3]);
    assert_eq!(Arr::join(&["a", "b", "c"], ", ", " and "), "a, b and c");
    assert_eq!(
        Arr::to_css_classes([("panel", true), ("bad", false), ("active", true)]),
        "panel active"
    );
}
#[test]
fn unicode_chains_preserve_combining_marks_and_emoji() {
    let s = "a👩🏽‍💻e\u{301}🇨🇭";
    assert_eq!(Str::length(s), 4);
    assert_eq!(Str::char_at(s, -1), Some("🇨🇭"));
    assert_eq!(Str::char_at(s, isize::MIN), None);
    assert_eq!(Str::substr(s, -3, Some(-1)), "👩🏽‍💻e\u{301}");
    assert_eq!(Str::limit(s, 2, "…"), "a👩🏽‍💻…");
    assert_eq!(Str::mask(s, "*", 1, Some(2)), "a**🇨🇭");
    assert_eq!(Str::of(s).reverse().reverse().value(), s);
    assert_eq!(Str::word_wrap(s, 2, "|", true), "a👩🏽‍💻|e\u{301}🇨🇭");
    assert_eq!(
        Str::of("  Café  du    lac ")
            .squish()
            .when_contains("Café", |x| x.slug())
            .append(".md")
            .value(),
        "cafe-du-lac.md"
    );
    assert_eq!(
        Str::of("wine_12+34").match_all(r"(\d+)").unwrap(),
        ["12", "34"]
    );
    assert!(Str::match_all("[", s).is_err());
    assert!(Str::is("user.*", "user.13"));
    assert!(!Str::is("user.*", "users"));
    assert_eq!(Str::plural_studly("UserPerson"), "UserPeople");
    assert_eq!(Str::counted("child", 2), "2 children");
    assert_eq!(Str::plural("sheep"), "sheep");
}
#[test]
fn markdown_ids_and_encrypted_strings() {
    assert_eq!(Str::inline_markdown("**Hello**"), "<strong>Hello</strong>");
    let rendered = Str::markdown("Hello <script>alert(1)</script> [bad](javascript:void(0))");
    assert!(!rendered.contains("script"));
    assert!(!rendered.contains("alert"));
    assert!(Str::is_uuid(&Str::uuid7()));
    assert!(Str::is_ulid(&Str::ulid()));
    assert!(Str::from_base64("***").is_err());
    assert_eq!(
        Str::from_base64(&Str::to_base64([0, 255])).unwrap(),
        [0, 255]
    );
    let keys = Str::KeyRing::new(&rf_encryption::Encryptor::generate_key(), &[]).unwrap();
    let encrypted = Str::of("Café").encrypt(&keys).unwrap();
    assert_ne!(encrypted.as_ref(), "Café");
    assert_eq!(encrypted.decrypt(&keys).unwrap().as_ref(), "Café");
    assert!(Str::password(12, false, false, false, false).is_none());
    let digits = Str::password(50, false, true, false, false).unwrap();
    assert_eq!(digits.len(), 50);
    assert!(digits.bytes().all(|b| b.is_ascii_digit()));
}
#[test]
fn localized_numbers_are_isolated_and_parse_strict_groups() {
    let ch = Number::for_locale("de_CH")
        .unwrap()
        .with_currency("chf")
        .unwrap();
    let de = ch
        .with_locale("de-DE")
        .unwrap()
        .with_currency("EUR")
        .unwrap();
    assert_eq!(ch.currency_minor(123455, 2).unwrap(), "CHF 1’234.55");
    assert_eq!(
        de.currency_minor(i64::MIN, 2).unwrap(),
        "EUR -92.233.720.368.547.758,08"
    );
    assert_eq!(de.parse_int("-2.147.483.648"), Ok(-2147483648));
    assert_eq!(de.parse("12.345,50"), Ok(12345.5));
    assert_eq!(ch.parse_float("+12’345.50"), Ok(12345.5));
    for input in ["1.23.456", "1.000,", "NaN", "2.000,00,00", "1e100", "--5"] {
        assert_eq!(de.parse(input), Err(NumberError::Invalid), "{input}");
    }
    assert_eq!(ch.format(f64::INFINITY, 2), Err(NumberError::Invalid));
    assert_eq!(ch.format(100.0, 19), Err(NumberError::Precision));
    assert_eq!(ch.trim("9’003.0100").unwrap(), "9’003.01");
    assert_eq!(
        ch.spell(123456).unwrap(),
        "einhundertdreiundzwanzigtausendvierhundertsechsundfünfzig"
    );
    assert_eq!(ch.spell_ordinal(3).unwrap(), "dritte");
    assert_eq!(ch.percentage(12.5, 1).unwrap(), "12.5%");
    assert_eq!(Number::default().ordinal(22).unwrap(), "22nd");
    assert_eq!(Number::default().file_size(1536, 1).unwrap(), "1.5 KB");
    assert_eq!(
        Number::pairs(11, NonZeroUsize::new(5).unwrap()).collect::<Vec<_>>(),
        [(1, 5), (6, 10), (11, 11)]
    );
}
#[test]
fn mix_limits_manifest_locations_and_assets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("build")).unwrap();
    fs::write(root.join("build/mix-manifest.json"),r#"{"/app.js":"/js/app.js?id=9","/offsite.js":"//external.test/file","/bad.js":"/../outside.js"}"#).unwrap();
    assert_eq!(
        mix_in(root, "app.js", Some("build")).unwrap(),
        "/build/js/app.js?id=9"
    );
    for item in [
        "absent.js",
        "offsite.js",
        "bad.js",
        "../app.js",
        "%2e%2e/app.js",
        r"foo\app.js",
    ] {
        assert!(mix_in(root, item, Some("build")).is_err());
    }
    assert!(mix_in(root, "app.js", Some("../build")).is_err());
    assert_eq!(rf_helpers::abort(0).status(), 500);
}

#[test]
fn local_currency_and_language_defaults_do_not_leak_to_other_formatters() {
    let original = rf_helpers::Number::default();
    let mut formatter = original.clone();
    formatter
        .use_locale("fr")
        .unwrap()
        .use_currency("eur")
        .unwrap();
    assert!(formatter.use_locale("not-a-locale").is_err());
    assert!(formatter.use_currency("e1r").is_err());
    assert_eq!(formatter.default_locale(), "fr");
    assert_eq!(formatter.default_currency(), "EUR");
    assert_eq!(original.default_locale(), "en");
    assert_eq!(original.default_currency(), "USD");
    assert!(rf_helpers::Str::doesnt_contain("a b", "c"));
    assert_eq!(
        rf_helpers::str(" hello ").trim().upper().to_string(),
        "HELLO"
    );
}
