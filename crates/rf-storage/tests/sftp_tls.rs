#![cfg(feature = "sftp")]

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use rf_storage::{SftpConfig, SftpStorage, StorageError};
use rf_tls::rustls::{
    self,
    crypto::aws_lc_rs,
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
};
use std::{sync::Arc, time::Duration};
use tokio::{io::AsyncReadExt, net::TcpListener};
use tokio_rustls::TlsAcceptor;

struct Id {
    cert: String,
    key: String,
}

struct Certificates {
    ca: String,
    server: Id,
    client: Id,
    other: Id,
}

impl Certificates {
    fn new() -> Self {
        let mut params = CertificateParams::new(vec![]).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
        let issue = |name: &str| {
            let key = KeyPair::generate().unwrap();
            let cert = CertificateParams::new(vec![name.into()])
                .unwrap()
                .signed_by(&key, &ca)
                .unwrap();
            Id {
                cert: cert.pem(),
                key: key.serialize_pem(),
            }
        };
        Self {
            ca: ca.pem(),
            server: issue("127.0.0.1"),
            client: issue("disk"),
            other: issue("other"),
        }
    }

    fn config(&self, port: u16, root: &str, client: &Id) -> SftpConfig {
        SftpConfig::from_pem(
            "127.0.0.1",
            port,
            root,
            self.ca.as_bytes(),
            client.cert.as_bytes(),
            client.key.as_bytes(),
        )
        .unwrap()
        .limits(Duration::from_secs(6), 4)
        .unwrap()
    }
}

#[tokio::test]
async fn rejects_classical_and_hybrid_peers_and_pure_peers_without_client_auth() {
    let certs = Certificates::new();
    for group in [
        aws_lc_rs::kx_group::X25519,
        aws_lc_rs::kx_group::X25519MLKEM768,
        aws_lc_rs::kx_group::MLKEM768,
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = certs.config(listener.local_addr().unwrap().port(), "/", &certs.client);
        let mut provider = aws_lc_rs::default_provider();
        provider.kx_groups = vec![group];
        let cfg_peer = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_slice(certs.server.cert.as_bytes()).unwrap()],
                PrivateKeyDer::from_pem_slice(certs.server.key.as_bytes()).unwrap(),
            )
            .unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let session = TlsAcceptor::from(Arc::new(cfg_peer)).accept(tcp).await;
            if group.name() == rustls::NamedGroup::MLKEM768 {
                if let Ok(mut stream) = session {
                    assert!(!matches!(stream.read(&mut [0_u8; 8]).await, Ok(n) if n > 0));
                }
            } else {
                assert!(session.is_err());
            }
        });
        let Err(StorageError::Other(message)) = SftpStorage::connect(cfg).await else {
            panic!("expected a rejected handshake");
        };
        if group.name() == rustls::NamedGroup::MLKEM768 {
            assert!(message.contains("client authentication"));
        } else {
            assert!(message.contains("handshake failed"));
        }
        server.await.unwrap();
    }
    assert!(SftpConfig::from_pem(
        "127.0.0.1",
        1,
        "/",
        certs.ca.as_bytes(),
        certs.client.cert.as_bytes(),
        certs.other.key.as_bytes()
    )
    .is_err());
}

#[tokio::test]
async fn a_stalled_peer_cannot_keep_the_connection_after_the_deadline() {
    let certs = Certificates::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = certs
        .config(listener.local_addr().unwrap().port(), "/", &certs.client)
        .limits(Duration::from_millis(400), 1)
        .unwrap();
    let peer = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        tcp.read_to_end(&mut Vec::new()).await
    });
    assert!(matches!(SftpStorage::connect(cfg).await,
        Err(StorageError::IoError(e)) if e.kind() == std::io::ErrorKind::TimedOut));
    tokio::time::timeout(Duration::from_secs(3), peer)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[cfg(all(feature = "sftp-gateway", unix))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the OpenSSH sftp-server subsystem and local sockets"]
async fn real_subsystem_rejects_unpinned_certificates_and_preserves_atomic_files() {
    use rf_storage::Storage;
    use std::{
        fs,
        os::unix::fs::symlink,
        path::Path,
        process::Stdio,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        net::UnixListener,
        process::Command,
        time::timeout,
    };

    let program = [
        "/usr/lib/openssh/sftp-server",
        "/usr/libexec/sftp-server",
        "/usr/libexec/openssh/sftp-server",
        "/usr/lib/ssh/sftp-server",
    ]
    .into_iter()
    .find(|file| Path::new(file).is_file())
    .expect("install openssh-sftp-server");
    let fixture = tempfile::tempdir_in("/tmp").unwrap();
    let base = fixture.path().canonicalize().unwrap();
    let root = base.join("vault");
    fs::create_dir(&root).unwrap();
    let root_key = root.to_str().unwrap();
    let certs = Certificates::new();
    let socket = base.join("subsystem.sock");
    let unix = UnixListener::bind(&socket).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let accepted = count.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut stream, _) = unix.accept().await.unwrap();
            accepted.fetch_add(1, Ordering::AcqRel);
            let mut command = Command::new(program);
            command
                .args(["-u", "077"])
                .env_clear()
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true);
            let mut child = command.spawn().unwrap();
            tokio::spawn(async move {
                let (mut rd, mut wr) = stream.split();
                let mut input = child.stdin.take().unwrap();
                let mut output = child.stdout.take().unwrap();
                tokio::select! {
                    _ = tokio::io::copy(&mut rd, &mut input) => (),
                    _ = tokio::io::copy(&mut output, &mut wr) => (),
                }
                drop(input);
                if timeout(Duration::from_secs(1), child.wait()).await.is_err() {
                    let _ = child.kill().await;
                }
            });
        }
    });

    let mut command = Command::new(env!("CARGO_BIN_EXE_rf-sftp-gateway"));
    command.arg("127.0.0.1:0");
    for (name, pem) in [
        ("server", &certs.server.cert),
        ("key", &certs.server.key),
        ("ca", &certs.ca),
        ("allowed", &certs.client.cert),
    ] {
        let path = base.join(name);
        fs::write(&path, pem).unwrap();
        command.arg(path);
    }
    let mut gateway = command
        .arg(socket)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(gateway.stdout.take().unwrap()).lines();
    let ready = timeout(Duration::from_secs(8), reader.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let port = ready
        .strip_prefix("LISTENING 127.0.0.1:")
        .unwrap()
        .parse()
        .unwrap();

    assert!(
        SftpStorage::connect(certs.config(port, root_key, &certs.other))
            .await
            .is_err()
    );
    let unrelated = Certificates::new();
    assert!(
        SftpStorage::connect(certs.config(port, root_key, &unrelated.client))
            .await
            .is_err()
    );
    assert!(
        SftpStorage::connect(unrelated.config(port, root_key, &unrelated.client))
            .await
            .is_err()
    );
    assert_eq!(count.load(Ordering::Acquire), 0);

    let disk = SftpStorage::connect(certs.config(port, root_key, &certs.client))
        .await
        .unwrap();
    assert_eq!(count.load(Ordering::Acquire), 1);
    assert!(disk.list("").await.unwrap().is_empty());
    assert!(disk.list("missing").await.unwrap().is_empty());
    let key = "inbox/über.bin";
    let large = (0..160_001).map(|n| (n % 241) as u8).collect::<Vec<_>>();
    assert!(!disk.exists(key).await.unwrap());
    disk.put(key, large.clone()).await.unwrap();
    assert_eq!(fs::read(root.join(key)).unwrap(), large);
    assert_eq!(disk.size(key).await.unwrap(), 160_001);
    assert!(disk.last_modified(key).await.unwrap().is_some());
    assert!(matches!(
        disk.get_bounded(key, 160_000).await,
        Err(StorageError::ReadLimit { .. })
    ));
    assert_eq!(disk.get_bounded(key, 160_001).await.unwrap(), large);
    disk.put(key, vec![]).await.unwrap();
    assert_eq!(disk.get_bounded(key, 0).await.unwrap(), Vec::<u8>::new());
    assert_eq!(disk.list("inbox/").await.unwrap(), [key]);
    assert!(disk.url(key).is_empty());
    assert_eq!(disk.put_if_absent(key, vec![9]).await.unwrap(), Some(false));
    let target = "separate/out";
    let (a, b) = tokio::join!(
        disk.put_if_absent(target, vec![1]),
        disk.put_if_absent(target, vec![2])
    );
    let (a, b) = (a.unwrap().unwrap(), b.unwrap().unwrap());
    assert_ne!(a, b);
    let winner = vec![if a { 1 } else { 2 }];
    assert_eq!(disk.get(target).await.unwrap(), winner);
    disk.copy(target, "copy").await.unwrap();
    disk.move_file("copy", key).await.unwrap();
    assert!(!disk.exists("copy").await.unwrap());
    assert_eq!(disk.get(key).await.unwrap(), winner);
    disk.delete(key).await.unwrap();
    assert!(matches!(
        disk.get(key).await,
        Err(StorageError::FileNotFound(_))
    ));

    let outside = base.join("ignored.txt");
    fs::write(&outside, b"untouched").unwrap();
    symlink(&outside, root.join("link")).unwrap();
    symlink(&base, root.join("escape")).unwrap();
    for bad in [
        "link",
        "escape/ignored.txt",
        "../ignored.txt",
        "/ignored.txt",
    ] {
        assert!(disk.get(bad).await.is_err());
        assert!(disk.put(bad, vec![]).await.is_err());
        assert!(disk.delete(bad).await.is_err());
    }
    assert!(!disk
        .list("")
        .await
        .unwrap()
        .iter()
        .any(|x| x == "link" || x == "escape"));
    assert_eq!(fs::read(outside).unwrap(), b"untouched");
    assert!(SftpStorage::connect(certs.config(
        port,
        root.join("escape").to_str().unwrap(),
        &certs.client
    ))
    .await
    .is_err());
    assert!(fs::read_dir(root.join("separate"))
        .unwrap()
        .all(|entry| entry.unwrap().file_name() == "out"));
    gateway.kill().await.unwrap();
    server.abort();
}
