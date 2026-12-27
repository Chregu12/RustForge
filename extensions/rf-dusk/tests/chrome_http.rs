use rf_dusk::{Browser, BrowserConfig, BrowserType, Cookie, DuskError, DuskResult};
use serde_json::json;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
};

const FORM: &str = r#"<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>RustForge form</title></head>
<body>
<button id="open-menu" onclick="setTimeout(() => { document.querySelector('#menu').hidden = false }, 200)">Open</button>
<ul id="menu" hidden><li><button data-value="owner's option" onclick="document.querySelector('#menu').hidden = true">Choose</button></li></ul>
<form action="/done">
    <label>Project <input id="project" name="project" value="Initial"></label>
    <label><input id="remember" name="remember" type="checkbox"> Remember</label>
    <label>Environment <select id="environment" name="environment">
        <option value="test">Test</option><option value="release">Release</option>
    </select></label>
    <input id="attachment" type="file"><span hidden>Hidden fixture</span>
    <button id="submit">Save</button>
</form>
</body></html>"#;

const SAVED: &str = r#"<!doctype html><html lang="en">
<head><meta charset="utf-8"><title>Project saved</title></head>
<body><main id="saved" data-label="project's result">RustForge saved</main></body></html>"#;

async fn serve(mut connection: TcpStream) -> std::io::Result<()> {
    let mut request = [0; 4096];
    let mut bytes_read = 0;
    while bytes_read < request.len() {
        let read = connection.read(&mut request[bytes_read..]).await?;
        if read == 0 {
            return Ok(());
        }
        bytes_read += read;
        if request[..bytes_read]
            .windows(4)
            .any(|bytes| bytes == b"\r\n\r\n")
        {
            break;
        }
    }
    let Some(header_end) = request[..bytes_read]
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .map(|position| position + 4)
    else {
        return Ok(());
    };
    let headers = String::from_utf8_lossy(&request[..header_end]);
    let target = headers
        .split_ascii_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    if content_length > request.len() - header_end {
        return Ok(());
    }
    if bytes_read < header_end + content_length {
        connection
            .read_exact(&mut request[bytes_read..header_end + content_length])
            .await?;
    }
    let uploaded = request[header_end..header_end + content_length]
        .windows(b"synthetic upload".len())
        .any(|bytes| bytes == b"synthetic upload");
    let (status, body) = match target.as_str() {
        "/" => ("200 OK", FORM),
        "/done?project=RustForge&environment=release" => ("200 OK", SAVED),
        "/upload" if uploaded => ("200 OK", "fixture received"),
        _ => ("404 Not Found", "Not found"),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    connection.write_all(response.as_bytes()).await?;
    connection.shutdown().await
}

#[tokio::test]
#[ignore = "requires a separately provisioned ChromeDriver and Chrome"]
async fn headless_chrome_submits_form_and_captures_screenshot() -> DuskResult<()> {
    let driver_url = std::env::var("RUSTFORGE_WEBDRIVER_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:9515".to_owned());
    browser_workflow(driver_url, BrowserType::Chrome).await
}

#[tokio::test]
#[ignore = "requires a separately provisioned GeckoDriver and Firefox"]
async fn headless_firefox_submits_form_and_captures_screenshot() -> DuskResult<()> {
    let driver_url =
        std::env::var("RUSTFORGE_GECKODRIVER_URL").expect("set RUSTFORGE_GECKODRIVER_URL");
    browser_workflow(driver_url, BrowserType::Firefox).await
}

async fn browser_workflow(driver_url: String, kind: BrowserType) -> DuskResult<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        while let Ok((connection, _)) = listener.accept().await {
            tokio::spawn(serve(connection));
        }
    });

    let screenshots = tempfile::tempdir()?;
    let config = BrowserConfig::new()
        .browser_type(kind)
        .webdriver_url(driver_url)
        .base_url(base_url)
        .timeout(Duration::from_secs(5))
        .window_size(1000, 800)
        .screenshot_dir(screenshots.path().to_string_lossy());
    let proxy = TcpSocket::new_v4()?;
    proxy.bind((std::net::Ipv4Addr::LOCALHOST, 0).into())?;
    let options = if kind == BrowserType::Firefox {
        json!({"prefs": {
            "network.proxy.type": 1,
            "network.proxy.http": "127.0.0.1",
            "network.proxy.http_port": proxy.local_addr()?.port(),
            "network.proxy.ssl": "127.0.0.1",
            "network.proxy.ssl_port": proxy.local_addr()?.port(),
            "network.proxy.no_proxies_on": "127.0.0.1",
            "network.trr.mode": 5
        }})
    } else {
        json!({"args": [
            "--headless", "--window-size=1000,800", "--disable-dev-shm-usage",
            "--no-first-run", "--disable-background-networking",
            "--disable-component-update", "--disable-sync",
            format!("--proxy-server=http://127.0.0.1:{}", proxy.local_addr()?.port()),
            "--proxy-bypass-list=127.0.0.1",
            "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
        ]})
    };
    let browser = Browser::with_options(config, options.as_object().unwrap().clone()).await?;

    browser
        .visit("/")
        .await?
        .assert_title("RustForge form")
        .await?;
    browser
        .clear_and_type("#project", "RustForge")
        .await?
        .assert_input_value("#project", "RustForge")
        .await?;
    let menu = rf_dusk::components::Dropdown::new("#open-menu", "#menu");
    menu.open(&browser).await?.assert_open(&browser).await?;
    menu.select(&browser, "owner's option").await?;
    browser.assert_not_visible("#menu").await?;
    browser.assert_dont_see("Hidden fixture").await?;
    let attachment = screenshots.path().join("fixture upload.txt");
    std::fs::write(&attachment, "synthetic upload")?;
    browser.attach("#attachment", attachment).await?;
    assert_eq!(
        browser
            .execute_script("return document.querySelector('#attachment').files[0].name")
            .await?,
        json!("fixture upload.txt")
    );
    let receipt = browser.execute_script(
        "const form = new FormData(); form.append('file', document.querySelector('#attachment').files[0]); return fetch('/upload', {method: 'POST', body: form}).then(response => response.text());"
    ).await?;
    assert_eq!(receipt, json!("fixture received"));
    browser
        .add_cookie(Cookie::new("fixture", "session-value"))
        .await?;
    assert_eq!(browser.cookie("fixture").await?.value, "session-value");
    browser.delete_cookie("fixture").await?;
    assert!(browser.cookie("fixture").await.is_err());
    browser
        .check("#remember")
        .await?
        .check("#remember")
        .await?
        .assert_checked("#remember", true)
        .await?;
    browser
        .uncheck("#remember")
        .await?
        .assert_checked("#remember", false)
        .await?
        .select("#environment", "release")
        .await?;
    browser
        .click("#submit")
        .await?
        .wait_for("#saved")
        .await?
        .assert_path_is("/done")
        .await?
        .assert_query_string_has("project", Some("RustForge"))
        .await?
        .assert_query_string_has("environment", None)
        .await?
        .assert_query_string_missing("remember")
        .await?
        .assert_title("Project saved")
        .await?
        .assert_see("RustForge saved")
        .await?
        .assert_attribute("#saved", "data-label", Some("project's result"))
        .await?
        .assert_attribute("#saved", "data-unassigned", None)
        .await?
        .assert_not_present("#project")
        .await?
        .scroll_to("[data-label=\"project's result\"]")
        .await?;
    browser
        .execute_script("history.replaceState(null, '', '/done?filter=first&filter=a%2Bb&blank=')")
        .await?;
    browser
        .assert_query_string_has("filter", Some("a+b"))
        .await?
        .assert_query_string_has("blank", Some(""))
        .await?;
    assert!(matches!(
        browser.assert_query_string_has("filter", Some("a b")).await,
        Err(DuskError::AssertionFailed(_))
    ));
    assert!(matches!(
        browser.assert_not_present("[").await,
        Err(DuskError::BrowserError(_))
    ));

    let screenshot = browser.screenshot("saved").await?;
    assert!(screenshot.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(
        screenshot,
        std::fs::read(screenshots.path().join("saved.png"))?
    );
    let baseline = screenshots.path().join("saved.png");
    let image = rf_dusk::Screenshot::new(screenshot, "saved", baseline.clone());
    assert!(image.compare_with_baseline(&baseline)?.matches_within(0.0));
    assert!(browser.screenshot("../outside").await.is_err());
    browser.quit().await?;
    browser.quit().await?;
    assert!(matches!(
        browser.title().await,
        Err(DuskError::BrowserError(_))
    ));
    server.abort();
    Ok(())
}
