# Manage Rust dependencies

Use Cargo to manage application dependencies and commit the resulting
`Cargo.lock` for reproducible builds.

```sh
cargo add serde
cargo tree --locked
```

The [`rf-infra` package manager](../../extensions/rf-infra/src/package_manager.rs)
wraps Cargo dependency operations for framework tooling and can query package
metadata. See the
[package command implementations](../../extensions/rf-application/src/commands/package.rs)
for supported arguments. Use Cargo manifest features to configure optional
RustForge functionality, such as the
[reference application's driver profiles](../../examples/reference-app/README.md#build-profiles).

For distributing a RustForge extension, see the
[`rf-package-dev` documentation](../../extensions/rf-package-dev/README.md).
