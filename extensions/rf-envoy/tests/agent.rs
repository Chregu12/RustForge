use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use rf_envoy::{
    agent::{Agent, Identity},
    ssh, Envoy, Server, TaskRunner,
};
use std::{fs, net::SocketAddr, path::Path, process::Command, time::Duration};
use tokio::net::TcpListener;

fn issue(dir: &Path) -> Identity {
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
    fs::write(dir.join("ca.pem"), ca.pem()).unwrap();
    for name in ["agent", "operator", "stranger"] {
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec!["127.0.0.1".to_owned()])
            .unwrap()
            .signed_by(&key, &ca)
            .unwrap();
        fs::write(dir.join(format!("{name}.pem")), cert.pem()).unwrap();
        fs::write(dir.join(format!("{name}.key")), key.serialize_pem()).unwrap();
    }
    Identity {
        ca: dir.join("ca.pem"),
        certificate: dir.join("agent.pem"),
        key: dir.join("agent.key"),
        client_certificate: dir.join("operator.pem"),
    }
}

fn client(dir: &Path, address: SocketAddr, who: &str) -> Envoy {
    let path = dir.join(format!("{who}.toml"));
    fs::write(
        &path,
        format!(
            r#"
[agents.stage]
url = "https://{address}"
ca = "ca.pem"
certificate = "{who}.pem"
key = "{who}.key"

[tasks.check]
servers = ["stage"]
[tasks.broken]
servers = ["stage"]
[tasks.local]
servers = ["stage"]
[tasks.confused]
servers = ["stage"]
commands = ["must-never-be-sent"]
[stories.release]
tasks = ["check", "broken", "check"]
"#
        ),
    )
    .unwrap();
    Envoy::from_file(path).unwrap()
}

#[tokio::test]
async fn only_pinned_operator_can_trigger_named_tasks_without_sending_code() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let secret = "these logs remain local";
    let plan = Envoy::new()
        .task("check", |t| t.run(format!("echo '{secret}'")).confirm())
        .task("broken", |t| t.run("exit 17"))
        .task("local", |t| t.run("echo local only"));
    let agent = Agent::new(&plan, issue(dir), &["check".into(), "broken".into()]).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(agent.serve(listener));

    let stranger = client(dir, address, "stranger");
    assert!(stranger.run("broken").await.is_err());
    let user = client(dir, address, "operator");
    assert!(user
        .run("local")
        .await
        .unwrap_err()
        .to_string()
        .contains("404"));
    assert!(user
        .run("check")
        .await
        .unwrap_err()
        .to_string()
        .contains("428"));
    assert!(user.run("confused").await.is_err());
    let user = user.options(vec!["exit 22".into()], None, true);
    assert!(user.run("broken").await.is_err());
    let user = user.options(vec![], None, true);
    let results = tokio::time::timeout(Duration::from_secs(10), user.run("release"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(results.len(), 2);
    assert!(results[0].success);
    assert!(results[0].stdout.is_empty());
    assert_eq!(results[1].exit_code, 17);
    assert!(!results[1].success);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn missing_pure_ssh_support_cannot_trigger_external_clients() {
    let server = Server::new("127.0.0.1:1");
    let mut session = ssh::SshSession::new(server.clone());
    assert!(session
        .connect()
        .await
        .unwrap_err()
        .to_string()
        .contains("ML-KEM"));
    assert!(!session.is_connected());
    assert!(TaskRunner::new(server.clone())
        .run_command("true")
        .await
        .unwrap_err()
        .to_string()
        .contains("ML-KEM"));
    assert!(ssh::scp_upload(&server, "a", "b")
        .await
        .unwrap_err()
        .to_string()
        .contains("ML-KEM"));
    assert!(ssh::scp_download(&server, "a", "b")
        .await
        .unwrap_err()
        .to_string()
        .contains("ML-KEM"));
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("Envoy.toml");
    fs::write(
        &file,
        r#"
[servers.web]
host = "127.0.0.1"
port = 1
external_ssh = true
[tasks.local]
commands = ["echo must-not-run"]
[tasks.remote]
servers = ["web"]
commands = ["true"]
hidden = true
[stories.release]
tasks = ["local", "remote"]
"#,
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rf-envoy"))
        .arg("--file")
        .arg(&file)
        .args(["run", "--yes", "release"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("ML-KEM"));
    assert_eq!(Envoy::from_file(&file).unwrap().list_tasks(), vec!["local"]);
}

#[test]
fn agent_never_takes_an_http_endpoint_or_an_unrestricted_allowlist() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("client.toml");
    for url in [
        "http://127.0.0.1",
        "https://user@host",
        "https://host/sub",
        "https://host/?key",
    ] {
        fs::write(
            &file,
            format!(
                "[tasks]\n[agents.one]\nurl={url:?}\nca='cacert'\ncertificate='id'\nkey='priv'\n"
            ),
        )
        .unwrap();
        let Err(error) = Envoy::from_file(&file) else {
            panic!("unexpected endpoint")
        };
        assert!(error.to_string().contains("HTTPS origin"));
    }
    let remote = Envoy::new().task("remote", |t| t.on("one").run("true"));
    assert!(Agent::new(&remote, issue(dir.path()), &[]).is_err());
    assert!(Agent::new(&remote, issue(dir.path()), &["remote".into()]).is_err());
}
