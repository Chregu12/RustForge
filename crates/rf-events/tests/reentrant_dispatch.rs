use async_trait::async_trait;
use rf_events::{Event, EventDispatcher, EventListenerFor, EventResult};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Weak,
    },
    time::Duration,
};

struct Parent;
impl Event for Parent {}

struct Child;
impl Event for Child {}

struct Count(Arc<AtomicUsize>);

#[async_trait]
impl EventListenerFor<Child> for Count {
    async fn handle(&self, _: &Child) -> EventResult<()> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

struct RegisterAndDispatch {
    dispatcher: Weak<EventDispatcher>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl EventListenerFor<Parent> for RegisterAndDispatch {
    async fn handle(&self, _: &Parent) -> EventResult<()> {
        let dispatcher = self.dispatcher.upgrade().unwrap();
        dispatcher.listen(Count(self.calls.clone())).await;
        dispatcher.dispatch(Child).await
    }
}

#[tokio::test]
async fn a_typed_listener_can_register_and_dispatch_another_event() {
    let dispatcher = Arc::new(EventDispatcher::new());
    let calls = Arc::new(AtomicUsize::new(0));
    dispatcher
        .listen(RegisterAndDispatch {
            dispatcher: Arc::downgrade(&dispatcher),
            calls: calls.clone(),
        })
        .await;
    tokio::time::timeout(Duration::from_secs(1), dispatcher.dispatch(Parent))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}
