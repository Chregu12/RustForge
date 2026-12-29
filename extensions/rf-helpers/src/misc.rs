//! Value and control flow helpers for ordinary Rust types. Errors stay typed.
//! The retry callback receives a one-based attempt number.
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    future::Future,
    num::NonZeroUsize,
    time::Duration,
};

pub trait Blank {
    fn is_blank(&self) -> bool;
}
impl<T: Blank + ?Sized> Blank for &T {
    fn is_blank(&self) -> bool {
        (**self).is_blank()
    }
}
impl Blank for str {
    fn is_blank(&self) -> bool {
        self.trim().is_empty()
    }
}
impl Blank for String {
    fn is_blank(&self) -> bool {
        self.as_str().is_blank()
    }
}
impl<T: Blank> Blank for Option<T> {
    fn is_blank(&self) -> bool {
        self.as_ref().is_none_or(Blank::is_blank)
    }
}
impl Blank for Value {
    fn is_blank(&self) -> bool {
        match self {
            Value::Null => true,
            Value::String(s) => s.is_blank(),
            Value::Array(v) => v.is_empty(),
            Value::Object(v) => v.is_empty(),
            Value::Bool(_) | Value::Number(_) => false,
        }
    }
}
impl<T, const N: usize> Blank for [T; N] {
    fn is_blank(&self) -> bool {
        N == 0
    }
}
impl<T> Blank for [T] {
    fn is_blank(&self) -> bool {
        self.is_empty()
    }
}
impl<T> Blank for Vec<T> {
    fn is_blank(&self) -> bool {
        self.is_empty()
    }
}
impl<T> Blank for rf_collections::Collection<T> {
    fn is_blank(&self) -> bool {
        self.is_empty()
    }
}
impl<T> Blank for BTreeSet<T> {
    fn is_blank(&self) -> bool {
        self.is_empty()
    }
}
impl<K, V> Blank for BTreeMap<K, V> {
    fn is_blank(&self) -> bool {
        self.is_empty()
    }
}
impl<T, S> Blank for HashSet<T, S> {
    fn is_blank(&self) -> bool {
        self.is_empty()
    }
}
impl<K, V, S> Blank for HashMap<K, V, S> {
    fn is_blank(&self) -> bool {
        self.is_empty()
    }
}
macro_rules! nonempty{
    ($($item:ty),*)=>{$(
        impl Blank for $item {fn is_blank(&self)->bool{false}}
    )*}
}
nonempty!(bool, i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize, f32, f64, char);
pub fn blank(value: impl Blank) -> bool {
    value.is_blank()
}
pub fn filled(value: impl Blank) -> bool {
    !value.is_blank()
}
pub fn tap<T>(mut value: T, work: impl FnOnce(&mut T)) -> T {
    work(&mut value);
    value
}
pub fn with<T, R>(value: T, work: impl FnOnce(T) -> R) -> R {
    work(value)
}
pub fn when<T>(condition: bool, yes: impl FnOnce() -> T, no: impl FnOnce() -> T) -> T {
    if condition {
        yes()
    } else {
        no()
    }
}
pub fn optional<T, R>(value: Option<T>, work: impl FnOnce(T) -> R) -> Option<R> {
    value.map(work)
}
pub fn transform<T: Blank, R>(
    value: T,
    work: impl FnOnce(T) -> R,
    default: impl FnOnce() -> R,
) -> R {
    if value.is_blank() {
        default()
    } else {
        work(value)
    }
}
pub fn rescue<T, E>(work: impl FnOnce() -> Result<T, E>, fallback: impl FnOnce(E) -> T) -> T {
    work().unwrap_or_else(fallback)
}
pub fn throw_if<E>(condition: bool, error: impl FnOnce() -> E) -> Result<(), E> {
    if condition {
        Err(error())
    } else {
        Ok(())
    }
}
pub fn throw_unless<E>(condition: bool, error: impl FnOnce() -> E) -> Result<(), E> {
    throw_if(!condition, error)
}
pub fn report_if<E>(condition: bool, error: &E, reporter: impl FnOnce(&E)) -> bool {
    if condition {
        reporter(error);
    }
    condition
}
pub fn report_unless<E>(condition: bool, error: &E, reporter: impl FnOnce(&E)) -> bool {
    report_if(!condition, error, reporter)
}
pub fn head<T>(items: &[T]) -> Option<&T> {
    items.first()
}
pub fn last<T>(items: &[T]) -> Option<&T> {
    items.last()
}

/// Retry only errors accepted by `should_retry`. Delays are calculated after
/// each failed attempt. A dropped future cancels any pending sleep.
pub async fn retry<T, E, F: Future<Output = Result<T, E>>>(
    times: NonZeroUsize,
    mut operation: impl FnMut(usize) -> F,
    mut delay: impl FnMut(usize, &E) -> Duration,
    mut should_retry: impl FnMut(&E) -> bool,
) -> Result<T, E> {
    let mut attempt = 1;
    loop {
        match operation(attempt).await {
            Ok(value) => return Ok(value),
            Err(e) if attempt < times.get() && should_retry(&e) => {
                let sleep = delay(attempt, &e);
                if sleep.is_zero() {
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(sleep).await;
                }
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn values_and_fallbacks() {
        assert!(blank(None::<String>));
        assert!(blank("  \t"));
        assert!(blank(json!([])));
        assert!(blank(Vec::<u32>::new()));
        assert!(filled(false) && filled(0) && filled(json!(false)));
        assert_eq!(tap(vec![1], |v| v.push(2)), [1, 2]);
        assert_eq!(transform(" ", |_| unreachable!(), || 17), 17);
        assert_eq!(transform(0, |n| n + 1, || unreachable!()), 1);
        assert_eq!(throw_unless(false, || "error"), Err("error"));
    }
    #[tokio::test]
    async fn retries_filter_and_keep_the_original_error() {
        let n = NonZeroUsize::new(4).unwrap();
        let success = retry(
            n,
            |i| async move {
                if i < 3 {
                    Err(i)
                } else {
                    Ok(i)
                }
            },
            |i, e| {
                assert_eq!(&i, e);
                Duration::ZERO
            },
            |_| true,
        )
        .await;
        assert_eq!(success, Ok(3));
        let stop = retry(
            n,
            |i| async move { Err::<(), _>(i) },
            |_, _| Duration::ZERO,
            |i| *i < 2,
        )
        .await;
        assert_eq!(stop, Err(2));
    }
}
