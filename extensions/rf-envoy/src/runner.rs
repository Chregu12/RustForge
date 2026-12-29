//! Task execution runner

use crate::{EnvoyError, EnvoyResult, Server, TaskResult};
use std::process::Stdio;
use std::time::Instant;
use tokio::process::Command;

/// Task runner executes commands on servers
pub struct TaskRunner {
    server: Server,
    arguments: Vec<String>,
    known_hosts: Option<std::path::PathBuf>,
}

impl TaskRunner {
    pub fn new(server: Server) -> Self {
        Self {
            server,
            arguments: Vec::new(),
            known_hosts: None,
        }
    }

    pub fn arguments(mut self, arguments: Vec<String>) -> Self {
        self.arguments = arguments;
        self
    }

    pub fn known_hosts(mut self, path: Option<std::path::PathBuf>) -> Self {
        self.known_hosts = path;
        self
    }

    /// Run commands on the server
    pub async fn run(
        &self,
        task_name: &str,
        commands: &[String],
        server_name: &str,
    ) -> EnvoyResult<TaskResult> {
        let start = Instant::now();

        // Build the SSH command
        let script = self.build_script(commands);
        let result = self.execute_ssh(&script).await?;

        Ok(TaskResult {
            task: task_name.to_string(),
            server: server_name.to_string(),
            success: result.0 == 0,
            exit_code: result.0,
            stdout: result.1,
            stderr: result.2,
            duration: start.elapsed(),
        })
    }

    /// Build a bash script from commands
    fn build_script(&self, commands: &[String]) -> String {
        let mut script = String::from("set -e\n");

        // Add working directory change if configured (quote path to prevent injection)
        if let Some(ref dir) = self.server.working_dir {
            let escaped_dir = dir.replace('\'', "'\\''");
            script.push_str(&format!("cd '{}'\n", escaped_dir));
        }

        // Add each command
        for cmd in commands {
            script.push_str(cmd);
            script.push('\n');
        }

        script
    }

    /// Execute script via SSH
    async fn execute_ssh(&self, script: &str) -> EnvoyResult<(i32, String, String)> {
        self.server.validate()?;
        let mut cmd = Command::new("ssh");

        // Add SSH options
        cmd.arg("-o").arg("BatchMode=yes");
        cmd.arg("-o").arg("StrictHostKeyChecking=yes");
        cmd.arg("-o").arg("ConnectTimeout=10");
        if let Some(path) = &self.known_hosts {
            cmd.args(["-F", "none", "-o", "GlobalKnownHostsFile=none"]);
            let path = path
                .to_str()
                .filter(|path| !path.contains(['\r', '\n']))
                .ok_or_else(|| EnvoyError::ConfigError("invalid known-hosts path".into()))?;
            let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
            cmd.arg("-o")
                .arg(format!(r#"UserKnownHostsFile="{escaped}""#));
        }
        cmd.arg("-p").arg(self.server.port.to_string());

        // Add identity file if specified
        if let Some(ref key) = self.server.identity_file {
            cmd.arg("-i").arg(key);
        }

        // Add jump host if specified
        if let Some(ref jump) = self.server.jump_host {
            cmd.arg("-J").arg(jump);
        }

        // Add host
        cmd.arg("--").arg(self.server.ssh_host());

        // Add the script to execute
        let remote = format!(
            "bash -s -- {}",
            self.arguments
                .iter()
                .map(|argument| shell_quote(argument))
                .collect::<Vec<_>>()
                .join(" ")
        );
        cmd.arg(remote);
        cmd.kill_on_drop(true);

        // Set up stdin for script
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| EnvoyError::ConnectionError(e.to_string()))?;

        let mut stdin = child.stdin.take().expect("stdin was piped");
        let write = async {
            use tokio::io::AsyncWriteExt;
            stdin.write_all(script.as_bytes()).await?;
            drop(stdin);
            Ok::<_, std::io::Error>(())
        };
        let (written, output) = tokio::join!(write, child.wait_with_output());
        let output = output.map_err(|e| EnvoyError::ExecutionError(e.to_string()))?;
        if output.status.success() {
            written.map_err(|e| EnvoyError::ExecutionError(e.to_string()))?;
        }

        let exit_code = output.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        Ok((exit_code, stdout, stderr))
    }

    /// Run a single command and return output
    pub async fn run_command(&self, command: &str) -> EnvoyResult<String> {
        let result = self.execute_ssh(command).await?;

        if result.0 != 0 {
            return Err(EnvoyError::ExecutionError(format!(
                "Command failed with exit code {}: {}",
                result.0, result.2
            )));
        }

        Ok(result.1)
    }

    /// Test SSH connection
    pub async fn test_connection(&self) -> EnvoyResult<bool> {
        match self.run_command("echo 'connected'").await {
            Ok(output) => Ok(output.trim() == "connected"),
            Err(_) => Ok(false),
        }
    }
}

pub(crate) fn shell_quote(argument: &str) -> String {
    format!("'{}'", argument.replace('\'', "'\\''"))
}

/// Execute a local command
pub async fn run_local(commands: &[String]) -> EnvoyResult<TaskResult> {
    run_local_with_args(commands, &[]).await
}

pub(crate) async fn run_local_with_args(
    commands: &[String],
    arguments: &[String],
) -> EnvoyResult<TaskResult> {
    let start = Instant::now();
    let script = format!("set -e\n{}", commands.join("\n"));

    let output = Command::new("bash")
        .arg("-c")
        .arg(&script)
        .arg("envoy")
        .args(arguments)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| EnvoyError::ExecutionError(e.to_string()))?;

    let exit_code = output.status.code().unwrap_or(-1);

    Ok(TaskResult {
        task: "local".to_string(),
        server: "localhost".to_string(),
        success: exit_code == 0,
        exit_code,
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        duration: start.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_script() {
        let server = Server::new("example.com").working_dir("/var/www");
        let runner = TaskRunner::new(server);

        let script = runner.build_script(&["git pull".to_string(), "cargo build".to_string()]);

        assert!(script.contains("set -e"));
        assert!(script.contains("cd '/var/www'"));
        assert!(script.contains("git pull"));
        assert!(script.contains("cargo build"));
    }

    #[tokio::test]
    async fn test_run_local() {
        let result = run_local(&["echo 'hello'".to_string()]).await.unwrap();

        assert!(result.success);
        assert!(result.stdout.contains("hello"));
    }
}
