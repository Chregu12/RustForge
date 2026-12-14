# Measure application performance

Run the benchmarks from the repository root with the checked-in toolchain
and lockfile.

```sh
cargo bench --locked -p rustforge-benchmarks --bench hot_paths
cargo bench --locked -p rustforge-benchmarks --bench dx_vs_raw_axum
```

[Hot-path benchmarks](../../benchmarks/benches/hot_paths.rs) cover the async
bridge, HTTP, SQLite and validation. The [Axum comparison](../../benchmarks/benches/dx_vs_raw_axum.rs)
measures RustForge's request context and input helpers against a handler that
uses Axum extractors directly. The [benchmark manifest](../../benchmarks/Cargo.toml)
lists additional suites for the ORM, cache, queue and validation.

## Measure your deployment

Benchmark the same workload, build profile and configuration before and
after a change. Record the database driver, cache configuration, dataset
size and concurrency alongside the results.

For an end-to-end sample, see the [reference app concurrency and recovery checks](../../examples/reference-app/README.md#concurrency-and-recovery)
and the [recorded local sample](../PRODUCTION_READINESS.md#local-concurrency-sample).
The reference app exposes request counters and a duration histogram at
`/metrics`. Its Redis post-list cache still performs a SQL version lookup
on each hit. See the [replica and cache configuration](../../examples/reference-app/README.md#running-several-instances)
for the behavior to measure.
