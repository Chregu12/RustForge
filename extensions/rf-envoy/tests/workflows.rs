use std::process::Command;

fn fixture(contents: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("Envoy.toml");
    std::fs::write(&path, contents).unwrap();
    (directory, path)
}

#[test]
fn cli_preserves_positional_arguments_and_stops_story_after_failure() {
    let (_directory, file) = fixture(
        r#"
[tasks.check]
commands = ['printf "%s\n" "$1" "$2"', 'exit 7']
confirm = true

[tasks.after]
commands = ['printf "forbidden"']

[stories.deploy]
tasks = ["check", "after"]
"#,
    );
    let entry = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rf-envoy"));
        command.arg("--file").arg(&file);
        command
    };
    let result = entry().args(["run", "deploy"]).output().unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("confirmation"));
    let literal = "a b 'quoted' $(exit 0); ?*";
    let result = entry()
        .args(["run", "--yes", "deploy", "--", literal, "--option"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert_eq!(
        String::from_utf8_lossy(&result.stdout),
        format!("{literal}\n--option\n")
    );
    assert!(String::from_utf8_lossy(&result.stderr).contains("exited with 7"));
}

#[test]
#[ignore = "requires an isolated OpenSSH server and explicit host keys"]
fn ssh_parallel_hosts_verify_host_key_and_preserve_arguments() {
    let destination = std::env::var("RF_ENVOY_TEST_SSH_DESTINATION").expect("set SSH destination");
    let identity = std::env::var("RF_ENVOY_TEST_SSH_IDENTITY").expect("set private key file");
    let hosts = std::env::var("RF_ENVOY_TEST_SSH_KNOWN_HOSTS").expect("set known-hosts file");
    let (user_host, port) = destination.rsplit_once(':').expect("user@127.0.0.1:port");
    let (user, host) = user_host.split_once('@').expect("user@127.0.0.1");
    assert_eq!(host, "127.0.0.1");
    let fields = format!(
        "host = \"{host}\"\nport = {port}\nuser = {}\nidentity_file = {}\n",
        serde_json::to_string(user).unwrap(),
        serde_json::to_string(&identity).unwrap()
    );
    let (directory, file) = fixture(&format!(
        r#"
[servers.one]
{fields}
[servers.two]
{fields}
[tasks.check]
servers = ["one", "two"]
parallel = true
commands = ['printf "%s\n" "$1" "$2"']
"#
    ));
    let literal = "spaces 'quotes' $(exit 9); &*";
    let result = Command::new(env!("CARGO_BIN_EXE_rf-envoy"))
        .arg("--file")
        .arg(&file)
        .args([
            "run",
            "--allow-external-ssh",
            "--known-hosts",
            &hosts,
            "check",
            "--",
            literal,
            "--flags",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&result.stdout),
        format!("{literal}\n--flags\n{literal}\n--flags\n")
    );

    let untrusted = directory.path().join("untrusted hosts");
    std::fs::write(&untrusted, "").unwrap();
    let rejected = Command::new(env!("CARGO_BIN_EXE_rf-envoy"))
        .arg("--file")
        .arg(&file)
        .args(["run", "--allow-external-ssh", "--known-hosts"])
        .arg(&untrusted)
        .args(["check", "--", "must not execute"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("Host key verification failed"));
}
