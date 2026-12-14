# =============================================================================
# RustForge Reference Application — Docker image
# =============================================================================
#
# Build context: REPO ROOT (the workspace Cargo.toml must be at context root)
# Referenced by: examples/reference-app/docker-compose.yml
#
#   docker compose -f examples/reference-app/docker-compose.yml build
#
# Stage 1 (builder): compiles the release binary using the workspace toolchain.
# Stage 2 (runtime): copies the binary into a minimal Debian image.
#
# HONEST CAPABILITY MAP — what is wired today vs future work:
#
#   Mail:           FileMailer by default or a TLS SMTP relay
#   Database:       SQLite by default or Postgres via DATABASE_URL
#   Cache:           Local by default, shared with RF_POSTS_REDIS_URL
#   Storage:         local files under RF_STORAGE_ROOT or RF_STORAGE_DISK=s3

# ── Stage 1: Build ─────────────────────────────────────────────────────────
FROM rust:1.96.0-bookworm AS builder

# Build tools for native dependencies such as bundled SQLite.
RUN apt-get update && apt-get install -y \
    pkg-config \
    libssl-dev \
    build-essential \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./

# Copy all workspace members (cargo workspace resolution requires them all).
COPY crates ./crates
COPY extensions ./extensions
COPY examples ./examples
COPY tests ./tests
COPY benchmarks ./benchmarks

# BuildKit reuses dependency artifacts across the two builds. Only the
# selected executable enters the runtime image.
ARG RF_BUILD=default
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/build/target,sharing=locked \
    set -eu; \
    case "$RF_BUILD" in \
        default) set -- ;; \
        postgres-local) set -- --no-default-features ;; \
        *) echo "RF_BUILD must be default or postgres-local" >&2; exit 2 ;; \
    esac; \
    cargo build --locked --release -p reference-app "$@"; \
    cp target/release/reference-app /build/reference-app

# ── Stage 2: Runtime ───────────────────────────────────────────────────────
FROM debian:bookworm-slim

# curl: Docker HEALTHCHECK probe against /health/ready.
# ca-certificates: TLS verification for outbound SMTP.
RUN apt-get update && apt-get install -y \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 1000 appuser \
    && mkdir -p /app/data /tmp/rustforge-mailbox \
    && chown -R appuser:appuser /app /tmp/rustforge-mailbox

WORKDIR /app

COPY --from=builder /build/reference-app /usr/local/bin/reference-app

USER appuser

# PORT env var controls the listen address (default 3000 set inside the binary).
EXPOSE 3000

# Docker-level health probe includes the readiness check for the database.
HEALTHCHECK --interval=10s --timeout=3s --start-period=15s --retries=3 \
    CMD curl -sf "http://localhost:${PORT:-3000}/health/ready" >/dev/null || exit 1

CMD ["reference-app"]
