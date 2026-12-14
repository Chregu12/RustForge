//! Tera 1 built-ins for RF template engines.
//!
//! RF disables Tera's bundled time-zone dependency and restores the filters
//! and functions gated by its default features. RF constructors and their
//! returned engine instances include these registrations. Applications that
//! construct a separate `tera::Tera` (including `Tera::one_off`) can call
//! [`register`] and use `Tera::render_str` on the configured instance.

use jiff::{
    civil::{Date, DateTime, Time},
    fmt::{strtime, temporal::Pieces},
    tz::TimeZone,
    Timestamp, Zoned,
};
use rand::Rng;
use serde::{de::DeserializeOwned, Deserialize};
use std::collections::HashMap;
use tera::{Context, Error, Result, Tera, Value};

type Args = HashMap<String, Value>;

/// Register Tera 1's optional default built-ins on an existing engine.
///
/// Call this before registering application overrides of the same names.
pub fn register(tera: &mut Tera) {
    tera.register_filter("date", date);
    tera.register_filter("filesizeformat", filesizeformat);
    tera.register_filter("slugify", slugify);
    tera.register_function("get_random", get_random);
    tera.register_function("now", now);
}

/// Render a standalone template using the same built-ins as the RF engines.
pub fn render_once(template: &str, context: &Context, autoescape: bool) -> Result<String> {
    let mut tera = Tera::default();
    register(&mut tera);
    if autoescape {
        tera.autoescape_on(vec!["__tera_one_off"]);
    }
    tera.render_str(template, context)
}

fn argument<T: DeserializeOwned>(args: &Args, name: &str) -> Result<Option<T>> {
    args.get(name)
        .map(|value| {
            T::deserialize(value).map_err(|err| Error::msg(format!("Invalid `{name}`: {err}")))
        })
        .transpose()
}

fn slugify(value: &Value, _: &Args) -> Result<Value> {
    let text = value
        .as_str()
        .ok_or_else(|| Error::msg("`slugify` requires a string"))?;
    Ok(Value::String(slug::slugify(text)))
}

fn filesizeformat(value: &Value, args: &Args) -> Result<Value> {
    let size = usize::deserialize(value)
        .map_err(|_| Error::msg("`filesizeformat` requires an unsigned integer"))?;
    let format = if argument(args, "binary")?.unwrap_or(false) {
        humansize::BINARY
    } else {
        humansize::WINDOWS
    };
    Ok(Value::String(humansize::format_size(size, format)))
}

fn get_random(args: &Args) -> Result<Value> {
    let start = argument::<isize>(args, "start")?.unwrap_or(0);
    let end = argument::<isize>(args, "end")?
        .ok_or_else(|| Error::msg("`get_random` requires an `end` argument"))?;
    if start >= end {
        return Err(Error::msg("`get_random` requires start < end"));
    }
    Ok(Value::from(rand::thread_rng().gen_range(start..end)))
}

fn now(args: &Args) -> Result<Value> {
    let utc = argument(args, "utc")?.unwrap_or(false);
    let timestamp = argument(args, "timestamp")?.unwrap_or(false);
    let instant = Timestamp::now();
    if timestamp {
        return Ok(Value::from(instant.as_second()));
    }
    let zone = if utc {
        TimeZone::UTC
    } else {
        TimeZone::system()
    };
    render_date(&instant.to_zoned(zone), "%+", false)
}

fn date(value: &Value, args: &Args) -> Result<Value> {
    format_date(value, args, "%Y-%m-%d")
}

/// Format an integer Unix timestamp, an offset date-time, or a civil date.
///
/// Numeric and offset-bearing values can be converted to an IANA time zone.
/// As in Tera 1, a date or date-time without an offset is displayed in UTC,
/// keeping the input's calendar date and wall time. The Jiff date range
/// applies and leap seconds are represented as second 59. Invalid formats
/// and out-of-range inputs are returned as template errors.
pub fn format_date(value: &Value, args: &HashMap<String, Value>, default: &str) -> Result<Value> {
    let format = argument::<String>(args, "format")?;
    let zone = argument::<String>(args, "timezone")?
        .map(|name| {
            TimeZone::get(&name)
                .map_err(|_| Error::msg(format!("Error parsing `{name}` as a timezone")))
        })
        .transpose()?;

    let (datetime, fixed_offset) = if let Some(seconds) = value.as_i64() {
        let instant = Timestamp::from_second(seconds)
            .map_err(|err| Error::msg(format!("Invalid timestamp: {err}")))?;
        (instant.to_zoned(zone.unwrap_or(TimeZone::UTC)), false)
    } else if let Some(text) = value.as_str() {
        parse_date(text, zone)?
    } else {
        return Err(Error::msg(
            "`date` requires an integer timestamp or a date string",
        ));
    };

    render_date(
        &datetime,
        format.as_deref().unwrap_or(default),
        fixed_offset,
    )
}

fn parse_date(text: &str, zone: Option<TimeZone>) -> Result<(Zoned, bool)> {
    if let Ok(instant) = text.parse::<Timestamp>() {
        if let Some(zone) = zone {
            return Ok((instant.to_zoned(zone), false));
        }
        let offset = Pieces::parse(text)
            .ok()
            .and_then(|pieces| pieces.to_numeric_offset())
            .ok_or_else(|| Error::msg("`date` could not parse the date's UTC offset"))?;
        return Ok((instant.to_zoned(TimeZone::fixed(offset)), true));
    }
    let datetime = text
        .parse::<DateTime>()
        .or_else(|_| {
            text.parse::<Date>()
                .map(|date| date.to_datetime(Time::midnight()))
        })
        .and_then(|datetime| datetime.to_zoned(TimeZone::UTC))
        .map_err(|err| Error::msg(format!("Invalid date: {err}")))?;
    Ok((datetime, false))
}

fn render_date(datetime: &Zoned, format: &str, fixed_offset: bool) -> Result<Value> {
    let nanos = datetime.time().subsec_nanosecond();
    let fraction = if nanos == 0 {
        ""
    } else if nanos % 1_000_000 == 0 {
        "%.3f"
    } else if nanos % 1_000 == 0 {
        "%.6f"
    } else {
        "%.9f"
    };

    // Translate the strftime directives whose formatting differs between
    // Tera 1's date implementation and Jiff. Skip escaped percent signs.
    let mut compatible = String::with_capacity(format.len());
    let mut remaining = format;
    while let Some((text, specifier)) = remaining.split_once('%') {
        compatible.push_str(text);
        remaining = match specifier {
            s if s.starts_with("+") => {
                compatible.push_str("%Y-%m-%dT%H:%M:%S");
                compatible.push_str(fraction);
                compatible.push_str("%:z");
                &s[1..]
            }
            s if s.starts_with(".f") => {
                compatible.push_str(fraction);
                &s[2..]
            }
            s if s.starts_with("-f") || s.starts_with("_f") || s.starts_with("0f") => {
                match s.as_bytes()[0] {
                    b'-' => compatible.push_str(&nanos.to_string()),
                    b'_' => compatible.push_str(&format!("{nanos:9}")),
                    _ => compatible.push_str("%9f"),
                }
                &s[2..]
            }
            s if s.starts_with(|c: char| c.is_ascii_digit() && c != '0') || s.starts_with('.') => {
                if let Some(prefix) = ["3f", "6f", "9f", ".3f", ".6f", ".9f"]
                    .into_iter()
                    .find(|prefix| s.starts_with(*prefix))
                {
                    compatible.push('%');
                    compatible.push_str(prefix);
                    &s[prefix.len()..]
                } else {
                    return Err(Error::msg(format!("Invalid date format `{format}`")));
                }
            }
            s if s.starts_with(":::z") => {
                let offset = datetime.offset().seconds();
                let sign = if offset < 0 { '-' } else { '+' };
                compatible.push_str(&format!("{sign}{:02}", offset.abs() / 3600));
                &s[4..]
            }
            s => {
                let Some(c) = s.chars().next() else {
                    return Err(Error::msg(format!("Invalid date format `{format}`")));
                };
                match c {
                    'f' => compatible.push_str("%9f"),
                    'C' => compatible.push_str("%02C"),
                    'c' => compatible.push_str("%a %b %e %T %Y"),
                    'r' => compatible.push_str("%I:%M:%S %p"),
                    'v' => compatible.push_str("%e-%b-%Y"),
                    'x' => compatible.push_str("%m/%d/%y"),
                    'X' => compatible.push_str("%T"),
                    'Z' if fixed_offset => compatible.push_str("%:z"),
                    _ => {
                        compatible.push('%');
                        compatible.push(c);
                    }
                }
                &s[c.len_utf8()..]
            }
        };
    }
    compatible.push_str(remaining);

    strtime::format(&compatible, datetime)
        .map(Value::String)
        .map_err(|err| Error::msg(format!("Invalid date format `{format}`: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(source: &str) -> Result<String> {
        render_once(source, &Context::new(), false)
    }

    #[test]
    fn inherited_builtins_work_together_in_tera_1_templates() {
        let rendered = render(concat!(
            r#"{% include "missing.html" ignore missing %}"#,
            r#"{{ get_env(name="RF_VIEW_BUILTINS_TEST_MISSING", default="fallback") }}|"#,
            r#"{{ [1, 2] | concat(with=[3]) | join(sep=",") }}|"#,
            r#"{{ "Café déjà vu" | slugify }}|"#,
            r#"{{ 1024 | filesizeformat }}|{{ 1024 | filesizeformat(binary=true) }}|"#,
            r#"{{ "a b/c" | urlencode }}|{{ "a b/c" | urlencode_strict }}|"#,
            r#"{{ get_random(start=-2, end=-1) }}|{{ get_random(end=1) }}"#,
        ))
        .unwrap();
        assert_eq!(
            rendered,
            "fallback|1,2,3|cafe-deja-vu|1 kB|1 KiB|a%20b/c|a%20b%2Fc|-2|0"
        );
    }

    #[test]
    fn date_accepts_timestamps_and_preserves_wall_time_and_rfc3339_offsets() {
        let output = render(concat!(
            r#"{{ -1 | date(format="%Y-%m-%d %T %s") }}|"#,
            r#"{{ "2024-02-29" | date(timezone="America/Los_Angeles") }}|"#,
            r#"{{ "2024-07-01T10:20:30.12" | date(format="%T%.f", timezone="Europe/Paris") }}|"#,
            r#"{{ "2024-07-01T10:20:30.12-08:00" | date(format="%+ %f %Z %%f") }}|"#,
            r#"{{ "2024-07-01T10:20:30+05:30" | date(format="%x %v %:::z") }}"#,
        ))
        .unwrap();
        assert_eq!(
            output,
            "1969-12-31 23:59:59 -1|2024-02-29|10:20:30.120|2024-07-01T10:20:30.120-08:00 120000000 -08:00 %f|07/01/24  1-Jul-2024 +05"
        );
    }

    #[test]
    fn named_zones_handle_dst_transitions_for_instants() {
        let output = render(concat!(
            r#"{{ "2024-03-10T06:59:59Z" | date(timezone="America/New_York", format="%T %Z %z") }}|"#,
            r#"{{ "2024-03-10T07:00:00Z" | date(timezone="America/New_York", format="%T %Z %z") }}|"#,
            r#"{{ "2024-11-03T05:30:00Z" | date(timezone="America/New_York", format="%T %Z %z") }}|"#,
            r#"{{ "2024-11-03T06:30:00Z" | date(timezone="America/New_York", format="%T %Z %z") }}"#,
        ))
        .unwrap();
        assert_eq!(
            output,
            "01:59:59 EST -0500|03:00:00 EDT -0400|01:30:00 EDT -0400|01:30:00 EST -0500"
        );
    }

    #[test]
    fn now_keeps_timestamp_and_string_return_types() {
        let output = render(concat!(
            "{% set t = now(timestamp=true) %}",
            "{% if t is number %}number{% endif %}|",
            "{{ now(utc=true) }}|{{ now() }}",
        ))
        .unwrap();
        let parts = output.split('|').collect::<Vec<_>>();
        assert_eq!(parts[0], "number");
        assert!(parts[1].ends_with("+00:00"));
        assert!(parts[1].parse::<Timestamp>().is_ok());
        assert!(parts[2].parse::<Timestamp>().is_ok());
    }

    #[test]
    fn invalid_builtin_input_returns_an_error() {
        for source in [
            "{{ true | date }}",
            "{{ 1.2 | date }}",
            "{{ 9223372036854775807 | date }}",
            r#"{{ "2024-02-30" | date }}"#,
            r#"{{ 0 | date(timezone="Not/AZone") }}"#,
            r#"{{ 0 | date(format="%!") }}"#,
            r#"{{ 0 | date(format="%2f") }}"#,
            "{{ 0 | date(format=12) }}",
            "{{ 123 | slugify }}",
            "{{ -1 | filesizeformat }}",
            "{{ 1 | filesizeformat(binary=1) }}",
            r#"{{ now(timestamp="true") }}"#,
            "{{ now(utc=1) }}",
            "{{ get_random() }}",
            "{{ get_random(start=2, end=2) }}",
            "{{ get_random(start=3, end=2) }}",
            "{{ get_random(end=1.5) }}",
        ] {
            assert!(render(source).is_err(), "{source}");
        }
    }
}
