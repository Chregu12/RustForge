use std::fmt::Write as _;
use time::{OffsetDateTime, PrimitiveDateTime, Time};

/// Use the same wire shapes for SQLx and Tiberius regardless of their
/// underlying time types or the precision used by a database column.
pub(super) fn clock(value: Time) -> String {
    let mut text = format!(
        "{:02}:{:02}:{:02}",
        value.hour(),
        value.minute(),
        value.second()
    );
    let nanos = value.nanosecond();
    if nanos != 0 {
        if nanos.is_multiple_of(1_000_000) {
            let _ = write!(text, ".{:03}", nanos / 1_000_000);
        } else if nanos.is_multiple_of(1_000) {
            let _ = write!(text, ".{:06}", nanos / 1_000);
        } else {
            let _ = write!(text, ".{nanos:09}");
        }
    }
    text
}

pub(super) fn wall(value: PrimitiveDateTime, separator: char) -> String {
    format!("{}{separator}{}", value.date(), clock(value.time()))
}

pub(super) fn instant(value: OffsetDateTime) -> String {
    let offset = value.offset();
    let sign = if offset.is_negative() { '-' } else { '+' };
    format!(
        "{}T{}{sign}{:02}:{:02}",
        value.date(),
        clock(value.time()),
        offset.whole_hours().unsigned_abs(),
        offset.minutes_past_hour().unsigned_abs(),
    )
}
