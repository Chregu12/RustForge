# Tinker

The `forge tinker` CLI command is a placeholder. The
[`rf-tinker-enhanced` beta extension](../../extensions/rf-tinker-enhanced)
provides an interactive shell for use from Rust. The former `rf-tinker`
crate has been removed. See the [workspace maturity tiers](../TIERS.md).

## Running saved scripts

The [script guide](Scripts.md) targets development revision `44b7502`.
For repeatable tasks in a Rust source file, use `use rf::script::*;`
and [run the file with Cargo](Scripts.md#run-your-first-script).
The interactive shell has its own imports and execution context.

## Forge CLI

Run `forge tinker` from a Forge application. The `forge t` alias opens the
same shell. The [CLI implementation](../../crates/forge-cli/src/commands/tinker.rs)
accepts `help`, `.clear`, `.models` and `exit`. Its model list contains
hard-coded examples. The command cannot evaluate Rust, connect to the
application database or inspect registered models. It has no `--database`
flag.

## Use the enhanced shell from Rust

Add the extension from a sibling RustForge checkout. Adjust the path to
match your directory layout.

```toml
[dependencies]
rf-tinker-enhanced = { path = "../RustForge/extensions/rf-tinker-enhanced" }
```

Create a [`TinkerRepl`](../../extensions/rf-tinker-enhanced/src/repl.rs)
and run its synchronous terminal loop.

```rust
use rf_tinker_enhanced::{TinkerRepl, TinkerReplConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut repl = TinkerRepl::new(TinkerReplConfig::default())?;
    repl.run()?;
    Ok(())
}
```

The shell provides rustyline completion, syntax highlighting, persistent
history and session files. Its commands use bare words.

| Command | Aliases | Behavior |
| --- | --- | --- |
| `help` | `?` | Show available commands |
| `exit` | `quit`, `q` | Exit the shell |
| `clear` | `cls` | Clear the terminal |
| `history` | `hist` | Show the most recent 20 entries |
| `helpers` | | List helper functions |
| `env <key>` | | Print an environment variable |
| `config <key>` | | Look up a value in the shell's config map |
| `save <name>` | | Save the current session as JSON |
| `models`, `routes` | | Print placeholder messages |

The default paths are `~/.rustforge/tinker_history` and
`~/.rustforge/sessions/`. Use [`SessionManager`](../../extensions/rf-tinker-enhanced/src/session.rs)
to list, load or delete saved sessions from Rust. The files contain entered
commands, so keep credentials out of shell input.

[`TinkerHelpers`](../../extensions/rf-tinker-enhanced/src/helpers.rs)
provides Rust methods for timestamps, environment and config lookup, a
session-local in-memory cache, and JSON formatting. The shell lists
`db_query`, but has no SQL execution or Rust evaluation. The Forge CLI
does not start this extension.

See [installation](Installation.md) for using a local checkout and
[the query builder guide](Laravel-Syntax.md#db-query-builder) for running
database queries from application code.
