#![allow(dead_code)] // fields/methods retained for planned functionality, not read internally yet
//! Browser control and automation

use crate::{DuskError, DuskResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::Duration;
use thirtyfour::{error::WebDriverErrorInner, By, WebDriver};
use tokio::sync::RwLock;
use tokio::time::sleep;

/// Browser types supported
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BrowserType {
    #[default]
    Chrome,
    Firefox,
    Safari,
    Edge,
}

/// Browser configuration
#[derive(Debug, Clone)]
pub struct BrowserConfig {
    pub browser_type: BrowserType,
    pub headless: bool,
    pub window_width: u32,
    pub window_height: u32,
    pub timeout: Duration,
    pub webdriver_url: String,
    pub base_url: String,
    pub screenshot_on_failure: bool,
    pub screenshot_dir: String,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            browser_type: BrowserType::Chrome,
            headless: true,
            window_width: 1920,
            window_height: 1080,
            timeout: Duration::from_secs(30),
            webdriver_url: "http://localhost:4444".to_string(),
            base_url: "http://localhost:8000".to_string(),
            screenshot_on_failure: true,
            screenshot_dir: "tests/Browser/screenshots".to_string(),
        }
    }
}

impl BrowserConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn browser_type(mut self, browser_type: BrowserType) -> Self {
        self.browser_type = browser_type;
        self
    }

    pub fn headless(mut self, headless: bool) -> Self {
        self.headless = headless;
        self
    }

    pub fn window_size(mut self, width: u32, height: u32) -> Self {
        self.window_width = width;
        self.window_height = height;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn webdriver_url(mut self, url: impl Into<String>) -> Self {
        self.webdriver_url = url.into();
        self
    }

    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into();
        self
    }

    pub fn screenshot_on_failure(mut self, enabled: bool) -> Self {
        self.screenshot_on_failure = enabled;
        self
    }

    pub fn screenshot_dir(mut self, dir: impl Into<String>) -> Self {
        self.screenshot_dir = dir.into();
        self
    }
}

/// Main browser automation struct
pub struct Browser {
    client: Arc<RwLock<Option<WebDriver>>>,
    config: BrowserConfig,
}

impl Browser {
    /// Create a new browser with default configuration
    pub async fn new() -> DuskResult<Self> {
        Self::with_config(BrowserConfig::default()).await
    }

    /// Create a new browser with custom configuration
    pub async fn with_config(config: BrowserConfig) -> DuskResult<Self> {
        Self::with_options(config, Map::new()).await
    }

    /// Merge browser-specific W3C options into the generated capabilities.
    /// The caller owns their isolated profile and any proxy preferences.
    pub async fn with_options(
        config: BrowserConfig,
        options: Map<String, Value>,
    ) -> DuskResult<Self> {
        let mut caps = browser_capabilities(&config);
        let key = match config.browser_type {
            BrowserType::Chrome => "goog:chromeOptions",
            BrowserType::Firefox => "moz:firefoxOptions",
            BrowserType::Edge => "ms:edgeOptions",
            BrowserType::Safari => "safari:options",
        };
        let existing = caps.entry(key).or_insert_with(|| Value::Object(Map::new()));
        if let Some(existing) = existing.as_object_mut() {
            existing.extend(options);
        }
        caps.insert(
            "timeouts".into(),
            json!({
                "implicit": 0,
                "pageLoad": u64::try_from(config.timeout.as_millis()).unwrap_or(u64::MAX),
                "script": u64::try_from(config.timeout.as_millis()).unwrap_or(u64::MAX),
            }),
        );
        let transport = crate::transport::DriverTransport::connect(&config.webdriver_url)?;
        let client = WebDriver::builder(config.webdriver_url.as_str(), caps)
            .client(transport)
            .await
            .map_err(|_| DuskError::WebDriverError("Could not start WebDriver session".into()))?;

        Ok(Self {
            client: Arc::new(RwLock::new(Some(client))),
            config,
        })
    }

    /// Navigate to a URL
    pub async fn visit(&self, url: &str) -> DuskResult<&Self> {
        let base = reqwest::Url::parse(&self.config.base_url)
            .map_err(|_| DuskError::BrowserError("Invalid browser base URL".into()))?;
        let full_url = base
            .join(url)
            .map_err(|_| DuskError::BrowserError("Invalid navigation URL".into()))?;
        if !rf_tls::allows_http_endpoint(&full_url)
            || !full_url.username().is_empty()
            || full_url.password().is_some()
        {
            return Err(DuskError::BrowserError(
                "Expected HTTPS or loopback HTTP navigation without credentials".into(),
            ));
        }

        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        client
            .goto(full_url.as_str())
            .await
            .map_err(|_| driver_error())?;

        Ok(self)
    }

    /// Click on an element
    pub async fn click(&self, selector: &str) -> DuskResult<&Self> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        let element = client
            .find(By::Css(selector))
            .await
            .map_err(|_| DuskError::ElementNotFound("Requested element".into()))?;

        element.click().await.map_err(|_| driver_error())?;

        Ok(self)
    }

    /// Type text into an element
    pub async fn type_text(&self, selector: &str, text: &str) -> DuskResult<&Self> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        let element = client
            .find(By::Css(selector))
            .await
            .map_err(|_| DuskError::ElementNotFound("Requested element".into()))?;

        element.send_keys(text).await.map_err(|_| driver_error())?;

        Ok(self)
    }

    /// Clear and type text into an element
    pub async fn clear_and_type(&self, selector: &str, text: &str) -> DuskResult<&Self> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        let element = client
            .find(By::Css(selector))
            .await
            .map_err(|_| DuskError::ElementNotFound("Requested element".into()))?;

        element.clear().await.map_err(|_| driver_error())?;

        element.send_keys(text).await.map_err(|_| driver_error())?;

        Ok(self)
    }

    /// Select an option from a dropdown
    pub async fn select(&self, selector: &str, value: &str) -> DuskResult<&Self> {
        // Escape special CSS characters in value to prevent selector injection
        let escaped_value = value.replace('\\', "\\\\").replace('"', "\\\"");
        let option_selector = format!("{} option[value=\"{}\"]", selector, escaped_value);
        self.click(&option_selector).await
    }

    /// Check a checkbox
    pub async fn check(&self, selector: &str) -> DuskResult<&Self> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        let element = client
            .find(By::Css(selector))
            .await
            .map_err(|_| DuskError::ElementNotFound("Requested element".into()))?;

        let is_checked = element.is_selected().await.map_err(|_| driver_error())?;

        if !is_checked {
            element.click().await.map_err(|_| driver_error())?;
        }

        Ok(self)
    }

    /// Uncheck a checkbox
    pub async fn uncheck(&self, selector: &str) -> DuskResult<&Self> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        let element = client
            .find(By::Css(selector))
            .await
            .map_err(|_| DuskError::ElementNotFound("Requested element".into()))?;

        let is_checked = element.is_selected().await.map_err(|_| driver_error())?;

        if is_checked {
            element.click().await.map_err(|_| driver_error())?;
        }

        Ok(self)
    }

    /// Press Enter key
    pub async fn press_enter(&self, selector: &str) -> DuskResult<&Self> {
        self.type_text(selector, "\u{E007}").await
    }

    /// Wait for an element to be present
    pub async fn wait_for(&self, selector: &str) -> DuskResult<&Self> {
        self.wait_for_with_timeout(selector, self.config.timeout)
            .await
    }

    /// Wait for an element with custom timeout
    pub async fn wait_for_with_timeout(
        &self,
        selector: &str,
        timeout: Duration,
    ) -> DuskResult<&Self> {
        let start = std::time::Instant::now();

        while start.elapsed() < timeout {
            let guard = self.client.read().await;
            let client = guard
                .as_ref()
                .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

            match client.find(By::Css(selector)).await {
                Ok(_) => return Ok(self),
                Err(error) if matches!(error.as_inner(), WebDriverErrorInner::NoSuchElement(_)) => {
                }
                Err(_) => return Err(driver_error()),
            }

            drop(guard);
            sleep(Duration::from_millis(100)).await;
        }

        Err(DuskError::Timeout(
            "Element was not found before the deadline".into(),
        ))
    }

    /// Wait for text to appear on the page
    pub async fn wait_for_text(&self, text: &str) -> DuskResult<&Self> {
        let start = std::time::Instant::now();

        while start.elapsed() < self.config.timeout {
            let guard = self.client.read().await;
            let client = guard
                .as_ref()
                .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

            let source = client
                .find(By::Tag("body"))
                .await
                .map_err(|_| driver_error())?
                .text()
                .await
                .map_err(|_| driver_error())?;

            if source.contains(text) {
                return Ok(self);
            }

            drop(guard);
            sleep(Duration::from_millis(100)).await;
        }

        Err(DuskError::Timeout(
            "Visible text did not appear before the deadline".into(),
        ))
    }

    /// Pause execution for a duration
    pub async fn pause(&self, duration: Duration) -> DuskResult<&Self> {
        sleep(duration).await;
        Ok(self)
    }

    /// Get the current URL
    pub async fn current_url(&self) -> DuskResult<String> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        client
            .current_url()
            .await
            .map(|u| u.to_string())
            .map_err(|_| driver_error())
    }

    /// Get the page title
    pub async fn title(&self) -> DuskResult<String> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        client.title().await.map_err(|_| driver_error())
    }

    /// Get the page source
    pub async fn source(&self) -> DuskResult<String> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        client.source().await.map_err(|_| driver_error())
    }

    async fn driver(&self) -> DuskResult<WebDriver> {
        self.client
            .read()
            .await
            .clone()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".into()))
    }

    pub(crate) async fn select_in_component(&self, scope: &str, value: &str) -> DuskResult<()> {
        let root = self
            .driver()
            .await?
            .find(By::Css(scope))
            .await
            .map_err(|_| driver_error())?;
        for entry in root
            .find_all(By::Css("[data-value], li"))
            .await
            .map_err(|_| driver_error())?
        {
            let key = entry.attr("data-value").await.map_err(|_| driver_error())?;
            if key.as_deref() == Some(value)
                || (key.is_none() && entry.text().await.map_err(|_| driver_error())? == value)
            {
                return entry.click().await.map_err(|_| driver_error());
            }
        }
        Err(DuskError::ElementNotFound(
            "Requested component option".into(),
        ))
    }

    pub async fn wait_for_visible(&self, selector: &str) -> DuskResult<&Self> {
        let client = self.driver().await?;
        tokio::time::timeout(self.config.timeout, async {
            loop {
                match client.find(By::Css(selector)).await {
                    Ok(element) => match element.is_displayed().await {
                        Ok(true) => return Ok(self),
                        Ok(false) => {}
                        Err(error)
                            if matches!(
                                error.as_inner(),
                                WebDriverErrorInner::StaleElementReference(_)
                            ) => {}
                        Err(_) => return Err(driver_error()),
                    },
                    Err(error)
                        if matches!(error.as_inner(), WebDriverErrorInner::NoSuchElement(_)) => {}
                    Err(_) => return Err(driver_error()),
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| DuskError::Timeout("Element did not become visible".into()))?
    }

    pub async fn visible_text(&self) -> DuskResult<String> {
        self.driver()
            .await?
            .find(By::Tag("body"))
            .await
            .map_err(|_| driver_error())?
            .text()
            .await
            .map_err(|_| driver_error())
    }

    /// Upload a local file with a driver running on the same host.
    pub async fn attach(
        &self,
        selector: &str,
        path: impl AsRef<std::path::Path>,
    ) -> DuskResult<&Self> {
        let path = std::fs::canonicalize(path)?;
        if !std::fs::metadata(&path)?.is_file() {
            return Err(DuskError::BrowserError(
                "Upload must be a regular file".into(),
            ));
        }
        let path = path
            .to_str()
            .filter(|path| !path.contains(['\r', '\n']))
            .ok_or_else(|| {
                DuskError::BrowserError("Upload path is not supported by WebDriver".into())
            })?;
        #[cfg(windows)]
        let path = path.strip_prefix(r"\\?\").unwrap_or(path);
        self.type_text(selector, path).await
    }

    pub async fn add_cookie(&self, cookie: thirtyfour::Cookie) -> DuskResult<&Self> {
        self.driver()
            .await?
            .add_cookie(cookie)
            .await
            .map_err(|_| driver_error())?;
        Ok(self)
    }

    pub async fn cookie(&self, name: &str) -> DuskResult<thirtyfour::Cookie> {
        self.driver()
            .await?
            .get_named_cookie(name)
            .await
            .map_err(|_| driver_error())
    }

    pub async fn delete_cookie(&self, name: &str) -> DuskResult<&Self> {
        self.driver()
            .await?
            .delete_cookie(name)
            .await
            .map_err(|_| driver_error())?;
        Ok(self)
    }

    /// Take a screenshot
    pub async fn screenshot(&self, name: &str) -> DuskResult<Vec<u8>> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        let screenshot = client
            .screenshot_as_png()
            .await
            .map_err(|_| DuskError::ScreenshotError("Could not capture screenshot".into()))?;

        // Optionally save to file
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(DuskError::ScreenshotError(
                "Expected a single screenshot name".into(),
            ));
        }
        let path = std::path::Path::new(&self.config.screenshot_dir).join(format!("{name}.png"));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &screenshot)?;

        Ok(screenshot)
    }

    /// Execute JavaScript
    pub async fn execute_script(&self, script: &str) -> DuskResult<serde_json::Value> {
        self.execute_script_with_args(script, Vec::new()).await
    }

    async fn execute_script_with_args(&self, script: &str, args: Vec<Value>) -> DuskResult<Value> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        client
            .execute(script, args)
            .await
            .map(|result| result.json().clone())
            .map_err(|_| driver_error())
    }

    /// Scroll to an element
    pub async fn scroll_to(&self, selector: &str) -> DuskResult<&Self> {
        self.execute_script_with_args(
            "document.querySelector(arguments[0]).scrollIntoView({behavior: 'smooth', block: 'center'})",
            vec![Value::String(selector.to_owned())],
        )
        .await?;
        Ok(self)
    }

    /// Scroll to top
    pub async fn scroll_to_top(&self) -> DuskResult<&Self> {
        self.execute_script("window.scrollTo(0, 0)").await?;
        Ok(self)
    }

    /// Scroll to bottom
    pub async fn scroll_to_bottom(&self) -> DuskResult<&Self> {
        self.execute_script("window.scrollTo(0, document.body.scrollHeight)")
            .await?;
        Ok(self)
    }

    /// Go back in browser history
    pub async fn back(&self) -> DuskResult<&Self> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        client.back().await.map_err(|_| driver_error())?;

        Ok(self)
    }

    /// Go forward in browser history
    pub async fn forward(&self) -> DuskResult<&Self> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        client.forward().await.map_err(|_| driver_error())?;

        Ok(self)
    }

    /// Refresh the current page
    pub async fn refresh(&self) -> DuskResult<&Self> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        client.refresh().await.map_err(|_| driver_error())?;

        Ok(self)
    }

    /// Assert that the current path matches
    pub async fn assert_path_is(&self, path: &str) -> DuskResult<&Self> {
        let url = reqwest::Url::parse(&self.current_url().await?)
            .map_err(|_| DuskError::AssertionFailed("Browser URL could not be parsed".into()))?;
        if url.path() != path {
            return Err(DuskError::AssertionFailed(
                "Browser URL path did not match".into(),
            ));
        }

        Ok(self)
    }

    /// Assert that text is visible on the page
    pub async fn assert_see(&self, text: &str) -> DuskResult<&Self> {
        let source = self.visible_text().await?;
        if !source.contains(text) {
            return Err(DuskError::AssertionFailed(
                "Expected visible text was not found".into(),
            ));
        }
        Ok(self)
    }

    /// Assert that text is NOT visible on the page
    pub async fn assert_dont_see(&self, text: &str) -> DuskResult<&Self> {
        let source = self.visible_text().await?;
        if source.contains(text) {
            return Err(DuskError::AssertionFailed(
                "Unexpected text was visible".into(),
            ));
        }
        Ok(self)
    }

    /// Assert that the current URL has a decoded query parameter.
    /// When a value is supplied, at least one occurrence must match it.
    pub async fn assert_query_string_has(
        &self,
        name: &str,
        expected: Option<&str>,
    ) -> DuskResult<&Self> {
        let matched = self
            .execute_script_with_args(
                "const query = new URLSearchParams(location.search);
             return arguments[1] === null
               ? query.has(arguments[0])
               : query.getAll(arguments[0]).includes(arguments[1]);",
                vec![json!(name), json!(expected)],
            )
            .await?;
        if matched != json!(true) {
            return Err(DuskError::AssertionFailed(
                "Expected query parameter did not match".into(),
            ));
        }
        Ok(self)
    }

    /// Assert that the current URL does not contain the decoded query key.
    pub async fn assert_query_string_missing(&self, name: &str) -> DuskResult<&Self> {
        let matched = self
            .execute_script_with_args(
                "return new URLSearchParams(location.search).has(arguments[0]);",
                vec![json!(name)],
            )
            .await?;
        if matched != json!(false) {
            return Err(DuskError::AssertionFailed(
                "Unexpected query parameter was present".into(),
            ));
        }
        Ok(self)
    }

    /// Assert that an element is visible
    pub async fn assert_visible(&self, selector: &str) -> DuskResult<&Self> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        let element = client
            .find(By::Css(selector))
            .await
            .map_err(|_| DuskError::AssertionFailed("Requested element was not found".into()))?;

        let is_displayed = element.is_displayed().await.map_err(|_| driver_error())?;

        if !is_displayed {
            return Err(DuskError::AssertionFailed(
                "Requested element is not visible".into(),
            ));
        }

        Ok(self)
    }

    /// Assert that an element is absent or not displayed.
    pub async fn assert_not_visible(&self, selector: &str) -> DuskResult<&Self> {
        match self.driver().await?.find(By::Css(selector)).await {
            Ok(element) if !element.is_displayed().await.map_err(|_| driver_error())? => Ok(self),
            Ok(_) => Err(DuskError::AssertionFailed("Element is displayed".into())),
            Err(error) if matches!(error.as_inner(), WebDriverErrorInner::NoSuchElement(_)) => {
                Ok(self)
            }
            Err(_) => Err(driver_error()),
        }
    }

    /// Assert that an element is NOT present
    pub async fn assert_not_present(&self, selector: &str) -> DuskResult<&Self> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        match client.find(By::Css(selector)).await {
            Ok(_) => Err(DuskError::AssertionFailed(
                "Unexpected element is present".into(),
            )),
            Err(error) if matches!(error.as_inner(), WebDriverErrorInner::NoSuchElement(_)) => {
                Ok(self)
            }
            Err(_) => Err(driver_error()),
        }
    }

    /// Assert input has a value
    pub async fn assert_input_value(&self, selector: &str, expected: &str) -> DuskResult<&Self> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".to_string()))?;

        let element = client
            .find(By::Css(selector))
            .await
            .map_err(|_| DuskError::ElementNotFound("Requested element".into()))?;

        let value = element
            .prop("value")
            .await
            .map_err(|_| driver_error())?
            .unwrap_or_default();

        if value != expected {
            return Err(DuskError::AssertionFailed(
                "Input value did not match".into(),
            ));
        }

        Ok(self)
    }

    /// Assert a DOM attribute's exact value. Use `None` to check absence.
    pub async fn assert_attribute(
        &self,
        selector: &str,
        attribute: &str,
        expected: Option<&str>,
    ) -> DuskResult<&Self> {
        let actual = self
            .assertion_element(selector)
            .await?
            .attr(attribute)
            .await
            .map_err(|_| driver_error())?;
        if actual.as_deref() != expected {
            return Err(DuskError::AssertionFailed(
                "Element attribute did not match".into(),
            ));
        }
        Ok(self)
    }

    /// Assert the current checked state, including changes made by the browser.
    pub async fn assert_checked(&self, selector: &str, expected: bool) -> DuskResult<&Self> {
        let selected = self
            .assertion_element(selector)
            .await?
            .is_selected()
            .await
            .map_err(|_| driver_error())?;
        if selected != expected {
            return Err(DuskError::AssertionFailed(
                "Element selection did not match".into(),
            ));
        }
        Ok(self)
    }

    async fn assertion_element(&self, selector: &str) -> DuskResult<thirtyfour::WebElement> {
        let guard = self.client.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| DuskError::BrowserError("Browser closed".into()))?;
        client.find(By::Css(selector)).await.map_err(|error| {
            if matches!(error.as_inner(), WebDriverErrorInner::NoSuchElement(_)) {
                DuskError::ElementNotFound("Requested element".into())
            } else {
                driver_error()
            }
        })
    }

    /// Assert title matches
    pub async fn assert_title(&self, expected: &str) -> DuskResult<&Self> {
        let title = self.title().await?;
        if title != expected {
            return Err(DuskError::AssertionFailed(
                "Page title did not match".into(),
            ));
        }
        Ok(self)
    }

    /// Assert title contains text
    pub async fn assert_title_contains(&self, text: &str) -> DuskResult<&Self> {
        let title = self.title().await?;
        if !title.contains(text) {
            return Err(DuskError::AssertionFailed(
                "Page title did not contain expected text".into(),
            ));
        }
        Ok(self)
    }

    /// Quit the browser
    pub async fn quit(&self) -> DuskResult<()> {
        let mut guard = self.client.write().await;
        if let Some(client) = guard.take() {
            client.quit().await.map_err(|_| driver_error())?;
        }
        Ok(())
    }
}

fn driver_error() -> DuskError {
    DuskError::BrowserError("WebDriver command failed".into())
}

fn browser_capabilities(config: &BrowserConfig) -> Map<String, Value> {
    let mut caps = Map::new();
    match config.browser_type {
        BrowserType::Chrome | BrowserType::Edge => {
            let (browser, options) = if config.browser_type == BrowserType::Chrome {
                ("chrome", "goog:chromeOptions")
            } else {
                ("MicrosoftEdge", "ms:edgeOptions")
            };
            let mut args = vec![
                "--disable-dev-shm-usage".to_owned(),
                format!(
                    "--window-size={},{}",
                    config.window_width, config.window_height
                ),
            ];
            if config.headless {
                args.push("--headless".to_owned());
            }
            caps.insert("browserName".to_owned(), json!(browser));
            caps.insert(options.to_owned(), json!({ "args": args }));
        }
        BrowserType::Firefox => {
            caps.insert("browserName".to_owned(), json!("firefox"));
            if config.headless {
                caps.insert(
                    "moz:firefoxOptions".to_owned(),
                    json!({ "args": ["-headless"] }),
                );
            }
        }
        BrowserType::Safari => {
            caps.insert("browserName".to_owned(), json!("safari"));
        }
    }
    caps
}
