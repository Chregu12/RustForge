# Installation

Follow the [installation guide](wiki/Installation.md) to set up the pinned toolchain, run the workspace example, or add RustForge to a sibling Cargo project.

## Prerequisites

Before you begin, ensure you have the following installed:

- **Rust 1.96+** - [Install Rust](https://rustup.rs/)
- **Git** - [Install Git](https://git-scm.com/)
- **Redis** (optional) - For caching and queue features

## Installing the Forge CLI

Install the Forge CLI from a RustForge checkout.

```bash
cargo install --locked --path crates/forge-cli
```

Verify the installation:

```bash
forge --version
```

## Creating a New Application

```bash
forge new my-app --template api
cd my-app
forge migrate run
cargo test
forge serve --host 127.0.0.1
```

The API starter includes a SQLite-backed posts endpoint. Use `forge new my-app`
for the web starter with a welcome page and health endpoint. Both produce a
standalone Cargo application using the pinned RustForge Git release. Cargo
needs access to the release repository. To build the starter against framework
changes in a local checkout, pass `--framework-path /path/to/RustForge`.

## Configuration

The generated starter reads environment variables from its process.
The `.env.example` file lists the available settings. Export `HOST` and `PORT`
before running `cargo run` to change its listen address. `forge serve` accepts
`--host` and `--port`.

The starter uses SQLite at `database/app.sqlite`. Set `DATABASE_URL` to a
different SQLite URL to change the database. From the application directory,
use `forge migrate run` to apply pending migrations and `forge migrate status`
to inspect them. The generated HTTP tests use their own SQLite database.

### Redis Setup

If you plan to use caching or queues, install and start Redis:

```bash
# macOS
brew install redis
brew services start redis

# Ubuntu
sudo apt install redis-server
sudo systemctl start redis

# Windows (WSL)
sudo apt install redis-server
sudo service redis-server start
```

## Running Your Application

### Development Server

```bash
cargo run
```

Your application will be available at `http://localhost:3000`

### Watch Mode (Auto-reload)

Install cargo-watch for auto-reloading:

```bash
cargo install cargo-watch
cargo watch -x run
```

### Production Build

```bash
cargo build --release
./target/release/my-rustforge-app
```

## Next Steps

- [Quick Start Tutorial](quickstart.md)
- [Routing Guide](STABLE_CORE.md#1-routing)
- [Database & ORM](STABLE_CORE.md#4-orm)
- [Authentication](STABLE_CORE.md#5-authentication)

## Troubleshooting

### Cargo Build Fails

Make sure you have the latest Rust version:
```bash
rustup update
```

### Database Connection Error

1. Check your database is running
2. Verify credentials in `.env`
3. Ensure the database exists

### Port Already in Use

Change the port in `.env`:
```env
APP_PORT=3001
```

## Getting Help

- [Documentation](https://rustforge.dev/docs)
- [Discord Community](https://discord.gg/rustforge)
- [GitHub Issues](https://github.com/rustforge/rustforge/issues)
