//! Laravel-style placeholders and choice strings.

use crate::locale::primary;
use serde_json::{Map, Value};
use std::borrow::Cow;

pub(crate) fn replace(template: &str, params: &Map<String, Value>) -> String {
    let mut result = String::with_capacity(template.len());
    let mut rest = template;
    while let Some((before, after)) = rest.split_once(':') {
        result.push_str(before);
        let len = if after.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_') {
            after
                .bytes()
                .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'-'))
                .count()
        } else {
            0
        };
        let full = &after[..len];
        let matched_len = std::iter::once(len)
            .chain(full.rmatch_indices('-').map(|(index, _)| index))
            .find(|&length| params.contains_key(&full[..length].to_ascii_lowercase()))
            .unwrap_or(len);
        let (name, tail) = after.split_at(matched_len);
        let key = name.to_ascii_lowercase();
        let value = (!name.is_empty()).then(|| params.get(&key)).flatten();
        match value {
            Some(value) => {
                let value = match value {
                    Value::String(value) => Cow::Borrowed(value.as_str()),
                    Value::Null => Cow::Borrowed(""),
                    _ => Cow::Owned(value.to_string()),
                };
                if name == name.to_ascii_uppercase()
                    && name.bytes().any(|b| b.is_ascii_alphabetic())
                {
                    result.push_str(&value.to_uppercase());
                } else if name.as_bytes()[0].is_ascii_uppercase() && name[1..] == key[1..] {
                    let mut chars = value.chars();
                    if let Some(first) = chars.next() {
                        result.extend(first.to_uppercase());
                        result.push_str(chars.as_str());
                    }
                } else {
                    result.push_str(&value);
                }
            }
            None => {
                result.push(':');
                result.push_str(name);
            }
        }
        rest = tail;
    }
    result.push_str(rest);
    result
}

/// Preserve exact i64 comparisons where both values are integers.
#[derive(Clone, Copy)]
pub(crate) enum Count {
    Integer(i64),
    Decimal(f64),
}

impl Count {
    fn number(self) -> f64 {
        match self {
            Self::Integer(number) => number as f64,
            Self::Decimal(number) => number,
        }
    }

    fn compare(self, bound: &str) -> Option<std::cmp::Ordering> {
        if let Self::Integer(number) = self {
            if let Ok(bound) = bound.parse::<i64>() {
                return Some(number.cmp(&bound));
            }
        }
        self.number().partial_cmp(&bound.parse::<f64>().ok()?)
    }
}

pub(crate) fn choice<'a>(template: &'a str, count: Count, locale: &str) -> Option<&'a str> {
    use std::cmp::Ordering::{Equal, Greater, Less};

    if !template.contains('|') && condition(template.trim()).is_none() {
        return Some(template);
    }

    let mut forms = Vec::new();
    for form in template.split('|').map(str::trim) {
        let Some((start, end, text)) = condition(form) else {
            forms.push(form);
            continue;
        };
        let matches = if let Some(end) = end {
            let above = start == "*" || matches!(count.compare(start), Some(Greater | Equal));
            let below = end == "*" || matches!(count.compare(end), Some(Less | Equal));
            above && below
        } else {
            count.compare(start) == Some(Equal)
        };
        if matches {
            return Some(text);
        }
    }

    forms
        .get(place(locale, count))
        .or_else(|| forms.first())
        .copied()
}

fn condition(value: &str) -> Option<(&str, Option<&str>, &str)> {
    let (condition, end) = if let Some(exact) = value.strip_prefix('{') {
        exact.split_once('}')?
    } else {
        value.strip_prefix('[')?.split_once(']')?
    };
    if let Some((lower, upper)) = condition.split_once(',') {
        if !bound(lower.trim()) || !bound(upper.trim()) {
            return None;
        }
        return Some((lower.trim(), Some(upper.trim()), end.trim_start()));
    }
    if !condition.trim().parse::<f64>().is_ok_and(f64::is_finite) {
        return None;
    }
    Some((condition.trim(), None, end.trim_start()))
}

fn bound(value: &str) -> bool {
    value == "*" || value.parse::<f64>().is_ok_and(f64::is_finite)
}

// Laravel 13's positional rules use the magnitude and truncate fractional
// counts for modulus tests. Named category maps are handled separately.
fn place(locale: &str, count: Count) -> usize {
    let magnitude = count.number().abs();
    let integer = match count {
        Count::Integer(number) => number.unsigned_abs(),
        Count::Decimal(number) => (number.abs() % 100.0) as u64,
    };
    let tens = integer % 10;
    let hundreds = integer % 100;
    let one = magnitude == 1.0;
    let two = magnitude == 2.0;
    let zero = magnitude == 0.0;
    let slavic_one = tens == 1 && hundreds != 11;
    let slavic_few = (2..=4).contains(&tens) && !(12..=14).contains(&hundreds);

    match primary(locale) {
        "af" | "bg" | "bn" | "ca" | "da" | "de" | "el" | "en" | "eo" | "es" | "et" | "eu"
        | "fa" | "fi" | "fo" | "fur" | "fy" | "gl" | "gu" | "ha" | "he" | "hu" | "is" | "it"
        | "ku" | "lb" | "ml" | "mn" | "mr" | "nah" | "nb" | "ne" | "nl" | "nn" | "no" | "om"
        | "or" | "pa" | "pap" | "ps" | "pt" | "so" | "sq" | "sv" | "sw" | "ta" | "te" | "tk"
        | "ur" | "zu" => usize::from(!one),
        "am" | "bh" | "fil" | "fr" | "gun" | "hi" | "hy" | "ln" | "mg" | "nso" | "ti" | "wa"
        | "xbr" => usize::from(!(zero || one)),
        "be" | "bs" | "hr" | "ru" | "sr" | "uk" if slavic_one => 0,
        "be" | "bs" | "hr" | "ru" | "sr" | "uk" if slavic_few => 1,
        "be" | "bs" | "hr" | "ru" | "sr" | "uk" => 2,
        "cs" | "sk" if one => 0,
        "cs" | "sk" if (2.0..=4.0).contains(&magnitude) => 1,
        "cs" | "sk" => 2,
        "ga" if one => 0,
        "ga" if two => 1,
        "ga" => 2,
        "lt" if slavic_one => 0,
        "lt" if tens >= 2 && !(10..=19).contains(&hundreds) => 1,
        "lt" => 2,
        "sl" => match hundreds {
            1 => 0,
            2 => 1,
            3 | 4 => 2,
            _ => 3,
        },
        "mk" => usize::from(tens != 1),
        "mt" if one => 0,
        "mt" if zero || (2..=10).contains(&hundreds) => 1,
        "mt" if (11..=19).contains(&hundreds) => 2,
        "mt" => 3,
        "lv" if zero => 0,
        "lv" if slavic_one => 1,
        "lv" => 2,
        "pl" if one => 0,
        "pl" if slavic_few => 1,
        "pl" => 2,
        "cy" if one => 0,
        "cy" if two => 1,
        "cy" if magnitude == 8.0 || magnitude == 11.0 => 2,
        "cy" => 3,
        "ro" if one => 0,
        "ro" if zero || (1..=19).contains(&hundreds) => 1,
        "ro" => 2,
        "ar" if zero => 0,
        "ar" if one => 1,
        "ar" if two => 2,
        "ar" if (3..=10).contains(&hundreds) => 3,
        "ar" if (11..=99).contains(&hundreds) => 4,
        "ar" => 5,
        _ => 0,
    }
}
