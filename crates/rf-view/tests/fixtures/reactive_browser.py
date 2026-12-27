"""Run a local HTTP fixture in an isolated ChromeDriver or Playwright session."""

from http.client import HTTPConnection
import json
import os
from pathlib import Path
from queue import Queue
import re
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic, sleep


def webdriver(port, method, path, data=None):
    connection = HTTPConnection("127.0.0.1", port, timeout=15)
    try:
        body = None if data is None else json.dumps(data).encode()
        connection.request(method, path, body, {"Content-Type": "application/json"})
        response = connection.getresponse()
        if response.status != 200:
            raise RuntimeError(f"WebDriver returned HTTP {response.status}")
        return json.load(response)["value"]
    finally:
        connection.close()


def run(driver_path, origin, entry):
    with TemporaryDirectory(prefix="rf-reactive-") as profile, socket.socket() as proxy:
        # The browser can reach the test origin only. All other connections
        # go to an unlistened loopback port.
        proxy.bind(("127.0.0.1", 0))
        child = subprocess.Popen(
            [driver_path, "--port=0", "--log-level=WARNING"],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            text=True,
        )
        listening = Queue()
        def read_startup():
            with child.stdout:
                for line in child.stdout:
                    match = re.search(r"ChromeDriver was started successfully on port ([0-9]+)", line)
                    if match:
                        listening.put(int(match[1]))
            listening.put(None)
        reader = Thread(target=read_startup, daemon=True)
        reader.start()
        session = None
        try:
            port = listening.get(timeout=12)
            if port is None:
                raise RuntimeError("ChromeDriver did not start")
            options = {
                "args": [
                    "--headless=new", "--no-first-run", "--no-default-browser-check",
                    "--disable-background-networking", "--disable-component-update",
                    "--disable-crash-reporter", "--disable-dev-shm-usage",
                    "--disable-quic", "--disable-sync", "--use-mock-keychain",
                    f"--user-data-dir={profile}",
                    f"--proxy-server=http://127.0.0.1:{proxy.getsockname()[1]}",
                    "--proxy-bypass-list=127.0.0.1",
                    "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE localhost",
                ],
            }
            if chrome := os.getenv("RF_REACTIVE_CHROME_BIN"):
                options["binary"] = str(Path(chrome).resolve(strict=True))
            opened = webdriver(port, "POST", "/session", {"capabilities": {"alwaysMatch": {
                "browserName": "chrome", "goog:chromeOptions": options,
                "timeouts": {"pageLoad": 10000, "script": 5000},
            }}})
            session = f'/session/{opened["sessionId"]}'
            webdriver(port, "POST", session + "/url", {"url": origin + entry})
            until = monotonic() + 15
            while monotonic() < until:
                result = webdriver(port, "POST", session + "/execute/sync", {
                    "script": "return document.querySelector('#result')?.textContent",
                    "args": [],
                })
                if result == "passed":
                    return
                if result and result.startswith("failed:"):
                    raise RuntimeError(result)
                sleep(0.05)
            raise RuntimeError("Browser fixture never finished")
        finally:
            try:
                if session is not None:
                    webdriver(port, "DELETE", session)
            finally:
                if child.poll() is None:
                    child.terminate()
                    try:
                        child.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        child.kill()
                        child.wait(timeout=5)
                # Chrome may still hold the pipe after a failed session startup.
                # Its reader owns the pipe so shutdown never waits on its lock.
                reader.join(timeout=2)


def run_playwright(origin, entry):
    browser = os.getenv("RF_REACTIVE_PLAYWRIGHT_BROWSER", "webkit")
    if browser not in {"webkit", "chrome"}:
        raise RuntimeError("RF_REACTIVE_PLAYWRIGHT_BROWSER must be webkit or chrome")
    runner = Path(__file__).with_name("reactive_playwright.cjs")
    with socket.socket() as proxy:
        proxy.bind(("127.0.0.1", 0))
        result = subprocess.run(
            [
                os.getenv("RF_REACTIVE_NODE", "node"), str(runner), origin,
                f"http://127.0.0.1:{proxy.getsockname()[1]}", entry,
            ],
            timeout=40, check=False,
        )
        if result.returncode:
            raise RuntimeError("Playwright browser fixture failed")


if __name__ == "__main__":
    try:
        driver, origin, *paths = sys.argv[1:]
        entry = paths[0] if paths else "/"
        if os.getenv("RF_REACTIVE_PLAYWRIGHT"):
            run_playwright(origin, entry)
        else:
            if not driver:
                raise RuntimeError("set RF_REACTIVE_CHROMEDRIVER or RF_REACTIVE_PLAYWRIGHT")
            run(driver, origin, entry)
    except RuntimeError as error:
        sys.exit(f"reactive component browser test: {error}")
    except Exception as error:
        sys.exit(f"reactive component browser test could not run ({type(error).__name__})")
