use rf_helpers::{e, preg_replace_array, Str};

#[test]
fn substitutions_are_literal_and_unmatched_slots_survive() {
    let result = preg_replace_array(r":\w+", &["$1", r"\two"], "é:a/:b/:c").unwrap();
    assert_eq!(result, r"é$1/\two/:c");
    assert_eq!(preg_replace_array("", &["1", "2"], "é").unwrap(), "1é2");
    assert!(preg_replace_array("[", &[], "").is_err());
    assert_eq!(Str::substr_count("ababab", "abab"), 1);
    assert_eq!(Str::substr_count("abc", ""), 0);
}

#[test]
fn fluent_matches_return_first_group_and_errors() {
    let input = Str::of("HelloÉtéWorld");
    assert_eq!(input.ucsplit(), ["Hello", "Été", "World"]);
    assert_eq!(input.substr_count("é"), 1);
    assert_eq!(Str::r#match("H(.+)W", &input).unwrap().unwrap(), "elloÉté");
    assert_eq!(input.r#match("(É.+)World").unwrap().unwrap(), "Été");
    assert!(input.is_match("^Hello").unwrap());
    assert!(input.is_match("[").is_err());
}

#[test]
fn output_requires_an_explicit_choice_between_plain_text_and_trusted_markup() {
    let html = Str::of("<b>ok</b>").to_html_string();
    assert_eq!(html.as_html(), "<b>ok</b>");
    assert_eq!(html.into_html(), "<b>ok</b>");
    assert_eq!(e("🤖<&\"'>"), "🤖&lt;&amp;&quot;&#039;&gt;");
    let plain = Str::of("<b>&amp;</b>").escaped().to_html_string();
    assert_eq!(plain.to_string(), "&lt;b&gt;&amp;amp;&lt;/b&gt;");
}
