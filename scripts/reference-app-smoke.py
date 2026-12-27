"""Exercise the built reference application against an isolated database."""

import argparse
import os
import secrets
import sqlite3
import tempfile
from contextlib import closing, ExitStack
from pathlib import Path

from reference_app import check_mail, databases, running_app, wait_for_mail


def probe(request, root, database):
    request("GET", "/health", 200)
    request("GET", "/health/live", 200)
    request("GET", "/me", 401)
    request("POST", "/posts", 401, {})
    assert request("GET", "/posts", 200) == [], "use an empty test database"

    recipients = []

    def register():
        credentials = {"email": secrets.token_hex(10) + "@example.com",
                       "password": secrets.token_hex(24)}
        created = request("POST", "/auth/register", 201, credentials)
        recipients.append(credentials["email"])
        logged_in = request("POST", "/auth/login", 200, credentials)
        me = request("GET", "/me", 200, token=logged_in["token"])
        assert me["user_id"] == created["id"] and me["email"] == credentials["email"]
        return created["id"], logged_in["token"]

    owner_id, owner = register()
    other_id, other = register()
    upload = (b'--rf\r\nContent-Disposition: form-data; name="file"; filename="hello.txt"\r\n'
              b'Content-Type: text/plain\r\n\r\nhello\r\n--rf--\r\n')
    request("POST", "/upload", 401, upload)
    stored = request("POST", "/upload", 201, upload, owner)
    assert stored["path"].startswith(f"uploads/{owner_id}/")
    assert stored["filename"] == "hello.txt"
    assert (root / stored["path"]).read_bytes() == b"hello"
    url = stored["storage_url"]
    request("GET", url, 401)
    request("GET", url, 404, token=other)
    assert request("GET", url, 200, token=owner) == b"hello"
    second = request("POST", "/upload", 201, upload.replace(b"hello\r", b"world\r"), owner)
    assert stored["path"] != second["path"] and url != second["storage_url"]
    assert request("GET", second["storage_url"], 200, token=owner) == b"world"
    assert request("GET", url, 200, token=owner) == b"hello"
    request("POST", "/upload", 422, upload.replace(b"hello.txt", b"bad/name"), owner)
    request("POST", "/upload", 413, upload.replace(b"hello\r", b"x" * (2**21 + 1) + b"\r"), owner)
    (root / second["path"]).unlink()
    request("GET", second["storage_url"], 404, token=owner)
    # A readable root can still be unable to accept new files. Once a write
    # fails, readiness must stay down until another write actually succeeds.
    directory = root / "uploads"
    backup = root / "offline"
    directory.rename(backup)
    directory.touch()
    try:
        request("POST", "/upload", 503, upload, owner)
        report = request("GET", "/health/ready", 503)
        assert any(c["name"] == "storage" and c["status"] == "unhealthy" for c in report["checks"])
        request("GET", "/health/live", 200)
    finally:
        directory.unlink()
        backup.rename(directory)
    request("GET", "/health/ready", 200)
    assert not any((directory / ".rf-health").iterdir())
    assert request("GET", url, 200, token=owner) == b"hello"
    if database:
        # A legacy row can name a file in the user's directory, but never
        # recorded ownership. A failed visibility update also stays private.
        request("GET", "/storage/1", 404, token=owner)
        with closing(sqlite3.connect(database, isolation_level=None)) as db:
            assert db.execute("SELECT user_id, ready FROM files WHERE id = 1").fetchone() == (None, 0)
            db.execute("""CREATE TRIGGER fail_publish BEFORE UPDATE OF ready ON files
                          WHEN new.filename = 'pending.txt'
                          BEGIN SELECT RAISE(ABORT, 'test failure'); END""")
            request("POST", "/upload", 500, upload.replace(b"hello.txt", b"pending.txt"), owner)
            row = db.execute("SELECT id, path, ready FROM files WHERE filename = 'pending.txt'").fetchone()
            assert row and row[2] == 0 and (root / row[1]).read_bytes() == b"hello"
            request("GET", f"/storage/{row[0]}", 404, token=owner)
            db.execute("DROP TRIGGER fail_publish")
        print("Legacy and interrupted uploads remain private")
    request("POST", "/posts", 422, {"title": "Incomplete"}, owner)
    data = {"title": "First", "body": "Hello", "user_id": other_id}
    created = request("POST", "/posts", 201, data, owner)
    path = f"/posts/{created['id']}"
    assert created["user_id"] == owner_id
    assert request("GET", "/posts", 200) == [created]
    data["title"] = "Edited"
    request("PUT", path, 404, data, other)
    request("DELETE", path, 404, token=other)
    assert request("GET", path, 200) == created
    updated = request("PUT", path, 200, data, owner)
    assert updated["title"] == "Edited" and updated["user_id"] == owner_id
    assert request("GET", "/posts", 200) == [updated]
    request("DELETE", path, 204, token=owner)
    request("GET", path, 404)
    assert request("GET", "/posts", 200) == []
    metrics = request("GET", "/metrics", 200).decode().splitlines()
    assert '# TYPE http_requests_total counter' in metrics
    assert 'http_requests_total{method="GET",path="/posts/{id}",status="200"} 1' in metrics
    assert 'http_requests_total{method="GET",path="/posts/{id}",status="404"} 1' in metrics
    assert 'http_requests_total{method="POST",path="/upload",status="401"} 1' in metrics
    assert 'active_connections 0' in metrics
    assert all(path not in line and url not in line for line in metrics)
    return recipients


def rollback_uploads(binary, work):
    """An old authenticated writer may run again after the first upgrade."""
    work.mkdir()
    database = work / "rollback.db"
    key = secrets.token_hex(32)
    credentials = {"email": "owner@example.org", "password": secrets.token_hex(24)}
    first, second, orphan, pending = (f"uploads/{owner}/00000000-0000-4000-8000-{i:012}"
                                      for i, owner in enumerate((1, 1, 2, 1)))
    for path in (first, second, orphan, pending):
        destination = work / "storage" / path
        destination.parent.mkdir(exist_ok=True, parents=True)
        destination.write_bytes(path.encode())

    with running_app(binary, work, database, key, worker=False) as app:
        owner = app.request("POST", "/auth/register", 201, credentials)
        assert owner["id"] == 1
    with closing(sqlite3.connect(database, isolation_level=None)) as db:
        # Only the fresh, private fixture's file table is replaced with the old layout.
        db.executescript("""
            DROP TABLE files;
            CREATE TABLE files (id INTEGER PRIMARY KEY AUTOINCREMENT, path TEXT NOT NULL, filename TEXT NOT NULL);
        """)
        db.executemany("INSERT INTO files (path, filename) VALUES (?, 'legacy.txt')", [(first,), (orphan,)])
        with running_app(binary, work, database, key, worker=False) as app:
            assert db.execute("SELECT disk, user_id, ready FROM files ORDER BY id").fetchall() == [
                ("local", 1, 1), (None, None, 0)]
            other = app.request("POST", "/auth/register", 201,
                                {**credentials, "email": "other@example.org"})
            assert other["id"] == 2
        # Both the new interrupted write and the old INSERT coexist after rollback.
        db.execute("INSERT INTO files (path,filename,user_id,disk) VALUES (?, 'pending.txt',1,'local')", (pending,))
        db.execute("INSERT INTO files (path,filename) VALUES (?, 'rollback.txt')", (second,))
        with running_app(binary, work, database, key, worker=False) as app:
            assert db.execute("SELECT disk, user_id, ready FROM files ORDER BY id").fetchall() == [
                ("local", 1, 1), (None, None, 0), ("local", 1, 0), ("local", 1, 1)]
            owner = app.request("POST", "/auth/login", 200, credentials)["token"]
            for row, path in ((1, first), (4, second)):
                assert app.request("GET", f"/storage/{row}", 200, token=owner) == path.encode()
                assert app.request("GET", "/files/" + path.split("/")[-1], 200, token=owner) == path.encode()
            app.request("GET", "/storage/3", 404, token=owner)
            login = app.request("POST", "/auth/login", 200,
                                {**credentials, "email": "other@example.org"})
            for row in (1, 2, 3, 4):
                app.request("GET", f"/storage/{row}", 404, token=login["token"])
    print("Authenticated upgrade and rollback preserve ownership and private pending uploads")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    backend = parser.add_mutually_exclusive_group()
    backend.add_argument("--postgres", action="store_true",
                         help="use RF_PG_TEST_URL, creating tables and users in a disposable DB")
    backend.add_argument("--postgres-bin", type=Path,
                         help="start and tear down a private PostgreSQL cluster using this bin directory")
    args = parser.parse_args()
    if not __debug__:
        parser.error("Python assertions must be enabled")
    with tempfile.TemporaryDirectory(prefix="rf-smoke-") as tmp, ExitStack() as services:
        work = Path(tmp)
        postgres = args.postgres or args.postgres_bin is not None
        database = str(Path(tmp) / "blog.db")
        if args.postgres_bin:
            database, _, _ = services.enter_context(databases(work, args.postgres_bin))
        elif args.postgres:
            database = os.getenv("RF_PG_TEST_URL", "")
            if not database.startswith(("postgres://", "postgresql://")):
                parser.error("--postgres requires RF_PG_TEST_URL")
        if not postgres:
            legacy = "uploads/1/4a9a7b3f-b54d-460f-92d5-118e4058edc2"
            original = work / "storage" / legacy
            original.parent.mkdir(parents=True)
            original.write_bytes(b"legacy")
            with closing(sqlite3.connect(database, isolation_level=None)) as db:
                db.execute("""CREATE TABLE files (id INTEGER PRIMARY KEY AUTOINCREMENT,
                              path TEXT NOT NULL, filename TEXT NOT NULL)""")
                db.execute("INSERT INTO files (path,filename) VALUES (?,?)", (legacy, "legacy"))
        with running_app(args.binary, work, database, secrets.token_hex(32), verbose=True) as client:
            recipients = probe(client.request, work / "storage", None if postgres else database)
            wait_for_mail(work, len(recipients))
        # Validate the final count and addresses after the worker has stopped.
        check_mail(work, recipients)
        if not postgres:
            rollback_uploads(args.binary, work / "rollback")
        print("Reference app passed HTTP checks, mail delivery and graceful shutdown")


if __name__ == "__main__":
    main()
