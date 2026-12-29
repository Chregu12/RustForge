"""Check file uploads and downloads on two instances with a disposable S3 bucket."""

import argparse
from contextlib import closing, contextmanager
from functools import partial
from http.client import HTTPConnection
import os
from pathlib import Path
import secrets
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import time

from reference_app import databases, running_app


def ports():
    reserved = []
    try:
        for service in ("master", "volume", "filer", "s3"):
            for suffix in ("port", "port.grpc"):
                sock = socket.socket()
                reserved.append(sock)
                sock.bind(("127.0.0.1", 0))
                yield f"-{service}.{suffix}={sock.getsockname()[1]}"
    finally:
        for sock in reserved:
            sock.close()


def private_s3(weed, work):
    """Start only private loopback services, with a new bucket and test credentials."""
    work.mkdir()
    total, _, available = shutil.disk_usage(work)
    if available * 100 < total:
        raise RuntimeError("SeaweedFS mini requires at least 1% free space. "
                           "Use --scratch-dir on a different test filesystem.")
    args = list(ports())
    port = int(next(arg.split("=")[1] for arg in args if arg.startswith("-s3.port=")))
    bucket = "rf-uploads"
    config = dict(RF_STORAGE_DISK="s3", S3_BUCKET=bucket, S3_REGION="us-east-1",
                  S3_ACCESS_KEY_ID=secrets.token_hex(10), S3_SECRET_ACCESS_KEY=secrets.token_hex(24),
                  S3_ENDPOINT=f"http://127.0.0.1:{port}")
    env = dict(PATH=os.environ["PATH"], HOME=str(work), TMPDIR=str(work),
               AWS_ACCESS_KEY_ID=config["S3_ACCESS_KEY_ID"],
               AWS_SECRET_ACCESS_KEY=config["S3_SECRET_ACCESS_KEY"])
    command = [str(weed.resolve()), "mini", "-ip=127.0.0.1", "-ip.bind=127.0.0.1",
               "-dir=" + str(work), "-bucket=" + bucket, "-admin.ui=false",
               "-master.telemetry=false", "-webdav=false", "-mq.broker=false",
               "-vector=false", "-volume.max=8", "-master.volumeSizeLimitMB=64",
               "-s3.port.iceberg=0", "-s3.port.lance=0",
               "-grpc.localSocketDir=" + str(work),
               "-filer.localSocket=" + str(work / "filer.sock"),
               "-s3.localSocket=" + str(work / "s3.sock"), *args]
    return config, partial(run_bucket, work, command, env, config, port, bucket)


def bucket_is_writable(url, env):
    auth = f'user = "{env["AWS_ACCESS_KEY_ID"]}:{env["AWS_SECRET_ACCESS_KEY"]}"\n'
    command = ["curl", "-q", "--config", "-", "--noproxy", "*",
               "--aws-sigv4", "aws:amz:us-east-1:s3", "--silent",
               "--max-time", "2", "--output", os.devnull, "--write-out", "%{http_code}"]

    def run(method, status, *args):
        result = subprocess.run(
            [*command, "-X", method, *args, url], input=auth, text=True,
            stdout=subprocess.PIPE, check=False,
        )
        return result.returncode == 0 and result.stdout == status

    return run("PUT", "200", "--data-binary", "ready") and run("DELETE", "204")


@contextmanager
def run_bucket(work, command, env, config, port, bucket):
    with (work / "log").open("a") as log, subprocess.Popen(
            command, cwd=work, env=env, stdout=log, stderr=subprocess.STDOUT) as server:
        try:
            deadline = time.monotonic() + 45
            while time.monotonic() < deadline:
                if server.poll() is not None:
                    raise RuntimeError("SeaweedFS stopped during startup. Check the weed mini version.")
                try:
                    with closing(HTTPConnection("127.0.0.1", port, timeout=2)) as http:
                        http.request("HEAD", "/" + bucket)
                        status = http.getresponse().status
                        if status == 403:
                            # Anonymous access may be denied before the
                            # bucket's volumes become writable.
                            url = config["S3_ENDPOINT"] + "/" + bucket + "/fixture-ready"
                            if bucket_is_writable(url, env):
                                break
                        if status == 200:
                            raise AssertionError("anonymous bucket access must be disabled")
                except OSError:
                    pass
                time.sleep(0.2)
            else:
                raise TimeoutError("The private SeaweedFS endpoint did not become writable")
            yield server
        finally:
            if server.poll() is None:
                server.terminate()
                try:
                    server.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait()


def verify(binary, work, database, storage, server, start_bucket):
    jwt = secrets.token_hex(32)
    replicas = [work / "node1", work / "node2"]
    for path in replicas:
        path.mkdir()

    def node(index):
        return running_app(binary, replicas[index], database, jwt, worker=False, storage=storage)

    with node(0) as first, node(1) as second:
        credentials = {"email": "reader@example.org", "password": secrets.token_hex(18)}
        first.request("POST", "/auth/register", 201, credentials)
        token = first.request("POST", "/auth/login", 200, credentials)["token"]
        template = (b'--rf\r\nContent-Disposition: form-data; name="file"; filename="report.bin"\r\n'
                    b'Content-Type: application/octet-stream\r\n\r\n%s\r\n--rf--\r\n')
        data = b"\x00RF\xff" + secrets.token_bytes(64)
        stored = first.request("POST", "/upload", 201, template % data, token)
        url = stored["storage_url"]
        assert second.request("GET", url, 200, token=token) == data
        second.request("GET", url, 401)
        empty = second.request("POST", "/upload", 201, template % b"", token)
        assert empty["storage_url"] != url
        assert first.request("GET", empty["storage_url"], 200, token=token) == b""
        assert first.request("GET", url, 200, token=token) == data
        for path in replicas:
            assert not (path / "storage").exists()
        print("Two replicas exchanged binary and empty objects without a local disk", flush=True)

    with node(1) as restarted:
        assert restarted.request("GET", url, 200, token=token) == data
        print("The second instance read the same object after restarting")
        server.terminate()
        server.wait(timeout=15)
        report = restarted.request("GET", "/health/ready", 503)
        assert any(c["name"] == "storage" and c["status"] == "unhealthy" for c in report["checks"])
        restarted.request("GET", "/health/live", 200)
        restarted.request("POST", "/upload", 503, template % data, token)
        assert not (replicas[1] / "storage").exists()
        if isinstance(database, Path):
            with closing(sqlite3.connect(database)) as db:
                pending = db.execute("SELECT id FROM files WHERE ready = 0").fetchall()
                assert len(pending) == 1
            restarted.request("GET", f"/storage/{pending[0][0]}", 404, token=token)
        print("Storage outage failed readiness, kept liveness and left uploads private")
        with start_bucket():
            restarted.wait_ready()
            assert restarted.request("GET", url, 200, token=token) == data
            new = restarted.request("POST", "/upload", 201, template % b"recovered", token)
            assert restarted.request("GET", new["storage_url"], 200, token=token) == b"recovered"
            print("Readiness, reads and writes recovered without restarting the app")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--postgres-bin", type=Path)
    parser.add_argument("--scratch-dir", type=Path, default=Path("/tmp"),
                        help="parent of the private fixture directory")
    parser.add_argument("--weed", type=Path, required=True, help="SeaweedFS 4.57 binary")
    parser.add_argument("--test-facade", action="store_true", help="also run the Rust disk test")
    args = parser.parse_args()
    if not __debug__ or os.getenv("SMOKE_PORT"):
        parser.error("enable Python assertions and leave SMOKE_PORT unset")
    with tempfile.TemporaryDirectory(prefix="rf-s3-", dir=args.scratch_dir) as tmp:
        work = Path(tmp)
        with databases(work, args.postgres_bin) as (database, _, _):
            storage, start_bucket = private_s3(args.weed, work / "bucket")
            with start_bucket() as server:
                if args.test_facade:
                    fixture = dict(os.environ, RF_FIXTURE_PORT=storage["S3_ENDPOINT"].rsplit(":", 1)[1],
                                   RF_FIXTURE_ID=storage["S3_ACCESS_KEY_ID"],
                                   RF_FIXTURE_SECRET=storage["S3_SECRET_ACCESS_KEY"])
                    result = subprocess.run([
                        "cargo", "test", "--locked", "--color", "never", "-p", "rf",
                        "--no-default-features", "--features", "s3",
                        "--test", "storage_s3", "--", "--ignored",
                    ], env=fixture, text=True, stdout=subprocess.PIPE)
                    print(result.stdout, flush=True)
                    if result.returncode or "1 passed" not in result.stdout:
                        raise AssertionError("named S3 facade test failed or was skipped")
                verify(args.binary, work, database, storage, server, start_bucket)


if __name__ == "__main__":
    main()
