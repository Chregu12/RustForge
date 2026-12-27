"""Run the Precognition fixture in a private ChromeDriver session."""

from http.client import HTTPConnection
import json
import os
from pathlib import Path
from queue import Queue
import re
import signal
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic, sleep


def webdriver(port, method, path, data=None, *, timeout=15):
    connection = HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        body = None if data is None else json.dumps(data).encode()
        connection.request(method, path, body, {"Content-Type": "application/json"})
        response = connection.getresponse()
        if response.status != 200:
            raise RuntimeError(f"WebDriver returned HTTP {response.status}")
        return json.load(response)["value"]
    finally:
        connection.close()


def run(driver_path, origin):
    with TemporaryDirectory(prefix="rf-precognition-") as profile, socket.socket() as proxy:
        # The browser can reach the test origin only. All other connections
        # go to an unlistened loopback port.
        proxy.bind(("127.0.0.1", 0))
        child = subprocess.Popen(
            [driver_path, "--port=0", "--log-level=WARNING"],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            text=True, start_new_session=os.name == "posix",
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
            if chrome := os.getenv("RF_PRECOGNITION_CHROME_BIN"):
                options["binary"] = str(Path(chrome).resolve(strict=True))
            opened = webdriver(port, "POST", "/session", {"capabilities": {"alwaysMatch": {
                "browserName": "chrome", "goog:chromeOptions": options,
                "timeouts": {"pageLoad": 10000, "script": 5000},
            }}})
            session = f'/session/{opened["sessionId"]}'
            webdriver(port, "POST", session + "/url", {"url": origin + "/"})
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
                    try:
                        webdriver(port, "DELETE", session, timeout=5)
                    except TimeoutError:
                        # A completed workflow must survive a hung driver shutdown.
                        pass
            finally:
                if os.name == "posix":
                    try:
                        os.killpg(child.pid, signal.SIGTERM)
                    except ProcessLookupError:
                        pass
                elif os.name == "nt" and child.poll() is None:
                    try:
                        subprocess.run(
                            ["taskkill", "/PID", str(child.pid), "/T", "/F"],
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                            timeout=5, check=False,
                        )
                    except subprocess.TimeoutExpired:
                        pass
                if child.poll() is None:
                    try:
                        child.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        if os.name == "posix":
                            os.killpg(child.pid, signal.SIGKILL)
                        else:
                            child.kill()
                        child.wait(timeout=5)
                reader.join(timeout=2)
                child.stdout.close()


if __name__ == "__main__":
    try:
        run(*sys.argv[1:])
    except RuntimeError as error:
        sys.exit(f"Precognition browser test: {error}")
    except Exception as error:
        sys.exit(f"Precognition browser test could not run ({type(error).__name__})")
