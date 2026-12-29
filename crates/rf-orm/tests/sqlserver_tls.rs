#![cfg(feature = "sqlserver")]

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use rf_orm::DB;
use rf_tls::rustls::{
    crypto::{aws_lc_rs, SupportedKxGroup},
    pki_types::PrivatePkcs8KeyDer,
    version, NamedGroup, ProtocolVersion, ServerConfig, ServerConnection, StreamOwned,
};
use std::{
    io::{ErrorKind, Read, Write},
    net::TcpListener,
    thread,
    time::{Duration, Instant},
};

// The negative cases stop during TLS. The command case continues with a fixed
// TDS response transcript after the same strict handshake.
fn prelogin(
    group: &'static dyn SupportedKxGroup,
    hostname: &str,
    trust_fixture_ca: bool,
    expect_prelogin: bool,
    login_ack: Option<u32>,
) {
    let run_commands = login_ack.is_some();
    let directory = tempfile::tempdir().unwrap();
    let ca_path = directory.path().join("root.pem");
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
    let trusted_pem = if trust_fixture_ca {
        ca.pem()
    } else {
        let mut unrelated = CertificateParams::new(Vec::<String>::new()).unwrap();
        unrelated.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        CertifiedIssuer::self_signed(unrelated, KeyPair::generate().unwrap())
            .unwrap()
            .pem()
    };
    std::fs::write(&ca_path, trusted_pem).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec![hostname.to_owned()])
        .unwrap()
        .signed_by(&key, &ca)
        .unwrap();
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![group];
    let mut config = ServerConfig::builder_with_provider(provider.into())
        .with_protocol_versions(&[&version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
    config.alpn_protocols = vec![b"tds/8.0".to_vec()];
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let source = format!(
        "sqlserver:Server=tcp:127.0.0.1,{};Database=app;User ID=fixture;Password=local-only;Encrypt=false;TrustServerCertificateCA={}",
        listener.local_addr().unwrap().port(),
        ca_path.display(),
    );
    let name = if run_commands {
        "tds_command_fixture"
    } else {
        "tds_tls_fixture"
    };
    let client = thread::spawn(move || -> Result<(), String> {
        DB::register_connection(name, &source)?;
        if run_commands {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(DB::using(name, || async {
                    DB::transaction(|| async {
                        assert_eq!(
                            DB::insert(
                                "INSERT INTO fixture (label) VALUES (?)",
                                &["Zürich' --".into()],
                            )?,
                            123456789012345678
                        );
                        let rows = DB::select(
                            "SELECT ? AS id, ? AS enabled",
                            &[123456789012345678i64.into(), true.into()],
                        )?;
                        assert_eq!(
                            rows,
                            [serde_json::json!({"id": 123456789012345678i64, "enabled": true})]
                        );
                        let result: Result<(), String> = DB::savepoint(|| async {
                            assert_eq!(
                                DB::update(
                                    "UPDATE fixture SET label = ? WHERE id = ?",
                                    &["Zürich' --".into(), 123456789012345678i64.into()]
                                )?,
                                1
                            );
                            Err("undo fixture update".into())
                        })
                        .await;
                        assert_eq!(result.unwrap_err(), "undo fixture update");
                        assert_eq!(
                            DB::delete(
                                "DELETE FROM fixture WHERE id = ?",
                                &[123456789012345678i64.into()]
                            )?,
                            1
                        );
                        Ok(())
                    })
                    .await
                }))?;
            DB::unregister_connection(name)?;
        }
        Ok(())
    });
    let timeout = Duration::from_secs(10);
    let start = Instant::now();
    let socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(error) if error.kind() == ErrorKind::WouldBlock && start.elapsed() < timeout => {
                if client.is_finished() {
                    panic!("Client ended before TLS: {:?}", client.join().unwrap());
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("No local SQL Server connection: {error}"),
        }
    };
    socket.set_nonblocking(false).unwrap();
    socket.set_write_timeout(Some(timeout)).unwrap();
    socket.set_read_timeout(Some(timeout)).unwrap();
    let mut stream = StreamOwned::new(ServerConnection::new(config.into()).unwrap(), socket);
    let mut head = [0_u8; 8];
    let result = stream.read_exact(&mut head);
    if expect_prelogin {
        result.unwrap();
        assert_eq!(
            stream.conn.protocol_version(),
            Some(ProtocolVersion::TLSv1_3)
        );
        assert_eq!(stream.conn.alpn_protocol(), Some(&b"tds/8.0"[..]));
        assert_eq!(
            stream.conn.negotiated_key_exchange_group().unwrap().name(),
            NamedGroup::MLKEM768
        );
        assert_eq!(head[0], 0x12, "expected a TDS PRELOGIN packet inside TLS");
        assert!(u16::from_be_bytes([head[2], head[3]]) > 8);
        if let Some(version) = login_ack {
            command_exchange(&mut stream, head, version);
        }
    } else {
        let error = result.expect_err("incompatible peer received a TDS packet");
        assert_ne!(error.kind(), ErrorKind::TimedOut);
        assert_ne!(error.kind(), ErrorKind::WouldBlock);
        assert_eq!(head, [0; 8]);
    }
    drop(stream);
    let result = client.join().unwrap();
    if run_commands {
        result.unwrap();
    } else {
        assert!(!result.unwrap_err().contains("local-only"));
    }
}

#[test]
fn sql_server_encrypts_the_first_packet_and_rejects_incompatible_peers() {
    use aws_lc_rs::kx_group::{MLKEM768, X25519, X25519MLKEM768};
    prelogin(MLKEM768, "127.0.0.1", true, true, None);
    prelogin(X25519, "127.0.0.1", true, false, None);
    prelogin(X25519MLKEM768, "127.0.0.1", true, false, None);
    prelogin(MLKEM768, "wrong-name.invalid", true, false, None);
    prelogin(MLKEM768, "127.0.0.1", false, false, None);
}

fn payload(stream: &mut impl Read, head: [u8; 8]) -> Vec<u8> {
    assert_eq!(head[1] & 1, 1, "fixture expects a complete packet");
    let mut body = vec![0; usize::from(u16::from_be_bytes([head[2], head[3]])) - 8];
    stream.read_exact(&mut body).unwrap();
    body
}

fn request(stream: &mut impl Read, packet_type: u8) -> Vec<u8> {
    let mut head = [0; 8];
    stream.read_exact(&mut head).unwrap();
    assert_eq!(head[0], packet_type);
    payload(stream, head)
}

fn respond(stream: &mut impl Write, payload: &[u8]) {
    let total = u16::try_from(payload.len() + 8).unwrap().to_be_bytes();
    stream
        .write_all(&[0x04, 1, total[0], total[1], 0, 0, 1, 0])
        .unwrap();
    stream.write_all(payload).unwrap();
    stream.flush().unwrap();
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn contains(payload: &[u8], value: &[u8]) -> bool {
    payload.windows(value.len()).any(|window| window == value)
}

fn done(count: Option<u64>) -> Vec<u8> {
    let mut token = vec![0xfd, if count.is_some() { 0x10 } else { 0 }, 0, 0, 0];
    token.extend_from_slice(&count.unwrap_or_default().to_le_bytes());
    token
}

fn batch_request(stream: &mut impl Read, sql: &str) -> Vec<u8> {
    let request = request(stream, 0x01);
    assert!(contains(&request, &utf16(sql)), "expected SQL batch {sql}");
    request
}

const TRANSACTION: [u8; 8] = [17, 34, 51, 68, 85, 102, 119, 136];

fn transactional_request(stream: &mut impl Read, packet_type: u8) -> Vec<u8> {
    let request = request(stream, packet_type);
    assert_eq!(request[10..18], TRANSACTION);
    request
}

fn transaction_batch(stream: &mut (impl Read + Write), sql: &str) {
    let request = batch_request(stream, sql);
    assert_eq!(request[10..18], TRANSACTION);
    respond(stream, &done(None));
}

// The peer emits valid TDS tokens for a fixed exchange. It has no SQL engine.
fn command_exchange(stream: &mut (impl Read + Write), prelogin_head: [u8; 8], version: u32) {
    let login_options = payload(stream, prelogin_head);
    respond(stream, &login_options);
    let login = request(stream, 0x10);
    assert_eq!(login[4..8], 0x08000000u32.to_le_bytes());
    assert!(contains(&login, &utf16("fixture")));
    assert!(contains(&login, &utf16("app")));

    let mut ack = vec![0xad, 10, 0, 1];
    ack.extend(version.to_be_bytes());
    ack.extend([0, 0, 0, 0, 0]);
    ack.extend(done(None));
    respond(stream, &ack);

    batch_request(stream, "EXEC sys.sp_reset_connection");
    respond(stream, &done(None));
    batch_request(stream, "BEGIN TRANSACTION");
    let mut began = vec![0xe3, 11, 0, 8, 8]; // ENVCHANGE, begin, new transaction descriptor
    began.extend(TRANSACTION);
    began.push(0);
    began.extend(done(None));
    respond(stream, &began);
    let insert = transactional_request(stream, 0x03);
    assert!(contains(
        &insert,
        &utf16("INSERT INTO fixture (label) VALUES (@P1)")
    ));
    assert!(contains(
        &insert,
        &utf16("SELECT CAST(SCOPE_IDENTITY() AS BIGINT) AS rf_generated_id")
    ));
    assert!(contains(&insert, &utf16("Zürich' --")));
    let mut generated = vec![0x81, 1, 0, 0, 0, 0, 0, 0, 0, 0x7f, 15];
    generated.extend(utf16("rf_generated_id"));
    generated.push(0xd1);
    generated.extend(123456789012345678i64.to_le_bytes());
    generated.extend(done(None));
    respond(stream, &generated);

    let select = transactional_request(stream, 0x03);
    assert!(contains(
        &select,
        &utf16("SELECT @P1 AS id, @P2 AS enabled")
    ));
    assert!(contains(&select, &123456789012345678i64.to_le_bytes()));
    let mut row = vec![0x81, 2, 0]; // COLMETADATA, two columns
    row.extend([0, 0, 0, 0, 0, 0, 0x7f, 2]); // BIGINT, two-character name
    row.extend(utf16("id"));
    row.extend([0, 0, 0, 0, 0, 0, 0x32, 7]); // BIT, seven-character name
    row.extend(utf16("enabled"));
    row.push(0xd1); // ROW
    row.extend(123456789012345678i64.to_le_bytes());
    row.push(1);
    row.extend(done(None));
    respond(stream, &row);

    transaction_batch(stream, "SAVE TRANSACTION rf_sp_");
    let update = transactional_request(stream, 0x03);
    assert!(contains(
        &update,
        &utf16("UPDATE fixture SET label = @P1 WHERE id = @P2")
    ));
    assert!(contains(&update, &utf16("Zürich' --")));
    respond(stream, &done(Some(1)));
    transaction_batch(stream, "ROLLBACK TRANSACTION rf_sp_");
    let delete = transactional_request(stream, 0x03);
    assert!(contains(
        &delete,
        &utf16("DELETE FROM fixture WHERE id = @P1")
    ));
    assert!(contains(&delete, &123456789012345678i64.to_le_bytes()));
    respond(stream, &done(Some(1)));
    transaction_batch(stream, "COMMIT TRANSACTION");
}

#[test]
fn sql_server_uses_native_tds_login_parameters_rows_and_savepoints() {
    for login_ack in [0x08000000, 0x74000004] {
        prelogin(
            aws_lc_rs::kx_group::MLKEM768,
            "127.0.0.1",
            true,
            true,
            Some(login_ack),
        );
    }
}
