//! Validate the plugin JSON contract used by Foundry commands and generated requests.
//! Required entries and field keys use dotted object paths and numeric array indices.
//! Absent and null optional fields are skipped. Invalid rule declarations fail
//! separately from input violations, even when the affected field is absent.

use super::SimpleValidationService;
use async_trait::async_trait;
use regex::Regex;
use rf_plugins::{
    CommandError, ValidationPort, ValidationReport, ValidationRules, ValidationViolation,
};
use serde_json::{Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

#[async_trait]
impl ValidationPort for SimpleValidationService {
    async fn validate(
        &self,
        payload: Value,
        rules: ValidationRules,
    ) -> Result<ValidationReport, CommandError> {
        validate(&payload, &rules.rules)
    }
}

fn validate(payload: &Value, schema: &Value) -> Result<ValidationReport, CommandError> {
    // ValidationRules::default() carries a null rules value.
    if schema.is_null() {
        return Ok(ValidationReport::valid());
    }
    let schema = schema
        .as_object()
        .ok_or_else(|| invalid_rule("rules", "expected an object"))?;
    let mut required = BTreeSet::new();
    let mut fields = Vec::new();
    for (key, value) in schema {
        match key.as_str() {
            "required" => {
                let names = value
                    .as_array()
                    .ok_or_else(|| invalid_rule("required", "expected an array of field paths"))?;
                for (index, name) in names.iter().enumerate() {
                    let name = valid_path(name.as_str()).ok_or_else(|| {
                        invalid_rule(&format!("required.{index}"), "expected a field path")
                    })?;
                    required.insert(name);
                }
            }
            "fields" => {
                let values = value
                    .as_object()
                    .ok_or_else(|| invalid_rule("fields", "expected an object"))?;
                for (field, value) in values {
                    let location = format!("fields.{field}");
                    if valid_path(Some(field)).is_none() {
                        return Err(invalid_rule(&location, "expected a field path"));
                    }
                    let map = value
                        .as_object()
                        .ok_or_else(|| invalid_rule(&location, "expected an object"))?;
                    fields.push((field.as_str(), field_rules(&location, map)?));
                }
            }
            _ => return Err(invalid_rule(key, "unknown rule group")),
        }
    }

    if (!required.is_empty() || fields.iter().any(|(_, rules)| !rules.is_empty()))
        && !payload.is_object()
    {
        return Ok(ValidationReport::with_errors(vec![violation(
            "payload",
            "Must be a JSON object",
            "object",
        )]));
    }

    fields.sort_unstable_by_key(|(field, _)| *field);
    let mut missing = BTreeSet::new();
    let mut errors = Vec::new();
    for field in required {
        if lookup(payload, field).is_none_or(is_empty) {
            missing.insert(field);
            errors.push(violation(field, "Field is required", "required"));
        }
    }
    for (field, rules) in fields {
        if missing.contains(field) {
            continue;
        }
        // Optional omitted and null values are left alone, including nullable
        // fields emitted by the registration scaffold. A present empty value
        // still has to satisfy its declared length, format, or type checks.
        let Some(value) = lookup(payload, field).filter(|value| !value.is_null()) else {
            continue;
        };
        for rule in rules {
            if let Some(failure) = rule.check(payload, field, value) {
                errors.push(failure);
            }
        }
    }

    Ok(ValidationReport::with_errors(errors))
}

enum FieldRule<'a> {
    MinLength(usize),
    MaxLength(usize),
    LengthBetween(usize, usize),
    Email,
    Pattern(&'static str, Regex),
    RegistrationPassword,
    Numeric,
    Min(Numeric),
    Max(Numeric),
    Between(Numeric, Numeric),
    In(&'a [Value]),
    MatchesField(&'a str),
    Custom(Predicate<'a>, Option<&'a str>),
}

enum Predicate<'a> {
    NonEmptyArray,
    UniqueArray,
    Accepted,
    MatchesField(&'a str),
}

const REGISTRATION_PASSWORD: &str = r"^(?=.*[A-Za-z])(?=.*\d)[A-Za-z\d@$!%*#?&]{8,}$";
static REGISTRATION_CHARACTERS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z\d@$!%*#?&]{8,}\z").expect("valid character policy"));
static REGISTRATION_DIGIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d").expect("valid digit rule"));

fn field_rules<'a>(
    field: &str,
    map: &'a Map<String, Value>,
) -> Result<Vec<FieldRule<'a>>, CommandError> {
    let mut compiled = Vec::new();
    let mut min_length = None;
    let mut max_length = None;
    let mut min_number = None;
    let mut max_number = None;
    let mut definitions: Vec<_> = map.iter().collect();
    definitions.sort_unstable_by(|left, right| left.0.cmp(right.0));
    for (rule, value) in definitions {
        let invalid = |reason| invalid_rule(&format!("{field}.{rule}"), reason);
        let rule = match rule.as_str() {
            "min_length" => {
                let limit =
                    length(value).ok_or_else(|| invalid("expected a nonnegative integer"))?;
                min_length = Some(limit);
                FieldRule::MinLength(limit)
            }
            "max_length" => {
                let limit =
                    length(value).ok_or_else(|| invalid("expected a nonnegative integer"))?;
                max_length = Some(limit);
                FieldRule::MaxLength(limit)
            }
            "length_between" => {
                let (min, max) = pair(value, length)
                    .filter(|(min, max)| min <= max)
                    .ok_or_else(|| invalid("expected ordered nonnegative integer bounds"))?;
                FieldRule::LengthBetween(min, max)
            }
            "email" | "numeric" => {
                match value
                    .as_bool()
                    .ok_or_else(|| invalid("expected a boolean"))?
                {
                    false => continue,
                    true if rule == "email" => FieldRule::Email,
                    true => FieldRule::Numeric,
                }
            }
            "format" if value.as_str() == Some("email") => FieldRule::Email,
            "format" => return Err(invalid("unknown format; expected email")),
            "regex" | "matches" => {
                let pattern = value
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| invalid("expected a nonempty regular expression"))?;
                if rule == "matches" && pattern == REGISTRATION_PASSWORD {
                    // The existing generator emits this one lookahead expression.
                    // Enforce its equivalent character and presence checks with
                    // the linear-time regex engine used by other field patterns.
                    FieldRule::RegistrationPassword
                } else {
                    let regex = Regex::new(pattern)
                        .map_err(|_| invalid("invalid or unsupported regular expression"))?;
                    let code = if rule == "regex" { "regex" } else { "matches" };
                    FieldRule::Pattern(code, regex)
                }
            }
            "min" => {
                let limit =
                    schema_number(value).ok_or_else(|| invalid("expected a finite number"))?;
                min_number = Some(limit);
                FieldRule::Min(limit)
            }
            "max" => {
                let limit =
                    schema_number(value).ok_or_else(|| invalid("expected a finite number"))?;
                max_number = Some(limit);
                FieldRule::Max(limit)
            }
            "between" => {
                let (min, max) = pair(value, schema_number)
                    .filter(|(min, max)| min.compare(*max) != Ordering::Greater)
                    .ok_or_else(|| invalid("expected two ordered finite numeric bounds"))?;
                FieldRule::Between(min, max)
            }
            "in" => {
                let choices = value
                    .as_array()
                    .filter(|list| !list.is_empty() && list.iter().all(is_choice))
                    .ok_or_else(|| {
                        invalid("expected a nonempty array of strings, numbers, or booleans")
                    })?;
                FieldRule::In(choices)
            }
            "matches_field" => {
                let other =
                    valid_path(value.as_str()).ok_or_else(|| invalid("expected a field path"))?;
                FieldRule::MatchesField(other)
            }
            "custom_predicate" => {
                let predicate = match value.as_str() {
                    Some("non_empty_array") => Predicate::NonEmptyArray,
                    Some("unique_array") => Predicate::UniqueArray,
                    Some("accepted") => Predicate::Accepted,
                    Some("matches_field") => {
                        let other = valid_path(map.get("other").and_then(Value::as_str))
                            .ok_or_else(|| {
                                invalid_rule(
                                    &format!("{field}.other"),
                                    "matches_field needs a field path",
                                )
                            })?;
                        Predicate::MatchesField(other)
                    }
                    _ => return Err(invalid("unknown custom predicate")),
                };
                FieldRule::Custom(predicate, map.get("custom_message").and_then(Value::as_str))
            }
            "custom_message"
                if map.contains_key("custom_predicate")
                    && value
                        .as_str()
                        .is_some_and(|message| !message.trim().is_empty()) =>
            {
                continue
            }
            "custom_message" => {
                return Err(invalid(
                    "expected a nonempty message for a custom predicate",
                ))
            }
            "other"
                if map.get("custom_predicate").and_then(Value::as_str) == Some("matches_field") =>
            {
                continue
            }
            "other" => return Err(invalid("only valid for a matches_field predicate")),
            _ => return Err(invalid("unknown field rule")),
        };
        compiled.push(rule);
    }
    if min_length
        .zip(max_length)
        .is_some_and(|(min, max)| min > max)
    {
        return Err(invalid_rule(field, "min_length exceeds max_length"));
    }
    if min_number
        .zip(max_number)
        .is_some_and(|(min, max)| min.compare(max).is_gt())
    {
        return Err(invalid_rule(field, "min exceeds max"));
    }
    Ok(compiled)
}

impl FieldRule<'_> {
    fn check(&self, payload: &Value, field: &str, value: &Value) -> Option<ValidationViolation> {
        let text = value.as_str();
        let text_length = || text.map(|text| text.chars().count());
        let (valid, code, message) = match self {
            Self::MinLength(min) => (
                text_length().is_some_and(|length| length >= *min),
                "min_length",
                format!("Must be text with at least {min} characters"),
            ),
            Self::MaxLength(max) => (
                text_length().is_some_and(|length| length <= *max),
                "max_length",
                format!("Must be text with at most {max} characters"),
            ),
            Self::LengthBetween(min, max) => (
                text_length().is_some_and(|length| (*min..=*max).contains(&length)),
                "length_between",
                format!("Must be text with between {min} and {max} characters"),
            ),
            Self::Email => (
                text.is_some_and(valid_email),
                "email",
                "Must be a valid email address".into(),
            ),
            Self::Pattern(code, regex) => (
                text.is_some_and(|text| regex.is_match(text)),
                *code,
                "Format is invalid".into(),
            ),
            Self::RegistrationPassword => (
                text.is_some_and(|text| {
                    REGISTRATION_CHARACTERS.is_match(text)
                        && text.bytes().any(|byte| byte.is_ascii_alphabetic())
                        && REGISTRATION_DIGIT.is_match(text)
                }),
                "matches",
                "Must contain a letter and a digit and use the allowed characters".into(),
            ),
            Self::Numeric => (
                numeric(value).is_some(),
                "numeric",
                "Must be numeric".into(),
            ),
            Self::Min(min) => (
                numeric(value).is_some_and(|value| !value.compare(*min).is_lt()),
                "min",
                format!("Must be at least {min}"),
            ),
            Self::Max(max) => (
                numeric(value).is_some_and(|value| !value.compare(*max).is_gt()),
                "max",
                format!("Must be at most {max}"),
            ),
            Self::Between(min, max) => (
                numeric(value).is_some_and(|value| {
                    !value.compare(*min).is_lt() && !value.compare(*max).is_gt()
                }),
                "between",
                format!("Must be between {min} and {max}"),
            ),
            Self::In(choices) => (
                choices
                    .iter()
                    .any(|candidate| equal_choice(value, candidate)),
                "in",
                "Value not allowed".into(),
            ),
            Self::MatchesField(other) => (
                lookup(payload, other) == Some(value),
                "matches_field",
                format!("Must match {other}"),
            ),
            Self::Custom(predicate, message) => {
                let (valid, code) = predicate.check(payload, value);
                (
                    valid,
                    code,
                    message.unwrap_or("Custom rule validation failed").into(),
                )
            }
        };
        (!valid).then(|| violation(field, &message, code))
    }
}

impl Predicate<'_> {
    fn check(&self, payload: &Value, value: &Value) -> (bool, &'static str) {
        match self {
            Self::NonEmptyArray => (
                value.as_array().is_some_and(|items| !items.is_empty()),
                "non_empty_array",
            ),
            Self::UniqueArray => (
                value.as_array().is_some_and(|items| {
                    let mut seen = HashSet::new();
                    items.iter().all(|item| seen.insert(item))
                }),
                "unique_array",
            ),
            Self::Accepted => (value.as_bool() == Some(true), "accepted"),
            Self::MatchesField(other) => (lookup(payload, other) == Some(value), "matches_field"),
        }
    }
}

fn length(value: &Value) -> Option<usize> {
    usize::try_from(value.as_u64()?).ok()
}

fn pair<T>(value: &Value, parse: impl Fn(&Value) -> Option<T>) -> Option<(T, T)> {
    let [first, second] = value.as_array()?.as_slice() else {
        return None;
    };
    Some((parse(first)?, parse(second)?))
}

fn is_choice(value: &Value) -> bool {
    value.is_boolean() || value.is_string() || value.is_number()
}

fn equal_choice(value: &Value, candidate: &Value) -> bool {
    match (schema_number(value), schema_number(candidate)) {
        (Some(left), Some(right)) => left.compare(right).is_eq(),
        _ => value == candidate,
    }
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    }
}

fn valid_path(path: Option<&str>) -> Option<&str> {
    path.filter(|path| {
        !path.chars().any(char::is_control)
            && !path.contains('*')
            && path.split('.').all(|segment| !segment.trim().is_empty())
    })
}

fn lookup<'a>(payload: &'a Value, field: &str) -> Option<&'a Value> {
    field
        .split('.')
        .try_fold(payload, |current, segment| match current {
            Value::Object(map) => map.get(segment),
            Value::Array(items) if segment.bytes().all(|byte| byte.is_ascii_digit()) => {
                items.get(segment.parse::<usize>().ok()?)
            }
            _ => None,
        })
}

fn valid_email(address: &str) -> bool {
    // Conservative ASCII mailbox syntax, suitable for the generated forms.
    let Some((local, domain)) = address.split_once('@') else {
        return false;
    };
    address.len() <= 254
        && local.len() <= 64
        && local.split('.').all(|part| {
            !part.is_empty()
                && part.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_{}|~`".contains(&byte)
                })
        })
        && domain
            .rsplit_once('.')
            .is_some_and(|(_, suffix)| suffix.bytes().any(|byte| byte.is_ascii_alphabetic()))
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

#[derive(Clone, Copy)]
enum Numeric {
    Integer(i128),
    Decimal(f64),
}

impl Numeric {
    fn compare(self, other: Self) -> Ordering {
        match (self, other) {
            (Self::Integer(left), Self::Integer(right)) => left.cmp(&right),
            (Self::Decimal(left), Self::Decimal(right)) => {
                left.partial_cmp(&right).expect("numeric values are finite")
            }
            (Self::Decimal(left), Self::Integer(right)) => {
                compare_integer_decimal(right, left).reverse()
            }
            (Self::Integer(left), Self::Decimal(right)) => compare_integer_decimal(left, right),
        }
    }
}

impl std::fmt::Display for Numeric {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Integer(value) => value.fmt(formatter),
            Self::Decimal(value) => value.fmt(formatter),
        }
    }
}

// Keep integer limits exact, including integers above the f64 exact range.
fn compare_integer_decimal(integer: i128, decimal: f64) -> Ordering {
    if decimal >= i128::MAX as f64 {
        return Ordering::Less;
    }
    if decimal < i128::MIN as f64 {
        return Ordering::Greater;
    }
    integer.cmp(&(decimal as i128)).then_with(|| {
        if decimal.fract() == 0.0 {
            Ordering::Equal
        } else {
            0.0f64.total_cmp(&decimal.fract())
        }
    })
}

fn schema_number(value: &Value) -> Option<Numeric> {
    let number = value.as_number()?;
    if let Some(integer) = number
        .as_i64()
        .map(i128::from)
        .or_else(|| number.as_u64().map(i128::from))
    {
        return Some(Numeric::Integer(integer));
    }
    number
        .as_f64()
        .filter(|value| value.is_finite())
        .map(Numeric::Decimal)
}

fn numeric(value: &Value) -> Option<Numeric> {
    match value {
        Value::String(raw) => {
            let raw = raw.trim();
            if let Ok(value) = raw.parse::<i128>() {
                return Some(Numeric::Integer(value));
            }
            raw.parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
                .map(Numeric::Decimal)
        }
        _ => schema_number(value),
    }
}

fn invalid_rule(path: &str, description: &str) -> CommandError {
    CommandError::Message(format!(
        "Invalid validation rule at {path:?}: {description}"
    ))
}

fn violation(field: &str, description: &str, code: &str) -> ValidationViolation {
    ValidationViolation {
        field: field.to_owned(),
        message: description.to_owned(),
        code: Some(code.to_owned()),
    }
}

#[cfg(test)]
#[path = "simple_validation_tests.rs"]
mod tests;
