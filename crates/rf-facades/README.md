# rf-facades

Macro accessors for the existing RustForge database, cache, configuration,
and logging backends. The accessors share state with the underlying crates.

```rust,no_run
use rf_facades::{Cache, Config, Log, DB};
use serde_json::json;

async fn example() -> Result<(), Box<dyn std::error::Error>> {
    DB!().connect(":memory:")?;
    DB!().statement("CREATE TABLE notes (id INTEGER PRIMARY KEY, title TEXT NOT NULL)")?;
    DB!().table("notes").insert(json!({"id": 1, "title": "First"})).await?;

    let note = DB!()
        .query("SELECT title FROM notes WHERE id = ?")
        .bind(1)
        .first()
        .await?;

    Cache!().put("latest", "First".into(), 60).await?;
    let cached = Cache!().get("latest").await?;
    Cache!().forget("latest").await?;

    Config!().set("app.env", "production".into());
    Log!().info("Note stored")?;
    Ok(())
}
```

- `DB!().table()` exposes the full `rf_orm` query builder. Raw reads take
  driver-native placeholders and typed JSON bindings. The connection
  accessor reports the active database driver.
- `Cache!()` uses the shared default in-memory cache. TTLs are in seconds.
  Use the named-store APIs in `rf-cache` for a shared Redis backend.
- `Config!()` reads and writes the shared flat configuration store. Its
  environment accessor checks `app.env`, then `APP_ENV`, then
  `development`.
- `Log!()` writes through `rf_logging::Log`. Set its minimum severity using
  `set_level(rf_logging::Severity::Warning)`. Active channels retain their
  own thresholds and writer failures propagate to the caller.

Database and cache reads distinguish a missing value from a backend error
through `Result`. Cache writes and log calls also return their backend errors.

```bash
cargo test --locked -p rf-facades --test builtin_facades
```

The integration test drives the exported macros through real SQLite SQL,
the shared memory cache and configuration store, and a scoped log writer.
It exercises read, write and failure paths, including filtered events and
a failing log sink.
