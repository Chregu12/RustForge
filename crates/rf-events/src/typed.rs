//! Dispatch in-process events by Rust type. Listeners receive a reference to
//! the original value and can use types without serialization support.
//!
//! ```
//! use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
//!
//! struct UserRegistered { id: u64 }
//!
//! let hits = Arc::new(AtomicUsize::new(0));
//! let h = hits.clone();
//! rf_events::typed::listen::<UserRegistered, _>(move |e: &UserRegistered| {
//!     assert_eq!(e.id, 7);
//!     h.fetch_add(1, Ordering::SeqCst);
//! });
//!
//! let fired = rf_events::typed::event(UserRegistered { id: 7 });
//! assert_eq!(fired, 1);
//! assert_eq!(hits.load(Ordering::SeqCst), 1);
//! ```

use once_cell::sync::Lazy;
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// A type-erased listener. Receives the event as `&dyn Any` and downcasts to the
/// concrete type it was registered for.
pub(crate) type ErasedListener = Arc<dyn Fn(&(dyn Any + Send + Sync)) + Send + Sync>;

pub(crate) type Listeners = HashMap<TypeId, Vec<ErasedListener>>;
static TYPED_BUS: Lazy<RwLock<Listeners>> = Lazy::new(RwLock::default);

pub(crate) fn bus(active: &Option<Arc<crate::fake::Scope>>) -> &RwLock<Listeners> {
    active.as_ref().map_or(&TYPED_BUS, |scope| &scope.typed)
}

/// Register a listener for events of type `E`.
///
/// The closure is invoked (synchronously, in-process) every time an `E` value is
/// dispatched via [`event`]. Multiple listeners for the same type are all fired,
/// in registration order.
pub fn listen<E, F>(callback: F)
where
    E: Send + Sync + 'static,
    F: Fn(&E) + Send + Sync + 'static,
{
    let erased: ErasedListener = Arc::new(move |any: &(dyn Any + Send + Sync)| {
        // Downcast can only fail if the bus is misused via unsafe; the public
        // API guarantees the stored TypeId matches E, so this always succeeds.
        if let Some(event) = any.downcast_ref::<E>() {
            callback(event);
        }
    });

    let active = crate::fake::current();
    bus(&active)
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .entry(TypeId::of::<E>())
        .or_default()
        .push(erased);
}

/// Dispatch `payload` to every listener registered for its type.
///
/// Returns the number of listeners that were invoked. Dispatching an event with
/// no registered listeners is a safe no-op that returns `0`.
///
/// Listeners are cloned out from under the lock before being invoked, so a
/// listener may itself call [`listen`] or [`event`] without deadlocking.
pub fn event<E>(payload: E) -> usize
where
    E: Send + Sync + 'static,
{
    if let Some(fake) = crate::fake::intercept(std::any::type_name::<E>()) {
        fake.record_typed(payload, None);
        return 0;
    }
    let active = crate::fake::current();
    let listeners: Vec<ErasedListener> = {
        let bus = bus(&active).read().unwrap_or_else(|e| e.into_inner());
        match bus.get(&TypeId::of::<E>()) {
            Some(list) => list.clone(),
            None => return 0,
        }
    };

    let erased: &(dyn Any + Send + Sync) = &payload;
    for listener in &listeners {
        listener(erased);
    }
    listeners.len()
}

/// Dispatch `payload` to its type's listeners after `delay` has elapsed.
///
/// A real delayed dispatch: a background OS thread sleeps for `delay` and then
/// performs a normal synchronous [`event`] dispatch. Fire-and-forget; requires no
/// async runtime. `payload` must be `Send + 'static` so it can cross the thread
/// boundary.
pub fn event_later<E>(payload: E, delay: std::time::Duration)
where
    E: Send + Sync + 'static,
{
    if let Some(fake) = crate::fake::intercept(std::any::type_name::<E>()) {
        fake.record_typed(payload, Some(delay));
        return;
    }
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        event(payload);
    });
}

/// Number of listeners currently registered for event type `E`.
pub fn typed_listener_count<E: 'static>() -> usize {
    let active = crate::fake::current();
    let listeners = bus(&active).read().unwrap_or_else(|e| e.into_inner());
    listeners
        .get(&TypeId::of::<E>())
        .map(|l| l.len())
        .unwrap_or(0)
}

/// Remove all listeners registered for event type `E`.
pub fn forget<E: 'static>() {
    let active = crate::fake::current();
    bus(&active)
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&TypeId::of::<E>());
}

/// Remove every typed listener for every event type.
pub fn forget_all() {
    let active = crate::fake::current();
    bus(&active)
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}
