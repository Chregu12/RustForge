"""Test concurrent requests, backup, recovery and restart against disposable databases."""

import argparse
import math
import secrets
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path

from reference_app import Client, check_mail, databases, running_app, wait_for_mail


def register(client):
    credentials = {"email": secrets.token_hex(12) + "@example.com", "password": secrets.token_hex(20)}
    ready = threading.Barrier(2, timeout=15)

    def signup(_):
        with closing(Client(client.port)) as peer:
            ready.wait()
            return peer.exchange("POST", "/auth/register", credentials)

    with ThreadPoolExecutor(max_workers=2) as pool:
        created, duplicate = sorted(pool.map(signup, range(2)), key=lambda result: result[0])
    assert [created[0], duplicate[0]] == [201, 409], "expected exactly one registration"
    assert duplicate[1] == {"error": "Email already registered"}
    account = client.request("POST", "/auth/login", 200, credentials)
    assert account["user_id"] == created[1]["id"]
    return credentials, account


def posts_by_id(rows):
    posts = {row["id"]: row for row in rows}
    assert len(rows) == len(posts), "duplicate post IDs"
    return posts


def workload(client, accounts, concurrency, rounds):
    posts = []
    for i in range(concurrency):
        data = {"title": f"Post {i}", "body": "Initial"}
        posts.append(client.request("POST", "/posts", 201, data, accounts[i % 2]["token"]))
    initial = posts_by_id(posts)
    assert posts_by_id(client.request("GET", "/posts", 200)) == initial
    start = threading.Barrier(concurrency + 1, timeout=30)

    def run(i):
        owner, other = accounts[i % 2], accounts[1 - i % 2]
        post = posts[i]
        path = f"/posts/{post['id']}"
        durations = []
        with closing(Client(client.port)) as peer:
            def request(*args, **kwargs):
                before = time.perf_counter()
                result = peer.request(*args, **kwargs)
                durations.append((time.perf_counter() - before) * 1000)
                return result

            start.wait()
            for n in range(rounds):
                data = {"title": f"Post {i}, edit {n}", "body": "Saved", "user_id": other["user_id"]}
                assert request("GET", path, 200) == post
                request("GET", "/me", 401)
                assert request("GET", "/me", 200, token=owner["token"])["user_id"] == owner["user_id"]
                request("POST", "/posts", 422, {"title": "Incomplete"}, owner["token"])
                request("PUT", path, 404, data, other["token"])
                assert request("GET", path, 200) == post
                post = request("PUT", path, 200, data, owner["token"])
                assert post["user_id"] == owner["user_id"] and post["title"] == data["title"]
                assert request("GET", path, 200) == post
                rows = posts_by_id(request("GET", "/posts", 200))
                assert rows.keys() == initial.keys() and rows[post["id"]] == post, "stale post list"
                request("GET", "/health/ready", 200)
        return durations, post

    with ThreadPoolExecutor(max_workers=concurrency) as pool:
        futures = [pool.submit(run, i) for i in range(concurrency)]
        before = time.perf_counter()
        start.wait()
        results = [f.result() for f in futures]
        elapsed = time.perf_counter() - before

    expected = posts_by_id([post for _, post in results])
    assert posts_by_id(client.request("GET", "/posts", 200)) == expected
    times = sorted(ms for durations, _ in results for ms in durations)

    def percentile(p):
        return times[math.ceil(len(times) * p / 100) - 1]

    print(f"{concurrency} clients, {len(times)} requests, {len(times)/elapsed:.0f} req/s, "
          f"p50 {percentile(50):.2f} ms, p95 {percentile(95):.2f} ms, p99 {percentile(99):.2f} ms")
    return expected, percentile(95)


def verify(args, work, source, target, recover):
    key = secrets.token_hex(32)
    # An upgrade rehearsal writes the fixture with the previous release.
    writer = args.from_binary or args.binary
    with running_app(writer, work, source, key) as client:
        assert client.request("GET", "/posts", 200) == []
        credentials, accounts = zip(register(client), register(client))
        expected, p95 = workload(client, accounts, args.clients, args.rounds)
        wait_for_mail(work, len(credentials))
        recover(client)
        marker = client.request("POST", "/posts", 201, {"title": "After backup", "body": "Original"},
                                accounts[0]["token"])
    check_mail(work, [user["email"] for user in credentials])

    # Read the restored copy and the live source independently with the candidate.
    with running_app(args.binary, work, target, key) as restored:
        assert posts_by_id(restored.request("GET", "/posts", 200)) == expected
        for user, account in zip(credentials, accounts):
            logged_in = restored.request("POST", "/auth/login", 200, user)
            assert logged_in["user_id"] == account["user_id"]
        extra = restored.request("POST", "/posts", 201, {"title": "New", "body": "Restored"},
                                 accounts[0]["token"])
        assert extra["id"] not in expected
    with running_app(args.binary, work, source, key) as original:
        live = {**expected, marker["id"]: marker}
        assert posts_by_id(original.request("GET", "/posts", 200)) == live
        if args.from_binary:
            post = original.request("POST", "/posts", 201, {"title": "Upgraded", "body": "Live"},
                                    accounts[1]["token"])
            assert post["id"] not in live
            live[post["id"]] = post
    if args.from_binary:
        with running_app(args.binary, work, source, key) as reopened:
            assert posts_by_id(reopened.request("GET", "/posts", 200)) == live
        with running_app(args.binary, work, target, key) as reopened:
            assert posts_by_id(reopened.request("GET", "/posts", 200)) == {**expected, extra["id"]: extra}
        print("Candidate read the previous version's databases and persisted separate writes after restart")
    if args.max_p95_ms is not None and p95 > args.max_p95_ms:
        raise AssertionError(f"p95 {p95:.2f} ms exceeds {args.max_p95_ms} ms")
    print("Passed concurrency, unique signup, mail, independent restore and restart checks")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--from-binary", type=Path,
                        help="create the disposable data and backup with a previous reference binary")
    parser.add_argument("--clients", type=int, default=8)
    parser.add_argument("--rounds", type=int, default=5, help="10 HTTP requests per client per round")
    parser.add_argument("--max-p95-ms", type=float, help="optional local latency budget")
    parser.add_argument("--postgres-bin", type=Path, help="directory containing initdb, pg_ctl and backup tools")
    args = parser.parse_args()
    if args.from_binary and args.binary.resolve() == args.from_binary.resolve():
        parser.error("provide separate writer and candidate paths")
    if not __debug__ or args.clients < 2 or args.rounds < 1:
        parser.error("enable assertions and use at least 2 clients and 1 round")
    if args.max_p95_ms is not None and not (0 < args.max_p95_ms < math.inf):
        parser.error("--max-p95-ms must be positive and finite")
    with tempfile.TemporaryDirectory(prefix="rf-recovery-") as tmp:
        work = Path(tmp)
        with databases(work, args.postgres_bin) as params:
            verify(args, work, *params)


if __name__ == "__main__":
    main()
