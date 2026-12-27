//! Tera's dependency-backed helpers using Jiff for IANA timezone data.

use std::collections::HashMap;
use std::fmt::{self, Write};

use chrono::format::{DelayedFormat, Item, StrftimeItems};
use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, Offset, Utc};
use jiff::{tz::TimeZone, Timestamp};
use rand::Rng;
use serde::de::DeserializeOwned;
use tera::{Error, Result, Tera, Value};

/// Create a Tera instance with the standard RustForge template helpers.
///
/// The same built-ins are registered by the view engines, Folio, and the stub
/// renderer. Prefer this over a bare `Tera::default()` for custom renderers.
pub fn template_engine() -> Tera {
    let mut tera = Tera::default();
    register_template_builtins(&mut tera);
    tera
}

/// Restore dependency-backed helpers to a newly configured Tera instance.
/// Register application-specific filters after calling this function.
pub fn register_template_builtins(tera: &mut Tera) {
    tera.register_filter("date", date);
    tera.register_filter("filesizeformat", filesize_format);
    tera.register_filter("slugify", slugify);
    tera.register_function("now", now);
    tera.register_function("get_random", get_random);
}

fn argument<T: DeserializeOwned>(args: &HashMap<String, Value>, name: &str) -> Result<Option<T>> {
    args.get(name).map(|value| parse(name, value)).transpose()
}

fn parse<T: DeserializeOwned>(name: &str, value: &Value) -> Result<T> {
    serde_json::from_value(value.clone())
        .map_err(|error| Error::msg(format!("Invalid {name}: {error}")))
}

fn date(value: &Value, args: &HashMap<String, Value>) -> Result<Value> {
    let format = argument::<String>(args, "format")?.unwrap_or_else(|| "%Y-%m-%d".into());
    let items = StrftimeItems::new(&format);
    if items.clone().any(|item| matches!(item, Item::Error)) {
        return Err(Error::msg(format!("Invalid date format {format:?}")));
    }
    let zone = argument::<String>(args, "timezone")?
        .map(|name| {
            TimeZone::get(&name).map_err(|_| Error::msg(format!("Unknown timezone {name:?}")))
        })
        .transpose()?;

    let mut result = String::new();
    let write_date = match value {
        Value::Number(number) => {
            let seconds = number
                .as_i64()
                .ok_or_else(|| Error::msg("date timestamp must be an integer"))?;
            let date = DateTime::from_timestamp(seconds, 0)
                .ok_or_else(|| Error::msg("date timestamp out of range"))?;
            if let Some(zone) = zone {
                return format_in_zone(date, zone, items);
            }
            write!(&mut result, "{}", date.naive_utc().format_with_items(items))
        }
        Value::String(value) if value.contains('T') => {
            if let Ok(date) = value.parse::<DateTime<FixedOffset>>() {
                if let Some(zone) = zone {
                    return format_in_zone(date, zone, items);
                }
                write!(&mut result, "{}", date.format_with_items(items))
            } else {
                // As in Tera 1, a naive input is treated as UTC.
                let naive = value.parse::<NaiveDateTime>().map_err(|_| {
                    Error::msg("date expects an RFC 3339 timestamp or a naive date-time")
                })?;
                write!(&mut result, "{}", naive.and_utc().format_with_items(items))
            }
        }
        Value::String(value) => {
            let date = NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .map_err(|_| Error::msg("date expects a YYYY-MM-DD date"))?;
            let midnight = date.and_time(chrono::NaiveTime::MIN).and_utc();
            write!(&mut result, "{}", midnight.format_with_items(items))
        }
        _ => return Err(Error::msg("date expects epoch seconds or a date string")),
    };
    write_date.map_err(|_| Error::msg("date format requires fields absent from the input"))?;
    Ok(Value::String(result))
}

#[derive(Clone, Debug)]
struct NamedOffset<'a> {
    offset: FixedOffset,
    abbreviation: &'a str,
}

impl fmt::Display for NamedOffset<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.abbreviation)
    }
}

impl Offset for NamedOffset<'_> {
    fn fix(&self) -> FixedOffset {
        self.offset
    }
}

fn format_in_zone<Tz: chrono::TimeZone>(
    date: DateTime<Tz>,
    zone: TimeZone,
    items: StrftimeItems<'_>,
) -> Result<Value> {
    let timestamp = Timestamp::from_second(date.timestamp())
        .map_err(|_| Error::msg("date timestamp out of timezone range"))?;
    let offset = zone.to_offset_info(timestamp);
    let fixed = FixedOffset::east_opt(offset.offset().seconds())
        .ok_or_else(|| Error::msg("date timezone offset out of range"))?;
    let timestamp = date
        .naive_utc()
        .checked_add_signed(chrono::TimeDelta::seconds(i64::from(
            fixed.local_minus_utc(),
        )))
        .ok_or_else(|| Error::msg("local date out of range"))?;
    let offset = NamedOffset {
        offset: fixed,
        abbreviation: offset.abbreviation(),
    };
    let formatted = DelayedFormat::new_with_offset(
        Some(timestamp.date()),
        Some(timestamp.time()),
        &offset,
        items,
    );
    let mut result = String::new();
    write!(&mut result, "{formatted}").map_err(|_| Error::msg("could not format date"))?;
    Ok(Value::String(result))
}

fn now(args: &HashMap<String, Value>) -> Result<Value> {
    let utc = argument::<bool>(args, "utc")?.unwrap_or(false);
    let timestamp = argument::<bool>(args, "timestamp")?.unwrap_or(false);
    let now = Utc::now();
    if timestamp {
        Ok(Value::from(now.timestamp()))
    } else if utc {
        Ok(Value::String(now.to_rfc3339()))
    } else {
        Ok(Value::String(now.with_timezone(&Local).to_rfc3339()))
    }
}

fn get_random(args: &HashMap<String, Value>) -> Result<Value> {
    let start = argument::<isize>(args, "start")?.unwrap_or(0);
    let end =
        argument::<isize>(args, "end")?.ok_or_else(|| Error::msg("get_random requires end"))?;
    if start >= end {
        return Err(Error::msg("get_random requires start < end"));
    }
    Ok(Value::from(rand::thread_rng().gen_range(start..end)))
}

fn filesize_format(value: &Value, args: &HashMap<String, Value>) -> Result<Value> {
    let bytes = parse::<usize>("file size", value)?;
    let binary = argument::<bool>(args, "binary")?.unwrap_or(false);
    let format = if binary {
        humansize::BINARY
    } else {
        humansize::WINDOWS
    };
    Ok(Value::String(humansize::format_size(bytes, format)))
}

fn slugify(value: &Value, _: &HashMap<String, Value>) -> Result<Value> {
    let value = value
        .as_str()
        .ok_or_else(|| Error::msg("slugify expects a string"))?;
    Ok(Value::String(slug::slugify(value)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tera::Context;

    #[test]
    fn preserves_date_input_forms_and_offsets() {
        let mut tera = template_engine();
        for (value, template, expected) in [
            (
                Value::from(1_704_110_400_i64),
                r#"{{ value | date(format="%Y-%m-%d %H:%M %Z %:z", timezone="America/New_York") }}"#,
                "2024-01-01 07:00 EST -05:00",
            ),
            (
                Value::from("2024-06-01T01:00:00+03:00"),
                r#"{{ value | date(format="%F %H:%M %:z") }}"#,
                "2024-06-01 01:00 +03:00",
            ),
            (
                Value::from("2024-06-01T01:00:00+03:00"),
                r#"{{ value | date(timezone="UTC") }}"#,
                "2024-05-31",
            ),
            (
                Value::from("2024-06-01T01:00:00"),
                r#"{{ value | date(format="%F %H:%M %:z", timezone="America/New_York") }}"#,
                "2024-06-01 01:00 +00:00",
            ),
            (
                Value::from("2024-06-01"),
                r#"{{ value | date(format="%F %H:%M %:z", timezone="America/New_York") }}"#,
                "2024-06-01 00:00 +00:00",
            ),
        ] {
            let mut context = Context::new();
            context.insert("value", &value);
            assert_eq!(tera.render_str(template, &context).unwrap(), expected);
        }
    }

    #[test]
    fn handles_out_of_range_dates_and_random_arguments() {
        let mut tera = template_engine();
        let context = Context::new();
        for template in [
            r#"{{ 9223372036854775807 | date }}"#,
            r#"{{ 0 | date(timezone="Missing/TimeZone") }}"#,
            r#"{{ 0 | date(format="%J") }}"#,
            r#"{{ get_random(start=4, end=4) }}"#,
        ] {
            assert!(tera.render_str(template, &context).is_err(), "{template}");
        }
        let timestamp = tera
            .render_str("{{ now(timestamp=true) }}", &context)
            .unwrap();
        assert!((timestamp.parse::<i64>().unwrap() - Utc::now().timestamp()).abs() <= 5);
        let datetime = tera.render_str("{{ now(utc=true) }}", &context).unwrap();
        assert_eq!(
            DateTime::parse_from_rfc3339(&datetime)
                .unwrap()
                .offset()
                .local_minus_utc(),
            0
        );
    }
}
