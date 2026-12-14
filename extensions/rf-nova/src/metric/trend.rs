//! Trend Metric - displays data over time as a line chart
//!
//! Shows how a value changes over time.

use async_trait::async_trait;
use jiff::{civil::Date, tz::TimeZone, SignedDuration, Span, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::HashMap;

use super::value::{MetricError, MetricWidth};

/// Trend metric result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrendData {
    pub data: HashMap<String, f64>,
    pub trend: Option<TrendDirection>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrendDirection {
    Up,
    Down,
    Flat,
}

impl TrendData {
    pub fn new() -> Self {
        Self {
            data: HashMap::new(),
            trend: None,
        }
    }

    pub fn add(mut self, label: impl Into<String>, value: f64) -> Self {
        self.data.insert(label.into(), value);
        self
    }

    pub fn with_trend(mut self, trend: TrendDirection) -> Self {
        self.trend = Some(trend);
        self
    }

    pub fn calculate_trend(mut self) -> Self {
        let mut entries: Vec<(&String, &f64)> = self.data.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        let values: Vec<f64> = entries.iter().map(|(_, v)| **v).collect();
        if values.len() >= 2 {
            let first = values[0];
            let last = values[values.len() - 1];
            let diff = last - first;

            self.trend = Some(if diff > 0.0 {
                TrendDirection::Up
            } else if diff < 0.0 {
                TrendDirection::Down
            } else {
                TrendDirection::Flat
            });
        }
        self
    }

    /// Helper to create trend data by days
    pub async fn by_days<F, Fut>(range: DateRange, mut f: F) -> Result<Self, MetricError>
    where
        F: FnMut(Date) -> Fut,
        Fut: std::future::Future<Output = Result<f64, MetricError>>,
    {
        let mut data = Self::new();
        let mut current = range.start;

        while current <= range.end {
            let value = f(current).await?;
            data = data.add(current.strftime("%Y-%m-%d").to_string(), value);
            let Ok(next) = current.tomorrow() else {
                break;
            };
            current = next;
        }

        Ok(data.calculate_trend())
    }

    /// Create one point per covered calendar month. The first partial month
    /// starts at the requested date, and subsequent months start on day one.
    pub async fn by_months<F, Fut>(range: DateRange, mut f: F) -> Result<Self, MetricError>
    where
        F: FnMut(Date) -> Fut,
        Fut: std::future::Future<Output = Result<f64, MetricError>>,
    {
        let mut data = Self::new();
        let mut current = range.start;

        while current <= range.end {
            let value = f(current).await?;
            data = data.add(current.strftime("%Y-%m").to_string(), value);

            let Ok(next) = current.first_of_month().checked_add(Span::new().months(1)) else {
                break;
            };
            current = next;
        }

        Ok(data.calculate_trend())
    }
}

impl Default for TrendData {
    fn default() -> Self {
        Self::new()
    }
}

/// Date range for trend calculations
#[derive(Debug, Clone)]
pub struct DateRange {
    pub start: Date,
    pub end: Date,
}

impl DateRange {
    pub fn new(start: Date, end: Date) -> Self {
        Self { start, end }
    }

    /// The last `days` UTC calendar days, including today.
    pub fn last_days(days: i64) -> Self {
        let end = Self::today();
        let previous = SignedDuration::from_secs(days.saturating_sub(1)).saturating_mul(86_400);
        Self::new(end.saturating_sub(previous), end)
    }

    pub fn last_weeks(weeks: i64) -> Self {
        Self::last_days(weeks.saturating_mul(7))
    }

    /// A rolling UTC range ending today, starting `months` calendar months ago.
    pub fn last_months(months: i64) -> Self {
        let end = Self::today();
        Self::new(Self::subtract_months(end, months), end)
    }

    pub fn this_month() -> Self {
        let end = Self::today();
        Self::new(end.first_of_month(), end)
    }

    pub fn this_year() -> Self {
        let end = Self::today();
        Self::new(end.first_of_year(), end)
    }

    fn today() -> Date {
        Timestamp::now().to_zoned(TimeZone::UTC).date()
    }

    fn subtract_months(end: Date, months: i64) -> Date {
        Span::new()
            .try_months(months)
            .and_then(|span| end.checked_sub(span))
            .unwrap_or_else(|_| if months < 0 { Date::MAX } else { Date::MIN })
    }
}

/// Trend metric trait
#[async_trait]
pub trait TrendMetric: Send + Sync {
    /// Get metric name
    fn name(&self) -> &str;

    /// Get metric URI key (kebab-case identifier)
    fn uri_key(&self) -> String {
        self.name().to_lowercase().replace(' ', "-")
    }

    /// Calculate the trend data
    async fn calculate(&self, range: DateRange) -> Result<TrendData, MetricError>;

    /// Default date range
    fn default_range(&self) -> DateRange {
        DateRange::last_days(30)
    }

    /// Width of the metric card
    fn width(&self) -> MetricWidth {
        MetricWidth::OneHalf
    }

    /// Serialize metric for JSON API
    fn to_json(&self) -> JsonValue {
        serde_json::json!({
            "type": "trend",
            "name": self.name(),
            "uri_key": self.uri_key(),
            "width": self.width(),
        })
    }
}

/// Helper macro to create trend metrics
#[macro_export]
macro_rules! trend_metric {
    (
        name: $name:expr,
        calculate: |$range:ident| $body:expr
    ) => {{
        struct CustomTrendMetric;

        #[async_trait::async_trait]
        impl $crate::metric::TrendMetric for CustomTrendMetric {
            fn name(&self) -> &str {
                $name
            }

            async fn calculate(
                &self,
                $range: $crate::metric::DateRange,
            ) -> Result<$crate::metric::TrendData, $crate::metric::MetricError> {
                $body
            }
        }

        Box::new(CustomTrendMetric) as Box<dyn $crate::metric::TrendMetric>
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    #[tokio::test]
    async fn month_trends_follow_calendar_boundaries() {
        let range = DateRange::new(date(2023, 12, 31), date(2024, 3, 1));
        let mut sampled = Vec::new();
        let data = TrendData::by_months(range, |day| {
            sampled.push(day);
            std::future::ready(Ok(f64::from(day.day())))
        })
        .await
        .unwrap();

        assert_eq!(
            sampled,
            [
                date(2023, 12, 31),
                date(2024, 1, 1),
                date(2024, 2, 1),
                date(2024, 3, 1)
            ]
        );
        assert_eq!(data.data.len(), 4);
        assert_eq!(data.data["2023-12"], 31.0);
        assert_eq!(data.data["2024-02"], 1.0);
    }

    #[test]
    fn rolling_month_ranges_constrain_the_day_to_the_target_month() {
        assert_eq!(
            DateRange::subtract_months(date(2024, 3, 31), 1),
            date(2024, 2, 29)
        );
        assert_eq!(
            DateRange::subtract_months(date(2023, 3, 31), 1),
            date(2023, 2, 28)
        );
        assert_eq!(
            DateRange::subtract_months(date(2024, 3, 31), i64::MAX),
            Date::MIN
        );
        assert_eq!(
            DateRange::subtract_months(date(2024, 3, 31), i64::MIN),
            Date::MAX
        );
    }

    #[tokio::test]
    async fn daily_trends_include_the_last_representable_date_once() {
        let range = DateRange::new(Date::MAX, Date::MAX);
        let data = TrendData::by_days(range, |_| std::future::ready(Ok(1.0)))
            .await
            .unwrap();
        assert_eq!(data.data.len(), 1);
        assert_eq!(data.data["9999-12-31"], 1.0);
    }
}
