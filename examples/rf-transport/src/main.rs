//! TLS 1.3 endpoints for isolated RustForge tests. All transports require pure
//! ML-KEM. A plaintext relay target is restricted to the same network namespace.
use anyhow::{bail, ensure, Context, Result};
use clap::{Parser, Subcommand};
use rf_tls::rustls::{pki_types::ServerName, CommonState, NamedGroup, ProtocolVersion};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const HANDSHAKE: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(name = "rf-transport", about = "Local RustForge ML-KEM test transport")]
struct Options {
    #[command(subcommand)]
    mode: Mode,
}
#[derive(Subcommand)]
enum Mode {
    /// Check local STARTTLS and complete a QUIT round trip through the mail relay.
    SmtpHealth {
        #[arg(long)]
        ca: PathBuf,
    },
    /// Read the local application's metrics or check readiness over strict HTTPS.
    Get {
        #[arg(long, default_value = "127.0.0.1:3000")]
        peer: SocketAddr,
        #[arg(long)]
        ca: PathBuf,
        #[arg(long, default_value = "/health/ready")]
        path: String,
        /// Print only the numerical HTTP status, including 503 for an unavailable database.
        #[arg(long)]
        status: bool,
    },
    /// Connect over verified TLS to a loopback endpoint. Standard I/O carries application data.
    Connect {
        #[arg(long)]
        peer: SocketAddr,
        #[arg(long)]
        ca: PathBuf,
    },
    /// Accept one encrypted loopback stream for a test fixture using standard I/O.
    Accept {
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
    },
    /// Terminate TLS at a loopback-only upstream. The staging STARTTLS mode can bind to a private container network.
    Relay {
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: SocketAddr,
        #[arg(long)]
        target: SocketAddr,
        #[arg(long)]
        smtp_starttls: bool,
    },
}

fn verify(state: &CommonState) -> Result<()> {
    ensure!(
        state.protocol_version() == Some(ProtocolVersion::TLSv1_3),
        "TLS 1.3 required"
    );
    ensure!(
        state
            .negotiated_key_exchange_group()
            .is_some_and(|k| k.name() == NamedGroup::MLKEM768),
        "ML-KEM-768 required"
    );
    Ok(())
}

fn acceptor(cert: PathBuf, key: PathBuf) -> Result<TlsAcceptor> {
    let config = rf_tls::server_config(Default::default(), cert, key)?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

async fn get(peer: SocketAddr, ca: PathBuf, path: &str, status: bool) -> Result<()> {
    ensure!(peer.ip().is_loopback(), "probe target must be loopback");
    ensure!(
        matches!(
            path,
            "/health/ready" | "/health/live" | "/metrics" | "/posts"
        ),
        "unsupported probe"
    );
    let roots = rf_tls::roots_from_pem(&std::fs::read(ca)?)?;
    let response = rf_tls::http_client_builder_with_roots(roots)?
        .no_proxy()
        .https_only(true)
        .timeout(Duration::from_secs(7))
        .build()?
        .get(format!("https://{peer}{path}"))
        .send()
        .await?;
    if status {
        print!("{}", response.status().as_u16());
    } else {
        ensure!(
            response.status().as_u16() == 200,
            "unexpected status {}",
            response.status()
        );
        let mut out = tokio::io::stdout();
        out.write_all(&response.bytes().await?).await?;
        out.flush().await?;
    }
    Ok(())
}

// Report a stable reason before the first byte of application data. OS-specific
// error strings, certificate details and paths stay outside the pipe protocol.
fn connect_error(error: &std::io::Error) -> &'static str {
    use rf_tls::rustls::Error;
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::ConnectionRefused => "REFUSED",
        ErrorKind::TimedOut => "TIMEOUT",
        ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::UnexpectedEof
        | ErrorKind::BrokenPipe => "INTERRUPTED",
        _ => match error.get_ref().and_then(|e| e.downcast_ref::<Error>()) {
            Some(Error::InvalidCertificate(_)) => "CERTIFICATE",
            Some(_) => "TLS",
            None => "NETWORK",
        },
    }
}

async fn connect(peer: SocketAddr, ca: PathBuf) -> Result<()> {
    ensure!(peer.ip().is_loopback(), "probe target must be loopback");
    let roots =
        rf_tls::roots_from_pem(&std::fs::read(ca).inspect_err(|_| println!("ERROR TRUST"))?)
            .inspect_err(|_| println!("ERROR TRUST"))?;
    let mut config = rf_tls::client_config(Default::default(), roots)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let service = TlsConnector::from(Arc::new(config));
    let socket = timeout(HANDSHAKE, TcpStream::connect(peer))
        .await
        .inspect_err(|_| println!("ERROR TIMEOUT"))?
        .inspect_err(|error| println!("ERROR {}", connect_error(error)))?;
    socket.set_nodelay(true)?;
    let tls = timeout(
        HANDSHAKE,
        service.connect(ServerName::from(peer.ip()), socket),
    )
    .await
    .inspect_err(|_| println!("ERROR TIMEOUT"))?
    .inspect_err(|error| println!("ERROR {}", connect_error(error)))?;
    verify(tls.get_ref().1).inspect_err(|_| println!("ERROR TLS"))?;
    pipe(tls).await
}

async fn pipe<T: AsyncRead + AsyncWrite + Unpin>(stream: T) -> Result<()> {
    let (mut read, mut write) = tokio::io::split(stream);
    let mut output = tokio::io::stdout();
    output.write_all(b"TLSv1.3 MLKEM768\n").await?;
    output.flush().await?;
    let input = async {
        tokio::io::copy(&mut tokio::io::stdin(), &mut write).await?;
        write.shutdown().await
    };
    let remote = async {
        tokio::io::copy(&mut read, &mut output).await?;
        output.flush().await
    };
    tokio::select! {
        result=input=>result?,
        result=remote=>result?,
    }
    Ok(())
}

async fn accept(acceptor: TlsAcceptor) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    println!("LISTEN {}", listener.local_addr()?);
    let (socket, _) = timeout(HANDSHAKE, listener.accept()).await??;
    drop(listener);
    socket.set_nodelay(true)?;
    match timeout(HANDSHAKE, acceptor.accept(socket)).await? {
        Ok(tls) => {
            verify(tls.get_ref().1)?;
            pipe(tls).await
        }
        Err(error) => {
            println!("REJECTED");
            Err(error.into())
        }
    }
}

async fn smtp_health(ca: PathBuf) -> Result<()> {
    let roots = rf_tls::roots_from_pem(&std::fs::read(ca)?)?;
    let config = rf_tls::client_config(Default::default(), roots)?;
    let service = TlsConnector::from(Arc::new(config));
    let host = Ipv4Addr::LOCALHOST;
    let mut stream = TcpStream::connect((host, 1025)).await?;
    ensure!(
        smtp_line(&mut stream).await?.starts_with(b"220 "),
        "no greeting"
    );
    stream.write_all(b"EHLO localhost\r\n").await?;
    ensure!(
        smtp_line(&mut stream).await?.starts_with(b"250-"),
        "no capabilities"
    );
    ensure!(
        smtp_line(&mut stream).await? == b"250 STARTTLS",
        "TLS unavailable"
    );
    stream.write_all(b"STARTTLS\r\n").await?;
    ensure!(
        smtp_line(&mut stream).await?.starts_with(b"220 "),
        "TLS declined"
    );
    let mut secured = service
        .connect(ServerName::from(IpAddr::V4(host)), stream)
        .await?;
    verify(secured.get_ref().1)?;
    secured.write_all(b"QUIT\r\n").await?;
    ensure!(
        smtp_line(&mut secured).await?.starts_with(b"221 "),
        "QUIT failed"
    );
    secured.shutdown().await?;
    Ok(())
}

async fn smtp_line(socket: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    // Do not read beyond STARTTLS into the TLS ClientHello.
    let mut line = Vec::new();
    while line.len() < 512 {
        line.push(socket.read_u8().await?);
        if line.ends_with(b"\r\n") {
            line.truncate(line.len() - 2);
            return Ok(line);
        }
    }
    bail!("SMTP command too long")
}

async fn begin(socket: &mut TcpStream) -> Result<()> {
    socket.write_all(b"220 RustForge ESMTP\r\n").await?;
    let greeting = smtp_line(socket).await?;
    ensure!(
        greeting.len() > 5 && greeting[..5].eq_ignore_ascii_case(b"EHLO "),
        "expected EHLO"
    );
    socket
        .write_all(b"250-RustForge\r\n250 STARTTLS\r\n")
        .await?;
    let command = smtp_line(socket).await?;
    if !command.eq_ignore_ascii_case(b"STARTTLS") {
        socket
            .write_all(b"530 Must issue STARTTLS first\r\n")
            .await?;
        bail!("TLS required")
    }
    socket.write_all(b"220 Ready to start TLS\r\n").await?;
    Ok(())
}

async fn forward(
    tls: TlsAcceptor,
    mut socket: TcpStream,
    target: SocketAddr,
    smtp: bool,
) -> Result<()> {
    socket.set_nodelay(true)?;
    if smtp {
        timeout(HANDSHAKE, begin(&mut socket)).await??;
    }
    let mut secured = timeout(HANDSHAKE, tls.accept(socket)).await??;
    verify(secured.get_ref().1)?;
    let mut backend = timeout(HANDSHAKE, TcpStream::connect(target)).await??;
    backend.set_nodelay(true)?;
    if smtp {
        // This greeting was already sent before the protocol upgrade. Relay
        // post-TLS EHLO, capabilities, authentication and DATA end to end.
        let response = timeout(HANDSHAKE, smtp_line(&mut backend)).await??;
        ensure!(response.starts_with(b"220 "), "missing upstream greeting");
        println!("SMTP STARTTLS TLSv1.3 MLKEM768");
    }
    tokio::io::copy_bidirectional(&mut secured, &mut backend).await?;
    Ok(())
}

// A Linux container's PID 1 needs an explicit handler even for SIGTERM.
// Register the handlers before announcing readiness so an immediate stop
// cannot race an unpolled signal future.
#[cfg(unix)]
fn relay_shutdown() -> std::io::Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {},
            _ = interrupt.recv() => {},
        }
    })
}

#[cfg(windows)]
fn relay_shutdown() -> std::io::Result<impl std::future::Future<Output = ()>> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    let mut quit = tokio::signal::windows::ctrl_break()?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = quit.recv() => {},
        }
    })
}

async fn drain(connections: &mut JoinSet<()>, grace: Duration) {
    if timeout(grace, async {
        while connections.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        connections.shutdown().await;
    }
}

async fn relay(tls: TlsAcceptor, listen: SocketAddr, target: SocketAddr, smtp: bool) -> Result<()> {
    ensure!(
        target.ip().is_loopback() && target.port() != 0,
        "target must be loopback"
    );
    ensure!(
        listen.ip().is_loopback() || (smtp && listen.ip() == IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
        "only the private SMTP service may bind a container port"
    );
    let listener = TcpListener::bind(listen).await?;
    ensure!(
        listener.local_addr()?.port() != target.port(),
        "relay must not forward to itself"
    );
    let stop = relay_shutdown()?;
    tokio::pin!(stop);
    let mut connections = JoinSet::new();
    println!("LISTEN {}", listener.local_addr()?);
    loop {
        let (socket, _) = tokio::select! {
            biased;
            _ = &mut stop => break,
            _ = connections.join_next(), if !connections.is_empty() => continue,
            accepted = listener.accept() => accepted?,
        };
        if connections.len() >= 64 {
            continue;
        }
        let acceptor = tls.clone();
        connections.spawn(async move {
            if !matches!(
                timeout(
                    Duration::from_secs(120),
                    forward(acceptor, socket, target, smtp)
                )
                .await,
                Ok(Ok(()))
            ) {
                eprintln!("Transport connection closed before a clean shutdown");
            }
        });
    }
    drop(listener);
    drain(&mut connections, Duration::from_secs(4)).await;
    Ok(())
}

async fn run(options: Options) -> Result<()> {
    match options.mode {
        Mode::SmtpHealth { ca } => timeout(HANDSHAKE, smtp_health(ca)).await?,
        Mode::Get {
            peer,
            ca,
            path,
            status,
        } => get(peer, ca, &path, status).await,
        Mode::Connect { peer, ca } => connect(peer, ca).await,
        Mode::Accept { cert, key } => accept(acceptor(cert, key)?).await,
        Mode::Relay {
            listen,
            target,
            cert,
            key,
            smtp_starttls,
        } => relay(acceptor(cert, key)?, listen, target, smtp_starttls).await,
    }
}

fn main() -> Result<()> {
    let options = Options::parse();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run(options));
    // An outstanding read on the parent pipe must not keep the process
    // alive after a peer has already closed the TLS connection.
    runtime.shutdown_timeout(Duration::from_millis(50));
    result.context("RustForge ML-KEM transport")
}

#[cfg(test)]
mod tests {
    use super::drain;
    use std::time::Duration;
    use tokio::{sync::oneshot, task::JoinSet};

    #[tokio::test]
    async fn relay_finishes_pending_work_within_the_grace_period() {
        let mut set = JoinSet::new();
        let (completed, check) = oneshot::channel();
        set.spawn(async move {
            tokio::task::yield_now().await;
            completed.send(()).unwrap();
        });
        drain(&mut set, Duration::from_secs(1)).await;
        check.await.unwrap();
        assert!(set.is_empty());
    }

    #[tokio::test]
    async fn stalled_client_cannot_hold_the_process_open() {
        let mut set = JoinSet::new();
        let (active, waiting) = oneshot::channel::<()>();
        set.spawn(async move {
            let _guard = active;
            std::future::pending::<()>().await;
        });
        drain(&mut set, Duration::from_millis(5)).await;
        assert!(waiting.await.is_err());
        assert!(set.is_empty());
    }
}
