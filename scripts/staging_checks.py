"""End-to-end checks against isolated Linux services. No external provider calls."""
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPException
from staging_tls import Connection, executable
import json
from math import ceil
from pathlib import Path
import re
import secrets
import ssl
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep


def check(ok, description):
    if not ok:
        raise RuntimeError(description)


def eventually(probe, timeout, description):
    deadline = monotonic() + timeout
    while True:
        try:
            if probe():
                return
        except ssl.SSLCertVerificationError:
            raise
        except (OSError, HTTPException, subprocess.CalledProcessError):
            pass
        if monotonic() >= deadline:
            raise RuntimeError(description)
        sleep(0.5)


class Probe:
    def __init__(self, stage):
        self.stage = stage
        self.ca = stage.secrets / "ca.pem"
        executable()

    def connect(self):
        return Connection(self.stage.port, self.ca)

    def send(self, method, path, status=200, token=None, data=None, headers=None, *, raw=False):
        headers = dict(headers or {})
        if token:
            headers["Authorization"] = "Bearer " + token
        if isinstance(data, dict):
            data = json.dumps(data).encode()
            headers["Content-Type"] = "application/json"
        connection = self.connect()
        try:
            connection.request(method, path, data, headers)
            reply = connection.getresponse()
            body = reply.read()
            check(reply.status == status, f"{method} {path} expected {status}, received {reply.status}")
            if path == "/auth/login" and status == 200:
                check(reply.getheader("Cache-Control") == "no-store", "Login response may be cached")
            return body if raw or not body or status >= 400 else json.loads(body)
        finally:
            connection.close()

    def ready(self, timeout=45):
        def available():
            conn = self.connect()
            try:
                conn.request("GET", "/posts")
                response = conn.getresponse()
                return response.status == 200 and isinstance(json.loads(response.read()), list)
            finally:
                conn.close()
        eventually(available, timeout, "Staging API did not become ready over verified TLS")

    def internal(self, path, status=False):
        return self.stage.execute("app", "rf-transport", "get", "--ca", "/run/secrets/ca",
                                  "--path", path, *(["--status"] if status else []))

    def database_transport(self):
        sql = """SELECT count(*) > 0 AND bool_and(ssl AND version='TLSv1.3')
                     AND current_setting('ssl_groups')='MLKEM768'
                 FROM pg_stat_ssl JOIN pg_stat_activity USING(pid)
                 WHERE usename='rf_app' AND client_addr IS NOT NULL"""
        result = self.stage.execute("postgres", "psql", "-X", "-qAtw", "-U", "postgres",
                                    "-d", "rustforge", "-c", sql)
        check(result.strip() == b"t", "Unexpected PostgreSQL client transport")

    def accounts(self):
        identities = []
        for _ in range(2):
            credentials = {"email": f"stage-{secrets.token_hex(10)}@example.test",
                           "password": secrets.token_urlsafe(24)}
            account = self.send("POST", "/auth/register", 201, data=credentials)
            check(set(account) == {"id", "email"} and account["email"] == credentials["email"],
                  "Registration returned an invalid account")
            auth = self.send("POST", "/auth/login", data=credentials)
            check(auth["user_id"] == account["id"], "Wrong login identity")
            identities.append((credentials, auth["token"]))
        return identities

    def await_mail(self, emails):
        def delivered():
            mailbox = json.loads(self.stage.execute(
                "smtp", "curl", "--noproxy", "*", "-fsS", "--max-time", "6",
                "http://127.0.0.1:8025/api/v1/messages?limit=100"))
            counts = Counter(address["Address"] for message in mailbox["messages"]
                             for address in message["To"])
            return all(counts[email] == 1 for email in emails)
        eventually(delivered, 40, "Expected one authenticated STARTTLS delivery per account")

    def validate_persistence(self, fixture):
        self.send("GET", "/me", 401, fixture["revoked"])
        self.send("GET", "/me", 200, fixture["owner"])
        self.send("GET", fixture["file"], 404, fixture["other"])
        check(self.send("GET", fixture["file"], 200, fixture["owner"], raw=True) == fixture["content"],
              "Private file did not survive")
        check(self.send("GET", fixture["post"])["title"] == fixture["title"], "Post did not survive")


def verify_handshakes(stage):
    """Prove the public and internal TLS endpoints negotiate only the required group."""
    return _verify_handshakes(stage, ("ingress", "app", "postgres", "smtp"))


def verify_ingress(stage):
    """Run independent positive and negative probes against the HTTPS listener."""
    return _verify_handshakes(stage, ("ingress",))


def _verify_handshakes(stage, layers):
    for layer in layers:
        for group in ("MLKEM768", "X25519MLKEM768", "X25519"):
            command = ["openssl", "s_client", "-brief", "-tls1_3", "-groups", group,
                       "-no_ticket", "-verify_ip", "127.0.0.1", "-verify_return_error"]
            options = dict(stdin=subprocess.DEVNULL, stderr=subprocess.STDOUT, timeout=25)
            try:
                if layer == "ingress":
                    command += ["-connect", f"127.0.0.1:{stage.port}", "-CAfile",
                                str(stage.secrets / "ca.pem")]
                    output = subprocess.run(command, check=True, stdout=subprocess.PIPE,
                                            **options).stdout
                elif layer == "postgres":
                    output = stage.execute("postgres", *command, "-connect", "127.0.0.1:5432",
                                           "-starttls", "postgres", "-CAfile",
                                           "/run/secrets/ca", **options)
                else:
                    if layer == "app":
                        command += ["-connect", "127.0.0.1:3000"]
                    else:
                        index = command.index("-verify_ip")
                        command[index:index + 2] = ["-verify_hostname", "mailpit"]
                        command += ["-connect", "mailpit:1025", "-starttls", "smtp",
                                    "-servername", "mailpit"]
                    output = stage.compose("run", "--rm", "--no-deps", "-T", "tls-probe",
                                           *command[1:], "-CAfile", "/run/secrets/ca", **options)
            except subprocess.CalledProcessError as error:
                check(group != "MLKEM768" and b"handshake failure" in error.stdout.lower(),
                      f"Unexpected handshake failure on {layer} with {group}")
                continue
            check(group == "MLKEM768" and b"TLSv1.3" in output and b"Verification: OK" in output
                  and re.search(rb"(?im)^Negotiated TLS1\.3 group:\s*MLKEM768\s*$", output)
                  and re.search(rb"(?im)^Signature type:\s*ML-?DSA-?65\s*$", output),
                  f"Unexpected negotiated parameters on {layer} with {group}")
    return dict(verified_endpoints=list(layers), protocol="TLSv1.3", group="MLKEM768",
                signature="ML-DSA-65", rejected_groups=["X25519MLKEM768", "X25519"])


def account_journey(probe):
    """Exercise the same production API through a gateway or a direct TLS listener."""
    probe.send("GET", "/me", 401)
    probe.send("POST", "/auth/register", 422, data={"email": "invalid", "password": "x"})
    (first, owner), (second, other) = probe.accounts()
    revoked = probe.send("POST", "/auth/login", data=first)["token"]
    probe.send("POST", "/auth/logout", 204, revoked)
    probe.send("GET", "/me", 401, revoked)
    check(probe.send("GET", "/me", 200, owner)["email"] == first["email"], "Session cross-talk")
    title = "TLS – " + secrets.token_hex(6)
    data = {"title": title, "body": "Private stage rehearsal"}
    post = "/posts/" + str(probe.send("POST", "/posts", 201, owner, data)["id"])
    probe.send("PUT", post, 404, other, data)
    probe.send("DELETE", post, 404, other)
    file_bytes = secrets.token_bytes(2048)
    boundary = secrets.token_hex(32)
    body = (f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="e2e.bin"'
            '\r\nContent-Type: application/octet-stream\r\n\r\n').encode()
    body += file_bytes + f"\r\n--{boundary}--\r\n".encode()
    key = probe.send("POST", "/upload", 201, owner, body, {
        "Content-Type": f"multipart/form-data; boundary={boundary}"})["path"]
    fixture = dict(post=post, owner=owner, other=other, revoked=revoked, title=title,
                   credentials=(first, second),
                   file="/files/" + key.rsplit("/", 1)[1], content=file_bytes)
    probe.validate_persistence(fixture)
    probe.await_mail([first["email"], second["email"]])
    return fixture


def exercise(stage):
    probe = Probe(stage)
    probe.ready()
    for path in ("/", "/health/live", "/health/ready", "/metrics"):
        probe.send("GET", path, 404)
    probe.send("GET", "/posts", 421, headers={"Host": "outside.invalid"})
    fixture = account_journey(probe)
    owner, other, revoked = (fixture[key] for key in ("owner", "other", "revoked"))
    first, second = fixture["credentials"]
    probe.database_transport()
    metrics = probe.internal("/metrics")
    check(b"http_requests_total{" in metrics, "Missing internal request metrics")
    output = stage.compose("logs", "--no-color", "--tail", "500", "app", "edge", "postgres", "mailpit", "smtp")
    check(b"SMTP STARTTLS TLSv1.3 MLKEM768" in output, "Missing authenticated SMTP transport")
    for value in [owner, other, revoked, first["password"], second["password"],
                  *((stage.secrets / name).read_text(encoding="ascii").strip()
                    for name in ("jwt", "admin", "db-user", "smtp"))]:
        check(value.encode() not in metrics + output, "A credential appeared in logs or metrics")
    return dict(tls=True, protocol="TLSv1.3", key_exchange="MLKEM768", private_routes=True,
                upstream_https=True, database=True, database_tls=True, smtp_tls=True,
                account_isolation=True, logout=True,
                uploads=True, queue_and_starttls=2, internal_metrics=True, log_check=True), fixture


def load_test(stage, requests, clients, max_p95_ms, profile="public", *, fixture=None):
    check(1 <= clients <= 32 and clients <= requests <= 20_000 and max_p95_ms > 0,
          "Use 1–32 clients, at least one request per client, up to 20000 total, positive p95 limit")
    probe = Probe(stage)
    probe.ready()

    check(profile in ("public", "mixed"), "Unknown load profile")
    routes = [("GET /posts", "/posts", None, 200, lambda b: isinstance(json.loads(b), list))]
    if profile == "mixed":
        check(requests >= 6, "Mixed traffic requires at least six requests")
        if fixture is None:
            _, fixture = exercise(stage)
        owner = fixture["owner"]
        routes.extend([
            ("GET /me", "/me", owner, 200,
             lambda b: json.loads(b)["email"] == fixture["credentials"][0]["email"]),
            ("GET /posts/{id}", fixture["post"], None, 200,
             lambda b: json.loads(b)["title"] == fixture["title"]),
            ("GET /files/{id}", fixture["file"], owner, 200,
             lambda b: b == fixture["content"]),
            ("other account", fixture["file"], fixture["other"], 404, lambda b: b != fixture["content"]),
            ("revoked session", "/me", fixture["revoked"], 401, lambda b: b"email" not in b),
        ])

    def worker(batch):
        timings = []
        conn = probe.connect()
        try:
            for index in batch:
                label, path, token, status, validate = routes[index % len(routes)]
                headers = {"Authorization": "Bearer " + token} if token else {}
                start = monotonic()
                conn.request("GET", path, headers=headers)
                reply = conn.getresponse()
                body = reply.read()
                elapsed = 1000 * (monotonic() - start)
                check(reply.status == status and validate(body),
                      f"Load test for {label} expected {status}, received {reply.status}")
                timings.append((label, elapsed))
        finally:
            conn.close()
        return timings

    batches = [range(i, requests, clients) for i in range(clients)]
    start = monotonic()
    with ThreadPoolExecutor(clients) as pool:
        samples = [item for batch in pool.map(worker, batches) for item in batch]
    elapsed = monotonic() - start

    def stats(times):
        times = sorted(times)
        check(times, "Load test produced no samples")
        values = {f"p{p}_ms": times[ceil(len(times) * p / 100) - 1] for p in (50, 95, 99)}
        check(values["p95_ms"] <= max_p95_ms,
              f"Load gate failed. Observed p95 {values['p95_ms']:.3f} ms, limit {max_p95_ms} ms")
        return dict(requests=len(times), **{key: round(value, 2) for key, value in values.items()})

    check(len(samples) == requests, "Incomplete load test")
    metrics = {label: stats(ms for key, ms in samples if key == label)
               for label, *_ in routes}
    return dict(profile=profile, routes=metrics, clients=clients, max_p95_ms=max_p95_ms,
                requests_per_second=round(requests / elapsed, 1),
                **stats(ms for _, ms in samples))


def archive(stage, directory, *, inspect=None):
    """Quiesce the application across both captures, including the mail worker."""
    try:
        stage.compose("stop", "app")
        info = inspect(stage) if inspect else None
        with (directory / "database").open("xb") as database:
            stage.execute("postgres", "pg_dump", "-U", "postgres", "-d", "rustforge", "-Fc",
                          "--no-acl", "--no-owner", stdout=database)
        with (directory / "files").open("xb") as files:
            stage.compose("run", "--rm", "-T", "--no-deps", "--entrypoint", "tar", "app", "-c",
                          "-C", "/var/lib/rustforge", ".", stdout=files)
        return info
    finally:
        stage.up()


def restore(copy, directory, *, before_files=None):
    """Only a drill or a brand new recovery project may receive a restore."""
    if re.fullmatch(r"rustforge-restore-[0-9a-f]{12}", copy.project):
        check(before_files is not None, "A persistent restore requires a verified inventory")
        copy.claim_recovery()
    else:
        check(re.fullmatch(r"rustforge-drill-[0-9a-f]{12}", copy.project),
              "Restore needs a new drill project")
    copy.compose("up", "-d", "--wait", "--wait-timeout", "240", "postgres", "mailpit", timeout=300)
    with (directory / "database").open("rb") as database:
        copy.execute("postgres", "pg_restore", "-U", "rf_app", "-d", "rustforge", "--no-owner",
                     "--no-acl", "--exit-on-error", "--single-transaction", stdin=database)
    info = before_files(copy) if before_files else None
    with (directory / "files").open("rb") as files:
        copy.compose("run", "--rm", "-T", "--no-deps", "--entrypoint", "tar", "app", "-x",
                     "--no-same-owner", "--no-overwrite-dir", "-C", "/var/lib/rustforge", stdin=files)
    copy.up()
    return info


def verify_transition(stage, fixture, invalidate_sessions):
    probe = Probe(stage)
    if invalidate_sessions:
        for token in (fixture["owner"], fixture["other"], fixture["revoked"]):
            probe.send("GET", "/me", 401, token)
        owner, other = (probe.send("POST", "/auth/login", data=credentials)["token"]
                        for credentials in fixture["credentials"])
        fixture = dict(fixture, owner=owner, other=other)
    probe.validate_persistence(fixture)


def preview_upgrade(stage, candidate, invalidate_sessions):
    """Test migration against isolated volumes before starting it on the saved project."""
    from dataclasses import replace
    _, fixture = exercise(stage)
    old = stage.isolated_copy()
    copy = replace(old, image=candidate)
    check(old.project != stage.project, "Upgrade test requires a separate project")
    with TemporaryDirectory(prefix="rf-upgrade-", dir=stage.secrets.parent) as tmp:
        directory = Path(tmp)
        archive(stage, directory)
        Probe(stage).validate_persistence(fixture)
        try:
            restore(copy, directory)
            verify_transition(copy, fixture, invalidate_sessions)
            _, fresh = exercise(copy)
            if not invalidate_sessions:
                old.up()
                Probe(old).validate_persistence(fresh)
                copy.up()
                Probe(copy).validate_persistence(fresh)
        finally:
            copy.compose("down", "--volumes", "--remove-orphans")
    return fixture


def check_outage(probe, fixture):
    """A connection failure must not leak session or transaction information."""
    def health(name):
        return probe.internal("/health/" + name, status=True)
    eventually(lambda: health("ready") == b"503" and health("live") == b"200", 35,
               "Readiness or liveness did not reflect the database outage")
    probe.send("GET", "/me", 401)
    for token in (fixture["owner"], fixture["revoked"]):
        body = probe.send("GET", "/me", 503, token)
        check(json.loads(body) == {"error": "Service unavailable"},
              "Identity response disclosed information during the outage")
    probe.send("DELETE", fixture["post"], 503, fixture["owner"])
    pending = {"email": f"outage-{secrets.token_hex(12)}@example.test",
               "password": secrets.token_urlsafe(24)}
    rejected = probe.send("POST", "/auth/register", 503, data=pending)
    check(json.loads(rejected) == {"error": "Service unavailable"},
          "Unexpected registration response during the outage")
    return pending


def check_recovery(probe, pending):
    probe.ready(timeout=75)
    probe.send("POST", "/auth/login", 401, data=pending)
    probe.send("POST", "/auth/register", 201, data=pending)
    probe.send("POST", "/auth/register", 409, data=pending)
    probe.await_mail([pending["email"]])


def drill(stage):
    """Rehearse loss of PostgreSQL on a separate project with restored data."""
    result, fixture = exercise(stage)
    copy = stage.isolated_copy()
    check(copy.project != stage.project, "Refusing to replace live volumes")
    with TemporaryDirectory(prefix="rf-stage-backup-", dir=stage.secrets.parent) as tmp:
        directory = Path(tmp)
        archive(stage, directory)
        Probe(stage).validate_persistence(fixture)
        try:
            restore(copy, directory)
            probe = Probe(copy)
            probe.validate_persistence(fixture)
            result.update(restore=True, restart=True, revocation_persisted=True)
            if stage.previous and stage.previous != stage.image:
                from dataclasses import replace
                previous = replace(copy, image=stage.previous)
                previous.up()
                probe.validate_persistence(fixture)
                copy.up()
                probe.validate_persistence(fixture)
                result.update(rollback=stage.previous)
            copy.compose("stop", "postgres")
            try:
                pending = check_outage(probe, fixture)
                result.update(session_checks_failed_closed=True)
            finally:
                copy.compose("start", "postgres")
            check_recovery(probe, pending)
            result.update(registration_recovered=True)
            probe.validate_persistence(fixture)
            result.update(database_outage_detected=True, recovered=True)
        finally:
            copy.compose("down", "--volumes", "--remove-orphans")
    return result
