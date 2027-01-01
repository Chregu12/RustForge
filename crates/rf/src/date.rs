//! Application time helpers. All implicit calendar operations use UTC.

use jiff::{civil, tz::TimeZone, Timestamp, Zoned};
use std::future::Future;

tokio::task_local! {
    static FIXED_NOW: Timestamp;
}

/// Read application time and convert it to a named time zone.
///
/// ```
/// use rf::prelude::*;
///
/// let instant = Date::parse("2026-03-29T01:30:00Z")?;
/// Date::with_now(instant, || {
///     assert_eq!(now(), instant);
///     assert_eq!(today().to_string(), "2026-03-29");
///     assert_eq!(Date::in_timezone("Europe/Zurich")?.hour(), 3);
///     Ok::<_, jiff::Error>(())
/// })?;
/// # Ok::<(), jiff::Error>(())
/// ```
///
/// Clock overrides affect these helpers only. Database clocks, job leases,
/// credential expiry and other system clocks remain independent.
pub struct Date;

#[rf_macros::script_facade]
impl Date {
    /// Current UTC instant, including any override in this call or task.
    pub fn now() -> Timestamp {
        FIXED_NOW
            .try_with(|t| *t)
            .unwrap_or_else(|_| Timestamp::now())
    }

    /// Today's UTC calendar date. For local dates, call
    /// `Date::in_timezone("Europe/Zurich")?.date()`.
    pub fn today() -> civil::Date {
        Self::now().to_zoned(TimeZone::UTC).date()
    }

    /// Parse an instant with an explicit UTC offset, such as an RFC 3339 timestamp.
    pub fn parse(value: &str) -> Result<Timestamp, jiff::Error> {
        value.parse()
    }

    /// Convert the current instant using the zone rules in effect at that instant.
    pub fn in_timezone(name: &str) -> Result<Zoned, jiff::Error> {
        Self::now().in_tz(name)
    }

    /// Fix the time for one synchronous call. The previous clock is restored
    /// on return or unwind. For a future use [Self::with_now_async].
    pub fn with_now<T>(instant: Timestamp, f: impl FnOnce() -> T) -> T {
        FIXED_NOW.sync_scope(instant, f)
    }

    /// Fix the time only while polling this future, even across suspension.
    /// Concurrent futures and newly spawned tasks keep their own clocks.
    pub async fn with_now_async<F: Future>(instant: Timestamp, work: F) -> F::Output {
        FIXED_NOW.scope(instant, work).await
    }
}

/// See [Date::now].
pub fn now() -> Timestamp {
    Date::now()
}

/// See [Date::today].
pub fn today() -> civil::Date {
    Date::today()
}
