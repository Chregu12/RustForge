//! Scalar and collection rules for JSON validation.

use crate::validator::{Rule, RuleResult};
use async_trait::async_trait;
use regex::Regex;
use serde_json::Value;
use std::{collections::HashMap, sync::LazyLock};

#[derive(Clone, Copy, Debug, Default)]
pub struct BooleanRule {
    strict: bool,
}

/// The default form rule, available as a value for Laravel-style rule lists.
#[allow(non_upper_case_globals)]
pub const BooleanRule: BooleanRule = BooleanRule::new();

impl BooleanRule {
    pub const fn strict() -> Self {
        Self { strict: true }
    }

    pub const fn new() -> Self {
        Self { strict: false }
    }
}

#[async_trait]
impl Rule for BooleanRule {
    fn name(&self) -> &str {
        "boolean"
    }

    async fn validate(&self, value: &Value, _: &HashMap<String, Value>) -> RuleResult {
        let coercible =
            matches!(value.as_str(), Some("0" | "1")) || matches!(value.as_u64(), Some(0 | 1));
        (value.is_boolean() || (!self.strict && coercible))
            .then_some(())
            .ok_or_else(|| self.message())
    }

    async fn validate_field(
        &self,
        _: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        match value {
            None => Ok(()),
            Some(value) => self.validate(value, data).await,
        }
    }

    fn message(&self) -> String {
        "This field must be true or false".to_owned()
    }
}

/// Rules with directly inspectable parameters and no external dependencies.
#[derive(Clone, Debug)]
pub enum ScalarRule {
    Accepted,
    Declined,
    AlphaDash { ascii: bool },
    Ascii,
    Decimal { min: usize, max: usize },
    DoesntStartWith(Vec<String>),
    DoesntEndWith(Vec<String>),
    HexColor,
    Json,
    List,
    Array,
    Contains(Vec<Value>),
    DoesntContain(Vec<Value>),
    RequiredArrayKeys(Vec<String>),
    AllowedArrayKeys(Vec<String>),
    NotRegex(Regex),
    Ulid,
    MacAddress,
    MultipleOf { divisor: i64 },
    MinDigits(usize),
    MaxDigits(usize),
}

#[async_trait]
impl Rule for ScalarRule {
    fn name(&self) -> &str {
        match self {
            Self::Accepted => "accepted",
            Self::Declined => "declined",
            Self::AlphaDash { .. } => "alpha_dash",
            Self::Ascii => "ascii",
            Self::Decimal { .. } => "decimal",
            Self::DoesntStartWith(_) => "doesnt_start_with",
            Self::DoesntEndWith(_) => "doesnt_end_with",
            Self::HexColor => "hex_color",
            Self::Json => "json",
            Self::List => "list",
            Self::Array => "array",
            Self::Contains(_) => "contains",
            Self::DoesntContain(_) => "doesnt_contain",
            Self::RequiredArrayKeys(_) => "required_array_keys",
            Self::AllowedArrayKeys(_) => "array",
            Self::NotRegex(_) => "not_regex",
            Self::Ulid => "ulid",
            Self::MacAddress => "mac_address",
            Self::MultipleOf { .. } => "multiple_of",
            Self::MinDigits(_) => "min_digits",
            Self::MaxDigits(_) => "max_digits",
        }
    }

    async fn validate(&self, value: &Value, _: &HashMap<String, Value>) -> RuleResult {
        let text = value.as_str();
        let valid = match self {
            Self::Accepted => is_accepted(value),
            Self::Declined => is_declined(value),
            Self::AlphaDash { ascii } => text.is_some_and(|text| {
                if *ascii {
                    !text.is_empty()
                        && text
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                } else {
                    static UNICODE_ALPHA_DASH: LazyLock<Regex> = LazyLock::new(|| {
                        Regex::new(r"^[\pL\pM\pN_-]+\z").expect("valid built-in character class")
                    });
                    UNICODE_ALPHA_DASH.is_match(text)
                }
            }),
            Self::Ascii => text.is_some_and(str::is_ascii),
            Self::Decimal { min, max } => {
                let number = value.as_number().map(ToString::to_string);
                text.or(number.as_deref())
                    .and_then(decimal_places)
                    .is_some_and(|digits| (*min..=*max).contains(&digits))
            }
            Self::DoesntStartWith(prefixes) => {
                text.is_some_and(|text| prefixes.iter().all(|prefix| !text.starts_with(prefix)))
            }
            Self::DoesntEndWith(suffixes) => {
                text.is_some_and(|text| suffixes.iter().all(|suffix| !text.ends_with(suffix)))
            }
            Self::HexColor => text
                .and_then(|text| text.strip_prefix('#'))
                .is_some_and(|digits| {
                    matches!(digits.len(), 3 | 4 | 6 | 8)
                        && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
                }),
            Self::Json => text.is_some_and(|text| serde_json::from_str::<Value>(text).is_ok()),
            Self::List => value.is_array(),
            Self::Array => value.is_array() || value.is_object(),
            Self::Contains(required) => value
                .as_array()
                .is_some_and(|items| required.iter().all(|item| items.contains(item))),
            Self::DoesntContain(forbidden) => value
                .as_array()
                .is_some_and(|items| forbidden.iter().all(|item| !items.contains(item))),
            Self::RequiredArrayKeys(required) => value
                .as_object()
                .is_some_and(|map| required.iter().all(|key| map.contains_key(key))),
            Self::AllowedArrayKeys(allowed) => value
                .as_object()
                .is_some_and(|map| map.keys().all(|key| allowed.contains(key))),
            Self::NotRegex(pattern) => text.is_some_and(|text| !pattern.is_match(text)),
            Self::Ulid => text.is_some_and(valid_ulid),
            Self::MacAddress => text.is_some_and(valid_mac),
            Self::MultipleOf { divisor } => {
                integer(value)
                    .and_then(|number| i128::from(number).checked_rem(i128::from(*divisor)))
                    == Some(0)
            }
            Self::MinDigits(length) => digits(value).is_some_and(|digits| digits >= *length),
            Self::MaxDigits(length) => digits(value).is_some_and(|digits| digits <= *length),
        };
        valid.then_some(()).ok_or_else(|| self.message())
    }

    async fn validate_field(
        &self,
        _: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        if value.is_none() && !self.is_implicit() {
            return Ok(());
        }
        self.validate(value.unwrap_or(&Value::Null), data).await
    }

    fn is_implicit(&self) -> bool {
        matches!(self, Self::Accepted | Self::Declined)
    }

    fn message(&self) -> String {
        format!("This field failed the {} rule", self.name())
    }
}

pub(crate) fn is_accepted(value: &Value) -> bool {
    value == &Value::Bool(true)
        || value.as_u64() == Some(1)
        || matches!(value.as_str(), Some("yes" | "on" | "1" | "true"))
}

pub(crate) fn is_declined(value: &Value) -> bool {
    value == &Value::Bool(false)
        || value.as_u64() == Some(0)
        || matches!(value.as_str(), Some("no" | "off" | "0" | "false"))
}

fn decimal_places(text: &str) -> Option<usize> {
    let text = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (whole, fractional) = text.split_once('.').unwrap_or((text, ""));
    (!text.is_empty()
        && !text.ends_with('.')
        && (!whole.is_empty() || !fractional.is_empty())
        && whole
            .bytes()
            .chain(fractional.bytes())
            .all(|byte| byte.is_ascii_digit()))
    .then_some(fractional.len())
}

fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

fn digits(value: &Value) -> Option<usize> {
    let number = value.as_u64().map(|value| value.to_string());
    let digits = value.as_str().or(number.as_deref())?;
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())).then_some(digits.len())
}

fn valid_ulid(text: &str) -> bool {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let bytes = text.as_bytes();
    bytes.len() == 26
        && matches!(bytes[0], b'0'..=b'7')
        && bytes
            .iter()
            .all(|byte| ALPHABET.contains(&byte.to_ascii_uppercase()))
}

fn valid_mac(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 17
        && matches!(bytes[2], b':' | b'-')
        && bytes.iter().enumerate().all(|(index, byte)| {
            if index % 3 == 2 {
                *byte == bytes[2]
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}
