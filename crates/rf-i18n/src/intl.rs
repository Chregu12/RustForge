//! Unicode CLDR decimal formatting and exact plural operands.

use crate::{locale::normalize, I18n, I18nError, I18nResult, PluralRule};
use icu_decimal::{input::Decimal, DecimalFormatter};
use icu_locale_core::Locale;
use icu_plurals::{PluralCategory, PluralOperands, PluralRules};
use serde_json::Value;

/// Whether a named catalog selects a grammatical count or an ordinal position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumberChoice {
    Cardinal,
    Ordinal,
}

pub(super) fn locale(tag: &str) -> I18nResult<Locale> {
    let tag = normalize(tag);
    tag.parse().map_err(|_| I18nError::LocaleNotFound(tag))
}

fn operands(number: &str) -> I18nResult<PluralOperands> {
    let number: Decimal = number
        .parse()
        .map_err(|_| I18nError::ParseError("Invalid decimal plural operand".into()))?;
    Ok(PluralOperands::from(&number))
}

pub(super) fn category(
    tag: &str,
    number: PluralOperands,
    choice: NumberChoice,
) -> I18nResult<PluralRule> {
    let locale = locale(tag)?;
    let rules = match choice {
        NumberChoice::Cardinal => PluralRules::try_new_cardinal(locale.into()),
        NumberChoice::Ordinal => PluralRules::try_new_ordinal(locale.into()),
    }
    .map_err(|_| I18nError::LocaleNotFound(tag.into()))?;
    Ok(match rules.category_for(number) {
        PluralCategory::Zero => PluralRule::Zero,
        PluralCategory::One => PluralRule::One,
        PluralCategory::Two => PluralRule::Two,
        PluralCategory::Few => PluralRule::Few,
        PluralCategory::Many => PluralRule::Many,
        PluralCategory::Other => PluralRule::Other,
    })
}

pub(super) fn fractional_category(tag: &str, number: &Value) -> PluralRule {
    operands(&number.to_string())
        .and_then(|input| category(tag, input, NumberChoice::Cardinal))
        .unwrap_or(PluralRule::Other)
}

impl I18n {
    /// Format an exact decimal using CLDR grouping, decimal marks and digits.
    /// Supply ASCII decimal text with any trailing zeros you want displayed.
    pub fn format_localized_decimal(&self, number: &str) -> I18nResult<String> {
        let parsed: Decimal = number
            .parse()
            .map_err(|_| I18nError::ParseError("Invalid decimal for localization".into()))?;
        let formatter =
            DecimalFormatter::try_new(locale(self.locale())?.into(), Default::default())
                .map_err(|_| I18nError::LocaleNotFound(self.locale().into()))?;
        Ok(formatter.format(&parsed).to_string())
    }

    /// Select from a named category map using exact CLDR cardinal or ordinal
    /// rules. Trailing zeros in the input affect selection and are preserved in
    /// the replacement. Each catalog uses its own locale as the rule source.
    pub fn trans_number_choice(
        &self,
        key: &str,
        number: &str,
        choice: NumberChoice,
        data: Option<Value>,
    ) -> I18nResult<String> {
        let number_operands = operands(number)?;
        let mut replacements = Self::parameters(data);
        replacements.insert("count".into(), Value::String(number.into()));
        let selected = self.lookup_catalogs().find_map(|(tag, catalog)| {
            let rule = category(tag, number_operands, choice).ok()?;
            Self::plural_value(catalog, key, rule)
        });
        Ok(match selected {
            Some(Value::String(text)) => crate::laravel::replace(text, &replacements),
            Some(value) => value.to_string(),
            None => crate::laravel::replace(key, &replacements),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TranslationCatalog;

    #[test]
    fn exact_decimals_and_ordinals_follow_locale_and_visible_precision() {
        let catalog = TranslationCatalog::new("en")
            .load_json(
                r#"{
                    "books": {"one": ":count book", "other": ":count books"},
                    "position": {"one": ":count first", "two": ":count second", "few": ":count third", "other": ":count ordinal"},
                    "trophies": {"one": ":count trophy", "other": ":count trophies"}
                }"#,
            )
            .unwrap();
        let french = TranslationCatalog::new("fr-CA")
            .load_json(r#"{"books": {"one": "un livre", "other": "des livres"}}"#)
            .unwrap();
        let shared = I18n::new("en")
            .fallback("en")
            .add_catalog(catalog)
            .add_catalog(french);
        assert_eq!(
            shared
                .trans_number_choice("books", "1", NumberChoice::Cardinal, None)
                .unwrap(),
            "1 book"
        );
        assert_eq!(
            shared
                .trans_number_choice("books", "1.0", NumberChoice::Cardinal, None)
                .unwrap(),
            "1.0 books"
        );
        assert_eq!(
            shared
                .for_locale("fr_CA")
                .trans_choice_decimal("books", 1.5, None)
                .unwrap(),
            "un livre"
        );
        assert_eq!(
            shared
                .for_locale("fr-CA")
                .trans_number_choice("trophies", "1.0", NumberChoice::Cardinal, None)
                .unwrap(),
            "1.0 trophies"
        );
        assert_eq!(
            shared
                .trans_number_choice("position", "21", NumberChoice::Ordinal, None)
                .unwrap(),
            "21 first"
        );
        assert_eq!(
            shared
                .trans_number_choice("position", "112", NumberChoice::Ordinal, None)
                .unwrap(),
            "112 ordinal"
        );
    }

    #[test]
    fn decimal_formatter_uses_grouping_numbering_system_and_trailing_zeros() {
        let en = I18n::new("en");
        assert_eq!(en.format_localized_decimal("1234.50").unwrap(), "1,234.50");
        assert_eq!(
            en.for_locale("de_DE")
                .format_localized_decimal("1234.50")
                .unwrap(),
            "1.234,50"
        );
        assert_eq!(
            en.for_locale("bn-BD")
                .format_localized_decimal("1000007.00")
                .unwrap(),
            "১০,০০,০০৭.০০"
        );
        assert!(en.format_localized_decimal("not a decimal").is_err());
    }
}
