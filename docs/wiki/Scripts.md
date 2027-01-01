# RustForge scripts

Use `use rf::script::*;` in a standalone Rust program. You can call
`DB::table("users").get()` directly in `fn main()`. The script facade waits
for completion, returns the success value and panics on a wrapped error.
A missing record can still return `None`.

## Run your first script

These examples target [revision 44b7502](https://github.com/Chregu12/RustForge/commit/44b750234b86394f119a8d93639a97ed61bbadd4)
on `feat/encrypted-artifacts`. Follow the [toolchain instructions](Installation.md).
Use a fresh checkout to try this revision alongside an existing application.

```sh
git clone --branch feat/encrypted-artifacts https://github.com/Chregu12/RustForge.git RustForge-scripts
cd RustForge-scripts
git checkout --detach 44b750234b86394f119a8d93639a97ed61bbadd4
mkdir -p crates/rf/examples
```

Save this as `crates/rf/examples/users.rs`. The database exists only for
this run. No server, database file or Tokio entry point is required.

```rust
use rf::script::*;

Model!(User: name, email);

fn main() {
    DB::connection(":memory:");
    DB::statement("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, email TEXT)");

    DB::transaction(|| {
        create!(User, name = "Ada", email = "ada@example.test");
    });

    let users = DB::table("users").get();
    let count = Cache::remember("users:count", 60, || User::count());
    println!("{} user(s), first name {}", count, users[0]["name"]);
}
```

```sh
cargo run --locked -p rf --no-default-features --features sqlite --example users
```

Expected output is `1 user(s), first name "Ada"`. In an existing project
enable `sqlite` on `rf` for this example. The script import itself needs no
feature flag.

## Models and transactions

Declare `Model!` and related models with the script import. Changing an
import at the call site leaves models defined in other modules unchanged.
Try these lines at the end of the previous `main` function.

```rust
if let Some(user) = find!(User, 1) {
    println!("{}", user["email"]);
}
update!(User, 1, name = "Ada Lovelace");
let rows = User::query().order_by_desc("id").get();
assert_eq!(rows[0]["name"], "Ada Lovelace");
delete!(User, 1);
assert_eq!(find!(User, 1), None);
Cache::forget("users:count");
```

A transaction closure can return `()` or `Result<T, String>`. Returning
`Err` triggers rollback before the script panic. To handle the error
yourself, call `rf::DB::transaction` and match its result.

## Storage and mail

This separate program writes a file and a local email preview under
the working directory. Run it in a fresh directory.

```rust
use rf::script::*;

fn main() {
    Storage::configure_local_disk("reports", "reports");
    let disk = Storage::disk("reports");
    disk.put("summary.txt", b"Import complete".to_vec());

    Mail::mailbox("mail-preview");
    Mail::to("reader@example.test")
        .subject("Report")
        .text(disk.get_string("summary.txt"))
        .send();
}
```

## Protect a release

Enable the `artifacts` feature. For a local test save this program as
`crates/rf/examples/protect.rs`. Use a disposable input and a fresh output
name. `Crypt::install()` sets up local keys once per key directory.

```rust
use rf::script::*;

fn main() {
    Crypt::install();
    Crypt::encrypt("app");
    Crypt::decrypt_to("app", "restored-app");
}
```

```sh
printf 'test release\n' > app
RF_ARTIFACT_KEYS="$(mktemp -d)/keys" cargo run --locked -p rf --no-default-features --features sqlite,artifacts --example protect
cmp app restored-app
```

The key directory must be new. The temporary keys in this example are
for disposable data only. Run the commands in the fresh checkout above. Keep real keys
in a protected, backed-up directory outside Git. For production, follow
the [separate host setup](../RELEASING.md#separate-release-and-deployment-hosts).

On the receiving host, with trusted keys and `app.rfa` present, call
`Crypt::decrypt("app");` to restore `app`. Existing outputs are never
overwritten. Decrypt before running a binary and restore execute permissions
on Unix. You can encrypt a source archive the same way. The original file
and repository remain readable.

## Choosing an import

| Task | Import and behavior |
| --- | --- |
| One-shot scripts | `use rf::script::*;` waits for wrapped calls and stops on unhandled errors |
| Web controllers | `use rf::prelude::*;` with `#[controller]` inserts awaits for recognized calls and keeps `?` for error propagation |
| Async services | `use rf::prelude::*;` supports explicit `.await` and recoverable errors |

Avoid blocking a thread needed by the operation. Request helpers and
authentication still need their respective scopes. Driver traits and
custom async functions keep their signatures. For callback variants,
queue workers and feature gates see the [script API audit](../SCRIPT_API_AUDIT.md)
and [script integration tests](../../crates/rf/tests/script.rs).
