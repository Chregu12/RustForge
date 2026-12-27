"""Run RF's live SQL, Redis, and optional Memcached tests using temporary services."""

import argparse
from contextlib import contextmanager, nullcontext
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import tempfile

from reference_app import databases, private_redis, wait_until


# Migration round-trip requires an empty schema, so run it before the queue.
CASES = (
    ("migrations", ("postgres_migration_round_trip", "--ignored")),
    ("migration_atomicity", ("postgres_migrations_are_atomic_and_serialized", "--ignored")),
    ("pooled_postgres", ("pooled_postgres_releases_abandoned_transactions", "--ignored")),
    ("facade_paging", ("postgres_paging", "--ignored")),
    ("transactional_queue", ("transactional_queue_survives_restart_and_fences_expired_workers",)),
    ("rf_orm", ("test_postgres_integration_full_cycle",)),
    ("rf_orm", ("test_postgres_transaction_atomicity",)),
    ("rf_notifications", ("postgres_notification_round_trip", "--ignored")),
    ("rf_search", ("postgres_executes_index_and_bound_search_queries", "--ignored")),
    ("redis_shared_process", ("redis_cache_is_shared_between_processes", "--ignored")),
    ("rf_jobs", ("scheduler_enqueues_a_job_once_at_a_due_poll", "--ignored")),
    ("rf_cache", ("test_pubsub_publish_subscribe_roundtrip",)),
    ("rf_broadcast", ("test_redis_", "--ignored")),
    ("rf_queue", ("test_redis_", "--ignored")),
)


@contextmanager
def private_memcached(work, binary):
    path = work / "memcached.sock"
    command = [str(binary), "-s", str(path), "-a", "0700", "-p", "0", "-U", "0"]
    with subprocess.Popen(command, cwd=work) as server:
        def ready():
            if server.poll() is not None:
                raise RuntimeError(f"Memcached exited with status {server.returncode}")
            try:
                with socket.socket(socket.AF_UNIX) as client:
                    client.settimeout(0.2)
                    client.connect(str(path))
                    client.sendall(b"version\r\n")
                    with client.makefile("rb") as response:
                        return response.readline(128).startswith(b"VERSION ")
            except OSError:
                return False

        try:
            wait_until(ready, "Memcached did not respond on its private Unix socket")
            yield f"memcache+unix://{path}"
        finally:
            if server.poll() is None:
                server.terminate()
                try:
                    server.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait()


def compile_tests(cases, postgres_only, with_memcached):
    cmd = ["cargo", "test", "--locked", "--no-run", "--message-format=json-render-diagnostics",
           "-p", "rf", "-p", "rf-orm"]
    if postgres_only:
        cmd.append("--no-default-features")
    else:
        cmd.extend(["-p", "rf-jobs", "-p", "rf-cache", "-p", "rf-queue", "-p", "rf-search",
                    "-p", "rf-broadcast", "-p", "rf-notifications", "--features",
                    "rf-notifications/database", "--features",
                    "rf/redis-cache,rf-broadcast/redis-backend,rf-queue/redis-backend,rf-search/postgres",
                    "--lib"])
        if with_memcached:
            cmd.extend(["--features", "rf-cache/memcached"])
    for name, _ in cases:
        if not name.startswith("rf_"):
            cmd.extend(["--test", name])
    result = subprocess.run(cmd, stdout=subprocess.PIPE, text=True, check=True)
    targets = {}
    for line in result.stdout.splitlines():
        item = json.loads(line)
        if item["reason"] == "compiler-artifact" and item.get("executable") and item["profile"]["test"]:
            targets[item["target"]["name"]] = item["executable"]
    missing = {name for name, _ in cases} - targets.keys()
    if missing:
        raise RuntimeError(f"Missing test binaries {sorted(missing)}")
    return targets


def check(cases, targets, db, redis, memcached):
    env = dict(os.environ, RF_PG_TEST_URL=db, RF_PG_QUEUE_TEST_URL=db,
               RF_PG_MIGRATION_TEST_URL=db, RF_SEARCH_TEST_POSTGRES_URL=db, REDIS_URL=redis,
               RF_BROADCAST_TEST_REDIS_URL=redis, RF_JOBS_SCHEDULER_TEST_REDIS_URL=redis,
               RF_QUEUE_TEST_REDIS_URL=redis, RF_NOTIFICATIONS_TEST_POSTGRES_URL=db)
    if memcached is not None:
        env["RF_CACHE_TEST_MEMCACHED_URL"] = memcached
    count = 0
    for name, options in cases:
        result = subprocess.run([targets[name], *options, "--nocapture"], env=env, text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=120)
        output = result.stdout.replace(db, "<temporary database>")
        passed = re.search(r"test result: ok\. ([1-9]\d*) passed; 0 failed; 0 ignored", output)
        if result.returncode or not passed or "Skipping test_" in output:
            raise RuntimeError(f"{name} did not complete its live checks\n{output}")
        count += int(passed.group(1))
    return count


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--postgres-bin", required=True, type=Path)
    parser.add_argument("--postgres-only", action="store_true",
                        help="disable default features and run only live PostgreSQL tests")
    parser.add_argument("--memcached-bin", type=Path,
                        help="also run live Memcached tests using this executable on a private Unix socket")
    parser.add_argument("--rounds", type=int, default=1)
    args = parser.parse_args()
    if args.rounds < 1 or not __debug__:
        parser.error("Use a positive number of rounds and enable Python assertions")
    memcached_bin = args.memcached_bin
    if memcached_bin is not None:
        if args.postgres_only:
            parser.error("--memcached-bin requires the regular service test suite")
        memcached_bin = memcached_bin.resolve()
        if not memcached_bin.is_file() or not os.access(memcached_bin, os.X_OK):
            parser.error("--memcached-bin must point to an executable file")
    cases = CASES
    label = "PostgreSQL and Redis"
    if args.postgres_only:
        # Without SQLite the queue test also requires an explicit database.
        names = ("migrations", "migration_atomicity", "pooled_postgres", "facade_paging", "transactional_queue")
        tests = dict(CASES)
        cases = [(name, (tests[name][0], "--ignored")) for name in names]
        label = "PostgreSQL without default features"
    if memcached_bin is not None:
        cases += (("rf_cache", ("test_memcached_", "--ignored")),)
        label = "PostgreSQL, Redis and Memcached"
    targets = compile_tests(cases, args.postgres_only, memcached_bin is not None)
    for iteration in range(args.rounds):
        with tempfile.TemporaryDirectory(prefix="rf-checks-", dir="/tmp") as temp:
            work = Path(temp)
            redis = nullcontext(("", None, None)) if args.postgres_only else private_redis(work)
            memcached = nullcontext() if memcached_bin is None else private_memcached(work, memcached_bin)
            with databases(work, args.postgres_bin) as (db, _, _), redis as (url, _, _), memcached as cache_url:
                count = check(cases, targets, db, url, cache_url)
            print(f"Round {iteration + 1} passed {count} checks for {label}", flush=True)


if __name__ == "__main__":
    main()
