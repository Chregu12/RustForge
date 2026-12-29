"""Drive the generated Breeze application through a private W3C WebDriver session."""

from contextlib import contextmanager
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import subprocess
import sys
import time


COOKIE = "rf_auth"
ELEMENT = "element-6066-11e4-a52e-4f735466cecf"
BROWSER_READY = re.compile(r"ChromeDriver was started successfully on port ([0-9]+)")
SITE_READY = re.compile(r"^BREEZE_READY=([0-9]+)$", re.MULTILINE)


class WorkflowError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise WorkflowError(message)


@contextmanager
def service(label, args, ready, env=None):
    """Find the allocated port in startup output without forwarding child logs."""
    with Path(f"{label}-startup.log").open("w") as output:
        child = subprocess.Popen(
            args,
            stdout=output,
            stderr=subprocess.DEVNULL,
            start_new_session=os.name == "posix",
            env=env,
        )
        try:
            until = time.monotonic() + 20
            while time.monotonic() < until:
                match = ready.search(Path(output.name).read_text(errors="replace"))
                if child.poll() is not None:
                    raise WorkflowError(f"{label} exited during startup")
                if match:
                    port = int(match[1])
                    require(0 < port < 65536, f"invalid {label} port")
                    break
                time.sleep(0.05)
            else:
                raise WorkflowError(f"{label} did not become ready")
            yield port
        finally:
            if label == "ChromeDriver":
                # The fixture owns this process tree and the private profile.
                if os.name == "posix":
                    try:
                        os.killpg(child.pid, signal.SIGTERM)
                    except ProcessLookupError:
                        pass
                elif os.name == "nt" and child.poll() is None:
                    try:
                        subprocess.run(
                            ["taskkill", "/PID", str(child.pid), "/T", "/F"],
                            stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL,
                            timeout=8,
                            check=False,
                        )
                    except subprocess.TimeoutExpired:
                        pass
            if child.poll() is None:
                if label != "ChromeDriver" or os.name != "posix":
                    child.terminate()
                try:
                    child.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    if os.name == "posix":
                        os.killpg(child.pid, signal.SIGKILL)
                    else:
                        child.kill()
                    child.wait(timeout=8)


class Driver:
    def __init__(self, port):
        self.port = port

    def call(self, method, path, data=None, *, operation="launch Chrome", timeout=30):
        connection = HTTPConnection("127.0.0.1", self.port, timeout=timeout)
        try:
            body = None if data is None else json.dumps(data).encode()
            connection.request(method, "/" + path, body, {"Content-Type": "application/json"})
            response = connection.getresponse()
            content = json.load(response)
            # Driver errors can echo form arguments and cookie values. Leave
            # its response body private, even when the request fails.
            if response.status != 200:
                message = content.get("value", {}).get("message", "")
                code = re.search(r"net::ERR_[A-Z0-9_]+", message)
                detail = f", {code[0]}" if code else ""
                raise WorkflowError(
                    f"WebDriver could not {operation} (HTTP {response.status}{detail})"
                )
            return content["value"]
        finally:
            connection.close()


class Browser:
    def __init__(self, driver):
        self.driver = driver
        self.session = None
        self.origin = None

    @contextmanager
    def start(self, proxy_port):
        options = {
            "args": [
                "--headless=new",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-crash-reporter",
                "--disable-dev-shm-usage",
                "--disable-quic",
                "--disable-sync",
                "--password-store=basic",
                "--use-mock-keychain",
                "--window-size=1200,1000",
                f"--user-data-dir={Path('chrome-profile').resolve()}",
                f"--proxy-server=http://127.0.0.1:{proxy_port}",
                "--proxy-bypass-list=127.0.0.1",
                "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE localhost",
            ],
            "prefs": {"credentials_enable_service": False, "profile.password_manager_enabled": False},
        }
        if chrome := os.getenv("RF_BREEZE_CHROME_BIN"):
            options["binary"] = str(Path(chrome).resolve(strict=True))
        opened = self.driver.call("POST", "session", {
            "capabilities": {"alwaysMatch": {
                "browserName": "chrome",
                "goog:chromeOptions": options,
                "timeouts": {"pageLoad": 20000, "script": 10000},
            }},
        })
        self.session = opened["sessionId"]
        try:
            yield
        finally:
            try:
                self.driver.call(
                    "DELETE", f"session/{self.session}", operation="close Chrome", timeout=10
                )
            except TimeoutError:
                print("WebDriver shutdown timed out. Cleaning up the private browser process tree.", flush=True)

    def command(self, method, suffix, data=None):
        operation = suffix.rsplit("/", 1)[-1]
        return self.driver.call(
            method, f"session/{self.session}/{suffix}", data, operation=f"complete {operation}"
        )

    def navigate(self, path):
        self.command("POST", "url", {"url": self.origin + path})

    def at(self, path):
        until = time.monotonic() + 8
        while time.monotonic() < until:
            actual = self.command("GET", "url")
            if actual == self.origin + path:
                return
            time.sleep(0.05)
        response = self.script(
            "return performance.getEntriesByType('navigation')[0].responseStatus"
        )
        known = next(
            (page for page in ("/login", "/register", "/dashboard", "/profile", "/logout")
             if actual == self.origin + page),
            "an unexpected page",
        )
        raise WorkflowError(f"expected {path}, got {known} (document status {response})")

    def script(self, source, *args):
        return self.command("POST", "execute/sync", {"script": source, "args": args})

    def status(self, expected):
        actual = self.script("return performance.getEntriesByType('navigation')[0].responseStatus")
        require(actual == expected, f"expected document HTTP status {expected}")

    def element(self, selector):
        return self.command("POST", "element", {"using": "css selector", "value": selector})[ELEMENT]

    def click(self, selector):
        self.command("POST", f"element/{self.element(selector)}/click", {})

    def type(self, selector, value):
        self.command("POST", f"element/{self.element(selector)}/value", {"text": value})

    def retained_cookie(self):
        return next((cookie for cookie in self.command("GET", "cookie") if cookie["name"] == COOKIE), None)

    def wait_for(self, source, expected, description):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            if self.script(source) == expected:
                return
            time.sleep(0.05)
        raise WorkflowError(description)

    def dashboard(self):
        self.at("/dashboard")
        self.status(200)
        self.wait_for("return document.querySelector('h1')?.textContent", "Dashboard",
                      "expected the generated dashboard")


def register_and_sign_in(browser, inertia=False):
    name = "Browser fixture <Breeze>"
    email = "breeze-browser@example.test"
    password = secrets.token_urlsafe(24)

    browser.navigate("/dashboard")
    browser.status(401)
    browser.navigate("/login?referrer_fixture=public")
    browser.click('a[href="/register"]')
    browser.at("/register")
    require(
        browser.script("return document.referrer") == browser.origin + "/",
        "authentication pages should restrict the referrer to the origin",
    )
    for field, value in {
        "name": name, "email": email, "password": password, "password_confirmation": password,
    }.items():
        browser.type(f"#{field}", value)
    browser.click('form[action="/register"] button[type="submit"]')
    browser.at("/login")
    browser.status(200)
    require(browser.retained_cookie() is None, "registration should lead to an anonymous login form")
    print("Registration accepted through the generated browser form", flush=True)

    browser.type("#email", email)
    browser.type("#password", password)
    browser.click("#remember")
    browser.click('form[action="/login"] button[type="submit"]')
    browser.dashboard()
    remembered = browser.retained_cookie()
    require(
        remembered is not None
        and remembered.get("httpOnly") is True
        and remembered.get("sameSite") == "Lax"
        and remembered.get("expiry", 0) > time.time(),
        "expected a persistent HttpOnly session cookie",
    )
    if inertia:
        browser.script("window.breezeDocument = 'dashboard-document'")
    browser.click('a[href="/profile"]')
    browser.at("/profile")
    browser.status(200)
    browser.wait_for("return document.querySelector('h1')?.textContent", "Profile",
                     "expected the generated profile")
    if inertia:
        require(browser.script("return window.breezeDocument") == "dashboard-document",
                "Inertia navigation caused a full document reload")
        check_inertia_protocol(browser)
    require(
        browser.script(
            "return Array.from(document.querySelectorAll('dd'), field => field.textContent)"
        )[:2] == [name, email],
        "profile should display the newly registered identity",
    )
    print("Native login and protected dashboard/profile passed", flush=True)
    return remembered


def sign_out_after_restart(browser, initial_cookie):
    browser.navigate("/dashboard")
    browser.dashboard()
    print("Browser session survived replacement of the application process", flush=True)
    browser.click('form[action="/logout"] button')
    browser.at("/login")
    browser.status(200)
    require(browser.retained_cookie() is None, "logout should clear the browser cookie")
    browser.navigate("/dashboard")
    browser.status(401)
    # The browser can reinsert a cookie over WebDriver. This checks server-side
    # revocation rather than merely observing a missing browser cookie.
    browser.command("POST", "cookie", {"cookie": initial_cookie})
    replayed = browser.retained_cookie()
    require(
        replayed is not None and replayed["value"] == initial_cookie["value"],
        "expected the browser to replay the prior cookie",
    )
    browser.navigate("/dashboard")
    browser.status(401)
    print("Logout cleared the cookie and invalidated the prior session", flush=True)


def check_inertia_protocol(browser):
    browser.script("""
        const request = async (headers, path = '/profile') => {
            const response = await fetch(path, { headers: { 'X-Inertia': 'true', ...headers } });
            return {
                status: response.status,
                marker: response.headers.get('X-Inertia'),
                location: response.headers.get('X-Inertia-Location'),
                vary: response.headers.get('Vary'),
                cache: response.headers.get('Cache-Control'),
                page: response.ok ? await response.json() : null,
            };
        };
        (async () => {
            const initial = await (await fetch('/profile')).text();
            if (!initial.includes('data-server-rendered="true"') || !initial.includes('<h1>Profile</h1>')) {
                throw new Error('initial document did not include the server-rendered page');
            }
            const { page, marker, vary, cache } = await request({});
            if (marker !== 'true' || !vary.includes('X-Inertia') || cache !== 'no-store'
                || !/^[0-9a-f]{64}$/.test(page.version) || page.component !== 'Profile') {
                throw new Error('invalid profile page protocol');
            }
            const { page: partial } = await request({
                'X-Inertia-Version': page.version,
                'X-Inertia-Partial-Component': 'Profile',
                'X-Inertia-Partial-Data': 'section',
            });
            if (JSON.stringify(partial.props) !== '{"section":"Profile"}') {
                throw new Error('partial reload returned extra props');
            }
            const stale = await request({ 'X-Inertia-Version': 'obsolete' }, '/profile?check=1');
            if (stale.status !== 409 || stale.location !== '/profile?check=1') {
                throw new Error('stale asset version did not return the same-origin reload path');
            }
            window.inertiaProtocol = 'passed';
        })().catch((error) => { window.inertiaProtocol = String(error); });
    """)
    browser.wait_for("return window.inertiaProtocol", "passed",
                     "Inertia protocol check failed")


def check_frontend(browser, mode):
    tags = browser.script("""
        return [
          document.querySelector('script[type="module"][src^="/build/"]')?.getAttribute('src'),
          document.querySelector('link[rel="stylesheet"][href^="/build/"]')?.getAttribute('href'),
        ];
    """)
    if mode == "plain":
        require(tags == [None, None], "the default starter should render without Vite")
        return

    manifest = json.loads(Path("public/build/.vite/manifest.json").read_text())
    entry = manifest["resources/breeze/app.jsx" if mode == "react" else "resources/breeze/app.js"]
    require(tags == ["/build/" + entry["file"], "/build/" + entry["css"][0]], "HTML did not use the manifest")
    require(all(re.fullmatch(r"/build/assets/app-[A-Za-z0-9_-]+\.(js|css)", tag) for tag in tags),
            "asset URLs were not fingerprinted")
    require(
        browser.script("return getComputedStyle(document.querySelector('.breeze-page')).backgroundColor") == "rgb(247, 248, 251)",
        "browser did not apply the bundled stylesheet",
    )
    if mode == "vite":
        require(browser.script("""
            const form = document.querySelector('.breeze-page form');
            form.dispatchEvent(new Event('submit'));
            const busy = form.getAttribute('aria-busy');
            form.removeAttribute('aria-busy');
            return busy;
        """) == "true", "browser did not execute the bundled module")
    for path, status, media in [
        (tags[0], 200, "text/javascript"), (tags[1], 200, "text/css"),
        ("/build/.vite/manifest.json", 404, None), ("/build/assets/unlisted.js", 404, None),
    ]:
        connection = HTTPConnection("127.0.0.1", int(browser.origin.rsplit(":", 1)[1]), timeout=5)
        try:
            connection.request("GET", path)
            response = connection.getresponse()
            require(response.status == status, f"unexpected asset status for {path}")
            if media:
                require(response.getheader("Content-Type").startswith(media), "incorrect asset MIME type")
                require(response.getheader("X-Content-Type-Options") == "nosniff", "missing nosniff")
        finally:
            connection.close()
    print("Browser loaded and executed both fingerprinted Vite assets", flush=True)



def check_bad_manifest(app):
    path = Path("public/build/.vite/manifest.json")
    original = path.read_bytes()
    try:
        path.write_text("{bad json")
        startup = subprocess.run([app, "0"], capture_output=True, text=True, timeout=8)
        require(startup.returncode != 0, "broken manifest should fail application startup")
        require("invalid .vite/manifest.json" in startup.stderr, "missing manifest startup diagnostic")
        require("BREEZE_READY=" not in startup.stdout, "app became ready without a valid manifest")
    finally:
        path.write_bytes(original)
    print("Broken manifest stopped startup with a clear diagnostic", flush=True)


def main(app, chromedriver, mode="plain"):
    if mode in ("react", "vue", "svelte"):
        env = dict(os.environ, RF_INERTIA_SSR_PORT="0")
        with service("Inertia SSR", ["node", "bootstrap/ssr/ssr.js"],
                     re.compile(r"RF_INERTIA_SSR_PORT=([0-9]+)"), env) as port:
            env["INERTIA_SSR_URL"] = f"http://127.0.0.1:{port}/render"
            run_browser(app, chromedriver, mode, env)
    else:
        run_browser(app, chromedriver, mode, None)


def run_browser(app, chromedriver, mode, env):
    if mode != "plain":
        check_bad_manifest(app)
    # Keep the proxy port privately reserved and unlistened. Except for the
    # test loopback origin, attempted browser connections are refused locally.
    with socket.socket() as proxy:
        proxy.bind(("127.0.0.1", 0))
        with service("ChromeDriver", [chromedriver, "--port=0", "--log-level=WARNING"], BROWSER_READY) as wd:
            # Keep Chrome alive when the app's first process is stopped.
            browser = Browser(Driver(wd))
            with browser.start(proxy.getsockname()[1]):
                with service("Breeze", [app, "0"], SITE_READY, env) as port:
                    browser.origin = f"http://127.0.0.1:{port}"
                    remembered = register_and_sign_in(browser, mode in ("react", "vue", "svelte"))
                    check_frontend(browser, mode)
                with service("Breeze-restarted", [app, str(port)], SITE_READY, env):
                    sign_out_after_restart(browser, remembered)



if __name__ == "__main__":
    try:
        main(*sys.argv[1:])
    except WorkflowError as error:
        sys.exit(f"Breeze browser test failed: {error}")
    except Exception as error:
        sys.exit(f"Breeze browser test failed unexpectedly ({type(error).__name__})")
