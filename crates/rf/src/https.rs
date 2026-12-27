//! TLS connections enter the same middleware stack as HTTP, including
//! ConnectInfo, graceful shutdown and deferred work.
use axum::{
    extract::ConnectInfo,
    serve::{IncomingStream, Listener},
    Extension, Router,
};
use rf_tls::Https;
use std::{convert::Infallible, future, io, net::SocketAddr, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use tokio_rustls::server::TlsStream;
use tower::Layer;

type Connection = (TlsStream<TcpStream>, SocketAddr);

struct SecureListener {
    socket: TcpListener,
    tls: Https,
    pending: JoinSet<io::Result<Connection>>,
}

impl Listener for SecureListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> Connection {
        const DEADLINE: Duration = Duration::from_secs(8);
        const MAX_HANDSHAKES: usize = 128;
        loop {
            tokio::select! {
                biased;
                finished = self.pending.join_next(), if !self.pending.is_empty() => {
                    if let Some(Ok(Ok(connection))) = finished {
                        return connection;
                    }
                }
                incoming = Listener::accept(&mut self.socket), if self.pending.len() < MAX_HANDSHAKES => {
                    let (socket, peer) = incoming;
                    let acceptor = self.tls.clone();
                    self.pending.spawn(async move {
                        socket.set_nodelay(true)?;
                        Ok((acceptor.accept(socket, DEADLINE).await?, peer))
                    });
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.socket.local_addr()
    }
}

pub(crate) async fn serve(
    socket: TcpListener,
    tls: Https,
    router: Router,
    shutdown: impl future::Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let listener = SecureListener {
        socket,
        tls,
        pending: JoinSet::new(),
    };
    let service = tower::service_fn(move |stream: IncomingStream<'_, SecureListener>| {
        let layer = Extension(ConnectInfo(*stream.remote_addr()));
        future::ready(Ok::<_, Infallible>(layer.layer(router.clone())))
    });
    axum::serve(listener, service)
        .with_graceful_shutdown(shutdown)
        .await
}
