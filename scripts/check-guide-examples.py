#!/usr/bin/env python3
"""Compile the public guides from a temporary application depending only on rf."""
import argparse
from contextlib import contextmanager
from http.cookiejar import CookieJar
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
from urllib.error import HTTPError
from urllib.request import build_opener, HTTPCookieProcessor, Request, urlopen
from reference_app import databases

ROOT = Path(__file__).resolve().parents[1]


def rust(source, heading):
    start = source.index(heading)
    return source[start:].split("```rust\n", 1)[1].split("```", 1)[0]


def test_address():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()


def built_binary(env, name):
    suffix = ".exe" if os.name == "nt" else ""
    return Path(env["CARGO_TARGET_DIR"]) / "debug" / (name + suffix)


@contextmanager
def serve(project, binary, address, database=None):
    env = dict(os.environ, APP_ENV="testing", SESSION_SECURE="false", PORT=str(address[1]))
    env.pop("DATABASE_URL", None)
    if database:
        env["DATABASE_URL"] = database
    process = subprocess.Popen([binary], cwd=project, env=env)
    try:
        for _ in range(100):
            if process.poll() is not None:
                raise RuntimeError(f"{binary.name} exited during startup")
            try:
                with socket.create_connection(address, timeout=0.2):
                    break
            except OSError:
                time.sleep(0.05)
        else:
            raise TimeoutError(f"{binary.name} did not start")
        yield f"http://{address[0]}:{address[1]}"
    finally:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
            raise


def blog_requests(base, create=True):
    post = {"title": "Hello", "body": "World"}
    expected = {"id": 1, **post}
    if create:
        request = Request(base + "/posts", data=json.dumps(post).encode(),
                          headers={"Content-Type": "application/json"})
        with urlopen(request, timeout=5) as response:
            created = json.load(response)
            if response.status != 201 or created != expected:
                raise AssertionError(created)
        invalid = Request(base + "/posts", data=json.dumps({"title": "No body"}).encode(),
                          headers={"Content-Type": "application/json"})
        expect_status(invalid, 422)
    with urlopen(base + "/posts", timeout=5) as response:
        if response.status != 200 or json.load(response) != [expected]:
            raise AssertionError("The generated blog did not list the created post")
    with urlopen(base + "/posts/1", timeout=5) as response:
        if response.status != 200 or json.load(response) != expected:
            raise AssertionError("The generated blog did not return the created post")
    expect_status(base + "/posts/404", 404)


def expect_status(request, status):
    try:
        with urlopen(request, timeout=5) as response:
            actual = response.status
    except HTTPError as error:
        with error:
            actual = error.code
    if actual != status:
        raise AssertionError(f"Expected HTTP {status}, got {actual}")


def postgres_project(project, env, pg_bin):
    subprocess.run(["cargo", "run", "--locked", "-p", "forge-cli", "--",
                    "new", str(project), "--minimal", "--postgres", "--framework-path", str(ROOT)],
                   check=True, cwd=ROOT, env=env)
    address = test_address()
    subprocess.run(["cargo", "build"], cwd=project, env=env, check=True)
    binary = built_binary(env, project.name)
    invalid = dict(os.environ, DATABASE_URL="postgres://user:canary@localhost:invalid/blog")
    result = subprocess.run([binary], cwd=project, env=invalid, capture_output=True, timeout=10)
    if (not result.returncode or b"DATABASE_URL" not in result.stderr
            or b"canary" in result.stdout + result.stderr):
        raise AssertionError("Expected a sanitized startup failure for an invalid PostgreSQL URL")
    with tempfile.TemporaryDirectory(prefix="rf-blog-", dir="/tmp") as work:
        with databases(Path(work), pg_bin) as (database, _, _):
            for create in (True, False):
                with serve(project, binary, address, database) as base:
                    blog_requests(base, create)
    print("Checked PostgreSQL startup, blog writes and persistence after restart.")


def http_examples(project, env, guides):
    """Exercise the first complete program in each guide on a private port."""
    address = test_address()
    programs = {name: rust(source, "") for name, source in guides.items()}
    for name, program in programs.items():
        if program.count("127.0.0.1:3000") != 1:
            raise ValueError(f"Expected one loopback address in {name}")
        program = program.replace("127.0.0.1:3000", f"{address[0]}:{address[1]}")
        path = project / f"src/bin/{name}.rs"
        path.write_text(program, encoding="utf-8")
    template = guides["page"].split("```html\n", 1)[1].split("```", 1)[0]
    views = project / "resources/views"
    views.mkdir(parents=True, exist_ok=True)
    (views / "about.blade.html").write_text(template, encoding="utf-8")
    targets = [arg for name in [project.name, *programs] for arg in ("--bin", name)]
    subprocess.run(["cargo", "build", "--locked", *targets],
                   cwd=project, env=env, check=True)
    with serve(project, built_binary(env, project.name), address) as base:
        blog_requests(base)
    with serve(project, built_binary(env, "page"), address) as base:
        with urlopen(base + "/about", timeout=5) as response:
            page = response.read().decode()
        if "<title>About</title>" not in page or "Rust &amp; Web" not in page or "@head" in page:
            raise AssertionError(page)
    javascript = guides["registration"].split("```javascript\n", 1)[1].split("```", 1)[0]
    with serve(project, built_binary(env, "registration"), address) as base:
        # Node needs a base URL for the browser's relative fetch calls.
        script = """
import assert from 'node:assert/strict';
const fetch = (url, init) => globalThis.fetch(new URL(url, process.argv[1]), init);
""" + javascript + """
assert.deepEqual(await validateEmail('chris@example.org'), []);
assert.ok((await validateEmail('invalid')).length > 0);
assert.equal((await submitRegistration('invalid', 'Chris')).status, 422);
const response = await submitRegistration('chris@example.org', 'Chris');
assert.equal(response.status, 201);
assert.deepEqual(await response.json(), {email: 'chris@example.org', name: 'Chris'});
"""
        subprocess.run(["node", "--input-type=module", "-e", script, base],
                       cwd=project, check=True, timeout=20)
    with serve(project, built_binary(env, "settings"), address) as base:
        first, second = (build_opener(HTTPCookieProcessor(CookieJar())) for _ in range(2))
        for client, payload, language, message in (
            (first, b"", "de", "Saved"), (second, None, None, None), (first, None, "de", None)
        ):
            with client.open(base + "/settings", payload, timeout=5) as response:
                result = json.load(response)
                if response.status != 200 or result != {"language": language, "message": message}:
                    raise AssertionError(result)
    print("Checked blog, HTML rendering, fetch validation and two independent sessions over HTTP.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--http", action="store_true", help="run the web examples (requires Node 20+)")
    parser.add_argument("--postgres-bin", type=Path, help="test the generated PostgreSQL app with disposable server tools")
    args = parser.parse_args()
    syntax = (ROOT / "docs/wiki/Laravel-Syntax.md").read_text(encoding="utf-8")
    features = (ROOT / "docs/wiki/Features.md").read_text(encoding="utf-8")
    migration = (ROOT / "docs/wiki/Migration-Guide.md").read_text(encoding="utf-8")
    comparison = (ROOT / "docs/LARAVEL_SYNTAX_AUDIT.md").read_text(encoding="utf-8")
    start = (ROOT / "docs/GETTING_STARTED.md").read_text(encoding="utf-8")
    drivers = (ROOT / "docs/PRODUCTION_BACKENDS.md").read_text(encoding="utf-8")
    facades = (ROOT / "docs/FACADE_EXAMPLES.md").read_text(encoding="utf-8")
    storage = (ROOT / "crates/rf-storage/README.md").read_text(encoding="utf-8")
    guides = {key: (ROOT / "docs" / filename).read_text(encoding="utf-8")
              for key, filename in (("page", "HEAD.md"), ("registration", "PRECOGNITION.md"),
                                    ("settings", "SESSIONS.md"))}
    # Separate modules isolate imports that would normally live in different files.
    groups = rust(syntax, "") + "\n" + rust(syntax, "### Protecting routes")
    samples = {
        "auth": rust(facades, "## Protect a route"),
        "comparison": rust(comparison, "## One endpoint, two languages"),
        "groups": groups,
        "date": rust(syntax, "## Dates and time zones"),
        "queries": "use super::*;\n" + rust(syntax, "## Async calls outside controllers"),
        "lookup": "use super::*;\n" + rust(start, "### Optional await"),
        "signup": rust(start, "### Validate a typed request"),
        "manual_validation": rust(syntax, "### Manual validation"),
        "validated_model": rust(start, "### Validated DTOs"),
        "json_values": "use super::*;\n" + rust(syntax, "With `serde_json::json!`"),
        "transactional": rust(drivers, "## Transactional queue"),
        "batch_reads": rust(syntax, "### Read rows in batches"),
        "jobs": rust(syntax, "## Queue and background jobs"),
        "migration": rust(syntax, "## Migrations and test data"),
        "redis": rust(syntax, "## Cache facade"),
        "cache": rust(drivers, "## Named cache stores"),
        "redis_queue": rust(drivers, "## Durable job delivery"),
        "queue": rust(facades, "## Database queue"),
        "sqs": rust(facades, "## Amazon SQS"),
        "mail": rust(syntax, "## Mail facade"),
        "relay": rust(drivers, "## Mail delivery"),
        "save": rust(facades, "## Save a file"),
        "photo": rust(features, "## File storage"),
        "public_files": rust(migration, "#### Storage"),
        "storage": rust(syntax, "## Storage facade"),
        "disk_driver": "use rf::services::storage as rf_storage;\n" + rust(storage, "## Usage"),
        "s3": rust(drivers, "## Storage"),
    }
    for name, text in guides.items():
        for i, block in enumerate(text.split("```rust\n")[1:]):
            samples[f"{name}_{i}"] = block.split("```", 1)[0]
    with tempfile.TemporaryDirectory(prefix="rf-guides-") as temp:
        project = Path(temp) / "rf-guide-check"
        env = dict(os.environ)
        env["CARGO_TARGET_DIR"] = str(Path(env.get("CARGO_TARGET_DIR", ROOT / "target")).resolve())
        subprocess.run(["cargo", "run", "--locked", "-p", "forge-cli", "--",
                        "new", str(project), "--minimal", "--framework-path", str(ROOT)],
                       check=True, cwd=ROOT, env=env)
        blog = (project / "src/main.rs").read_text(encoding="utf-8")
        check = ["cargo", "check", "--manifest-path", str(project / "Cargo.toml")]
        # Run outside the checkout so the generator cannot accidentally rely
        # on the framework workspace's .cargo/config.toml.
        subprocess.run(check, check=True, cwd=project, env=env)
        (project / "src/bin").mkdir()
        with (project / "Cargo.toml").open("a", encoding="utf-8") as manifest:
            manifest.write("""
[features]
backends = ["rf/cache-redis", "rf/queue-redis", "rf/queue-database", "rf/queue-sqs", "rf/storage-s3"]

[[bin]]
name = "drivers"
path = "src/bin/drivers.rs"
required-features = ["backends"]
""")
        examples = "#![allow(dead_code)]\n" + blog
        for name, code in samples.items():
            examples += f"\nmod {name} {{\n{code}\n}}\n"
        (project / "src/bin/drivers.rs").write_text(examples, encoding="utf-8")
        subprocess.run(check + ["--features", "backends", "--bin", "drivers"],
                       check=True, cwd=project, env=env)
        if args.http:
            http_examples(project, env, guides)
        if args.postgres_bin:
            postgres_project(Path(temp) / "rf-pg-blog", env, args.postgres_bin)
    print(f"Compiled the blog and {len(samples) + 1} examples using rf as the only direct dependency.")


if __name__ == "__main__":
    main()
