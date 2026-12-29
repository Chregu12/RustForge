//! Date validation rules
//!
//! Provides validation rules for date values including date parsing,
//! format validation, and temporal comparisons.

use crate::validator::{Rule, RuleResult};
use async_trait::async_trait;
use jiff::{
    civil::{Date, DateTime, Time},
    tz::Offset,
    Timestamp,
};
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;

// ============================================================================
// Date Type Rules
// ============================================================================

/// Validates that a value is a valid date
///
/// Accepts RFC 3339 instants, Unix seconds, common calendar dates and
/// `YYYY-MM-DD HH:MM:SS`. Offset-free values are interpreted in UTC.
/// When a slash date is ambiguous, the day comes first.
///
/// # Example
///
/// ```ignore
/// validator.rules(hashmap! {
///     "birth_date" => vec![Box::new(DateRule)],
/// });
/// ```
pub struct DateRule;

// Keep the RFC 3339 input contract. The generic Jiff timestamp parser
// additionally accepts compact dates and timezone annotations.
fn rfc3339_utc(value: &str) -> Option<DateTime> {
    static RFC3339: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^[0-9]{4}-[0-9]{2}-[0-9]{2}[Tt ][0-9]{2}:[0-9]{2}:[0-9]{2}",
            r"(?:\.[0-9]+)?(?:[Zz]|[+-](?:[01][0-9]|2[0-3]):[0-9]{2})$",
        ))
        .expect("valid RFC 3339 shape")
    });
    if !RFC3339.is_match(value) {
        return None;
    }
    value
        .parse::<Timestamp>()
        .ok()
        .map(|ts| Offset::UTC.to_datetime(ts))
}

/// Shared by the validation derive and the runtime format rule. A date
/// pattern must consume the full input, including any time fields.
#[doc(hidden)]
pub fn parse_calendar_date(value: &str, format: &str) -> Option<Date> {
    let pattern = match format {
        "%+" => return rfc3339_utc(value).map(DateTime::date),
        "%x" => "%m/%d/%y",
        "%v" => "%e-%b-%Y",
        "%c" => "%a %b %e %T %Y",
        "%x %X" => "%m/%d/%y %T",
        other => other,
    };
    Date::strptime(pattern, value).ok()
}

// Only a date-only bound expands to a full UTC day. An explicit timestamp
// retains its exact instant. Malformed bounds must never become "now".
fn parse_bound(value: &str, time: Time) -> Option<DateTime> {
    if value == "now" {
        return Some(Offset::UTC.to_datetime(Timestamp::now()));
    }
    parse_calendar_date(value, "%Y-%m-%d")
        .map(|date| date.to_datetime(time))
        .or_else(|| rfc3339_utc(value))
}

impl DateRule {
    fn parse_date(value: &Value) -> Option<DateTime> {
        if let Some(seconds) = value.as_i64() {
            return Timestamp::from_second(seconds)
                .ok()
                .map(|ts| Offset::UTC.to_datetime(ts));
        }
        let text = value.as_str()?;
        if let Some(dt) = rfc3339_utc(text) {
            return Some(dt);
        }
        if let Ok(dt) = DateTime::strptime("%Y-%m-%d %H:%M:%S", text) {
            return Some(dt);
        }
        ["%Y-%m-%d", "%Y/%m/%d", "%d-%m-%Y", "%d/%m/%Y", "%m/%d/%Y"]
            .iter()
            .find_map(|format| parse_calendar_date(text, format))
            .map(|date| date.to_datetime(Time::MIN))
    }
}

#[async_trait]
impl Rule for DateRule {
    fn name(&self) -> &str {
        "date"
    }

    async fn validate(&self, value: &Value, _data: &HashMap<String, Value>) -> RuleResult {
        if value.is_null() {
            return Ok(());
        }

        if Self::parse_date(value).is_some() {
            Ok(())
        } else {
            Err(self.message())
        }
    }

    fn message(&self) -> String {
        "This field must be a valid date".to_string()
    }
}

// ============================================================================
// Date Format Rule
// ============================================================================

/// Validates that a date string matches a specific format
///
/// # Example
///
/// ```ignore
/// validator.rules(hashmap! {
///     "birth_date" => vec![Box::new(DateFormatRule::new("%Y-%m-%d"))],
/// });
/// ```
pub struct DateFormatRule {
    format: String,
}

impl DateFormatRule {
    pub fn new(format: impl Into<String>) -> Self {
        Self {
            format: format.into(),
        }
    }
}

#[async_trait]
impl Rule for DateFormatRule {
    fn name(&self) -> &str {
        "date_format"
    }

    async fn validate(&self, value: &Value, _data: &HashMap<String, Value>) -> RuleResult {
        if value.is_null() {
            return Ok(());
        }

        let s = value
            .as_str()
            .ok_or_else(|| "Value must be a string".to_string())?;

        if parse_calendar_date(s, &self.format).is_some() {
            Ok(())
        } else {
            Err(self.message())
        }
    }

    fn message(&self) -> String {
        format!("This field must be a date in format '{}'", self.format)
    }
}

// ============================================================================
// Temporal Comparison Rules
// ============================================================================

/// Validates that a date is before a specific date
///
/// # Example
///
/// ```ignore
/// validator.rules(hashmap! {
///     "birth_date" => vec![Box::new(BeforeRule::new("2010-01-01"))],
/// });
/// ```
pub struct BeforeRule {
    date: Option<DateTime>,
    date_str: String,
}

impl BeforeRule {
    pub fn new(date: impl Into<String>) -> Self {
        let date_str = date.into();
        let date = parse_bound(&date_str, Time::MIN);

        Self { date, date_str }
    }
}

#[async_trait]
impl Rule for BeforeRule {
    fn name(&self) -> &str {
        "before"
    }

    async fn validate(&self, value: &Value, _data: &HashMap<String, Value>) -> RuleResult {
        if value.is_null() {
            return Ok(());
        }

        let value_date =
            DateRule::parse_date(value).ok_or_else(|| "Value must be a valid date".to_string())?;

        if self.date.is_some_and(|date| value_date < date) {
            Ok(())
        } else {
            Err(format!("This field must be before {}", self.date_str))
        }
    }

    fn message(&self) -> String {
        format!("This field must be before {}", self.date_str)
    }
}

/// Validates that a date is after a specific date
///
/// # Example
///
/// ```ignore
/// validator.rules(hashmap! {
///     "event_date" => vec![Box::new(AfterRule::new("2024-01-01"))],
/// });
/// ```
pub struct AfterRule {
    date: Option<DateTime>,
    date_str: String,
}

impl AfterRule {
    pub fn new(date: impl Into<String>) -> Self {
        let date_str = date.into();
        let date = parse_bound(&date_str, Time::MIN);

        Self { date, date_str }
    }
}

#[async_trait]
impl Rule for AfterRule {
    fn name(&self) -> &str {
        "after"
    }

    async fn validate(&self, value: &Value, _data: &HashMap<String, Value>) -> RuleResult {
        if value.is_null() {
            return Ok(());
        }

        let value_date =
            DateRule::parse_date(value).ok_or_else(|| "Value must be a valid date".to_string())?;

        if self.date.is_some_and(|date| value_date > date) {
            Ok(())
        } else {
            Err(format!("This field must be after {}", self.date_str))
        }
    }

    fn message(&self) -> String {
        format!("This field must be after {}", self.date_str)
    }
}

/// Validates that a date is between two dates
///
/// # Example
///
/// ```ignore
/// validator.rules(hashmap! {
///     "appointment" => vec![Box::new(BetweenDatesRule::new("2024-01-01", "2024-12-31"))],
/// });
/// ```
pub struct BetweenDatesRule {
    start: Option<DateTime>,
    end: Option<DateTime>,
    start_str: String,
    end_str: String,
}

impl BetweenDatesRule {
    pub fn new(start: impl Into<String>, end: impl Into<String>) -> Self {
        let start_str = start.into();
        let end_str = end.into();

        let start = parse_bound(&start_str, Time::MIN);

        let end = parse_bound(&end_str, Time::MAX);

        Self {
            start,
            end,
            start_str,
            end_str,
        }
    }
}

#[async_trait]
impl Rule for BetweenDatesRule {
    fn name(&self) -> &str {
        "between_dates"
    }

    async fn validate(&self, value: &Value, _data: &HashMap<String, Value>) -> RuleResult {
        if value.is_null() {
            return Ok(());
        }

        let value_date =
            DateRule::parse_date(value).ok_or_else(|| "Value must be a valid date".to_string())?;

        if self
            .start
            .zip(self.end)
            .is_some_and(|(start, end)| (start..=end).contains(&value_date))
        {
            Ok(())
        } else {
            Err(format!(
                "This field must be between {} and {}",
                self.start_str, self.end_str
            ))
        }
    }

    fn message(&self) -> String {
        format!(
            "This field must be between {} and {}",
            self.start_str, self.end_str
        )
    }
}

/// Validates that a date is before or equal to a specific date
///
/// # Example
///
/// ```ignore
/// validator.rules(hashmap! {
///     "deadline" => vec![Box::new(BeforeOrEqualRule::new("2024-12-31"))],
/// });
/// ```
pub struct BeforeOrEqualRule {
    date: Option<DateTime>,
    date_str: String,
}

impl BeforeOrEqualRule {
    pub fn new(date: impl Into<String>) -> Self {
        let date_str = date.into();
        let date = parse_bound(&date_str, Time::MAX);

        Self { date, date_str }
    }
}

#[async_trait]
impl Rule for BeforeOrEqualRule {
    fn name(&self) -> &str {
        "before_or_equal"
    }

    async fn validate(&self, value: &Value, _data: &HashMap<String, Value>) -> RuleResult {
        if value.is_null() {
            return Ok(());
        }

        let value_date =
            DateRule::parse_date(value).ok_or_else(|| "Value must be a valid date".to_string())?;

        if self.date.is_some_and(|date| value_date <= date) {
            Ok(())
        } else {
            Err(format!(
                "This field must be before or equal to {}",
                self.date_str
            ))
        }
    }

    fn message(&self) -> String {
        format!("This field must be before or equal to {}", self.date_str)
    }
}

/// Validates that a date is after or equal to a specific date
///
/// # Example
///
/// ```ignore
/// validator.rules(hashmap! {
///     "start_date" => vec![Box::new(AfterOrEqualRule::new("2024-01-01"))],
/// });
/// ```
pub struct AfterOrEqualRule {
    date: Option<DateTime>,
    date_str: String,
}

impl AfterOrEqualRule {
    pub fn new(date: impl Into<String>) -> Self {
        let date_str = date.into();
        let date = parse_bound(&date_str, Time::MIN);

        Self { date, date_str }
    }
}

#[async_trait]
impl Rule for AfterOrEqualRule {
    fn name(&self) -> &str {
        "after_or_equal"
    }

    async fn validate(&self, value: &Value, _data: &HashMap<String, Value>) -> RuleResult {
        if value.is_null() {
            return Ok(());
        }

        let value_date =
            DateRule::parse_date(value).ok_or_else(|| "Value must be a valid date".to_string())?;

        if self.date.is_some_and(|date| value_date >= date) {
            Ok(())
        } else {
            Err(format!(
                "This field must be after or equal to {}",
                self.date_str
            ))
        }
    }

    fn message(&self) -> String {
        format!("This field must be after or equal to {}", self.date_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;
    use serde_json::json;

    #[test]
    fn common_dates_and_unix_seconds_are_normalized_to_utc() {
        let day = date(2024, 2, 29).to_datetime(Time::MIN);
        for value in [
            json!("2024-02-29"),
            json!("2024/02/29"),
            json!("29-02-2024"),
            json!("29/02/2024"),
            json!("02/29/2024"),
            json!("2024-02-29 00:00:00"),
            json!("2024-02-29T01:00:00+01:00"),
            json!("2024-02-28T19:00:00-05:00"),
            json!(1_709_164_800),
        ] {
            assert_eq!(DateRule::parse_date(&value), Some(day), "{value}");
        }
        assert_eq!(
            DateRule::parse_date(&json!("03/04/2024")),
            Some(date(2024, 4, 3).to_datetime(Time::MIN))
        );
        for invalid in [
            json!("2023-02-29"),
            json!("2024-02-29T01:00:00"),
            json!("2024-02-29T01:00:00Z[UTC]"),
            json!("2024-02-29 25:00:00"),
            json!(i64::MAX),
            json!(0.25),
        ] {
            assert!(DateRule::parse_date(&invalid).is_none(), "{invalid}");
        }
    }

    #[tokio::test]
    async fn timestamp_boundaries_preserve_pre_epoch_fractional_instants() {
        let boundary = "1969-12-31T23:59:59.999999999Z".parse().unwrap();
        let rule = DateComparisonRule {
            order: DateOrder::Equal,
            boundary: DateBoundary::Fixed(boundary),
        };
        assert!(rule
            .validate(
                &json!("1970-01-01T00:59:59.999999999+01:00"),
                &HashMap::new()
            )
            .await
            .is_ok());
        assert!(rule
            .validate(&json!("1970-01-01T00:00:00Z"), &HashMap::new())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn calendar_end_includes_fractional_seconds_but_timestamp_bounds_are_exact() {
        let data = HashMap::new();
        let last = json!("2024-03-01T00:59:59.999999999+01:00");
        let next = json!("2024-03-01T01:00:00+01:00");
        let day = BetweenDatesRule::new("2024-02-29", "2024-02-29");
        assert!(day.validate(&last, &data).await.is_ok());
        assert!(day.validate(&next, &data).await.is_err());
        let end = BeforeOrEqualRule::new("2024-02-29");
        assert!(end.validate(&last, &data).await.is_ok());
        assert!(end.validate(&next, &data).await.is_err());
        let exact = BeforeOrEqualRule::new("2024-03-01T00:59:59+01:00");
        assert!(exact.validate(&last, &data).await.is_err());
        assert!(exact
            .validate(&json!("2024-02-29T23:59:59Z"), &data)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn malformed_limits_do_not_use_the_system_clock() {
        let data = HashMap::new();
        assert!(BeforeRule::new("2023-02-29")
            .validate(&json!("1970-01-01"), &data)
            .await
            .is_err());
        assert!(AfterRule::new("invalid")
            .validate(&json!("2099-01-01"), &data)
            .await
            .is_err());
        assert!(BetweenDatesRule::new("2000-01-01", "bad")
            .validate(&json!("2001-01-01"), &data)
            .await
            .is_err());
        assert!(parse_bound("now", Time::MIN).is_some());
    }

    #[tokio::test]
    async fn custom_patterns_parse_the_entire_input() {
        for (pattern, text) in [
            ("%d/%m/%Y", "29/02/2024"),
            ("%Y-%m-%d %H:%M:%S", "2024-02-29 23:59:59"),
            ("%F %T", "2024-02-29 23:59:59"),
            ("%+", "2024-02-29T23:59:59.500Z"),
            ("%x", "02/29/24"),
            ("%v", "29-Feb-2024"),
            ("%c", "Thu Feb 29 23:59:59 2024"),
            ("%x %X", "02/29/24 23:59:59"),
        ] {
            let rule = DateFormatRule::new(pattern);
            let data = HashMap::new();
            assert!(
                rule.validate(&json!(text), &data).await.is_ok(),
                "{pattern}"
            );
            assert!(
                rule.validate(&json!(format!("{text}!")), &data)
                    .await
                    .is_err(),
                "{pattern}"
            );
        }
    }

    #[tokio::test]
    async fn test_date_rule() {
        let rule = DateRule;

        assert!(rule
            .validate(&json!("2024-01-01"), &HashMap::new())
            .await
            .is_ok());
        assert!(rule
            .validate(&json!("2024-01-01T10:30:00Z"), &HashMap::new())
            .await
            .is_ok());
        assert!(rule
            .validate(&json!(1704067200), &HashMap::new())
            .await
            .is_ok()); // Unix timestamp
        assert!(rule
            .validate(&json!("not-a-date"), &HashMap::new())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_date_format_rule() {
        let rule = DateFormatRule::new("%Y-%m-%d");

        assert!(rule
            .validate(&json!("2024-01-01"), &HashMap::new())
            .await
            .is_ok());
        assert!(rule
            .validate(&json!("01/01/2024"), &HashMap::new())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_before_rule() {
        let rule = BeforeRule::new("2024-12-31");

        assert!(rule
            .validate(&json!("2024-01-01"), &HashMap::new())
            .await
            .is_ok());
        assert!(rule
            .validate(&json!("2025-01-01"), &HashMap::new())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_after_rule() {
        let rule = AfterRule::new("2024-01-01");

        assert!(rule
            .validate(&json!("2024-12-31"), &HashMap::new())
            .await
            .is_ok());
        assert!(rule
            .validate(&json!("2023-12-31"), &HashMap::new())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_between_dates_rule() {
        let rule = BetweenDatesRule::new("2024-01-01", "2024-12-31");

        assert!(rule
            .validate(&json!("2024-06-15"), &HashMap::new())
            .await
            .is_ok());
        assert!(rule
            .validate(&json!("2023-12-31"), &HashMap::new())
            .await
            .is_err());
        assert!(rule
            .validate(&json!("2025-01-01"), &HashMap::new())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_before_or_equal_rule() {
        let rule = BeforeOrEqualRule::new("2024-12-31");

        assert!(rule
            .validate(&json!("2024-12-31"), &HashMap::new())
            .await
            .is_ok());
        assert!(rule
            .validate(&json!("2024-01-01"), &HashMap::new())
            .await
            .is_ok());
        assert!(rule
            .validate(&json!("2025-01-01"), &HashMap::new())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_after_or_equal_rule() {
        let rule = AfterOrEqualRule::new("2024-01-01");

        assert!(rule
            .validate(&json!("2024-01-01"), &HashMap::new())
            .await
            .is_ok());
        assert!(rule
            .validate(&json!("2024-12-31"), &HashMap::new())
            .await
            .is_ok());
        assert!(rule
            .validate(&json!("2023-12-31"), &HashMap::new())
            .await
            .is_err());
    }
}

/// A date comparison boundary, resolved against an explicit calendar date,
/// another input field, or a relative offset measured from the supplied clock.
#[derive(Clone, Debug)]
pub enum DateBoundary {
    Fixed(Timestamp),
    Field(String),
    RelativeDays { days: i64, now: Timestamp },
}

impl DateBoundary {
    pub fn relative_days(days: i64) -> Self {
        Self::RelativeDays {
            days,
            now: Timestamp::now(),
        }
    }

    fn resolve(&self, field: &str, data: &HashMap<String, Value>) -> Option<DateTime> {
        match self {
            Self::Fixed(value) => Some(Offset::UTC.to_datetime(*value)),
            Self::Field(other) => crate::field_path::associated_value(data, field, other)
                .and_then(DateRule::parse_date),
            Self::RelativeDays { days, now } => Offset::UTC
                .to_datetime(*now)
                .date()
                .checked_add(jiff::Span::new().try_days(*days).ok()?)
                .ok()
                .map(|date| date.to_datetime(Time::MIN)),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum DateOrder {
    After,
    AfterOrEqual,
    Before,
    BeforeOrEqual,
    Equal,
}

/// Compare RFC3339 values, calendar dates or Unix timestamps with an explicit boundary.
#[derive(Clone, Debug)]
pub struct DateComparisonRule {
    pub order: DateOrder,
    pub boundary: DateBoundary,
}

#[async_trait]
impl Rule for DateComparisonRule {
    fn name(&self) -> &str {
        match self.order {
            DateOrder::After => "after",
            DateOrder::AfterOrEqual => "after_or_equal",
            DateOrder::Before => "before",
            DateOrder::BeforeOrEqual => "before_or_equal",
            DateOrder::Equal => "date_equals",
        }
    }

    async fn validate(&self, value: &Value, data: &HashMap<String, Value>) -> RuleResult {
        self.validate_field("", Some(value), data).await
    }

    async fn validate_field(
        &self,
        field: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        let Some(value) = value else {
            return Ok(());
        };
        let Some((date, boundary)) =
            DateRule::parse_date(value).zip(self.boundary.resolve(field, data))
        else {
            return Err(self.message());
        };
        let valid = match self.order {
            DateOrder::After => date > boundary,
            DateOrder::AfterOrEqual => date >= boundary,
            DateOrder::Before => date < boundary,
            DateOrder::BeforeOrEqual => date <= boundary,
            DateOrder::Equal => date == boundary,
        };
        valid.then_some(()).ok_or_else(|| self.message())
    }

    fn message(&self) -> String {
        format!("This date failed the {} comparison", self.name())
    }
}

/// Validate a name against the bundled IANA time zone database.
#[derive(Clone, Debug, Default)]
pub struct TimezoneRule {
    prefixes: Vec<String>,
}

impl TimezoneRule {
    /// Restrict to a set of IANA areas such as `Europe` or `America`.
    pub fn regions(mut self, areas: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.prefixes = areas.into_iter().map(Into::into).collect();
        self
    }
}

#[async_trait]
impl Rule for TimezoneRule {
    fn name(&self) -> &str {
        "timezone"
    }

    async fn validate(&self, value: &Value, _: &HashMap<String, Value>) -> RuleResult {
        value
            .as_str()
            .is_some_and(|zone| {
                (self.prefixes.is_empty()
                    || zone
                        .split_once('/')
                        .is_some_and(|(prefix, _)| self.prefixes.iter().any(|area| area == prefix)))
                    && jiff::tz::db().get(zone).is_ok()
            })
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
            Some(value) => self.validate(value, data).await,
            None => Ok(()),
        }
    }

    fn message(&self) -> String {
        "This field must name an allowed IANA time zone".to_owned()
    }
}
