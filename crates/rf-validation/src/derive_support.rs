//! Synchronous checks shared by generated validators. Keep all external
//! dependencies here so applications can depend on the facade alone.
use jiff::civil::Date;
use serde::Serialize;
use serde_json::{to_value, Value};

pub fn present<T: Serialize + ?Sized>(value: &T) -> bool {
    match to_value(value) {
        Err(_) | Ok(Value::Null) => false,
        Ok(Value::String(text)) => !text.trim().is_empty(),
        Ok(Value::Array(items)) => !items.is_empty(),
        Ok(Value::Object(properties)) => !properties.is_empty(),
        Ok(_) => true,
    }
}

pub fn required_when<T: Serialize + ?Sized>(value: &T, expected: &str, unless: bool) -> bool {
    let matches = match to_value(value) {
        Ok(Value::String(text)) => text == expected,
        Ok(Value::Bool(flag)) => expected == if flag { "true" } else { "false" },
        Ok(Value::Number(number)) => number.to_string() == expected,
        Ok(Value::Null) => expected == "null",
        // An unsupported type or serialization failure cannot waive a requirement.
        _ => return true,
    };
    matches != unless
}

pub fn digits(value: &str, min: usize, max: usize) -> bool {
    !value.is_empty()
        && (min..=max).contains(&value.len())
        && value.bytes().all(|c| c.is_ascii_digit())
}

pub fn number(value: &str) -> Option<f64> {
    value.parse::<f64>().ok().filter(|n| n.is_finite())
}

pub fn numeric_size(value: &str, min: Option<usize>, max: Option<usize>) -> bool {
    if let Ok(integer) = value.parse::<i128>() {
        return min.is_none_or(|n| integer >= n as i128)
            && max.is_none_or(|n| integer <= n as i128);
    }
    number(value).is_some_and(|n| {
        min.is_none_or(|limit| n >= limit as f64) && max.is_none_or(|limit| n <= limit as f64)
    })
}

pub fn date(value: &str, format: &str) -> Option<Date> {
    crate::rules::date::parse_calendar_date(value, format)
}

pub fn dates(value: &str, boundary: &str) -> Option<std::cmp::Ordering> {
    let parse = |text: &str| date(text, "%Y-%m-%d");
    Some(parse(value)?.cmp(&parse(boundary)?))
}

pub fn db_value<T: Serialize + ?Sized>(value: &T) -> Option<Value> {
    to_value(value)
        .ok()
        .filter(|v| matches!(v, Value::Bool(_) | Value::String(_) | Value::Number(_)))
}
