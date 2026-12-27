use crate::{Action, Control, Options, Shared, Status, WorkerStatus};
use anyhow::{ensure, Result};
use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Router,
};
use futures::{future::BoxFuture, FutureExt};
use http_body::{Frame, SizeHint};
use std::{
    future::Future,
    io,
    net::SocketAddr,
    panic::AssertUnwindSafe,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex,
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, Sleep},
};
use tower::ServiceExt;
use uuid::Uuid;

type Factory = Arc<dyn Fn(Worker) -> BoxFuture<'static, Result<Router>> + Send + Sync>;

/// Passed to the application factory and made available to handlers through
/// `axum::Extension<Worker>`. A slot may serve concurrent requests.
#[derive(Clone)]
pub struct Worker {
    pub slot: usize,
    pub generation: u64,
    pub serial: u64,
    pub shared: Shared,
}
struct Slot {
    meta: Worker,
    router: Router,
    requests: u64,
}
struct Pool {
    generation: u64,
    slots: Vec<Slot>,
    cursor: usize,
    secure: Vec<SocketAddr>,
}
#[derive(Default)]
struct Metrics {
    requests: AtomicU64,
    rejected: AtomicU64,
    timeouts: AtomicU64,
    failures: AtomicU64,
    recycled: AtomicU64,
}
struct Inner {
    instance: Uuid,
    options: Options,
    factory: Factory,
    pool: Mutex<Pool>,
    maintenance: tokio::sync::Mutex<()>,
    serial: AtomicU64,
    shared: Shared,
    admission: Arc<Semaphore>,
    connections: Arc<Semaphore>,
    metrics: Arc<Metrics>,
}
#[derive(Clone)]
pub struct Octane(Arc<Inner>);

impl Octane {
    /// Initialize every slot before accepting the first request. An error
    /// building any slot prevents a partially started server.
    pub async fn boot<F, Fut>(options: Options, create: F) -> Result<Self>
    where
        F: Fn(Worker) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Router>> + Send + 'static,
    {
        options.validate()?;
        let shared = Shared::new(&options);
        let instance = Self(Arc::new(Inner {
            instance: Uuid::new_v4(),
            factory: Arc::new(move |w| Box::pin(create(w))),
            pool: Mutex::new(Pool {
                generation: 0,
                slots: vec![],
                cursor: 0,
                secure: Vec::new(),
            }),
            maintenance: Default::default(),
            serial: AtomicU64::new(0),
            shared,
            admission: Arc::new(Semaphore::new(options.max_in_flight)),
            connections: Arc::new(Semaphore::new(options.max_connections)),
            metrics: Default::default(),
            options,
        }));
        instance.reload().await?;
        Ok(instance)
    }
    fn pool(&self) -> std::sync::MutexGuard<'_, Pool> {
        self.0.pool.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn shared(&self) -> &Shared {
        &self.0.shared
    }
    pub fn is_stopping(&self) -> bool {
        *self.shared().stop.borrow()
    }
    pub fn stop(&self) {
        self.shared().stop.send_replace(true);
    }
    pub async fn stopped(&self) {
        let mut stop = self.shared().stop.subscribe();
        let _ = stop.wait_for(|value| *value).await;
    }
    async fn build(&self, slot: usize, generation: u64) -> Result<Slot> {
        let serial = self.0.serial.fetch_add(1, Relaxed) + 1;
        let meta = Worker {
            slot,
            generation,
            serial,
            shared: self.shared().clone(),
        };
        let build = AssertUnwindSafe(async { (self.0.factory)(meta.clone()).await }).catch_unwind();
        let router = build
            .await
            .map_err(|_| anyhow::anyhow!("worker factory panicked"))??;
        Ok(Slot {
            meta,
            router,
            requests: 0,
        })
    }
    /// Commit a complete generation in one swap. An in-flight request holds
    /// a clone of its original router. A failed rebuild keeps all old slots.
    pub async fn reload(&self) -> Result<u64> {
        let _lock = self.0.maintenance.lock().await;
        ensure!(!self.is_stopping(), "worker pool is draining");
        let generation = self.pool().generation + 1;
        let mut slots = Vec::with_capacity(self.0.options.workers);
        for slot in 0..self.0.options.workers {
            slots.push(self.build(slot, generation).await?);
        }
        ensure!(!self.is_stopping(), "worker pool is draining");
        let prior = {
            let mut pool = self.pool();
            pool.generation = generation;
            pool.cursor = 0;
            std::mem::replace(&mut pool.slots, slots)
        };
        drop(prior);
        Ok(generation)
    }
    fn take(&self) -> Option<(Worker, Router)> {
        let mut pool = self.pool();
        let total = pool.slots.len();
        let index = pool.cursor;
        let max = self.0.options.max_requests;
        if max != 0 && pool.slots[index].requests >= max {
            return None;
        }
        pool.cursor = (index + 1) % total;
        let slot = &mut pool.slots[index];
        slot.requests += 1;
        Some((slot.meta.clone(), slot.router.clone()))
    }
    async fn reserve(&self) -> Result<(Worker, Router)> {
        if let Some(available) = self.take() {
            return Ok(available);
        }
        let _maintenance = self.0.maintenance.lock().await;
        if let Some(available) = self.take() {
            return Ok(available);
        }
        ensure!(!self.is_stopping(), "worker pool is draining");
        let (index, generation) = {
            let pool = self.pool();
            (pool.cursor, pool.generation)
        };
        let mut replacement = self.build(index, generation).await?;
        replacement.requests = 1;
        let chosen = (replacement.meta.clone(), replacement.router.clone());
        let former = {
            let mut pool = self.pool();
            pool.cursor = (index + 1) % pool.slots.len();
            std::mem::replace(&mut pool.slots[index], replacement)
        };
        drop(former);
        self.0.metrics.recycled.fetch_add(1, Relaxed);
        Ok(chosen)
    }
    pub fn status(&self, listen: SocketAddr) -> Status {
        let pool = self.pool();
        let workers = pool
            .slots
            .iter()
            .map(|slot| WorkerStatus {
                slot: slot.meta.slot,
                serial: slot.meta.serial,
                requests: slot.requests,
            })
            .collect();
        let metrics = &self.0.metrics;
        Status {
            instance: self.0.instance,
            pid: std::process::id(),
            listen,
            https: pool.secure.contains(&listen),
            generation: pool.generation,
            workers,
            connections: self.0.options.max_connections - self.0.connections.available_permits(),
            in_flight: self.0.options.max_in_flight - self.0.admission.available_permits(),
            requests: metrics.requests.load(Relaxed),
            rejected: metrics.rejected.load(Relaxed),
            timeouts: metrics.timeouts.load(Relaxed),
            failures: metrics.failures.load(Relaxed),
            recycled: metrics.recycled.load(Relaxed),
            stopping: self.is_stopping(),
        }
    }

    pub fn router(&self) -> Router {
        Router::new().fallback(dispatch).with_state(self.clone())
    }

    /// Listen until stop is requested. Draining owns all connections and cancels
    /// overdue connection tasks before returning, including pending streams.
    pub async fn serve(&self, listener: TcpListener) -> Result<()> {
        self.serve_connections(listener, rf_tls::Https::from_env()?)
            .await
    }

    /// Serve every worker behind the same TLS 1.3 policy. No cleartext listener is opened.
    pub async fn serve_tls(&self, listener: TcpListener, tls: rf_tls::Https) -> Result<()> {
        self.serve_connections(listener, Some(tls)).await
    }

    async fn serve_connections(
        &self,
        listener: TcpListener,
        tls: Option<rf_tls::Https>,
    ) -> Result<()> {
        // Status is scoped to each listener, including on cancellation.
        struct SecureListener<'a>(&'a Octane, SocketAddr);
        impl Drop for SecureListener<'_> {
            fn drop(&mut self) {
                self.0.pool().secure.retain(|addr| *addr != self.1);
            }
        }
        let _secure = if tls.is_some() {
            let address = listener.local_addr()?;
            self.pool().secure.push(address);
            Some(SecureListener(self, address))
        } else {
            None
        };
        let router = self.router();
        let mut clients = tokio::task::JoinSet::new();
        let stopped = self.stopped();
        tokio::pin!(stopped);
        loop {
            tokio::select! {
                biased;
                _=&mut stopped=>break,
                Some(result)=clients.join_next(), if !clients.is_empty()=>{
                    if result.is_err(){self.0.metrics.failures.fetch_add(1,Relaxed);}
                },
                incoming=listener.accept()=>{
                    let (socket,peer)=match incoming {
                        Ok(client)=>client,
                        Err(error) if matches!(error.kind(),io::ErrorKind::ConnectionAborted|io::ErrorKind::Interrupted|io::ErrorKind::ConnectionReset)=>continue,
                        Err(error)=>{
                            self.stop();
                            return Err(error.into());
                        }
                    };
                    let Ok(permit)=self.0.connections.clone().try_acquire_owned() else{
                        self.0.metrics.rejected.fetch_add(1,Relaxed);
                        continue;
                    };
                    let tls=tls.clone();
                    let app=router.clone();
                    let signal=self.clone();
                    clients.spawn(async move{
                        let _permit=permit;
                        let _=socket.set_nodelay(true);
                        if let Some(tls)=tls {
                            let deadline=Duration::from_millis(signal.0.options.header_timeout_ms);
                            tokio::select! {
                                _=signal.stopped()=>{},
                                result=tls.accept(socket,deadline)=>match result{
                                    Ok(stream)=>signal.connection(app,stream,peer).await,
                                    Err(_)=>{signal.0.metrics.rejected.fetch_add(1,Relaxed);}
                                },
                            }
                        } else {
                            signal.connection(app, socket, peer).await;
                        }
                    });
                },
            }
        }
        drop(listener);
        let drain = async {
            while let Some(result) = clients.join_next().await {
                if result.is_err() {
                    self.0.metrics.failures.fetch_add(1, Relaxed);
                }
            }
        };
        let limit = Duration::from_millis(self.0.options.drain_ms);
        if tokio::time::timeout(limit, drain).await.is_err() {
            clients.shutdown().await;
            anyhow::bail!("HTTP drain deadline exceeded");
        }
        Ok(())
    }

    async fn connection<T>(&self, router: Router, socket: T, peer: SocketAddr)
    where
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        use axum::extract::ConnectInfo;
        use hyper_util::{
            rt::{TokioExecutor, TokioIo, TokioTimer},
            server::conn::auto::Builder,
            service::TowerToHyperService,
        };
        use tokio::sync::Notify;
        let first = Arc::new(Notify::new());
        let notify = first.clone();
        let app = router.map_request(move |mut request: axum::http::Request<_>| {
            notify.notify_one();
            request.extensions_mut().insert(ConnectInfo(peer));
            request.map(Body::new)
        });
        let service = TowerToHyperService::new(app);
        let mut builder = Builder::new(TokioExecutor::new());
        let timeout = Duration::from_millis(self.0.options.header_timeout_ms);
        builder
            .http1()
            .timer(TokioTimer::new())
            .header_read_timeout(timeout);
        builder
            .http2()
            .timer(TokioTimer::new())
            .enable_connect_protocol()
            .max_concurrent_streams(self.0.options.max_in_flight.min(256) as u32);
        let connection = builder.serve_connection_with_upgrades(TokioIo::new(socket), service);
        tokio::pin!(connection);
        // Hyper's HTTP/1 deadline starts after protocol detection. A separate
        // first-header budget also covers a silent TCP peer or HTTP/2 preface.
        let signal = self.stopped();
        tokio::pin!(signal);
        tokio::select! {
            _=&mut connection=>return,
            _=&mut signal=>{},
            _=tokio::time::sleep(timeout)=>{self.0.metrics.timeouts.fetch_add(1,Relaxed);return;},
            _=first.notified()=>{
                tokio::select!{
                    _=&mut connection=>return,
                    _=&mut signal=>{},
                }
            },
        }
        connection.as_mut().graceful_shutdown();
        let _ = connection.await;
    }

    pub async fn serve_managed(&self, listener: TcpListener, control: Control) -> Result<()> {
        let listen = listener.local_addr()?;
        let _guard = control.acquire()?;
        let tls = rf_tls::Https::from_env()?;
        let mut initial = self.status(listen);
        initial.https = tls.is_some();
        control.publish(initial, None)?;
        let mut timer = tokio::time::interval(Duration::from_millis(100));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut reply: Option<(Uuid, bool)> = None;
        let serving = self.serve_connections(listener, tls);
        tokio::pin!(serving);
        let mut reload: Option<BoxFuture<'_, Result<u64>>> = None;
        let mut reloading_id = None;
        let mut ticks = 0u64;
        let mut management_error = None;
        let result = loop {
            tokio::select! {
                result=&mut serving=>break result,
                result=async{reload.as_mut().expect("guarded reload").await},if reload.is_some()=>{
                    reload=None;
                    if let Some(id)=reloading_id.take(){reply=Some((id,result.is_ok()));}
                    if result.is_err(){self.0.metrics.failures.fetch_add(1,Relaxed);}
                    ticks=0;
                }
                _=timer.tick(),if management_error.is_none()=>{
                    let update=(||->Result<()>{
                        if let Some(request)=control.request()?{
                            if request.instance==self.0.instance && reply.map(|r|r.0)!=Some(request.id)&& !self.is_stopping(){
                                match request.action{
                                    Action::Stop=>{self.stop();reply=Some((request.id,true));ticks=0;}
                                    Action::Reload if reload.is_none()=>{
                                        reloading_id=Some(request.id);
                                        reload=Some(self.reload().boxed());
                                    }
                                    _=>{}
                                }
                            }
                        }
                        if ticks.is_multiple_of(5){control.publish(self.status(listen),reply)?;}
                        ticks=ticks.wrapping_add(1);
                        Ok(())
                    })();
                    if let Err(error)=update{management_error=Some(error);self.stop();}
                }
            }
        };
        if let Some(error) = management_error {
            return Err(error);
        }
        if result.is_err() {
            reply = reply.map(|(id, _)| (id, false));
        }
        control.publish(self.status(listen), reply)?;
        result
    }
}

async fn dispatch(State(server): State<Octane>, mut request: Request) -> Response {
    let metrics = &server.0.metrics;
    let reject = || {
        metrics.rejected.fetch_add(1, Relaxed);
        StatusCode::SERVICE_UNAVAILABLE.into_response()
    };
    if server.is_stopping() {
        return reject();
    }
    let Ok(permit) = server.0.admission.clone().try_acquire_owned() else {
        return reject();
    };
    let deadline = (server.0.options.max_execution_ms != 0)
        .then(|| Instant::now() + Duration::from_millis(server.0.options.max_execution_ms));
    let run = async {
        let (worker, router) = match server.reserve().await {
            Ok(pair) => pair,
            Err(_) => {
                metrics.failures.fetch_add(1, Relaxed);
                return reject();
            }
        };
        metrics.requests.fetch_add(1, Relaxed);
        request.extensions_mut().insert(worker);
        // A fallback dispatcher should not override the application's route.
        request
            .extensions_mut()
            .remove::<axum::extract::MatchedPath>();
        match AssertUnwindSafe(router.oneshot(request))
            .catch_unwind()
            .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(never)) => match never {},
            Err(_) => {
                metrics.failures.fetch_add(1, Relaxed);
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    };
    let response = if let Some(limit) = deadline {
        match tokio::time::timeout_at(limit, run).await {
            Ok(value) => value,
            Err(_) => {
                metrics.timeouts.fetch_add(1, Relaxed);
                return StatusCode::GATEWAY_TIMEOUT.into_response();
            }
        }
    } else {
        run.await
    };
    response.map(|body| {
        Body::new(Held {
            body,
            permit: Some(permit),
            deadline: deadline.map(|end| Box::pin(tokio::time::sleep_until(end))),
            metrics: metrics.clone(),
        })
    })
}

/// Retain the admission permit until the complete body is sent or dropped.
struct Held {
    body: Body,
    permit: Option<OwnedSemaphorePermit>,
    deadline: Option<Pin<Box<Sleep>>>,
    metrics: Arc<Metrics>,
}
impl http_body::Body for Held {
    type Data = Bytes;
    type Error = axum::Error;
    fn is_end_stream(&self) -> bool {
        self.permit.is_none() || self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if self.permit.is_none() {
            return Poll::Ready(None);
        }
        if let Some(deadline) = &mut self.deadline {
            if deadline.as_mut().poll(cx).is_ready() {
                self.permit.take();
                self.metrics.timeouts.fetch_add(1, Relaxed);
                return Poll::Ready(Some(Err(axum::Error::new(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "response body deadline",
                )))));
            }
        }
        let frame = Pin::new(&mut self.body).poll_frame(cx);
        if matches!(frame, Poll::Ready(None | Some(Err(_)))) {
            self.permit.take();
        }
        frame
    }
}
