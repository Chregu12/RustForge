# syntax=docker/dockerfile:1
FROM rust:1.96.0-bookworm AS build
WORKDIR /build

# Keep the Rust SQLite FFI dependencies compatible and link the patched
# upstream engine in place of their bundled copy (RUSTSEC-2026-0459).
# Archive and source ID: sqlite.org/download.html and releaselog/3_55_0.html.
RUN curl --proto '=https' --fail --silent --show-error --location --max-time 90 \
        https://www.sqlite.org/2026/sqlite-autoconf-3550000.tar.gz -o /tmp/sqlite.tar.gz \
    && checksum="$(openssl dgst -sha3-256 -r /tmp/sqlite.tar.gz)" \
    && test "${checksum%% *}" = '21ba795069fe2197759d1622c281c299e1953c6640c327bc5604e2b0a8367a27' \
    && mkdir -p /opt/rustforge-sqlite \
    && tar -xzf /tmp/sqlite.tar.gz -C /opt/rustforge-sqlite --strip-components=1 \
        sqlite-autoconf-3550000/sqlite3.c sqlite-autoconf-3550000/sqlite3.h \
    && cc -O2 -fPIC -DSQLITE_CORE -DSQLITE_THREADSAFE=1 -DSQLITE_DEFAULT_FOREIGN_KEYS=1 \
        -DSQLITE_ENABLE_API_ARMOR -DSQLITE_ENABLE_COLUMN_METADATA -DSQLITE_ENABLE_DBSTAT_VTAB \
        -DSQLITE_ENABLE_FTS3 -DSQLITE_ENABLE_FTS3_PARENTHESIS -DSQLITE_ENABLE_FTS5 \
        -DSQLITE_ENABLE_MEMORY_MANAGEMENT -DSQLITE_ENABLE_RTREE -DSQLITE_ENABLE_STAT4 \
        -DSQLITE_ENABLE_UNLOCK_NOTIFY -DSQLITE_SOUNDEX -DSQLITE_USE_URI \
        -DHAVE_USLEEP=1 -DHAVE_ISNAN -DHAVE_LOCALTIME_R \
        -c /opt/rustforge-sqlite/sqlite3.c -o /tmp/sqlite3.o \
    && ar rcs /opt/rustforge-sqlite/libsqlite3.a /tmp/sqlite3.o \
    && rm /tmp/sqlite.tar.gz /tmp/sqlite3.o

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY vendor vendor
COPY crates crates
COPY extensions extensions
COPY examples examples
COPY benchmarks benchmarks
COPY tests tests

ARG CARGO_BUILD_JOBS=2
RUN LIBSQLITE3_SYS_USE_PKG_CONFIG=1 SQLITE3_NO_PKG_CONFIG=1 SQLITE3_STATIC=1 \
    SQLITE3_LIB_DIR=/opt/rustforge-sqlite SQLITE3_INCLUDE_DIR=/opt/rustforge-sqlite \
    cargo build --locked --release -p reference-app -p rf-transport \
    && grep -aFq 'c63252be05c68d554991a6c822b67595ea358916c16f2c27d1c611000e56a985' \
        /build/target/release/reference-app

FROM buildpack-deps:bookworm-curl
RUN groupadd --gid 10001 rustforge \
    && useradd --no-create-home --uid 10001 --gid 10001 rustforge \
    && install -d -o 10001 -g 10001 -m 0700 /var/lib/rustforge

COPY --from=build /build/target/release/rf-transport /usr/local/bin/rf-transport
COPY --from=build /build/target/release/reference-app /usr/local/bin/reference-app

ENV APP_ENV=production HOST=0.0.0.0 PORT=3000 RF_STORAGE_ROOT=/var/lib/rustforge
USER 10001:10001
EXPOSE 3000
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=10s --timeout=3s --start-period=15s --retries=3 \
    CMD if [ -n "$RF_TLS_CERT_FILE" ] || [ -n "$RF_TLS_KEY_FILE" ]; then \
          rf-transport get --peer "127.0.0.1:${PORT}" --ca "${RF_TLS_CA_FILE:-/run/secrets/ca}" >/dev/null; \
        else \
          curl --noproxy '*' --fail --silent --max-time 2 "http://127.0.0.1:${PORT}/health/ready" >/dev/null; \
        fi

ENTRYPOINT ["/usr/local/bin/reference-app"]
