#!/usr/bin/env python3
"""Exercise RustForge transports against disposable loopback service fixtures."""

import argparse
import base64
import contextlib
import json
import os
from pathlib import Path
import re
import shutil
import socket
import socketserver
import subprocess
import tempfile
import threading
import time
import uuid


ROOT = Path(__file__).resolve().parents[1]
GROUPS = ("MLKEM768", "X25519", "X25519MLKEM768")
SUITES = ("redis", "redis-cluster", "redis-failover", "cloud", "s3", "sqs", "beanstalkd", "memcached", "echo", "sns", "smtp")


def binary(value):
    path = shutil.which(value)
    if path is None:
        raise RuntimeError(f"Executable unavailable: {value}")
    return os.path.abspath(path)


def loopback_port():
    with socket.socket() as reserved:
        reserved.bind(("127.0.0.1", 0))
        return reserved.getsockname()[1]


def wait_until(condition, child, description):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        if child is not None and child.poll() is not None:
            raise RuntimeError(f"{description} exited before becoming ready")
        if condition():
            return
        time.sleep(0.05)
    raise RuntimeError(f"{description} did not become ready")


def can_connect(port):
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.2):
            return True
    except OSError:
        return False


def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()


@contextlib.contextmanager
def serve(handler, **settings):
    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), handler) as server:
        for name, value in settings.items():
            setattr(server, name, value)
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server
        finally:
            server.shutdown()
            worker.join()


class SmtpFixture(socketserver.StreamRequestHandler):
    def reply(self, response):
        self.wfile.write(response + b"\r\n")
        self.wfile.flush()

    def handle(self):
        self.request.settimeout(10)
        self.reply(b"220 localhost fixture")
        authorized = False
        while request := self.rfile.readline(65536).rstrip(b"\r\n"):
            if request.startswith(b"EHLO "):
                self.reply(b"250-localhost\r\n250 AUTH PLAIN")
            elif request.startswith(b"AUTH PLAIN "):
                authorized = base64.b64decode(request.split()[2]) == b"\x00local-test\x00fixture-only"
                self.reply(b"235 authenticated" if authorized else b"535 invalid credentials")
            elif authorized and request.startswith(b"MAIL FROM:"):
                self.reply(b"250 accepted")
            elif authorized and request.startswith(b"RCPT TO:") and b"inbox@example.test" in request:
                self.reply(b"250 accepted")
            elif authorized and request == b"DATA":
                self.reply(b"354 send message")
                content = bytearray()
                while line := self.rfile.readline(65536):
                    if line == b".\r\n":
                        break
                    content.extend(line)
                    if len(content) > 1024 * 1024:
                        raise ValueError("SMTP test message too large")
                if b"Local fixture" not in content:
                    self.reply(b"550 unexpected message")
                    return
                with self.server.deliveries_lock:
                    self.server.deliveries.append(bytes(content))
                self.reply(b"250 accepted")
            elif request == b"QUIT":
                self.reply(b"221 bye")
                return
            else:
                self.reply(b"500 fixture rejects this request")


def openssl_options(open_ssl, endpoint, ca):
    return [
        open_ssl, "s_client", "-tls1_3", "-groups", "MLKEM768",
        "-verify_return_error", "-verify_ip", "127.0.0.1", "-CAfile",
        str(ca), "-connect", endpoint,
    ]


class MemcachedSidecar(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.settimeout(15)
        with subprocess.Popen(
            self.server.command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.server.log,
            bufsize=0,
        ) as child:
            def send():
                try:
                    with child.stdin:
                        while data := self.request.recv(65536):
                            remaining = memoryview(data)
                            while remaining:
                                remaining = remaining[child.stdin.write(remaining):]
                except OSError:
                    pass

            sender = threading.Thread(target=send, daemon=True)
            sender.start()
            try:
                while data := child.stdout.read(65536):
                    self.request.sendall(data)
            except OSError:
                pass
            finally:
                try:
                    self.request.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                stop(child)
                sender.join()


class Runner:
    def __init__(self, args, work):
        self.args = args
        self.work = work
        self.services = contextlib.ExitStack()
        self.cargo = binary(args.cargo)
        self.env = dict(os.environ)
        self.env.setdefault("CARGO_NET_OFFLINE", "true")
        self.env.setdefault("CARGO_BUILD_JOBS", "2")
        self.env["NO_PROXY"] = self.env["no_proxy"] = "127.0.0.1,localhost,::1"
        if args.tls_fixture:
            self.tls_fixture = binary(args.tls_fixture)
        elif any(suite not in {"redis-cluster", "redis-failover"} for suite in args.suite):
            self.tls_fixture = self.build_tls_fixture()

    def run(self, suite):
        with self.services:
            getattr(self, suite.replace("-", "_"))()

    def build_tls_fixture(self):
        command = [
            self.cargo, "test", "--locked", "-p", "rf-tls", "--test",
            "loopback_proxy", "--no-run", "--message-format=json",
        ]
        output = subprocess.check_output(command, cwd=ROOT, env=self.env, text=True)
        for line in output.splitlines():
            item = json.loads(line)
            if item.get("target", {}).get("name") == "loopback_proxy" and item.get("executable"):
                return item["executable"]
        raise RuntimeError("Cargo did not produce the loopback_proxy executable")

    def start(self, label, command, *, env=None):
        path = self.work / f"{label}.log"
        log = self.services.enter_context(path.open("w", encoding="utf-8"))
        child = subprocess.Popen(
            command, cwd=ROOT, env=self.env | (env or {}),
            stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
        )
        self.services.callback(stop, child)
        return child, path

    def test(self, *arguments, env=None):
        command = [self.cargo, "test", "--locked", *arguments]
        print("+", " ".join(command), flush=True)
        with subprocess.Popen(
            command, cwd=ROOT, env=self.env | (env or {}),
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace",
        ) as child:
            passed = False
            for line in child.stdout:
                print(line, end="", flush=True)
                if line.startswith("test result: ok. "):
                    count = line.removeprefix("test result: ok. ").split(" ", 1)[0]
                    passed |= count.isdecimal() and int(count) > 0
            status = child.wait()
        if status:
            raise subprocess.CalledProcessError(status, command)
        if not passed:
            raise RuntimeError("Transport test filter did not run any passing tests")

    def tls(self, label, backend, group="MLKEM768"):
        ca = self.work / f"{label}.pem"
        bound = self.work / f"{label}.addr"
        child, log = self.start(
            label,
            [self.tls_fixture, "--ignored", "--exact", "run_loopback_proxy", "--nocapture"],
            env={
                "RF_TLS_FIXTURE_LISTEN": "127.0.0.1:0",
                "RF_TLS_FIXTURE_TARGET": f"127.0.0.1:{backend}",
                "RF_TLS_FIXTURE_CA": str(ca), "RF_TLS_FIXTURE_BOUND_ADDR": str(bound),
                "RF_TLS_FIXTURE_GROUP": group,
            },
        )
        wait_until(lambda: bound.exists() and ca.exists() and ca.stat().st_size, child, label)
        return bound.read_text().strip(), ca, log

    def negotiated(self, label, log):
        count = log.read_text().count("Negotiated MLKEM768")
        if count == 0:
            raise RuntimeError(f"{label} performed no pure ML-KEM768 handshake")
        print(f"{label} negotiated ML-KEM768 on {count} connection(s)", flush=True)

    def redis(self):
        port = loopback_port()
        child, _ = self.start("redis-server", [
            binary(self.args.redis_server), "--bind", "127.0.0.1", "--port", str(port),
            "--protected-mode", "yes", "--save", "", "--appendonly", "no",
            "--dir", str(self.work),
        ])
        wait_until(lambda: can_connect(port), child, "Redis")
        for group in GROUPS:
            address, ca, log = self.tls(f"redis-{group}", port, group)
            accepted = group == "MLKEM768"
            self.test(
                "-p", "rf-health", "--features", "redis-check", "--lib",
                "redis_readiness_requires_pure_ml_kem", "--", "--ignored",
                env={
                    "RF_HEALTH_TEST_TLS_REDIS_ADDR": address,
                    "RF_HEALTH_TEST_TLS_REDIS_ACCEPTED": str(accepted).lower(),
                    "SSL_CERT_FILE": str(ca),
                },
            )
            if accepted:
                pure = (address, ca, log)
            elif "Negotiated" in log.read_text():
                raise RuntimeError(f"Redis readiness negotiated forbidden {group}")
        address, ca, log = pure
        settings = {"SSL_CERT_FILE": str(ca)}
        redis_url = f"rediss://{address}"
        self.test(
            "-p", "rf-cache", "--features", "redis-backend", "--test", "named_redis_stores",
            "named_redis_stores_exchange_typed_values_and_scope_flush", "--", "--ignored", "--exact",
            env=settings | {"RF_CACHE_TEST_REDIS_URL": redis_url},
        )
        self.test(
            "-p", "rf-horizon", "--test", "redis_supervisor",
            "operator_http_pauses_resumes_terminates_and_reads_durable_attempts", "--", "--ignored", "--exact",
            env=settings | {"RF_HORIZON_TEST_REDIS_URL": redis_url},
        )
        self.test(
            "-p", "rf-broadcast", "--features", "pusher,redis-backend", "--test", "scaled_reverb",
            "independent_reverb_nodes_share_presence_and_expire_a_crashed_node", "--", "--ignored", "--exact",
            env=settings | {"RF_REVERB_TEST_REDIS_ADDR": address, "RF_REVERB_TEST_REDIS_TLS": "1"},
        )
        self.test(
            "-p", "rf-scheduler", "--features", "redis-locks", "--lib", "redis_tests", "--", "--ignored",
            env=settings | {"RF_SCHEDULER_TEST_REDIS_URL": redis_url},
        )
        self.test(
            "-p", "rf-queue", "--features", "redis-tls", "--test", "redis_class_routing",
            "named_route_pushes_to_a_redis_worker", "--", "--ignored", "--exact",
            env=settings | {"RF_QUEUE_TEST_REDIS_URL": redis_url},
        )
        self.test(
            "-p", "rf-ratelimit", "--features", "redis-backend", "--lib",
            "redis::tests::test_redis_concurrent_clients_enforce_one_shared_limit", "--", "--ignored", "--exact",
            env=settings | {"RF_RATELIMIT_TEST_REDIS_URL": redis_url},
        )
        self.negotiated("Redis", log)

    def redis_failover(self):
        fixtures = [
            ("rf-cache", "failover", "RF_CACHE_FAILOVER_TEST_ADDR"),
            ("rf-queue", "redis_failover", "RF_QUEUE_FAILOVER_TEST_ADDR"),
        ]
        for package, target, variable in fixtures:
            # The cache case changes eviction settings, so the queue test gets
            # its own Redis instance and no shared CI service is reconfigured.
            port = loopback_port()
            child, _ = self.start(f"{package}-failover", [
                binary(self.args.redis_server), "--bind", "127.0.0.1",
                "--port", str(port), "--protected-mode", "yes", "--save", "",
                "--appendonly", "no", "--dir", str(self.work),
            ])
            wait_until(lambda: can_connect(port), child, f"{package} failover Redis")
            self.test("-p", package, "--features", "redis-backend", "--test", target,
                      "--", "--include-ignored", env={variable: f"127.0.0.1:{port}"})

    def redis_cluster(self):
        # Deliberately exercise the explicitly local plaintext fixture mode.
        addresses = []
        for index in range(6):
            directory = self.work / f"redis-cluster-{index}"
            directory.mkdir()
            with socket.socket() as service, socket.socket() as cluster_bus:
                service.bind(("127.0.0.1", 0))
                cluster_bus.bind(("127.0.0.1", 0))
                port, bus = service.getsockname()[1], cluster_bus.getsockname()[1]
            child, _ = self.start(f"redis-cluster-{index}", [
                binary(self.args.redis_server), "--bind", "127.0.0.1", "--port", str(port),
                "--cluster-port", str(bus), "--cluster-enabled", "yes",
                "--cluster-announce-ip", "127.0.0.1", "--dir", str(directory),
                "--save", "", "--appendonly", "no", "--requirepass", "fixture-only",
                "--masterauth", "fixture-only", "--cluster-node-timeout", "1500",
            ])
            wait_until(lambda: can_connect(port), child, "Redis Cluster fixture")
            addresses.append(f"127.0.0.1:{port}")

        cli = binary(self.args.redis_cli)
        auth = self.env | {"REDISCLI_AUTH": "fixture-only"}
        subprocess.run(
            [cli, "--cluster", "create", *addresses, "--cluster-replicas", "1", "--cluster-yes"],
            env=auth, timeout=40, check=True,
        )

        def ready(port):
            result = subprocess.check_output(
                [cli, "-p", port, "INFO", "replication"], env=auth, timeout=3,
            )
            return b"role:master" in result or b"master_link_status:up" in result

        for address in addresses:
            port = address.rsplit(":", 1)[-1]
            deadline = time.monotonic() + 25
            while not ready(port):
                if time.monotonic() >= deadline:
                    raise RuntimeError("Redis Cluster fixture replica did not synchronize")
                time.sleep(0.1)

        settings = {
            "RF_REDIS_CLUSTER_TEST_NODES": ",".join(addresses),
            "RF_REDIS_CLUSTER_TEST_AUTH": "1",
        }
        for package, target, name in [
            ("rf-cache", "cluster", "primary_only_reads_and_primary_promotion_preserve_the_cluster_cache"),
            ("rf-ratelimit", "redis_cluster", "cluster_limit_is_atomic_across_clients_and_namespaces"),
        ]:
            self.test(
                "-p", package, "--features", "redis-cluster", "--test", target, name,
                "--", "--ignored", "--exact", env=settings,
            )

    def s3(self):
        backend = loopback_port()
        objects = self.work / "objects"
        (objects / "test-bucket").mkdir(parents=True)
        empty = self.work / "rclone.conf"
        empty.touch()
        rclone, _ = self.start("rclone", [
            binary(self.args.rclone), "--config", str(empty), "serve", "s3",
            str(objects), "--addr", f"127.0.0.1:{backend}", "--auth-key", "minioadmin,minioadmin",
        ])
        wait_until(lambda: can_connect(backend), rclone, "S3 fixture")
        self.test(
            "-p", "rf-storage", "--lib", "s3::tests::presigned_upload_roundtrips_through_the_s3_http_endpoint",
            "--", "--ignored", "--exact",
            env={"RF_S3_TEST_ADDR": f"127.0.0.1:{backend}", "RF_S3_TEST_PASSWORD": "minioadmin"},
        )
        address, ca, log = self.tls("s3", backend)
        self.test(
            "-p", "rf-storage", "--lib", "s3::tests::test_s3_operations", "--", "--ignored", "--exact",
            env={"RF_S3_TEST_ADDR": address, "RF_S3_TEST_CA_PEM": str(ca),
                 "RF_S3_TEST_PASSWORD": "minioadmin"},
        )
        self.negotiated("S3", log)
        self.test(
            "-p", "rf-upload", "--features", "s3-images", "--test", "storage_images",
            "transforms_an_s3_object_and_publishes_the_result_back_to_s3", "--", "--ignored", "--exact",
            env={"RF_S3_TEST_ADDR": address, "RF_S3_TEST_CA_PEM": str(ca),
                 "RF_S3_TEST_ACCESS_KEY": "minioadmin", "RF_S3_TEST_PASSWORD": "minioadmin"},
        )

    def cloud(self):
        self.s3()
        self.sqs()

    def sqs(self):
        backend = loopback_port()
        address, ca, log = self.tls("sqs", backend)
        sqs_port = address.rsplit(":", 1)[1]
        config = self.work / "elasticmq.conf"
        inner_port = 9324 if self.args.elasticmq_image else backend
        inner_host = "0.0.0.0" if self.args.elasticmq_image else "127.0.0.1"
        config.write_text(
            'include classpath("application.conf")\n'
            f'node-address {{ protocol = https, host = "127.0.0.1", port = {sqs_port}, context = "" }}\n'
            f'rest-sqs {{ bind-port = {inner_port}, bind-hostname = "{inner_host}" }}\n'
            'rest-stats { enabled = false }\nqueues { rustforge = {} }\n',
            encoding="utf-8",
        )
        if self.args.elasticmq_jar:
            jar = Path(self.args.elasticmq_jar).resolve(strict=True)
            child, _ = self.start("elasticmq", [
                binary(self.args.java), "-Xms32m", "-Xmx256m", f"-Dconfig.file={config}",
                "-jar", str(jar),
            ])
        else:
            docker = binary(self.args.docker)
            name = "rf-service-transports-" + uuid.uuid4().hex[:12]
            image = self.args.elasticmq_image
            subprocess.run([docker, "image", "inspect", image], stdout=subprocess.DEVNULL, timeout=20, check=True)
            remove = [docker, "rm", "-f", name]
            self.services.callback(subprocess.run, remove, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=20)
            child, _ = self.start("elasticmq", [
                docker, "run", "--rm", "--pull=never", "--name", name,
                "--memory", "512m", "--cpus", "1",
                "-p", f"127.0.0.1:{backend}:{inner_port}", "-v",
                f"{config}:/opt/elasticmq.conf:ro", image,
            ])
        wait_until(lambda: can_connect(backend), child, "SQS fixture")
        for key in tuple(self.env):
            if key.startswith("AWS_"):
                del self.env[key]
        self.test(
            "-p", "rf-queue", "--features", "sqs", "--lib",
            "drivers::sqs::tests", "--", "--include-ignored",
            env={
                "AWS_ENDPOINT_URL_SQS": f"https://{address}",
                "TEST_SQS_QUEUE_URL": f"https://{address}/000000000000/rustforge",
                "RF_SQS_TEST_CA_PEM": str(ca), "AWS_REGION": "us-east-1",
                "AWS_ACCESS_KEY_ID": "fixtureonly", "AWS_SECRET_ACCESS_KEY": "fixtureonly",
                "AWS_EC2_METADATA_DISABLED": "true", "AWS_CONFIG_FILE": str(self.work / "aws-config"),
                "AWS_SHARED_CREDENTIALS_FILE": str(self.work / "aws-credentials"),
            },
        )
        self.negotiated("SQS", log)

    def memcached(self):
        port = loopback_port()
        command = [
            binary(self.args.memcached), "-l", "127.0.0.1", "-U", "0",
            "-p", str(port),
        ]
        if hasattr(os, "geteuid") and os.geteuid() == 0:
            command.extend(["-u", "nobody"])
        child, _ = self.start("memcached-server", command)
        wait_until(lambda: can_connect(port), child, "Memcached")
        openssl = binary(self.args.openssl)
        for group in GROUPS[1:]:
            address, ca, log = self.tls(f"memcached-{group}", port, group)
            probe = subprocess.run(
                openssl_options(openssl, address, ca), input=b"", capture_output=True,
                check=False, timeout=10,
            )
            if probe.returncode == 0 or b"handshake failure" not in probe.stderr or "Negotiated" in log.read_text():
                raise RuntimeError(f"Unexpected Memcached TLS result against {group}: {probe.stderr.decode(errors='replace')}")
        address, ca, log = self.tls("memcached-pure", port)
        with (self.work / "sidecar.log").open("wb") as sidecar_log:
            command = openssl_options(openssl, address, ca) + ["-quiet", "-no_ign_eof"]
            with serve(MemcachedSidecar, command=command, log=sidecar_log) as sidecar:
                port = sidecar.server_address[1]
                self.test(
                    "-p", "rf-cache", "--features", "memcached", "--lib",
                    "drivers::memcached::tests::", "--", "--include-ignored",
                    env={"RF_MEMCACHED_TEST_URL": f"memcache://127.0.0.1:{port}"},
                )
        self.negotiated("Memcached sidecar", log)

    def beanstalkd(self):
        backend = loopback_port()
        child, _ = self.start("beanstalkd", [binary(self.args.beanstalkd), "-l", "127.0.0.1", "-p", str(backend)])
        wait_until(lambda: can_connect(backend), child, "Beanstalkd")
        address, ca, log = self.tls("beanstalkd-pure", backend)
        self.test(
            "-p", "rf-queue", "--features", "beanstalkd", "--test", "beanstalkd", "--", "--include-ignored",
            env={"RF_BEANSTALKD_TEST_ADDR": address, "RF_BEANSTALKD_TEST_CA": str(ca)},
        )
        self.negotiated("Beanstalkd", log)
        for group in GROUPS[1:]:
            address, ca, log = self.tls(f"beanstalkd-{group}", backend, group)
            self.test(
                "-p", "rf-queue", "--features", "beanstalkd", "--test", "beanstalkd",
                "beanstalkd_tls_peer_compatibility", "--", "--ignored", "--exact",
                env={"RF_BEANSTALKD_TEST_ADDR": address, "RF_BEANSTALKD_TEST_CA": str(ca),
                     "RF_BEANSTALKD_TEST_ACCEPTED": "false"},
            )
            if "Negotiated" in log.read_text():
                raise RuntimeError(f"Beanstalkd negotiated forbidden {group}")

    def echo(self):
        self.test(
            "-p", "rf-echo", "--features", "encrypted-channels", "--test", "reverb_protocol",
            "reverb_protocol_clients_require_pure_ml_kem_for_tls", "--", "--ignored", "--exact",
            env={"RF_TLS_FIXTURE_BIN": self.tls_fixture},
        )

    def sns(self):
        self.test(
            "-p", "rf-mail", "--features", "ses-bounce,bounce-sql", "--lib",
            "bounce::ses::tests", "--", "--include-ignored", "--nocapture",
            env={"RF_TLS_FIXTURE_BIN": self.tls_fixture, "RF_TEST_OPENSSL": binary(self.args.openssl)},
        )

    def smtp(self):
        with serve(SmtpFixture, deliveries=[], deliveries_lock=threading.Lock()) as server:
            for group in GROUPS:
                address, ca, log = self.tls(f"smtp-{group}", server.server_address[1], group)
                accepted = group == "MLKEM768"
                self.test(
                    "-p", "rf-auth-scaffolding", "--features", "email", "--test", "pq_smtp", "--",
                    "--ignored", "--exact", "authentication_mail_uses_only_pure_ml_kem",
                    env={
                        "RF_AUTH_TEST_SMTP_ADDR": address, "RF_AUTH_TEST_SMTP_CA": str(ca),
                        "RF_AUTH_TEST_SMTP_ACCEPTED": str(accepted).lower(),
                    },
                )
                if accepted:
                    self.negotiated("SMTP", log)
                elif "Negotiated" in log.read_text():
                    raise RuntimeError(f"SMTP negotiated forbidden {group}")
            with server.deliveries_lock:
                if len(server.deliveries) != 1:
                    raise RuntimeError("Expected one authenticated SMTP delivery")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suite", action="append", required=True, choices=SUITES, help="Repeat for multiple suites")
    parser.add_argument("--logs", type=Path, help="Retain logs in a new directory")
    parser.add_argument("--cargo", default="cargo")
    parser.add_argument("--tls-fixture", help="Reuse an already built loopback_proxy test binary")
    parser.add_argument("--redis-server", default="redis-server")
    parser.add_argument("--redis-cli", default="redis-cli")
    parser.add_argument("--rclone", default="rclone")
    parser.add_argument("--memcached", default="memcached")
    parser.add_argument("--beanstalkd", default="beanstalkd")
    parser.add_argument("--openssl", default="openssl")
    parser.add_argument("--java", default="java")
    parser.add_argument("--docker", default="docker")
    elastic = parser.add_mutually_exclusive_group()
    elastic.add_argument("--elasticmq-jar", help="Local ElasticMQ server JAR")
    elastic.add_argument("--elasticmq-image", help="Preloaded ElasticMQ Docker image pinned by digest or image ID")
    args = parser.parse_args()
    if {"cloud", "sqs"}.intersection(args.suite) and not (args.elasticmq_jar or args.elasticmq_image):
        parser.error("cloud and sqs suites require --elasticmq-jar or --elasticmq-image")
    if args.elasticmq_image and not re.search(r"(?:^|@)sha256:[0-9a-f]{64}$", args.elasticmq_image):
        parser.error("--elasticmq-image must identify an immutable local image")
    with contextlib.ExitStack() as stack:
        work = args.logs.resolve() if args.logs else Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="rf-transports-")))
        if args.logs:
            work.mkdir(parents=True, exist_ok=False)
        runner = Runner(args, work)
        for suite in dict.fromkeys(args.suite):
            runner.run(suite)


if __name__ == "__main__":
    main()
