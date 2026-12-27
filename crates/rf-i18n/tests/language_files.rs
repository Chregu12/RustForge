use rf_i18n::{I18n, LanguagePackage, TranslationCatalog};
use serde_json::json;
use std::path::Path;

#[test]
fn loads_literal_catalogs_grouped_packages_and_per_locale_overrides() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let i18n = I18n::new("fr-CA")
        .load_language_files(
            fixtures.join("lang"),
            &[LanguagePackage {
                namespace: "billing",
                directory: &fixtures.join("billing"),
            }],
        )
        .unwrap();
    assert_eq!(i18n.trans("Welcome.", None), "Bienvenue.");
    assert_eq!(i18n.trans("messages", None), "Messages publics");
    assert_eq!(i18n.trans("Billing help", None), "Aide locale");
    assert_eq!(i18n.trans("Pay now", None), "Payer maintenant");
    assert_eq!(
        i18n.trans("messages.hello", Some(json!({"name": "marie"}))),
        "Salut, Marie"
    );
    assert_eq!(
        i18n.trans("billing::invoices.status.open", None),
        "Paiement demandé"
    );
    assert_eq!(
        i18n.trans("billing::invoices.status.overdue", None),
        "En retard"
    );
    assert_eq!(i18n.trans("billing::invoices.status.paid", None), "Paid");
    assert_eq!(
        i18n.trans_choice("billing::invoices.number", 2, None),
        "Facture 2"
    );
    assert_eq!(i18n.trans_choice("messages.count", 3, None), "3 books");
    assert_eq!(
        i18n.trans_choice_decimal("messages.prices", 0.5, None)
            .unwrap(),
        "Half an hour"
    );
    assert_eq!(
        i18n.trans_choice_decimal("messages.prices", 1.75, None)
            .unwrap(),
        "1.75 hours"
    );
    assert_eq!(
        i18n.trans_choice("messages.prices", -10, None),
        "Zero or less"
    );
}

#[test]
fn positional_forms_use_the_matching_catalogs_laravel_rules() {
    let catalogs = I18n::new("fr")
        .fallback("ar")
        .add_catalog(
            TranslationCatalog::new("ar").add("slotted", json!("zero|one|two|few|many|other")),
        )
        .add_catalog(TranslationCatalog::new("ja").add("slotted", json!("first|second")))
        .add_catalog(TranslationCatalog::new("ru").add("slotted", json!("one|few|many")))
        .add_catalog(TranslationCatalog::new("en").add(
            "large",
            json!("{9223372036854775806} near|{9223372036854775807} max"),
        ));

    for (count, variant) in [
        (0, "zero"),
        (1, "one"),
        (2, "two"),
        (3, "few"),
        (11, "many"),
        (100, "other"),
    ] {
        assert_eq!(catalogs.trans_choice("slotted", count, None), variant);
    }
    assert_eq!(
        catalogs.for_locale("ja").trans_choice("slotted", 2, None),
        "first"
    );
    assert_eq!(
        catalogs.for_locale("ru").trans_choice("slotted", -22, None),
        "few"
    );
    assert_eq!(
        catalogs
            .for_locale("ru")
            .trans_choice_decimal("slotted", 21.5, None)
            .unwrap(),
        "one"
    );
    assert_eq!(
        catalogs
            .for_locale("en")
            .trans_choice("large", i64::MAX, None),
        "max"
    );
    assert!(catalogs
        .trans_choice_decimal("slotted", f64::NAN, None)
        .is_err());
}

#[test]
#[ignore = "requires a Laravel 13 Composer autoloader and PHP CLI"]
fn pipe_variants_match_laravel13_message_selector() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    let autoload = std::env::var_os("RF_LARAVEL_I18N_AUTOLOAD")
        .expect("set the Laravel 13 vendor/autoload.php path");
    let cases = json!([
        ["en", 0, "{0} Empty|[1,4] Several|[5,*] Many"],
        ["en", 4, "{0} Empty|[1,4] Several|[5,*] Many"],
        ["en", 5, "{0} Empty|[1,4] Several|[5,*] Many"],
        ["en", -4, "[*,0] Below|[0.5,1.25] Fraction|[2,*] Above"],
        ["en", 1.25, "[*,0] Below|[0.5,1.25] Fraction|[2,*] Above"],
        ["ru", 21.5, "Singular|Few|Many"],
        ["ru", -33, "Singular|Few|Many"],
        ["pl", 12, "One|Few|Many"],
        ["ar", 100, "Zero|One|Two|Few|Many|Other"],
        ["ja", 5, "First|Second"],
        ["fr_CA", 0, "Singulier|Pluriel"]
    ]);
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/message_selector.php");
    let mut child = Command::new("php")
        .arg(script)
        .arg(autoload)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(cases.to_string().as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let expected: Vec<String> = serde_json::from_slice(&result.stdout).unwrap();
    let selected: Vec<_> = cases
        .as_array()
        .unwrap()
        .iter()
        .map(|case| {
            let locale = case[0].as_str().unwrap();
            let i18n = I18n::new(locale)
                .add_catalog(TranslationCatalog::new(locale).add("slots", case[2].clone()));
            match case[1].as_i64() {
                Some(integer) => i18n.trans_choice("slots", integer, None),
                None => i18n
                    .trans_choice_decimal("slots", case[1].as_f64().unwrap(), None)
                    .unwrap(),
            }
        })
        .collect();
    assert_eq!(selected, expected);
}

#[test]
fn tests_translation_existence_with_and_without_fallback() {
    let translator = I18n::new("fr-CA")
        .fallback("en")
        .add_catalog(
            TranslationCatalog::new("en")
                .add("Same", json!("Same"))
                .add("Fallback", json!("English text")),
        )
        .add_catalog(
            TranslationCatalog::new("fr")
                .add("Present", json!("Français"))
                .add("Missing", json!(null)),
        );

    assert!(translator.has("Same"));
    assert!(translator.has("Fallback"));
    assert!(translator.has("Present"));
    assert!(!translator.has("Missing"));
    assert!(translator.has_for_locale("Present", "fr"));
    assert!(!translator.has_for_locale("Present", "fr-CA"));
    assert!(!translator.has_for_locale("Fallback", "fr"));
}
