//! Request-local memoization, also usable around a console command or queue job.
//! Use `once_by` when a call site computes a value for several different records.
use parking_lot::Mutex;
use std::{
    any::{Any, TypeId},
    collections::HashMap,
    future::Future,
    panic::Location,
    sync::{Arc, OnceLock},
};
use tokio::sync::OnceCell;

#[derive(Hash, Eq, PartialEq)]
struct Key {
    site: &'static Location<'static>,
    kind: TypeId,
    name: String,
}
type Cells = Mutex<HashMap<Key, Box<dyn Any + Send + Sync>>>;
tokio::task_local! {static CURRENT:Cells;}

/// Values are released when the future completes or is cancelled. Nested
/// scopes are independent and spawned tasks do not inherit another user's data.
pub async fn scope<T>(work: impl Future<Output = T>) -> T {
    CURRENT.scope(Cells::default(), work).await
}

#[track_caller]
fn cell<T: Send + Sync + Default + 'static>(name: String) -> Arc<T> {
    let key = Key {
        site: Location::caller(),
        kind: TypeId::of::<T>(),
        name,
    };
    CURRENT
        .try_with(|cells| {
            cells
                .lock()
                .entry(key)
                .or_insert_with(|| Box::new(Arc::<T>::default()))
                .downcast_ref::<Arc<T>>()
                .expect("cell type matches the TypeId in its key")
                .clone()
        })
        .unwrap_or_default()
}

/// Evaluate the operation once per call site in this scope. Outside a
/// scope it runs on each call. Captures do not form part of the key.
#[track_caller]
pub fn once<T: Clone + Send + Sync + 'static>(work: impl FnOnce() -> T) -> T {
    once_by("", work)
}
#[track_caller]
pub fn once_by<T: Clone + Send + Sync + 'static>(
    name: impl Into<String>,
    work: impl FnOnce() -> T,
) -> T {
    cell::<OnceLock<T>>(name.into()).get_or_init(work).clone()
}

/// Concurrent subscribers at the same call site share one initializer.
/// A cancelled initializer leaves the cell available for a later attempt.
#[track_caller]
pub fn once_async<T: Clone + Send + Sync + 'static, F: Future<Output = T>>(
    work: impl FnOnce() -> F,
) -> impl Future<Output = T> {
    once_async_by("", work)
}
#[track_caller]
pub fn once_async_by<T: Clone + Send + Sync + 'static, F: Future<Output = T>>(
    name: impl Into<String>,
    work: impl FnOnce() -> F,
) -> impl Future<Output = T> {
    let cell = cell::<OnceCell<T>>(name.into());
    async move { cell.get_or_init(work).await.clone() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn cached(value: usize) -> usize {
        once(|| value)
    }
    fn keyed(id: u32, value: usize) -> usize {
        once_by(id.to_string(), || value)
    }
    async fn read(counter: &AtomicUsize) -> usize {
        once_async(|| async {
            tokio::task::yield_now().await;
            counter.fetch_add(1, Ordering::Relaxed)
        })
        .await
    }
    #[tokio::test]
    async fn independent_request_and_job_scopes() {
        assert_eq!(cached(1), 1);
        assert_eq!(cached(2), 2);
        let task = |n| {
            scope(async move {
                assert_eq!(cached(n), n);
                tokio::task::yield_now().await;
                assert_eq!(cached(99), n);
                assert_eq!(keyed(3, n + 3), n + 3);
                assert_eq!(keyed(3, 100), n + 3);
                assert_eq!(keyed(4, 4), 4);
                assert_eq!(scope(async { cached(100) }).await, 100);
                assert_eq!(cached(0), n);
                let counter = AtomicUsize::new(n);
                let (a, b) = tokio::join!(read(&counter), read(&counter));
                assert_eq!((a, b), (n, n));
                assert_eq!(counter.load(Ordering::Relaxed), n + 1);
            })
        };
        tokio::join!(task(8), task(12));
    }
}
