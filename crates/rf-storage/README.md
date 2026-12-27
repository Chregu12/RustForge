# rf-storage

Use the same async Storage trait for local and in-memory files, S3 buckets
and an [SFTP subsystem](#sftp-over-mutual-tls). Disks can be scoped to a
prefix or made read-only. The application chooses who may access each key.

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
rf-storage = { path = "../RustForge/crates/rf-storage" }
```

The default `s3` feature enables S3 and S3-compatible backends through the
AWS SDK. Applications using local files or in-memory storage can omit it:

```toml
[dependencies]
rf-storage = { path = "../rf-storage", default-features = false }
```

The local and in-memory backends, disk manager, storage facade, streaming, and
synchronous bridge are available in either configuration. Enable `plugins` to
use `rf_storage::service::FileService` with an application-provided
`StoragePort`. Enable `s3` explicitly to use `S3Config`, `S3Storage`, or
`BridgedStorage::connect_s3` when defaults are disabled.

```toml
[dependencies]
rf-storage = { path = "../rf-storage", default-features = false, features = ["plugins"] }
```

Cargo unifies features across dependents. To keep the SDK out of a build,
disable the defaults on every dependency path to this crate that does not
need S3.

## Usage

```rust
use rf_storage::{LocalStorage, Storage, StorageResult};

async fn save(root: &std::path::Path) -> StorageResult<()> {
    let storage = LocalStorage::new(root, "/storage").await?;
    storage.put("hello.txt", b"Hello, RustForge!".to_vec()).await
}
```

## Isolating tests with the Storage facade

`StorageFacade::fake()` creates a unique temporary directory. `rf::Storage`
and `rf_storage_facade::Storage` use the same scoped facade. Tests use the
same file operations and path checks as the local facade.

```rust
use rf_storage::StorageFacade as Storage;

#[tokio::test]
async fn writes_an_export() {
    let fake = Storage::fake().unwrap();
    fake.scope(async {
        Storage::put("exports/result.txt", b"ready".to_vec()).unwrap();
    }).await;
    fake.assert_exists("exports/result.txt");
    fake.assert_contents("exports/result.txt", b"ready");
    fake.assert_missing("exports/other.txt");
}
```

Use `fake.scope_sync(|| { /* ... */ })` for a synchronous test. Each scope
restores the previous binding when it finishes or unwinds. Wrap spawned tasks
explicitly with `tokio::spawn(fake.scope(...))` so their storage calls also
use the fake. Cloned handles share the directory. The last handle or scope
to drop removes the directory, including after a cancelled task. On Unix,
permissions on the fake directory restrict access to its owner.

In a fake scope `try_set_root` returns an error and `set_root` panics. `disk`
changes the scope's disk label and keeps using the same directory. Direct
access to `GLOBAL_STORAGE` and independently constructed backends uses their
own configuration.

## Public storage URLs

`StorageFacade::url(key)` returns a root-relative `/storage/...` URL with the
key encoded as path segments. Configure a public route at `/storage` for
files the application intends to serve. Decode request path segments once
and use the storage facade's key validation when reading from that route.
Within a fake scope, `url` uses a unique test-only mount with no serving
behavior.

## Documentation

## Choosing an API

- Static `Storage::get` and `Storage::put` operate synchronously on the default
  local directory, `RF_STORAGE_ROOT` or `./storage/app`.
- Use relative keys and control write access to local directories. For private
  downloads check ownership and limit the size before returning any bytes.
  The [reference app](../../examples/reference-app/src/uploads.rs) uses
  `get_bounded_async` for this purpose.
- `rf_storage::Storage` is the async driver trait. `LocalStorage`, `S3Storage`
  and `MemoryStorage` implement it. The memory driver is useful for tests.

## Verification

From the workspace root run `cargo test --locked -p rf-storage` and
`cargo test --locked -p rf --test storage_disks --test storage_await`.
Use the [private bucket test](../../examples/reference-app/README.md#private-uploads)
to exercise both storage APIs against a temporary S3-compatible service.

## Contributing

Contributions are welcome! Please see the main RustForge repository for guidelines.

## Part of RustForge

This crate is part of [RustForge](https://github.com/RustForge/RustForge), a comprehensive full-stack application framework for Rust.

Use `Storage::get_bounded` when a source object is untrusted or when the
application needs a fixed input byte budget. Local, in-memory, and S3 disks
implement bounded reads. Custom disks can implement this method to participate
in consumers that require the guarantee. `Storage::put_with_content_type`
attaches media type metadata to S3 objects.


## TLS transport

The S3 transport verifies certificates and negotiates TLS 1.3 with pure
ML-KEM768. Use `S3Storage::with_private_roots` for a private CA and an
S3-compatible endpoint. Explicit literal loopback HTTP endpoints remain
available for local emulators. Public AWS endpoint support depends on the
service's enabled key agreement groups. The framework transport connects
directly to the configured service endpoint.

Run the S3 operations test against a disposable S3-compatible loopback
endpoint. Set `RF_S3_TEST_ADDR` and, for HTTPS, `RF_S3_TEST_CA_PEM`.

```sh
RF_S3_TEST_ADDR=127.0.0.1:9443 RF_S3_TEST_CA_PEM=/path/to/ca.pem \
  cargo test --locked -p rf-storage --lib s3::tests::test_s3_operations -- --ignored
```

### Scoped storage and direct S3 uploads

Wrap a configured disk in `ScopedStorage::new(disk, "tenant/photos")` to
give callers relative keys inside that prefix. Call `read_only()` on the
wrapper to reject mutations and temporary upload grants while preserving reads
and downloads. Scope keys use slash separators with a canonical relative path.

Call `Storage::temporary_upload_url(key, expires_in, content_type)` to get a
short-lived S3 PUT URL and the headers the uploader must preserve. Authorize
the application request and choose the destination key before issuing the
grant. Put limits and access policy for direct uploads remain deployment
controls. Backends without a signer return `None`.

### Local upload grants and read-through migration

Configure `LocalStorage::with_signed_uploads(endpoint, secret, max_bytes)`
and mount `Arc<LocalStorage>::upload_router()`. Use a dedicated HTTPS route
and a distinct deployment secret of at least 32 random bytes. An explicit
loopback IP may use HTTP for development and isolated tests. Issue grants only
after the application authorizes the operation and chooses the object key.
Serve the route through the configured HTTPS listener. If TLS terminates in
a proxy, keep the proxy-to-application HTTP hop on dedicated loopback.
The HMAC covers the route, method, file key, expiry and optional content type.
The endpoint enforces the body limit while reading, then atomically publishes
only if the key is absent. A repeated grant cannot overwrite the object.
Deleting the object before the grant expires makes the key available again.
Treat the signed query string as a bearer credential in access logs.

`ReadThroughStorage` reads from the configured secondary after a primary
miss. It warms objects within the configured copy budget using an atomic
conditional put where the primary supports it. Larger reads can still succeed
without hydration. Enable `with_read_failover` to also cover recognized
connection and timeout I/O errors. Other errors remain visible to the caller.
Promotion failures preserve the fallback read by default. Use
`with_required_promotion` to surface failed or unsupported conditional writes
for files within the copy budget.
Writes, deletion, listing and upload grants use the primary. Deleting a primary
object can expose a remaining fallback object on a later read. Keep the
fallback immutable during migration or delete from it explicitly where needed.
Conditional writes are supported by local, memory, hosted S3 and hardlink-capable SFTP drivers.
Custom S3 endpoints and other drivers lacking a conditional-write contract
serve the fallback object without hydration.

## SFTP over mutual TLS

Enable `rf/storage-sftp` or `rf-storage/sftp`. The disk uses the
[SFTP v3 client](https://docs.rs/openssh-sftp-client/latest/openssh_sftp_client/struct.Sftp.html)
on a TLS 1.3 byte stream. Each operation negotiates ML-KEM-768 from scratch.
A new connection verifies the server name and the private CA. The client
rejects a server that omits the client certificate request. The gateway
also verifies the client chain and pins one allowed client leaf certificate.

This deployment requires a dedicated endpoint. An ordinary SSH listener on
port 22 cannot accept this transport. [OpenSSH's documented post-quantum key
agreements](https://www.openssh.org/pq.html) are hybrid. The client has no
SSH, plaintext, hybrid or conventional fallback. Certificate signatures are
a separate mechanism from the key exchange.

```rust,no_run
use rf_storage::{SftpConfig, SftpStorage, Storage, StorageResult};
use std::{fs, time::Duration};

async fn private_disk() -> StorageResult<SftpStorage> {
    let config = SftpConfig::from_pem(
        "files.internal.example", 9443, "/data",
        &fs::read("/run/secrets/server-ca.pem")?,
        &fs::read("/run/secrets/client-cert.pem")?,
        &fs::read("/run/secrets/client-key.pem")?,
    )?.limits(Duration::from_secs(30), 16)?;
    let disk = SftpStorage::connect(config).await?;
    disk.put("exports/today.csv", b"id\n1\n".to_vec()).await?;
    Ok(disk)
}
```

Use one isolated subsystem per security boundary. Create the absolute
root beforehand. Reject links and special files, and exclude other writers
who can replace a checked directory. The client cannot make a remote series
of lstat and open calls atomic. The server must confine even a client with
direct protocol access. Give a dedicated unprivileged account access only
to the intended files, in a separate filesystem namespace or jail with no
secrets or host mounts. A starting directory specified with `-d` does not
provide confinement. Keep TLS keys outside the subsystem's namespace.

Provide the [subsystem's stdin and stdout](https://man.openbsd.org/sftp-server.8)
as a fresh stream per connection on a private local socket. For example,
a Linux [socket-activated service](https://man7.org/linux/man-pages/man5/systemd.socket.5.html)
can use `Accept=yes`, `StandardInput=socket`, `StandardOutput=socket` and
a separately confined service per connection. Restrict access to the
socket and its parent to the gateway account. On Windows the gateway
accepts a local `\\.\pipe\name` with a dedicated ACL. No remote backend
address or shell command is accepted by this binary.

```bash
cargo build --locked --release -p rf-storage --no-default-features --features sftp-gateway --bin rf-sftp-gateway
target/release/rf-sftp-gateway 127.0.0.1:9443 server-chain.pem server-key.pem client-ca.pem client-leaf.pem /run/private/sftp.sock
```

Use an internal listener protected by network policy for remote clients.
The gateway limits concurrent connections to 64, handshakes and private
connections to five seconds each, and a transfer to five minutes. Rebuild
the client configuration and restart the gateway to rotate identities.
The private disk issues no public URLs. Serve downloads through application
authorization. Writes stage in a separate exclusive file in the same
directory. Replacements require `posix-rename`. Create-only publication
uses `hardlink` when available and reports `None` without writing otherwise.
A disconnected client may leave an unlinked-from-the-target staging file.
Clean up stale `.rf-stage-*` entries after active transfers have drained.
After a timeout, verify the destination before retrying a mutation.

On Linux or macOS with the OpenSSH subsystem installed, test the real
gateway and a disposable directory with ephemeral client and server keys.

```bash
cargo test --locked -p rf-storage --no-default-features --features sftp-gateway --test sftp_tls -- --include-ignored
```
