# rf-storage

RustForge stores local files and S3 objects through named disks. Applications
using `rf` can import `Storage`, `StorageDisk` and `S3Config` from
`rf::prelude::*`. The [facade guide](../../docs/wiki/Laravel-Syntax.md#storage-facade)
shows how to call the same methods with or without `.await` in controllers.

The `s3` feature is enabled by default on `rf` and `rf-storage`. For local
files only, set `default-features = false` on `rf-storage`. If you use `rf`,
disabling defaults also omits SQLite. Add `features = ["sqlite"]` to keep it.
Without `s3`, the SDK, `S3Config` and S3 registration methods are absent.
See [driver selection](../../docs/PRODUCTION_BACKENDS.md#configuration).

## Use the crate directly

Add the local package as a path dependency. Adjust the path to your checkout.

```toml
[dependencies]
rf-storage = { path = "../RustForge/crates/rf-storage" }
```

Register a disk once during initialization. In ordinary async Rust, use
the async methods to keep filesystem operations off the executor thread.

```rust
use rf_storage::StorageFacade as Storage;

fn configure() -> Result<(), String> {
    Storage::configure_local_disk("reports", "./storage/reports")
}

async fn save(bytes: Vec<u8>) -> Result<u64, String> {
    let disk = Storage::disk("reports");
    disk.put_async("year/summary.csv", bytes).await?;
    disk.size_async("year/summary.csv").await
}
```

To use S3, register the same name with
`Storage::configure_s3_disk("reports", config).await?` and verify access
with `Storage::disk("reports").check_async().await?`. The
[backend guide](../../docs/PRODUCTION_BACKENDS.md#storage) covers credentials,
signed downloads and service tests. Regional signing is enabled by default.
Enable `s3-sigv4a` for multi-region signing. Existing handles keep their backend when
a name is reconfigured. Operations on unknown names fail.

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

Licensed under MIT OR Apache-2.0.
