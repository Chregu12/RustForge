//! Invoke the installed command boundary in a private directory, including
//! verbose logging and the optional key display path.
use serde_json::Value;
use std::process::Command;

#[test]
fn audit_contains_command_status_without_credentials_or_generated_keys() {
    let temp = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_foundry-cli"))
            .current_dir(temp.path())
            .env("APP_KEY", "only-a-test-value-not-a-real-key")
            .env_remove("RUST_LOG")
            .env_remove("DATABASE_URL")
            .env_remove("FOUNDRY_HTTP_TOKEN")
            .args(args)
            .output()
            .unwrap()
    };
    let dry = run(&[
        "--verbose",
        "--dry-run",
        "database:create",
        "--driver=mysql",
        "--db-password",
        "synthetic-business-credential",
        "--root-password=synthetic-admin-credential",
    ]);
    assert!(dry.status.success());
    let failed = run(&[
        "database:create",
        "--driver=invalid",
        "--db-password=synthetic-another-credential",
    ]);
    assert!(!failed.status.success());
    for output in [&dry, &failed] {
        for stream in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(stream).contains("synthetic-"));
        }
    }
    let show = run(&["key:generate", "--show"]);
    assert!(show.status.success());
    assert!(String::from_utf8_lossy(&show.stdout).contains("base64:"));
    assert!(!temp.path().join(".env").exists());
    let log = std::fs::read_to_string(temp.path().join(".foundry/audit.log")).unwrap();
    assert!(
        !log.contains("base64:")
            && !log.contains("synthetic-")
            && !log.contains("only-a-test-value")
    );
    let lines = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["command"], "database:create");
    assert_eq!(lines[0]["status"], "skipped");
    assert_eq!(lines[1]["outcome"], "error");
    assert_eq!(lines[2]["command"], "key:generate");
    assert_eq!(lines[2]["status"], "success");
}
