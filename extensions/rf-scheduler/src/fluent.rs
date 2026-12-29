//! Fluent API for building task schedules

use crate::{Scheduler, SchedulerError, SchedulerResult, Task, TaskOptions};
use jiff::Timestamp;
use std::future::Future;

/// Fluent task builder for chainable schedule configuration
pub struct TaskBuilder {
    name: Option<String>,
    cron_expression: Option<String>,
    error: Option<SchedulerError>,
    options: TaskOptions,
}

impl TaskBuilder {
    /// Create a new task builder
    pub fn new() -> Self {
        Self {
            name: None,
            cron_expression: None,
            error: None,
            options: TaskOptions::default(),
        }
    }

    /// Set the task name
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Set a custom five-field or six-field cron expression.
    pub fn with_cron(mut self, expression: impl Into<String>) -> Self {
        self.cron_expression = Some(expression.into());
        self
    }

    /// Schedule to run daily at midnight (00:00)
    pub fn daily(mut self) -> Self {
        self.cron_expression = Some("0 0 * * *".to_string());
        self
    }

    /// Schedule to run hourly (at minute 0)
    pub fn hourly(mut self) -> Self {
        self.cron_expression = Some("0 * * * *".to_string());
        self
    }

    /// Schedule to run weekly on Sunday at midnight
    pub fn weekly(mut self) -> Self {
        self.cron_expression = Some("0 0 * * SUN".to_string());
        self
    }

    /// Schedule to run monthly on the 1st at midnight
    pub fn monthly(mut self) -> Self {
        self.cron_expression = Some("0 0 1 * *".to_string());
        self
    }

    /// Schedule once per second.
    pub fn every_second(self) -> Self {
        self.every_seconds(1)
    }

    /// Schedule every N seconds, starting at second zero of each UTC minute.
    ///
    /// The interval must divide 60 evenly so runs remain equally spaced
    /// across minute boundaries.
    pub fn every_seconds(mut self, seconds: u32) -> Self {
        if seconds == 0 || !60_u32.is_multiple_of(seconds) {
            return self.invalid("Second interval must be a nonzero divisor of 60");
        }
        self.cron_expression = Some(if seconds == 60 {
            "* * * * *".into()
        } else {
            format!("*/{seconds} * * * * *")
        });
        self
    }

    /// Schedule to run every 5 minutes
    pub fn every_five_minutes(mut self) -> Self {
        self.cron_expression = Some("*/5 * * * *".to_string());
        self
    }

    /// Schedule to run every 10 minutes
    pub fn every_ten_minutes(mut self) -> Self {
        self.cron_expression = Some("*/10 * * * *".to_string());
        self
    }

    /// Schedule to run every 15 minutes
    pub fn every_fifteen_minutes(mut self) -> Self {
        self.cron_expression = Some("*/15 * * * *".to_string());
        self
    }

    /// Schedule to run every 30 minutes
    pub fn every_thirty_minutes(mut self) -> Self {
        self.cron_expression = Some("*/30 * * * *".to_string());
        self
    }

    /// Schedule to run at a specific UTC time (HH:MM).
    pub fn at(mut self, time: &str) -> Self {
        let Some((hour, minute)) = time.split_once(':') else {
            return self.invalid("Time must be in HH:MM format");
        };
        if !hour.parse::<u8>().is_ok_and(|hour| hour < 24)
            || !minute.parse::<u8>().is_ok_and(|minute| minute < 60)
        {
            return self.invalid("Time must be in HH:MM format");
        }
        let Some([_, _, day, month, weekdays]) = self.fields() else {
            return self.invalid("This schedule modifier requires five-field cron");
        };
        self.cron_expression = Some(format!("{minute} {hour} {day} {month} {weekdays}"));
        self
    }

    /// Schedule to run on one named day of the week.
    pub fn on(self, day: &str) -> Self {
        self.on_days(&[day])
    }

    /// Schedule to run on the specified named days of the week.
    pub fn on_days(mut self, days: &[&str]) -> Self {
        let mut numbers = Vec::with_capacity(days.len());
        for day in days {
            let weekday = match day.to_ascii_lowercase().as_str() {
                "sunday" | "sun" => "SUN",
                "monday" | "mon" => "MON",
                "tuesday" | "tue" => "TUE",
                "wednesday" | "wed" => "WED",
                "thursday" | "thu" => "THU",
                "friday" | "fri" => "FRI",
                "saturday" | "sat" => "SAT",
                _ => return self.invalid("Unknown weekday"),
            };
            numbers.push(weekday);
        }
        if numbers.is_empty() {
            return self.invalid("At least one weekday is required");
        }
        let Some([minute, hour, day, month, _]) = self.fields() else {
            return self.invalid("This schedule modifier requires five-field cron");
        };
        self.cron_expression = Some(format!(
            "{minute} {hour} {day} {month} {}",
            numbers.join(",")
        ));
        self
    }

    /// Schedule to run on weekdays (Monday-Friday).
    pub fn weekdays(self) -> Self {
        self.on_days(&["monday", "tuesday", "wednesday", "thursday", "friday"])
    }

    /// Schedule to run on weekends (Saturday-Sunday).
    pub fn weekends(self) -> Self {
        self.on_days(&["saturday", "sunday"])
    }

    /// Evaluate cron and time-window filters in an IANA timezone.
    pub fn timezone(mut self, zone: &str) -> Self {
        match crate::TimeZone::get(zone) {
            Ok(timezone) => self.options.timezone = Some(timezone),
            Err(_) => return self.invalid("Invalid IANA timezone"),
        }
        self
    }

    /// Only run occurrences within an inclusive local time window.
    /// The unconfigured scheduler timezone is UTC.
    ///
    /// Accepts HH:MM or whole hours. A whole end hour includes all its
    /// minutes. A window with its end before its start crosses midnight.
    pub fn between(mut self, start: &str, end: &str) -> Self {
        let (Some(start), Some(end)) = (window_minute(start, 0), window_minute(end, 59)) else {
            return self.invalid("Invalid time window");
        };
        self.options.conditions.push(Box::new(move |slot| {
            let minute = u32::from(slot.hour().cast_unsigned()) * 60
                + u32::from(slot.minute().cast_unsigned());
            if start <= end {
                (start..=end).contains(&minute)
            } else {
                minute >= start || minute <= end
            }
        }));
        self
    }

    /// Only run a due occurrence when this predicate returns true.
    pub fn when(mut self, predicate: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.options.conditions.push(Box::new(move |_| predicate()));
        self
    }

    /// Skip a due occurrence when this predicate returns true.
    pub fn skip(self, predicate: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.when(move || !predicate())
    }

    /// Run an async callback before the task starts, passing its UTC slot.
    pub fn before<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(Timestamp) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = SchedulerResult<()>> + Send + 'static,
    {
        self.options
            .hooks
            .before
            .push(Box::new(move |slot| Box::pin(callback(slot))));
        self
    }

    /// Run an async callback after an execution attempt, before the success
    /// or failure callbacks. Cancellation skips callbacks that have not started.
    pub fn after<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(Timestamp) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = SchedulerResult<()>> + Send + 'static,
    {
        self.options
            .hooks
            .after
            .push(Box::new(move |slot| Box::pin(callback(slot))));
        self
    }

    /// Run an async callback after a successful task and its after hooks.
    pub fn on_success<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(Timestamp) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = SchedulerResult<()>> + Send + 'static,
    {
        self.options
            .hooks
            .success
            .push(Box::new(move |slot| Box::pin(callback(slot))));
        self
    }

    /// Run an async callback when the task, a before hook, or an after hook fails.
    pub fn on_failure<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(Timestamp) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = SchedulerResult<()>> + Send + 'static,
    {
        self.options
            .hooks
            .failure
            .push(Box::new(move |slot| Box::pin(callback(slot))));
        self
    }

    /// Skip occurrences while another execution with this task name is active.
    pub fn without_overlapping(mut self) -> Self {
        self.options.prevent_overlap = Some(true);
        self
    }

    /// Allow another occurrence to start while this task name is active.
    pub fn allow_overlapping(mut self) -> Self {
        self.options.prevent_overlap = Some(false);
        self
    }

    /// Keep launching this task while the operator pauses the schedule.
    pub fn even_when_paused(mut self) -> Self {
        self.options.even_when_paused = true;
        self
    }

    /// Elect one Redis-backed scheduler for each UTC occurrence of this task.
    pub fn on_one_server(mut self) -> Self {
        self.options.on_one_server = true;
        self
    }

    fn fields(&self) -> Option<[&str; 5]> {
        let mut parts = self
            .cron_expression
            .as_deref()
            .unwrap_or("0 0 * * *")
            .split_whitespace();
        let fields = [
            parts.next()?,
            parts.next()?,
            parts.next()?,
            parts.next()?,
            parts.next()?,
        ];
        parts.next().is_none().then_some(fields)
    }

    fn invalid(mut self, error: &str) -> Self {
        self.error
            .get_or_insert_with(|| SchedulerError::InvalidCron(error.into()));
        self
    }

    /// Get the built cron expression before applying run-time conditions.
    pub fn cron(&self) -> Option<&str> {
        self.cron_expression.as_deref()
    }

    /// Schedule the task with the built configuration
    pub async fn schedule<T: Task + 'static>(
        self,
        scheduler: &Scheduler,
        task: T,
    ) -> SchedulerResult<()> {
        if let Some(error) = self.error {
            return Err(error);
        }
        scheduler
            .register(
                self.cron_expression.as_deref().unwrap_or("0 0 * * *"),
                task,
                self.name,
                self.options,
            )
            .await
    }
}

fn window_minute(value: &str, default_minute: u32) -> Option<u32> {
    let (hour, minute) = match value.split_once(':') {
        Some((hour, minute)) => (hour, minute.parse().ok()?),
        None => (value, default_minute),
    };
    let hour: u32 = hour.parse().ok()?;
    (hour < 24 && minute < 60).then(|| hour * 60 + minute)
}

impl Default for TaskBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_at_preserves_calendar_restrictions() {
        let builder = TaskBuilder::new().weekly().at("09:30");
        assert_eq!(builder.cron(), Some("30 09 * * SUN"));
    }

    #[test]
    fn test_invalid_modifiers_are_reported() {
        assert!(TaskBuilder::new().at("24:00").error.is_some());
        assert!(TaskBuilder::new().on("moonday").error.is_some());
        assert!(TaskBuilder::new().on_days(&[]).error.is_some());
        assert!(TaskBuilder::new().between("22", "24:00").error.is_some());
        assert!(TaskBuilder::new()
            .with_cron("* * * * * *")
            .weekdays()
            .error
            .is_some());
    }

    #[test]
    fn test_daily_schedule() {
        let builder = TaskBuilder::new().daily();
        assert_eq!(builder.cron(), Some("0 0 * * *"));
    }

    #[test]
    fn test_hourly_schedule() {
        let builder = TaskBuilder::new().hourly();
        assert_eq!(builder.cron(), Some("0 * * * *"));
    }

    #[test]
    fn seconds_intervals_are_regular_across_minutes() {
        assert!(TaskBuilder::new().every_seconds(0).error.is_some());
        assert!(TaskBuilder::new().every_seconds(7).error.is_some());
        for seconds in [1, 2, 3, 4, 5, 6, 10, 12, 15, 20, 30, 60] {
            let builder = TaskBuilder::new().every_seconds(seconds);
            let schedule = crate::parse_cron(builder.cron().unwrap()).unwrap();
            let start = jiff::Timestamp::new(1_704_067_199, 0).unwrap();
            let slots: Vec<_> = schedule
                .after(start.to_zoned(crate::TimeZone::UTC))
                .take(65)
                .collect();
            assert!(slots.windows(2).all(|pair| {
                pair[1].timestamp().as_second() - pair[0].timestamp().as_second()
                    == i64::from(seconds)
            }));
        }
    }

    #[test]
    fn test_weekly_schedule() {
        let builder = TaskBuilder::new().weekly();
        assert_eq!(builder.cron(), Some("0 0 * * SUN"));
    }

    #[test]
    fn test_monthly_schedule() {
        let builder = TaskBuilder::new().monthly();
        assert_eq!(builder.cron(), Some("0 0 1 * *"));
    }

    #[test]
    fn test_every_five_minutes() {
        let builder = TaskBuilder::new().every_five_minutes();
        assert_eq!(builder.cron(), Some("*/5 * * * *"));
    }

    #[test]
    fn test_at_specific_time() {
        let builder = TaskBuilder::new().at("14:30");
        assert_eq!(builder.cron(), Some("30 14 * * *"));
    }

    #[test]
    fn test_daily_at_time() {
        let builder = TaskBuilder::new().daily().at("09:00");
        assert_eq!(builder.cron(), Some("00 09 * * *"));
    }

    #[test]
    fn test_on_specific_day() {
        let builder = TaskBuilder::new().at("09:00").on("monday");
        assert_eq!(builder.cron(), Some("00 09 * * MON"));
    }

    #[test]
    fn test_on_multiple_days() {
        let builder = TaskBuilder::new()
            .at("09:00")
            .on_days(&["monday", "wednesday", "friday"]);
        assert_eq!(builder.cron(), Some("00 09 * * MON,WED,FRI"));
    }

    #[test]
    fn test_weekdays() {
        let builder = TaskBuilder::new().at("09:00").weekdays();
        assert_eq!(builder.cron(), Some("00 09 * * MON,TUE,WED,THU,FRI"));
    }

    #[test]
    fn test_weekends() {
        let builder = TaskBuilder::new().at("10:00").weekends();
        assert_eq!(builder.cron(), Some("00 10 * * SAT,SUN"));
    }

    #[test]
    fn test_between_hours() {
        let builder = TaskBuilder::new().hourly().between("9", "17");
        assert_eq!(builder.cron(), Some("0 * * * *"));
        let condition = &builder.options.conditions[0];
        let midnight = jiff::Timestamp::new(1_704_067_200, 0).unwrap();
        assert!(!condition(
            &(midnight + jiff::SignedDuration::from_hours(8)).to_zoned(crate::TimeZone::UTC)
        ));
        assert!(condition(
            &(midnight + jiff::SignedDuration::from_hours(9)).to_zoned(crate::TimeZone::UTC)
        ));
        assert!(condition(
            &(midnight + jiff::SignedDuration::from_hours(17)).to_zoned(crate::TimeZone::UTC)
        ));
        assert!(!condition(
            &(midnight + jiff::SignedDuration::from_hours(18)).to_zoned(crate::TimeZone::UTC)
        ));
    }

    #[test]
    fn test_builder_chaining() {
        let builder = TaskBuilder::new()
            .name("backup")
            .daily()
            .at("02:00")
            .weekdays();

        assert_eq!(builder.name, Some("backup".to_string()));
        assert_eq!(builder.cron(), Some("00 02 * * MON,TUE,WED,THU,FRI"));
    }
}
