# Example services

Start with the [blog example](../../examples/blog-slice/src/main.rs) to see
routing, validation and model writes in one file. It uses an in-memory
database and is designed to demonstrate the API syntax.

For a persistent service, follow the [reference app](../../examples/reference-app/README.md).
It runs startup migrations, authenticates requests, checks post ownership
and exposes health probes. Run it from the repository root.

```sh
cargo run --locked -p reference-app
```

To exercise the service's database, file and authentication behavior, use
the [HTTP smoke test](../../examples/reference-app/README.md#test-the-running-api).
