//! Integer cardinal categories used by the catalog lookup.

use crate::{locale::primary, PluralRule};
use PluralRule::{Few, Many, One, Other, Two};

pub(crate) fn category(locale: &str, count: i64) -> PluralRule {
    let n = count.unsigned_abs();
    match primary(locale) {
        "de" | "nl" | "af" | "sq" | "az" | "ka" | "lb" | "sw" => PluralRule::for_german(count),
        "fr" | "pt" | "es" | "it" if n != 0 && n.is_multiple_of(1_000_000) => Many,
        "pt" if locale == "pt-pt" || locale.starts_with("pt-pt-") => PluralRule::for_german(count),
        "fr" | "pt" | "am" | "ff" | "gu" | "hi" | "hy" | "ln" | "mg" | "ti" | "wa" => {
            PluralRule::for_french(count)
        }
        "ru" | "uk" | "be" => PluralRule::for_slavic(count),
        "bs" | "hr" | "sr" | "sh" => match PluralRule::for_slavic(count) {
            Many => Other,
            category => category,
        },
        "pl" => match PluralRule::for_slavic(count) {
            One if n == 1 => One,
            Few => Few,
            _ => Many,
        },
        "cs" | "sk" => match n {
            1 => One,
            2..=4 => Few,
            _ => Other,
        },
        "sl" => match n % 100 {
            1 => One,
            2 => Two,
            3 | 4 => Few,
            _ => Other,
        },
        "he" => match n {
            1 => One,
            2 => Two,
            _ => Other,
        },
        "ar" => PluralRule::for_arabic(count),
        "id" | "ja" | "ko" | "ms" | "th" | "vi" | "zh" => Other,
        "en" | "es" | "it" | "da" | "fi" | "nb" | "sv" | "el" | "hu" | "mr" | "tr" => {
            PluralRule::for_english(count)
        }
        _ => {
            tracing::warn!(
                locale,
                "No integer plural rules for locale; using English rules"
            );
            PluralRule::for_english(count)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variants_and_integer_categories_cover_distinct_language_families() {
        assert_eq!(category("pt-br", 0), One);
        assert_eq!(category("pt-pt", 0), Other);
        assert_eq!(category("fr-ch", 1_000_000), Many);
        assert_eq!(category("pl-pl", 21), Many);
        assert_eq!(category("pl-pl", 22), Few);
        assert_eq!(category("sr-latn", 5), Other);
        assert_eq!(category("sl", 102), Two);
        assert_eq!(category("ja-jp", -1), Other);
    }
}
