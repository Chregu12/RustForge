#!/usr/bin/env python3
"""Run the Mongo model integration test on a disposable local replica set."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import tempfile
import time
from urllib.parse import quote, urlencode


ROOT = Path(__file__).resolve().parents[1]
TEST = "scoped_mongo_models_relations_events_pagination_and_transactions"


def executable(package, target, *flags):
    result = subprocess.run(
        ["cargo", "test", "--offline", "--locked", "-p", package, *flags,
         "--test", target, "--no-run", "--message-format=json"],
        cwd=ROOT, stdout=subprocess.PIPE, text=True, check=True,
    )
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if message.get("target", {}).get("name") == target and message.get("executable"):
            return Path(message["executable"])
    raise RuntimeError(f"Cargo did not report a {target} executable")


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def launch(stack, command, log, env):
    handle = stack.enter_context(log.open("w", encoding="utf-8"))
    process = subprocess.Popen(command, env=env, stdout=handle, stderr=subprocess.STDOUT)
    stack.callback(stop, process)
    return process


def wait_ready(process, ready, label):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError(f"{label} exited with code {process.returncode}")
        if ready():
            return
        time.sleep(0.1)
    raise RuntimeError(f"{label} did not become ready")


def listening(port):
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.25):
            return True
    except OSError:
        return False


def run(mongod, peer, models):
    with tempfile.TemporaryDirectory(prefix="rf-mongo-") as directory:
        scratch = Path(directory)
        database = scratch / "db"
        database.mkdir()
        mongo_log = scratch / "mongod.log"
        peer_log = scratch / "peer.log"
        address = scratch / "address"
        ca = scratch / "ca.pem"
        with socket.socket() as reserve:
            reserve.bind(("127.0.0.1", 0))
            port = reserve.getsockname()[1]
        backend = f"127.0.0.1:{port}"
        env = os.environ.copy()
        try:
            with ExitStack() as stack:
                server = launch(stack, [
                    mongod, "--bind_ip", "127.0.0.1", "--port", str(port),
                    "--dbpath", str(database), "--replSet", "tests",
                    *(["--nounixsocket"] if os.name != "nt" else []),
                    "--wiredTigerCacheSizeGB", "0.25", "--noauth",
                ], mongo_log, env)
                wait_ready(
                    server,
                    lambda: '"msg":"Waiting for connections"' in mongo_log.read_text(
                        encoding="utf-8", errors="replace"
                    ) and listening(port),
                    "MongoDB",
                )
                proxy = launch(stack, [
                    peer, "--ignored", "--exact", "run_loopback_proxy", "--nocapture",
                ], peer_log, {
                    **env, "RF_TLS_FIXTURE_LISTEN": "127.0.0.1:0",
                    "RF_TLS_FIXTURE_TARGET": backend,
                    "RF_TLS_FIXTURE_CA": str(ca),
                    "RF_TLS_FIXTURE_BOUND_ADDR": str(address),
                    "RF_TLS_FIXTURE_GROUP": "MLKEM768",
                })
                wait_ready(proxy, lambda: ca.exists() and ca.stat().st_size > 0, "TLS peer")
                edge = address.read_text(encoding="utf-8").strip()
                params = urlencode({
                    "directConnection": "true", "replicaSet": "tests", "tls": "true",
                    "tlsCAFile": str(ca), "serverSelectionTimeoutMS": "5000",
                }, quote_via=quote)
                subprocess.run([models, "--ignored", "--exact", TEST], env={
                    **env, "RF_ELOQUENT_MONGO_FIXTURE_BACKEND": backend,
                    "RF_ELOQUENT_MONGO_URL": f"mongodb://{edge}/?{params}",
                }, timeout=60, check=True)
                if "Negotiated MLKEM768" not in peer_log.read_text(encoding="utf-8"):
                    raise RuntimeError("TLS peer did not report MLKEM768")
        except (OSError, RuntimeError, subprocess.SubprocessError):
            for log in (mongo_log, peer_log):
                if log.exists():
                    print(f"\n{log.name}:\n" + "\n".join(
                        log.read_text(encoding="utf-8", errors="replace").splitlines()[-20:]
                    ))
            raise
    print("MongoDB replica-set model tests passed with TLS 1.3 MLKEM768")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mongod", default="mongod", help="MongoDB 8 executable or PATH name")
    parser.add_argument("--peer-bin", type=Path, help="optional prebuilt rf-tls loopback_proxy")
    parser.add_argument("--models-bin", type=Path, help="optional prebuilt rf-eloquent mongo_models")
    args = parser.parse_args()
    mongod = shutil.which(args.mongod)
    if not mongod:
        parser.error("mongod not found. Supply a local MongoDB 8 executable with --mongod.")
    peer = args.peer_bin or executable("rf-tls", "loopback_proxy")
    models = args.models_bin or executable("rf-eloquent", "mongo_models", "--features", "mongodb")
    run(Path(mongod).resolve(), peer.resolve(), models.resolve())


if __name__ == "__main__":
    def interrupted(_signal, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, interrupted)
    main()
