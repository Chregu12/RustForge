//! Strict TLS front end for one private, isolated SFTP subsystem.
//! Never start a shell or use a network connection behind the TLS boundary.
use rf_tls::rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    server::WebPkiClientVerifier,
};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{io, net::TcpListener, sync::Semaphore, time::timeout};
use tokio_rustls::TlsAcceptor;

const USAGE: &str = "rf-sftp-gateway LISTEN SERVER_CHAIN_PEM SERVER_KEY_PEM CLIENT_CA_PEM ALLOWED_CLIENT_LEAF_PEM PRIVATE_SUBSYSTEM";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[cfg(unix)]
fn private_address(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    path.is_absolute()
        && path
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_socket())
}

#[cfg(unix)]
async fn subsystem(path: &Path) -> io::Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(path).await
}

#[cfg(windows)]
fn private_address(path: &Path) -> bool {
    path.to_str()
        .and_then(|name| name.strip_prefix(r"\\.\pipe\"))
        .is_some_and(|part| !part.is_empty() && !part.contains(['/', '\\', ':']))
}

#[cfg(windows)]
async fn subsystem(path: &Path) -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    tokio::net::windows::named_pipe::ClientOptions::new().open(path)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    if args.len() == 1 && args[0] == "--help" {
        println!("{USAGE}");
        return Ok(());
    }
    let [listen, cert, key, ca, client, socket] = args.as_slice() else {
        return Err(USAGE.into());
    };
    let listen = listen.to_str().ok_or(USAGE)?.parse::<SocketAddr>()?;
    let path = Arc::new(PathBuf::from(socket));
    if !private_address(&path) {
        return Err("expected an absolute local socket or local Windows named pipe".into());
    }
    let mut authorized = CertificateDer::pem_file_iter(client)?;
    let leaf = Arc::new(authorized.next().ok_or("missing authorized client")??);
    if authorized.next().is_some() {
        return Err("expected a single authorized leaf certificate".into());
    }
    let roots = rf_tls::roots_from_pem(&std::fs::read(ca)?)?;
    let verifier = WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        Arc::new(rf_tls::pure_crypto_provider(Default::default())),
    )
    .build()?;
    let chain = CertificateDer::pem_file_iter(cert)?.collect::<std::result::Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_file(key)?;
    let mut server = rf_tls::server_config_builder(Default::default())?
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain, key)?;
    rf_tls::disable_server_resumption(&mut server);
    let acceptor = TlsAcceptor::from(Arc::new(server));
    let listener = TcpListener::bind(listen).await?;
    println!("LISTENING {}", listener.local_addr()?);
    let admission = Arc::new(Semaphore::new(64));
    loop {
        let permit = admission.clone().acquire_owned().await?;
        let (stream, _) = listener.accept().await?;
        let acceptor = acceptor.clone();
        let path = path.clone();
        let leaf = leaf.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = stream.set_nodelay(true);
            let Ok(Ok(mut tls)) = timeout(Duration::from_secs(5), acceptor.accept(stream)).await
            else {
                return;
            };
            if tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|chain| chain.first())
                != Some(leaf.as_ref())
            {
                return;
            }
            // Open the backend only after the client chain and exact identity match.
            let Ok(Ok(mut backend)) = timeout(Duration::from_secs(5), subsystem(&path)).await
            else {
                eprintln!("SFTP subsystem unavailable");
                return;
            };
            let _ = timeout(
                Duration::from_secs(300),
                io::copy_bidirectional(&mut tls, &mut backend),
            )
            .await;
        });
    }
}
