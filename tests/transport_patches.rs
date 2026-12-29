//! Generate a standalone consumer with the database overrides of the main workspace.
pub fn section() -> String {
    use std::fmt::Write;
    let vendor = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vendor")
        .canonicalize()
        .expect("complete RustForge checkout");
    let mut section = String::from("[patch.crates-io]\n");
    for package in [
        "sqlx-core",
        "sqlx-postgres",
        "sqlx-mysql",
        "mongodb",
        "tiberius",
    ] {
        let path = serde_json::to_string(&vendor.join(package)).unwrap();
        writeln!(section, "{package} = {{ path = {path} }}").unwrap();
    }
    section
}
