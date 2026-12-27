use axum::{
    extract::State,
    http::{header, HeaderValue},
    response::Html,
    routing::get,
    Router,
};
use rf_vite::{ViteAssetMode, ViteConfig, ViteDevAssets, ViteError};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::Command,
};

const ENTRY: &str = "resources/breeze/app.js";

struct TemporaryProject(PathBuf);

impl TemporaryProject {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "RustForge Vite Zürich {} {}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir(&directory).unwrap();
        Self(directory)
    }
}

impl Drop for TemporaryProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn local_development_rejects_non_loopback_authorities_and_reserved_paths() {
    let app = "127.0.0.1:3800".parse().unwrap();
    let vite = "[::1]:5173".parse().unwrap();
    let dev = ViteDevAssets::new(app, vite).unwrap();
    for address in [
        "0.0.0.0:5173",
        "192.0.2.1:5173",
        "127.0.0.1:0",
        "[::1%3]:5173",
    ] {
        let address = address.parse().unwrap();
        assert!(ViteDevAssets::new(app, address).is_err());
        assert!(ViteDevAssets::new(address, vite).is_err());
    }
    for entry in [
        "https://elsewhere.test/app.js",
        "//elsewhere.test/app.js",
        "/resources/app.js",
        r"C:\Users\app.js",
        r"C:app.js",
        r"\\server\app.js",
        "../app.js",
        "resources/../app.js",
        "resources/%2e%2e/app.js",
        "resources//app.js",
        ".env.js",
        "resources/.config/app.js",
        "resources/app.js?x",
        "resources/app.js#x",
        "@fs/Users/app.js",
        "%40fs/Users/app.js",
        "node_modules/entry.js",
        "app.css",
    ] {
        assert!(dev.script(entry).is_err(), "{entry}");
    }
    assert_eq!(
        dev.script(r#"resources\Zürich & "entry".ts"#).unwrap(),
        concat!(
            r#"<script type="module" src="http://[::1]:5173/@vite/client"></script>"#,
            "\n",
            r#"<script type="module" src="http://[::1]:5173/resources/Z%C3%BCrich%20%26%20%22entry%22.ts"></script>"#,
        ),
    );
    assert_eq!(
        dev.link("resources/app.css").unwrap(),
        r#"<link rel="stylesheet" href="http://[::1]:5173/resources/app.css">"#,
    );
}

#[tokio::test]
async fn process_helper_requires_a_project_installation_and_loopback() {
    let project = TemporaryProject::new();
    assert!(matches!(
        ViteConfig::new(&project.0).dev_server().await,
        Err(ViteError::NotFound(_))
    ));
    assert!(matches!(
        ViteConfig::new(&project.0)
            .host("0.0.0.0")
            .dev_server()
            .await,
        Err(ViteError::DevServerError(_))
    ));
}

#[tokio::test]
async fn production_is_default_even_when_hot_files_are_present() {
    let project = TemporaryProject::new();
    let build = project.0.join("public/build");
    fs::create_dir_all(build.join(".vite")).await.unwrap();
    fs::create_dir_all(build.join("assets")).await.unwrap();
    fs::write(project.0.join("public/hot"), "http://elsewhere.test:5173")
        .await
        .unwrap();
    fs::write(build.join("hot"), "http://127.0.0.1:5173")
        .await
        .unwrap();
    let (head, assets) =
        {
            assert!(ViteAssetMode::default().load(&build, ENTRY).await.is_err());
            fs::write(
                build.join("assets/app-fingerprint.js"),
                "export const ok = true;",
            )
            .await
            .unwrap();
            fs::write(
            build.join(".vite/manifest.json"),
            r#"{"resources/breeze/app.js":{"file":"assets/app-fingerprint.js","isEntry":true}}"#,
        ).await.unwrap();
            ViteAssetMode::default().load(&build, ENTRY).await.unwrap()
        };
    assert_eq!(
        head,
        r#"<script type="module" src="/build/assets/app-fingerprint.js"></script>"#
    );
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, assets).await.unwrap() });
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket.write_all(
        b"GET /build/assets/app-fingerprint.js HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    ).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), socket.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.ends_with("export const ok = true;"));
    server.abort();
}

#[tokio::test]
#[ignore = "requires an existing local Vite installation, Node, Chrome, ChromeDriver, and Python 3"]
async fn local_vite_development_renders_and_hot_updates_in_chrome() {
    let vite = std::env::var_os("RF_VITE_LOCAL_CLI")
        .map(PathBuf::from)
        .expect("set RF_VITE_LOCAL_CLI to the local node_modules/vite/bin/vite.js")
        .canonicalize()
        .unwrap();
    let driver = std::env::var_os("RF_VITE_CHROMEDRIVER").expect("set RF_VITE_CHROMEDRIVER");
    let project = TemporaryProject::new();
    let entry = project.0.join(ENTRY);
    fs::create_dir_all(entry.parent().unwrap()).await.unwrap();
    fs::write(
        entry.parent().unwrap().join("app.css"),
        "main { color: rgb(17, 34, 51); }",
    )
    .await
    .unwrap();
    fs::write(
        &entry,
        r#"import './app.css';
document.querySelector('main').textContent = 'initial';
if (import.meta.hot) import.meta.hot.accept();
"#,
    )
    .await
    .unwrap();

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let backend = listener.local_addr().unwrap();
    let reserved = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let vite_address = reserved.local_addr().unwrap();
    let dev = ViteDevAssets::new(backend, vite_address).unwrap();
    let (head, assets) = ViteAssetMode::Development(dev)
        .load(project.0.join("absent-production-directory"), ENTRY)
        .await
        .unwrap();
    let policy = HeaderValue::from_str(&format!(
        "default-src 'none'; script-src {}; connect-src ws://{vite_address}; style-src 'unsafe-inline'",
        dev.origin(),
    )).unwrap();
    let app = Router::new().route("/", get(|State((head, policy)): State<(String, HeaderValue)>| async move {
        (
            [(header::CONTENT_SECURITY_POLICY, policy)],
            Html(format!("<!doctype html><html lang=\"en\"><head>{head}</head><body><main>loading</main></body></html>")),
        )
    })).with_state((head, policy)).merge(assets);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    fs::write(
        project.0.join("vite.config.mjs"),
        format!(
            r#"export default {{
            publicDir: false,
            server: {{ cors: {{ origin: "http://{backend}" }} }}
        }};"#
        ),
    )
    .await
    .unwrap();
    drop(reserved);
    let mut vite_process = Command::new("node")
        .arg(vite)
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &vite_address.port().to_string(),
            "--strictPort",
            "--configLoader",
            "native",
        ])
        .current_dir(&project.0)
        .kill_on_drop(true)
        .spawn()
        .expect("start local Vite");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            assert!(
                vite_process.try_wait().unwrap().is_none(),
                "Vite exited during startup"
            );
            if TcpStream::connect(vite_address).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("Vite failed to start");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/vite_browser.py");
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        Command::new(std::env::var_os("RF_VITE_PYTHON").unwrap_or_else(|| {
            if cfg!(windows) {
                "python".into()
            } else {
                "python3".into()
            }
        }))
        .arg(fixture)
        .arg(driver)
        .arg(format!("http://{backend}"))
        .arg(dev.origin())
        .arg(entry)
        .kill_on_drop(true)
        .output(),
    )
    .await
    .expect("browser workflow timed out")
    .expect("run browser fixture");
    vite_process.kill().await.unwrap();
    server.abort();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    print!("{}", String::from_utf8_lossy(&result.stdout));
}
