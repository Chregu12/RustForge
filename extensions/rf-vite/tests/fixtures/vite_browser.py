"""Check local Vite assets and hot updates in a private ChromeDriver session."""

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


def run(driver_path, origin, vite_origin, entry):
    with TemporaryDirectory(prefix="rf-vite-browser-") as profile, socket.socket() as proxy:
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
            if chrome := os.getenv("RF_VITE_CHROME_BIN"):
                options["binary"] = str(Path(chrome).resolve(strict=True))
            opened = webdriver(port, "POST", "/session", {"capabilities": {"alwaysMatch": {
                "browserName": "chrome", "goog:chromeOptions": options,
                "timeouts": {"pageLoad": 10000, "script": 5000},
            }}})
            session = f'/session/{opened["sessionId"]}'
            webdriver(port, "POST", session + "/url", {"url": origin + "/"})
            def script(source):
                return webdriver(port, "POST", session + "/execute/sync", {
                    "script": source, "args": [],
                })

            def wait_for_text(expected):
                until = monotonic() + 12
                while monotonic() < until:
                    if script("return document.querySelector('main')?.textContent") == expected:
                        return
                    sleep(0.05)
                raise RuntimeError(f"Vite did not render the {expected} module")

            wait_for_text("initial")
            tags = script("return Array.from(document.scripts, script => script.src)")
            if tags != [vite_origin + "/@vite/client", vite_origin + "/resources/breeze/app.js"]:
                raise RuntimeError("SSR did not use the explicit Vite origin and HMR entry")
            if script("return getComputedStyle(document.querySelector('main')).color") != "rgb(17, 34, 51)":
                raise RuntimeError("Vite did not apply the imported stylesheet")
            script("window.hmrFixtureSentinel = true")
            path = Path(entry)
            original = path.read_text(encoding="utf-8")
            path.write_text(original.replace("'initial'", "'hot-updated'"), encoding="utf-8")
            wait_for_text("hot-updated")
            if not script("return window.hmrFixtureSentinel === true"):
                raise RuntimeError("the page reloaded instead of accepting the Vite hot update")
            print("Chrome loaded the local Vite client, entry and CSS, then applied HMR in place")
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
                reader.join(timeout=2)
                child.stdout.close()


if __name__ == "__main__":
    try:
        run(*sys.argv[1:])
    except RuntimeError as error:
        sys.exit(f"Vite browser test: {error}")
    except Exception as error:
        sys.exit(f"Vite browser test could not run ({type(error).__name__})")
