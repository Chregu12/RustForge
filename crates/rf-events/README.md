# RustForge events

`rf::Event`, `rf_event_facade::Event` and `rf_events::EventFacade` share
the same named and typed listeners. Use named events for JSON payloads.
Typed events deliver a reference to a Rust value without serialization.

```rust
use rf::Event;

Event::listen("order.paid", |payload| {
    println!("Order {}", payload["id"]);
});
rf::dispatch!(order.paid, id = 31).unwrap();

struct Paid(u64);
Event::listen_typed::<Paid, _>(|event| assert_eq!(event.0, 31));
assert_eq!(rf::event!(Paid(31)), 1);
Event::forget("order.paid");
Event::forget_typed::<Paid>();
```

The synchronous facade keeps the 256 most recent named payloads by default.
Call `Event::set_history_limit(0)` at startup to clear and disable that history
when events can contain private data. Listener callbacks run after the registry
lock is released. A listener can register or remove other listeners for the
next dispatch. The asynchronous `rf_events::EventDispatcher` is a separate
instance-based API.

## Isolate a test

Creating a fake leaves normal dispatch active until you enter its scope.

```rust
use rf::Event;

let fake = Event::fake_only(["order.paid"]);
fake.scope_sync(|| {
    rf::dispatch!(order.paid, id = 31).unwrap();
});
fake.assert_dispatched_times("order.paid", 1);
assert_eq!(fake.dispatched("order.paid")[0]["id"], 31);
```

For asynchronous work use `fake.scope(async { /* run the test */ }).await`.
A separately spawned task needs an explicit scope of its own. Cloning the
fake shares its captured events. Inner scopes restore the previous listener
registry on return, cancellation or unwinding.

- `Event::fake()` intercepts all events.
- `Event::fake_only(names)` intercepts the selected events.
- `Event::fake_except(names)` allows the selected events to run.
- Use `std::any::type_name::<Paid>()` to select a typed event and
  `fake.assert_typed_times::<Paid>(1)` to check it. Captured delayed events
  record the delay immediately without starting a delivery thread.

Captured payloads stay in memory while a fake or its clones are alive.
See the [facade tests](../rf/tests/event_facade.rs) for selective interception,
concurrent tasks and nested scopes.
