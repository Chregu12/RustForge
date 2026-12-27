use axum::{http::header, response::Html, routing::get, Router};
use rf_vite::ProductionAssets;
use serde_json::json;
use std::{path::PathBuf, time::Duration};

const NONCE: &str = "Zml4dHVyZS1jc3Atbm9uY2U=";
const APP: &str = "import { label } from \"./shared.js\";\ndocument.querySelector(\"#loaded\").textContent = label;\n";
const SHARED: &str = "export const label = \"ready\";\n";
const STYLE: &str = "#loaded { color: rgb(20, 40, 60); }\n";
const REJECTED: &str = "document.querySelector('#rejected').textContent = 'executed';\n";

struct BuildDirectory(PathBuf);

impl Drop for BuildDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[ignore = "requires Python and ChromeDriver or Playwright WebKit"]
async fn browser_enforces_manifest_integrity_with_request_csp_nonce() {
    let temp = BuildDirectory(
        std::env::temp_dir().join(format!("rf-vite-integrity-{}", std::process::id())),
    );
    std::fs::create_dir(&temp.0).unwrap();
    std::fs::create_dir(temp.0.join(".vite")).unwrap();
    std::fs::create_dir(temp.0.join("assets")).unwrap();
    std::fs::write(temp.0.join("assets/app.js"), APP).unwrap();
    std::fs::write(temp.0.join("assets/shared.js"), SHARED).unwrap();
    std::fs::write(temp.0.join("assets/app.css"), STYLE).unwrap();
    std::fs::write(temp.0.join("assets/rejected.js"), REJECTED).unwrap();
    std::fs::write(
        temp.0.join(".vite/manifest.json"),
        json!({
            "main": {
                "file": "assets/app.js", "isEntry": true,
                "imports": ["shared"], "css": ["assets/app.css"],
                "integrity": "sha384-dIU9hB2OKV48Q2eDBZ4N+yGr4RNWBiqrJdvaQfB54YZcSKzVRMjROrqypRc6YR2b"
            },
            "shared": {
                "file": "assets/shared.js",
                "integrity": "sha384-uHvLTxb4V4TXEDiNtqt1Crmf0fC49DWeoXGuJ3hB959N2bjMRshYFBaX0Tw3CdoO"
            },
            "style": {
                "file": "assets/app.css",
                "integrity": "sha384-HRS6hurpcnpxZeZu8GErcDLblUQVeAjeCcOHM/I25ylKZ0DT74r+ZHuPBEEcl8bG"
            },
            "bad": {
                "file": "assets/rejected.js", "isEntry": true,
                "integrity": "sha384-SwN9B7yqiH+/8wPORX0B0e7G42PNgMOwSmP9B7weBTwRTQ24NeZkwRIjEZcfz9kp"
            }
        })
        .to_string(),
    )
    .unwrap();
    let assets = ProductionAssets::load(&temp.0, "main").await.unwrap();
    let rejected = ProductionAssets::load(&temp.0, "bad").await.unwrap();
    let page = format!(
        r##"<!doctype html><meta charset="utf-8">
<script nonce="{NONCE}">
let integrityRejected = false;
document.addEventListener("error", (event) => {{
  if (event.target.src?.endsWith("/rejected.js")) integrityRejected = true;
}}, true);
window.addEventListener("load", () => {{
  const source = document.querySelector("#loaded");
  const preload = document.querySelector('link[rel="modulepreload"]');
  document.querySelector("#result").textContent =
    source.textContent === "ready" &&
    getComputedStyle(source).color === "rgb(20, 40, 60)" &&
    preload.href.endsWith("/shared.js") && preload.integrity.startsWith("sha384-") &&
    integrityRejected && document.querySelector("#rejected").textContent === "waiting"
      ? "passed" : "failed: asset rendering or browser policy";
}});
</script>
{}{bad}
<p id="loaded">waiting</p><p id="rejected">waiting</p><p id="result">waiting</p>"##,
        assets.tags_with_nonce(NONCE).unwrap(),
        bad = rejected.tags_with_nonce(NONCE).unwrap(),
    );
    let site = Router::new()
        .route(
            "/",
            get(move || async move {
                (
                    [(
                        header::CONTENT_SECURITY_POLICY,
                        format!("default-src 'none'; script-src 'nonce-{NONCE}' 'strict-dynamic'; style-src 'self'"),
                    )],
                    Html(page),
                )
            }),
        )
        .merge(assets.router());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });
    let driver = std::env::var_os("RF_REACTIVE_CHROMEDRIVER").unwrap_or_default();
    let python = std::env::var_os("RF_REACTIVE_PYTHON").unwrap_or_else(|| {
        if cfg!(windows) {
            "python".into()
        } else {
            "python3".into()
        }
    });
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/rf-view/tests/fixtures/reactive_browser.py");
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(python)
            .arg(script)
            .arg(driver)
            .arg(origin)
            .kill_on_drop(true)
            .output(),
    )
    .await;
    task.abort();
    let result = result.unwrap().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
