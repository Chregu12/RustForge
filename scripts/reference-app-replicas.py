"""Verify cache coherence, job recovery and mailbox replay on isolated servers."""

import argparse
import os
import secrets
import sqlite3
import subprocess
import tempfile
import threading
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path
from urllib.parse import urlsplit

from reference_app import check_mail, databases, private_redis, running_app, wait_until


def jobs(database, pg_bin, *, retry=False):
    sql = "SELECT COUNT(*) FROM rf_queue_jobs WHERE queue_name = 'reference-welcome'"
    if retry:
        sql += " AND last_error IS NOT NULL AND attempts > 0 AND receipt IS NULL AND failed_at IS NULL"
    if pg_bin:
        url = urlsplit(database)
        env = {k: v for k, v in os.environ.items() if not k.startswith("PG")}
        env.update(PGHOST=url.hostname, PGPORT=str(url.port), PGUSER=url.username,
                   PGPASSWORD=url.password, PGDATABASE=url.path.lstrip("/"))
        return int(subprocess.check_output([pg_bin / "psql", "-XAtc", sql], env=env, timeout=5))
    with closing(sqlite3.connect(database)) as db:
        return db.execute(sql).fetchone()[0]


def simultaneous_boot(binary, work, database, key):
    barrier = threading.Barrier(3, timeout=60)

    def start(_):
        barrier.wait()
        try:
            with running_app(binary, work, database, key) as app:
                barrier.wait()
                assert app.request("GET", "/posts", 200) == []
        except BaseException:
            barrier.abort()
            raise

    with ThreadPoolExecutor(max_workers=3) as pool:
        list(pool.map(start, range(3)))


def verify(args, work, source, restored, recover):
    key = secrets.token_hex(32)
    simultaneous_boot(args.binary, work, source, key)
    credentials = {"email": secrets.token_hex(12) + "@example.com", "password": secrets.token_hex(24)}
    with running_app(args.binary, work, source, key, worker=False, crash=True) as web:
        web.request("POST", "/auth/register", 201, credentials)
        web.request("POST", "/auth/register", 409, credentials)
        assert jobs(source, args.postgres_bin) == 1
        check_mail(work, [])
        # Snapshot the pending job, then force a publisher crash without draining work.
        recover(web)

    # Make delivery fail deterministically on the first worker. A regular
    # file cannot be used as a mailbox directory, even by a privileged user.
    mailbox = work / "mailbox"
    mailbox.write_bytes(b"unavailable")
    with running_app(args.binary, work, source, key, crash=True):
        wait_until(lambda: jobs(source, args.postgres_bin, retry=True) == 1,
                   "failed transport was not released for retry")
    mailbox.unlink()
    assert jobs(source, args.postgres_bin, retry=True) == 1

    with private_redis(work) as (redis_url, redis, server):
        def instance(cache):
            return running_app(args.binary, work, source, key, redis_url=cache)

        with instance(redis_url) as first, instance(redis_url) as second, instance(None) as local:
            wait_until(lambda: jobs(source, args.postgres_bin) == 0, "job was not acknowledged")
            check_mail(work, [credentials["email"]])
            token = second.request("POST", "/auth/login", 200, credentials)["token"]
            assert first.request("GET", "/posts", 200) == []
            assert local.request("GET", "/posts", 200) == []
            keys = redis("KEYS", "rf-test:cache:posts:list:v1:*").splitlines()
            assert len(keys) == 1 and 0 < int(redis("TTL", keys[0])) <= 60
            before = redis("INFO", "stats").split("keyspace_hits:")[1].splitlines()[0]
            assert second.request("GET", "/posts", 200) == []
            after = redis("INFO", "stats").split("keyspace_hits:")[1].splitlines()[0]
            assert int(after) > int(before), "second replica did not read the first replica's key"
            post = first.request("POST", "/posts", 201, {"title": "One", "body": "v1"}, token)
            path = f"/posts/{post['id']}"
            assert second.request("GET", "/posts", 200) == [post]
            assert local.request("GET", "/posts", 200) == [post]
            post = local.request("PUT", path, 200, {"title": "Two", "body": "v2"}, token)
            assert first.request("GET", "/posts", 200) == [post]
            assert second.request("GET", "/posts", 200) == [post]
            server.terminate()
            server.wait(timeout=5)
            assert first.request("GET", "/posts", 200) == [post]
            second.request("DELETE", path, 204, token=token)
            assert first.request("GET", "/posts", 200) == []
            assert local.request("GET", "/posts", 200) == []
            # Restart the disposable cache on the same socket. Existing
            # clients should reconnect and refill it without a server restart.
            with private_redis(work) as (_, recovered, _server):
                def refilled():
                    assert first.request("GET", "/posts", 200) == []
                    return bool(recovered("KEYS", "rf-test:cache:posts:list:v1:*"))

                wait_until(refilled, "cache was not repopulated after Redis restarted")
    assert jobs(restored, args.postgres_bin) == 1
    with running_app(args.binary, work, restored, key):
        wait_until(lambda: jobs(restored, args.postgres_bin) == 0, "replayed job was not acknowledged")
    check_mail(work, [credentials["email"]])
    print("Passed simultaneous startup, publisher SIGKILL, mail retry, worker crash, three replicas, Redis hit, SQL fallback, reconnect and mailbox replay")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--postgres-bin", type=Path, help="directory with PostgreSQL server and client tools")
    args = parser.parse_args()
    if not __debug__ or os.environ.get("SMOKE_PORT"):
        parser.error("enable assertions and leave SMOKE_PORT unset so replicas can use distinct ports")
    with tempfile.TemporaryDirectory(prefix="rf-replicas-", dir="/tmp") as tmp:
        work = Path(tmp)
        with databases(work, args.postgres_bin) as params:
            verify(args, work, *params)


if __name__ == "__main__":
    main()
