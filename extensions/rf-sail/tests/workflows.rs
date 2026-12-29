use std::{
    path::{Path, PathBuf},
    process::Command,
};

fn sail_command() -> Command {
    Command::new(
        std::env::var_os("RF_SAIL_TEST_BIN")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_rf-sail").into()),
    )
}

struct Project(tempfile::TempDir);
impl Project {
    fn create() -> Self {
        Self(
            tempfile::Builder::new()
                .prefix("rf-sail-")
                .tempdir()
                .unwrap(),
        )
    }
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn write(&self, name: &str, value: &str) {
        std::fs::write(self.path().join(name), value).unwrap();
    }
    fn command(&self, name: &str) -> Command {
        let mut command = sail_command();
        command.arg("--config").arg(self.path().join(name));
        command
    }
}

#[test]
fn vagrant_generator_keeps_provisioning_project_scoped_and_refuses_replacing_custom_file() {
    let project = Project::create();
    project.write("provision.sh", "#!/bin/sh\nmkdir -p /workspace/runtime\n");
    project.write(
        "Sail.vm.toml",
        r#"
box_name = "debian/bookworm64"
memory = 2048
cpus = 2
provision = "provision.sh"
[[forwards]]
host = 8090
guest = 8080
"#,
    );
    let generate = || {
        sail_command()
            .args(["vm", "--file"])
            .arg(project.path().join("Sail.vm.toml"))
            .arg("generate")
            .output()
            .unwrap()
    };
    assert!(generate().status.success());
    let generated = std::fs::read_to_string(project.path().join("Vagrantfile")).unwrap();
    assert!(generated.contains("host_ip: \"127.0.0.1\""));
    let vm: serde_json::Value =
        serde_json::from_slice(&std::fs::read(project.path().join("Sail.vm.json")).unwrap())
            .unwrap();
    assert_eq!(vm["provision"], "provision.sh");
    assert_eq!(vm["forwards"][0]["guest"], 8080);
    project.write("Vagrantfile", "custom\n");
    assert!(!generate().status.success());
    assert_eq!(
        std::fs::read_to_string(project.path().join("Vagrantfile")).unwrap(),
        "custom\n"
    );
}

#[tokio::test]
async fn loopback_router_selects_domain_and_preserves_method_query_and_body() {
    use axum::{extract::Request, routing::any, Router};
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    let application = Router::new().fallback(any(|request: Request| async move {
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, 1024).await.unwrap();
        format!(
            "{} {} {}",
            parts.method,
            parts.uri,
            String::from_utf8_lossy(&body)
        )
    }));
    let app = tokio::spawn(async { axum::serve(upstream, application).await.unwrap() });
    let router = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = router.local_addr().unwrap();
    let proxy = tokio::spawn(rf_sail::router::serve_listener(
        router,
        [("app.localhost".into(), upstream_port)].into(),
    ));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let result = client
        .post(format!("http://{address}/hello?q=Z%C3%BCrich"))
        .header("host", "app.localhost")
        .body("payload")
        .send()
        .await
        .unwrap();
    assert_eq!(
        result.text().await.unwrap(),
        "POST /hello?q=Z%C3%BCrich payload"
    );
    let result = client
        .get(format!("http://{address}/"))
        .header("host", "example.test")
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), 404);
    proxy.abort();
    app.abort();
}

fn bounded_command(command: &mut Command, seconds: u64) -> std::io::Result<std::process::Output> {
    let mut command =
        tokio::process::Command::from(std::mem::replace(command, Command::new("unused")));
    command.kill_on_drop(true);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(seconds), command.output())
                .await
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "fixture command timed out")
                })?
        })
}

#[test]
#[ignore = "requires the Docker Compose CLI, but no Docker engine"]
fn generated_compose_passes_docker_compose_config_validation() {
    let project = Project::create();
    project.write(
        "Sail.toml",
        "app_name = \"notes\"\nservices = [\"postgres\", \"redis\"]\n",
    );
    let generated = bounded_command(project.command("Sail.toml").arg("generate"), 10).unwrap();
    assert!(generated.status.success());
    let result = bounded_command(
        Command::new("docker")
            .current_dir(project.path())
            .args(["compose", "config", "--quiet"]),
        10,
    )
    .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
#[ignore = "requires an isolated Docker engine with Compose and the staging Nginx image"]
fn generated_compose_runs_an_application_and_executes_literal_arguments() {
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = bounded_command(
                sail_command()
                    .arg("--config")
                    .arg(&self.0)
                    .args(["down", "--volumes"]),
                30,
            );
            // The image tag derives exclusively from this unique test project.
            if let Some(project) = self
                .0
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
            {
                let _ = bounded_command(
                    Command::new("docker").args(["image", "rm", &format!("{project}-app:latest")]),
                    20,
                );
            }
        }
    }
    let project = Project::create();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let image = std::env::var("RF_SAIL_TEST_IMAGE").unwrap_or_else(|_| "nginx:1.29.7-alpine@sha256:e7257f1ef28ba17cf7c248cb8ccf6f0c6e0228ab9c315c152f9c203cd34cf6d1".into());
    assert!(image
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b".-_:@/".contains(&byte)));
    project.write(
        "Sail.toml",
        &format!("app_name = \"app\"\napp_port = {port}\nservices = []\n"),
    );
    let rootfs_name = format!(
        "{}-rootfs",
        project.path().file_name().unwrap().to_str().unwrap()
    );
    let created = bounded_command(
        Command::new("docker").args([
            "create",
            "--pull=never",
            "--name",
            &rootfs_name,
            &image,
            "true",
        ]),
        10,
    )
    .unwrap();
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let container = String::from_utf8(created.stdout).unwrap();
    let container = container.trim();
    let exported = bounded_command(
        Command::new("docker")
            .arg("export")
            .arg(container)
            .arg("--output")
            .arg(project.path().join("rootfs.tar")),
        20,
    );
    let removed = bounded_command(Command::new("docker").args(["rm", container]), 8).unwrap();
    let exported = exported.unwrap();
    assert!(removed.status.success());
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    // Use an actual server from a locally available Linux image. Alpine's
    // minimal BusyBox build omits the standalone httpd applet.
    project.write(
        "Dockerfile",
        r#"FROM scratch AS development
ADD rootfs.tar /
CMD ["/usr/sbin/nginx","-c","/app/nginx.conf","-g","daemon off;"]
"#,
    );
    project.write("nginx.conf", &format!("worker_processes 1;\nevents {{ worker_connections 128; }}\nhttp {{ server {{ listen {port}; root /app; location / {{ index index.html; }} }} }}\n"));
    project.write("index.html", "sail-compose-live");
    let run = |args: &[&str]| {
        bounded_command(
            project
                .command("Sail.toml")
                .env("COMPOSE_BAKE", "false")
                .args(args),
            60,
        )
        .unwrap()
    };
    let assert_ok = |output: std::process::Output| {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    assert_ok(run(&["generate"]));
    assert!(project.path().join("docker-compose.yml").exists());
    let _cleanup = Cleanup(project.path().join("Sail.toml"));
    assert_ok(run(&["up", "--build"]));
    assert!(assert_ok(run(&["ps"])).contains("app"));
    let literal = "one 'argument' $() *";
    let output = assert_ok(run(&["exec", "app", "printf", "%s", literal]));
    assert_eq!(output, literal);
    let body = assert_ok(run(&[
        "exec",
        "app",
        "wget",
        "-T3",
        "-qO-",
        &format!("http://127.0.0.1:{port}"),
    ]));
    assert_eq!(body, "sail-compose-live");
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    use std::io::{Read, Write};
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(8)))
        .unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(response.ends_with(body.as_str()));
}

#[test]
fn vagrant_operations_require_explicit_external_transport_consent() {
    let project = Project::create();
    for action in ["up", "ssh", "provision", "status", "halt", "destroy"] {
        let output = project
            .command("unused")
            .current_dir(project.path())
            .args(["vm", action])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("--allow-external-transport"));
    }
}

#[tokio::test]
async fn local_domain_cli_persists_links_and_diagnoses_real_application_ports() {
    let project = Project::create();
    let app = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = app.local_addr().unwrap().port().to_string();
    let route = |arguments: &[&str]| {
        project
            .command("unused")
            .current_dir(project.path())
            .arg("route")
            .args(arguments)
            .output()
            .unwrap()
    };
    assert!(route(&["link", "Draft", &port]).status.success());
    assert!(!route(&["link", "draft.localhost", &port]).status.success());
    assert!(!route(&["link", "example.org", &port]).status.success());
    let doctor = route(&["doctor"]);
    assert!(doctor.status.success());
    let output = String::from_utf8_lossy(&doctor.stdout);
    assert!(output.contains("draft.localhost"));
    assert!(output.contains("TCP ready"));
    drop(app);
    assert!(!route(&["doctor"]).status.success());
    assert!(route(&["unlink", "draft"]).status.success());
    assert!(!String::from_utf8_lossy(&route(&["links"]).stdout).contains("draft.localhost"));
}

#[tokio::test]
async fn secure_route_serves_application_via_pure_mlkem768() {
    use axum::{extract::Request, routing::get, Router};
    let project = Project::create();
    let generated = rcgen::generate_simple_self_signed(vec!["app.localhost".to_owned()]).unwrap();
    let cert = generated.cert.pem();
    project.write("cert.pem", &cert);
    project.write("key.pem", &generated.signing_key.serialize_pem());
    let route = |args: &[&str]| {
        project
            .command("unused")
            .current_dir(project.path())
            .arg("route")
            .args(args)
            .output()
            .unwrap()
    };

    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = upstream.local_addr().unwrap().port();
    assert!(route(&["link", "app", &port.to_string()]).status.success());
    assert!(route(&["secure", "cert.pem", "key.pem"]).status.success());
    assert!(String::from_utf8_lossy(&route(&["links"]).stdout).contains("https://app.localhost"));
    assert!(route(&["unsecure"]).status.success());
    assert!(String::from_utf8_lossy(&route(&["links"]).stdout).contains("http://app.localhost"));
    let app = tokio::spawn(async move {
        axum::serve(
            upstream,
            Router::new().route(
                "/",
                get(|request: Request| async move {
                    let headers = request.headers();
                    assert_eq!(headers["x-forwarded-proto"], "https");
                    assert!(!headers.contains_key("x-forwarded-port"));
                    assert!(headers["x-forwarded-host"]
                        .to_str()
                        .unwrap()
                        .starts_with("app.localhost:"));
                    "secured application"
                }),
            ),
        )
        .await
        .unwrap();
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let chain = project.path().join("cert.pem");
    let key = project.path().join("key.pem");
    let proxy = tokio::spawn(async move {
        rf_sail::router::serve_https_listener(
            listener,
            [("app.localhost".into(), port)].into(),
            &chain,
            &key,
        )
        .await
        .unwrap();
    });
    let url = format!("https://app.localhost:{}/", address.port());
    let roots = rf_tls::roots_from_pem(cert.as_bytes()).unwrap();
    let client = rf_tls::http_client_builder_with_roots(roots.clone())
        .unwrap()
        .no_proxy()
        .resolve("app.localhost", address)
        .build()
        .unwrap();
    let response = client
        .get(&url)
        .header("x-forwarded-proto", "http")
        .header("x-forwarded-port", "1234")
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), "secured application");

    let wrong_group =
        rf_tls::client_config(rf_tls::TlsKeyExchange::PureMlKem1024, roots.clone()).unwrap();
    let other = reqwest::Client::builder()
        .use_preconfigured_tls(wrong_group)
        .timeout(std::time::Duration::from_secs(5))
        .no_proxy()
        .resolve("app.localhost", address)
        .build()
        .unwrap();
    assert!(other.get(&url).send().await.is_err());

    use rf_tls::rustls::{crypto::aws_lc_rs::kx_group, version::TLS13, ClientConfig};
    for group in [kx_group::X25519, kx_group::X25519MLKEM768] {
        let mut crypto = rf_tls::pure_crypto_provider(rf_tls::TlsKeyExchange::PureMlKem768);
        crypto.kx_groups = vec![group];
        let incompatible = ClientConfig::builder_with_provider(std::sync::Arc::new(crypto))
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_root_certificates(roots.clone())
            .with_no_client_auth();
        let client = reqwest::Client::builder()
            .use_preconfigured_tls(incompatible)
            .timeout(std::time::Duration::from_secs(5))
            .no_proxy()
            .resolve("app.localhost", address)
            .build()
            .unwrap();
        assert!(
            client.get(&url).send().await.is_err(),
            "accepted {:?}",
            group.name()
        );
    }
    proxy.abort();
    app.abort();
}

#[test]
fn compose_rejects_a_remote_daemon_before_starting_the_tool() {
    let project = Project::create();
    project.write("Sail.toml", r#"app_name = "fixture""#);
    let result = project
        .command("Sail.toml")
        .current_dir(project.path())
        .env("DOCKER_HOST", "tcp://example.invalid:2375")
        .arg("ps")
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("local socket or named pipe"));
}

#[cfg(unix)]
#[test]
fn consent_passes_only_the_scoped_command_to_a_vagrant_fixture() {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::create();
    project.write("provision.sh", "#!/bin/sh\n:");
    project.write(
        "Sail.vm.toml",
        "box_name = 'fixture'\nmemory = 512\ncpus = 1\nprovision = 'provision.sh'\n",
    );
    project.write(
        "vagrant",
        "#!/bin/sh\n[ \"$VAGRANT_CWD\" = \"$PWD\" ] || exit 2\n[ \"$VAGRANT_VAGRANTFILE\" = Vagrantfile ] || exit 3\nprintf '%s' \"$1\"\n",
    );
    std::fs::set_permissions(
        project.path().join("vagrant"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let run = |args: &[&str]| {
        project
            .command("unused")
            .current_dir(project.path())
            .env("PATH", project.path())
            .arg("vm")
            .args(args)
            .output()
            .unwrap()
    };
    assert!(run(&["generate"]).status.success());
    let blocked = run(&["status"]);
    assert!(!blocked.status.success());
    assert!(blocked.stdout.is_empty());
    let allowed = run(&["status", "--allow-external-transport"]);
    assert!(
        allowed.status.success(),
        "{}",
        String::from_utf8_lossy(&allowed.stderr)
    );
    assert_eq!(allowed.stdout, b"status");
}

#[test]
#[ignore = "requires a local Docker engine and RF_SAIL_PREBUILT_NGINX_ID"]
fn compose_controller_uses_an_isolated_prebuilt_image_without_external_network() {
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = bounded_command(
                sail_command()
                    .env("DOCKER_HOST", "unix:///var/run/docker.sock")
                    .env_remove("COMPOSE_PROJECT_NAME")
                    .env_remove("COMPOSE_ENV_FILES")
                    .arg("--config")
                    .arg(&self.0)
                    .arg("down"),
                20,
            );
        }
    }

    let image = std::env::var("RF_SAIL_PREBUILT_NGINX_ID").expect("set a cached Nginx image ID");
    assert!(image
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())));
    let project = Project::create();
    let name = project
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    project.write("Sail.toml", "app_name = \"app\"\nservices = []\n");
    project.write(
        "docker-compose.yml",
        &format!(
            r#"
name: {name}
services:
  app:
    image: "{image}"
    pull_policy: never
    network_mode: none
"#
        ),
    );
    let _cleanup = Cleanup(project.path().join("Sail.toml"));
    let command = |args: &[&str]| {
        bounded_command(
            project
                .command("Sail.toml")
                .env("DOCKER_HOST", "unix:///var/run/docker.sock")
                .env_remove("COMPOSE_PROJECT_NAME")
                .env_remove("COMPOSE_ENV_FILES")
                .args(args),
            25,
        )
        .unwrap()
    };
    let run = |args: &[&str]| {
        let output = command(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    run(&["up"]);
    let container = format!("{name}-app-1");
    assert!(run(&["ps"]).contains(&container));
    let literal = "one 'argument' $() *";
    assert_eq!(run(&["exec", "app", "printf", "%s", literal]), literal);

    let site = || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        loop {
            let output = command(&["exec", "app", "wget", "-T1", "-qO-", "http://127.0.0.1/"]);
            if output.status.success() {
                break String::from_utf8(output.stdout).unwrap();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "isolated app never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    assert!(site().contains("Welcome to nginx!"));
    run(&["restart"]);
    assert!(site().contains("Welcome to nginx!"));
    assert!(run(&["logs", "app"]).contains("GET / HTTP/1.1"));
    run(&["down"]);
    assert!(!run(&["ps"]).contains(&container));
}

#[tokio::test]
async fn proxy_streams_upload_and_response_before_completion() {
    use axum::{
        body::{Body, Bytes},
        extract::Request,
        routing::any,
        Router,
    };
    use futures::{stream, StreamExt};
    use std::{convert::Infallible, sync::Arc, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Notify,
    };
    let first_upload = Arc::new(Notify::new());
    let release_download = Arc::new(Notify::new());
    let application = Router::new().fallback(any({
        let first_upload = first_upload.clone();
        let release_download = release_download.clone();
        move |request: Request| {
            let first_upload = first_upload.clone();
            let release_download = release_download.clone();
            async move {
                let mut input = request.into_body().into_data_stream();
                let first = input.next().await.unwrap().unwrap();
                assert_eq!(&first[..], b"one");
                first_upload.notify_one();
                let mut tail_bytes = 0;
                while let Some(chunk) = input.next().await {
                    tail_bytes += chunk.unwrap().len();
                }
                assert_eq!(tail_bytes, 9 * 1024 * 1024);
                let slab = Bytes::from(vec![b'x'; 128 * 1024]);
                Body::from_stream(
                    stream::once(async {
                        Ok::<_, Infallible>(Bytes::from_static(b"first-event\n"))
                    })
                    .chain(stream::once(async move {
                        release_download.notified().await;
                        Ok::<_, Infallible>(Bytes::from_static(b"last-event\n"))
                    }))
                    .chain(stream::iter(std::iter::repeat_n(Ok(slab), 72))),
                )
            }
        }
    }));
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = upstream.local_addr().unwrap().port();
    let app = tokio::spawn(async { axum::serve(upstream, application).await.unwrap() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let proxy = tokio::spawn(rf_sail::router::serve_listener(
        listener,
        [("stream.localhost".into(), port)].into(),
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        socket.write_all(b"POST /upload HTTP/1.1\r\nHost: stream.localhost\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\none\r\n").await.unwrap();
        first_upload.notified().await;
        let slab = vec![b'y'; 128 * 1024];
        for _ in 0..72 {
            socket.write_all(b"20000\r\n").await.unwrap();
            socket.write_all(&slab).await.unwrap();
            socket.write_all(b"\r\n").await.unwrap();
        }
        socket.write_all(b"0\r\n\r\n").await.unwrap();
        let mut bytes = Vec::new();
        while !bytes.windows(b"first-event".len()).any(|chunk| chunk == b"first-event") {
            assert_ne!(socket.read_buf(&mut bytes).await.unwrap(), 0);
        }
        release_download.notify_one();
        socket.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes.iter().filter(|&&byte| byte == b'x').count(), 9 * 1024 * 1024);
        assert!(bytes.windows(b"last-event".len()).any(|chunk| chunk == b"last-event"));
    }).await.unwrap();
    proxy.abort();
    app.abort();
}

#[tokio::test]
async fn websocket_proxy_echoes_frames_over_http_and_pure_mlkem_https() {
    use axum::{
        extract::ws::{Message, WebSocketUpgrade},
        routing::get,
        Router,
    };
    use std::{sync::Arc, time::Duration};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

    async fn roundtrip(mut socket: impl AsyncRead + AsyncWrite + Unpin) {
        use tokio_tungstenite::tungstenite::handshake::{client::generate_key, derive_accept_key};
        let nonce = generate_key();
        let expected = derive_accept_key(nonce.as_bytes()).to_ascii_lowercase();
        let request = format!("GET /ws HTTP/1.1\r\nHost: ws.localhost\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {nonce}\r\nSec-WebSocket-Protocol: sail-test\r\n\r\n");
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut headers = Vec::new();
        loop {
            headers.push(socket.read_u8().await.unwrap());
            if headers.ends_with(b"\r\n\r\n") {
                break;
            }
            assert!(headers.len() < 4096);
        }
        let headers = String::from_utf8(headers).unwrap().to_ascii_lowercase();
        assert!(headers.starts_with("http/1.1 101"), "{headers}");
        assert!(headers.contains(&format!("sec-websocket-accept: {expected}")));
        assert!(headers.contains("sec-websocket-protocol: sail-test"));
        let mask = [1, 2, 3, 4];
        let mut frame = vec![0x81, 0x84];
        frame.extend_from_slice(&mask);
        frame.extend(b"sail".iter().zip(mask).map(|(byte, key)| byte ^ key));
        socket.write_all(&frame).await.unwrap();
        let mut received = [0; 6];
        socket.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"\x81\x04sail");
    }

    let application = Router::new().route(
        "/ws",
        get(|ws: WebSocketUpgrade| async {
            ws.protocols(["sail-test"])
                .on_upgrade(|mut socket| async move {
                    if let Some(Ok(Message::Text(text))) = socket.recv().await {
                        socket.send(Message::Text(text)).await.unwrap();
                    }
                })
        }),
    );
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = upstream.local_addr().unwrap().port();
    let app = tokio::spawn(async { axum::serve(upstream, application).await.unwrap() });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let proxy = tokio::spawn(rf_sail::router::serve_listener(
        listener,
        [("ws.localhost".into(), port)].into(),
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        roundtrip(tokio::net::TcpStream::connect(address).await.unwrap()).await;
    })
    .await
    .unwrap();
    proxy.abort();

    let project = Project::create();
    let generated = rcgen::generate_simple_self_signed(vec!["ws.localhost".to_owned()]).unwrap();
    let cert = generated.cert.pem();
    project.write("cert.pem", &cert);
    project.write("key.pem", &generated.signing_key.serialize_pem());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let chain = project.path().join("cert.pem");
    let key = project.path().join("key.pem");
    let proxy = tokio::spawn(async move {
        rf_sail::router::serve_https_listener(
            listener,
            [("ws.localhost".into(), port)].into(),
            &chain,
            &key,
        )
        .await
        .unwrap();
    });
    let roots = rf_tls::roots_from_pem(cert.as_bytes()).unwrap();
    let mut config = rf_tls::client_config(rf_tls::TlsKeyExchange::PureMlKem768, roots).unwrap();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config));
    tokio::time::timeout(Duration::from_secs(5), async {
        let stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let stream = tls
            .connect("ws.localhost".try_into().unwrap(), stream)
            .await
            .unwrap();
        roundtrip(stream).await;
    })
    .await
    .unwrap();
    proxy.abort();
    app.abort();
}

#[test]
fn background_route_owns_its_instance_and_stops_when_config_is_removed() {
    use std::{
        io::{Read, Write},
        net::{SocketAddr, TcpListener, TcpStream},
        time::Duration,
    };
    let project = Project::create();
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    project.write("Sail.routes.toml", "port = 0\n");
    let route = |args: &[&str]| {
        let mut command = project.command("unused");
        command.current_dir(project.path()).arg("route").args(args);
        bounded_command(&mut command, 12).unwrap()
    };
    let output = route(&[
        "proxy",
        "fixture.test",
        &format!("http://127.0.0.1:{upstream_port}"),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!route(&["proxy", "external", "http://192.0.2.10:8080"])
        .status
        .success());

    struct StopOnDrop<'a>(&'a Path);
    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            let _ = bounded_command(
                sail_command().current_dir(self.0).args(["route", "stop"]),
                12,
            );
        }
    }
    let _cleanup = StopOnDrop(project.path());

    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| route(&["start"]));
        let second = scope.spawn(|| route(&["start"]));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_ne!(
        first.status.success(),
        second.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&first.stderr),
        String::from_utf8_lossy(&second.stderr),
    );
    let started = if first.status.success() {
        first
    } else {
        second
    };
    let address: SocketAddr = format!(
        "127.0.0.1:{}",
        String::from_utf8_lossy(&started.stdout)
            .trim()
            .rsplit_once(':')
            .unwrap()
            .1
    )
    .parse()
    .unwrap();
    assert!(!route(&["start"]).status.success());
    let status = route(&["status"]);
    assert!(String::from_utf8_lossy(&status.stdout)
        .contains(&format!("running at http://localhost:{}", address.port())));

    let server = std::thread::spawn(move || {
        let (mut socket, _) = upstream.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut buffer = [0; 1024];
        let _ = socket.read(&mut buffer).unwrap();
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\nConnection: close\r\n\r\nbackground active").unwrap();
    });
    let mut client = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: fixture.test\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with("background active"));
    server.join().unwrap();

    std::fs::remove_file(project.path().join("Sail.routes.toml")).unwrap();
    let stopped = route(&["stop"]);
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(String::from_utf8_lossy(&route(&["status"]).stdout).contains("stopped"));
    assert!(TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_err());
}

#[test]
fn guest_provisioning_requires_explicit_consent() {
    let output = sail_command()
        .args(["vm", "guest-provision"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--allow-guest-provision"));
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn native_vm_requires_explicit_safe_project_snapshot() {
    let project = Project(tempfile::tempdir_in("/tmp").unwrap());
    project.write("Sail.vm.toml", "box_name = \"local\"\n");
    project.write("service.sh", "exit 1\n");
    let outside = Project::create();
    outside.write("secret", "fixture\n");
    std::os::unix::fs::symlink(outside.path().join("secret"), project.path().join("linked"))
        .unwrap();
    project.write(".env", "fixture=private\n");
    let test_binary = std::env::current_exe().unwrap();
    let settings = serde_json::json!({
        "qemu": test_binary, "mke2fs": test_binary,
        "kernel": null, "rootfs": null, "guest_sail": null,
        "service": "service.sh", "guest_port": 8000
    });
    project.write("settings.json", &settings.to_string());
    let prepare = |args: &[&str]| {
        sail_command()
            .arg("vm")
            .arg("--file")
            .arg(project.path().join("Sail.vm.toml"))
            .args(["native", "--state"])
            .arg(project.path().join("r"))
            .args(["prepare", "--settings"])
            .arg(project.path().join("settings.json"))
            .args(args)
            .output()
            .unwrap()
    };
    let refused = prepare(&[]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--allow-project-import"));
    for (path, message) in [
        ("../secret", "unsafe project path"),
        ("linked", "not a directory or regular file"),
        (".env", "unsafe project path"),
    ] {
        let rejected = prepare(&[
            "--allow-project-import",
            "--include",
            "service.sh",
            "--include",
            path,
        ]);
        assert!(!rejected.status.success());
        let stderr = String::from_utf8_lossy(&rejected.stderr);
        assert!(stderr.contains(message), "{path}: {stderr}");
        assert!(!project.path().join("r/vm.json").exists());
    }
}
