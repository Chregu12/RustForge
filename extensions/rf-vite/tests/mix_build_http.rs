use rf_vite::MixAssets;
use std::{fs, path::PathBuf, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[ignore = "requires Node.js and a local Laravel Mix 6 installation"]
async fn real_mix_production_build_serves_versioned_assets() {
    let installation =
        PathBuf::from(std::env::var_os("RF_MIX_INSTALL").expect("set RF_MIX_INSTALL"))
            .canonicalize()
            .unwrap();
    let root = Scratch(std::env::temp_dir().join(format!("rf mix build {}", std::process::id())));
    fs::create_dir(&root.0).unwrap();
    fs::write(
        root.0.join("source.js"),
        "console.log('mix-production-fixture');",
    )
    .unwrap();
    fs::write(root.0.join("style.css"), "body{color:#123456}").unwrap();
    fs::write(root.0.join("webpack.mix.js"), format!(
        "const mix = require({}); mix.disableNotifications(); mix.webpackConfig({{resolveLoader: {{ modules: [{}] }}}}).setPublicPath('public').js('source.js','js/app.js').styles(['style.css'],'public/css/app.css').version();",
        serde_json::to_string(&installation).unwrap(),
        serde_json::to_string(installation.parent().unwrap()).unwrap(),
    )).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let search = std::env::join_paths(
        std::iter::once(installation.parent().unwrap().join(".bin"))
            .chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let mut command = tokio::process::Command::new("node");
    let output = tokio::time::timeout(
        Duration::from_secs(45),
        command
            .arg(installation.join("bin/cli.js"))
            .arg("--production")
            .current_dir(&root.0)
            .env("NO_COLOR", "1")
            .env("PATH", search)
            .env("NODE_PATH", installation.parent().unwrap())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}
{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let assets = MixAssets::load(root.0.join("public")).await.unwrap();
    assert_eq!(assets.version().len(), 64);
    let js = assets.url("js/app.js").unwrap();
    let css = assets.url("/css/app.css").unwrap();
    assert!(assets.url("mix-manifest.json").is_none());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let app = assets.router();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for (path, content) in [
        (js.as_str(), "mix-production-fixture"),
        (css.as_str(), "#123456"),
    ] {
        let response = request(addr, path).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(
            response.contains("immutable") && response.contains(content),
            "{response}"
        );
    }
    for path in [
        "/mix/js/app.js?id=bad",
        "/mix/js/app.js",
        "/mix/mix-manifest.json",
    ] {
        assert!(request(addr, path).await.starts_with("HTTP/1.1 404"));
    }
    server.abort();
}

async fn request(addr: std::net::SocketAddr, path: &str) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    })
    .await
    .unwrap()
}
