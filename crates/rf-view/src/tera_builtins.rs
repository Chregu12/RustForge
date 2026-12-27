use tera::Tera;

pub use crate::template_builtins::register as register_template_builtins;

/// Create a Tera instance with the standard RustForge template helpers.
///
/// The same built-ins are registered by the view engines, Folio, and the stub
/// renderer. Prefer this over a bare `Tera::default()` for custom renderers.
pub fn template_engine() -> Tera {
    let mut tera = Tera::default();
    register_template_builtins(&mut tera);
    tera
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;
    use tera::{Context, Value};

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
        assert!((timestamp.parse::<i64>().unwrap() - Timestamp::now().as_second()).abs() <= 5);
        let datetime = tera.render_str("{{ now(utc=true) }}", &context).unwrap();
        assert!(datetime.parse::<Timestamp>().is_ok());
        assert!(datetime.ends_with('Z') || datetime.ends_with("+00:00"));
    }
}
