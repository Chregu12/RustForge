//! Project-scoped Vagrant VM provisioning.

use crate::{SailError, SailResult};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path};
use tokio::process::Command;

#[path = "vm_native.rs"]
mod native;
pub use native::{probe_forwarded_tls, NativeAction};

#[derive(Debug, Clone, Subcommand)]
pub enum Action {
    Generate,
    Up,
    Provision,
    /// Run the project's validated provisioning hook inside a Linux guest.
    GuestProvision {
        /// Explicitly execute the project's hook as the current guest user.
        #[arg(long)]
        allow_guest_provision: bool,
    },
    /// Run a project in a private local QEMU guest without Vagrant or SSH.
    Native {
        #[arg(long)]
        state: std::path::PathBuf,
        #[command(subcommand)]
        action: NativeAction,
    },
    Status,
    Ssh,
    Halt,
    Destroy,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Vm {
    box_name: String,
    memory: u32,
    cpus: u8,
    provision: String,
    #[serde(default)]
    forwards: Vec<Forward>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Forward {
    host: u16,
    guest: u16,
}

const VAGRANTFILE: &str = r#"require 'json'
settings = JSON.parse(File.read(File.join(__dir__, 'Sail.vm.json')))
Vagrant.configure("2") do |config|
  config.vm.box = settings.fetch('box_name')
  config.vm.synced_folder ".", "/workspace"
  config.vm.provision "shell", path: settings.fetch('provision')
  settings.fetch('forwards').each do |port|
    config.vm.network "forwarded_port", guest: port.fetch('guest'), host: port.fetch('host'), host_ip: "127.0.0.1", auto_correct: false
  end
  config.vm.provider "virtualbox" do |provider|
    provider.memory = settings.fetch('memory')
    provider.cpus = settings.fetch('cpus')
  end
end
"#;

pub async fn execute(file: &Path, action: Action) -> SailResult<()> {
    execute_with_external_transport(file, action, false).await
}

/// Permit Vagrant explicitly when its external transports are acceptable.
pub async fn execute_with_external_transport(
    file: &Path,
    action: Action,
    allow_external_transport: bool,
) -> SailResult<()> {
    let action = match action {
        Action::GuestProvision {
            allow_guest_provision,
        } => {
            return provision_guest(file, allow_guest_provision).await;
        }
        Action::Native { state, action } => return native::execute(file, &state, action).await,
        action => action,
    };
    if !matches!(action, Action::Generate) && !allow_external_transport {
        return Err(SailError::ConfigError(
            "Vagrant transport is not controlled by RustForge; pass --allow-external-transport to continue".into(),
        ));
    }
    let file = file.canonicalize()?;
    let directory = file.parent().expect("configuration has a parent directory");
    if matches!(action, Action::Generate) {
        let (vm, _) = validated_vm(&file)?;
        let vagrantfile = directory.join("Vagrantfile");
        if vagrantfile.exists() && fs::read_to_string(&vagrantfile)? != VAGRANTFILE {
            return Err(SailError::ConfigError(
                "the project has a custom Vagrantfile".into(),
            ));
        }
        let settings = serde_json::to_vec_pretty(&vm)
            .map_err(|error| SailError::ConfigError(error.to_string()))?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        temporary.write_all(&settings)?;
        temporary
            .persist(directory.join("Sail.vm.json"))
            .map_err(|error| error.error)?;
        if !vagrantfile.exists() {
            let mut output = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(vagrantfile)?;
            output.write_all(VAGRANTFILE.as_bytes())?;
        }
        return Ok(());
    }
    if fs::read_to_string(directory.join("Vagrantfile"))? != VAGRANTFILE {
        return Err(SailError::ConfigError(
            "generate the project Vagrantfile first".into(),
        ));
    }
    let command = match action {
        Action::Up => "up",
        Action::Provision => "provision",
        Action::Status => "status",
        Action::Ssh => "ssh",
        Action::Halt => "halt",
        Action::Destroy => "destroy",
        Action::Generate | Action::GuestProvision { .. } | Action::Native { .. } => unreachable!(),
    };
    let status = Command::new("vagrant")
        .arg(command)
        .current_dir(directory)
        .env("VAGRANT_CWD", directory)
        .env("VAGRANT_VAGRANTFILE", "Vagrantfile")
        .status()
        .await?;
    if status.success() {
        Ok(())
    } else {
        Err(SailError::CommandError(format!(
            "vagrant {command} exited with {status}"
        )))
    }
}

fn validated_vm(file: &Path) -> SailResult<(Vm, std::path::PathBuf)> {
    let directory = file.parent().expect("configuration has a parent directory");
    let vm: Vm = toml::from_str(&fs::read_to_string(file)?)
        .map_err(|error| SailError::ConfigError(error.to_string()))?;
    let provision = directory.join(&vm.provision).canonicalize()?;
    let mut forwards = std::collections::HashSet::new();
    if vm.box_name.trim().is_empty()
        || vm.memory < 256
        || vm.cpus == 0
        || !provision.starts_with(directory)
        || !provision.is_file()
        || vm
            .forwards
            .iter()
            .any(|port| port.host == 0 || port.guest == 0 || !forwards.insert(port.host))
    {
        return Err(SailError::ConfigError(
            "invalid VM settings or project provisioner".into(),
        ));
    }
    Ok((vm, provision))
}

/// Run the project's configured shell provisioner inside an explicitly selected Linux VM.
pub async fn provision_guest(file: &Path, confirmed: bool) -> SailResult<()> {
    if !confirmed {
        return Err(SailError::ConfigError(
            "pass --allow-guest-provision to execute the project hook inside the VM".into(),
        ));
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = file;
        Err(SailError::ConfigError(
            "guest provisioning requires a Linux VM".into(),
        ))
    }
    #[cfg(target_os = "linux")]
    {
        if !detect_linux_guest().await? {
            return Err(SailError::ConfigError(
                "guest provisioning requires a detected virtual machine".into(),
            ));
        }
        let file = file.canonicalize()?;
        let workspace = file.parent().expect("configuration has a parent directory");
        let (_, script) = validated_vm(&file)?;
        let status = Command::new("/bin/bash")
            .arg(&script)
            .current_dir(workspace)
            .env("RF_SAIL_WORKSPACE", workspace)
            .status()
            .await?;
        if !status.success() {
            return Err(SailError::CommandError(format!(
                "guest provisioner exited with {status}"
            )));
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
async fn detect_linux_guest() -> SailResult<bool> {
    let detection = Command::new("/usr/bin/systemd-detect-virt")
        .args(["--vm", "--quiet"])
        .status()
        .await;
    match detection {
        Ok(status) => Ok(status.success()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            use std::io::Read;
            // QEMU's ARM virt board publishes this compatible string in the
            // kernel-supplied device tree, independently of the guest init.
            for path in [
                "/proc/device-tree/compatible",
                "/sys/firmware/devicetree/base/compatible",
            ] {
                match fs::File::open(path) {
                    Ok(file) => {
                        let mut raw = Vec::new();
                        file.take(4097).read_to_end(&mut raw)?;
                        return Ok(qemu_virt_device_tree(&raw));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(any(target_os = "linux", test))]
fn qemu_virt_device_tree(raw: &[u8]) -> bool {
    raw.len() <= 4096
        && raw.last() == Some(&0)
        && raw
            .split(|byte| *byte == 0)
            .any(|id| id == b"linux,dummy-virt")
}

#[cfg(test)]
mod tests {
    use super::qemu_virt_device_tree;

    #[test]
    fn qemu_fallback_matches_only_a_complete_device_tree_identifier() {
        assert!(qemu_virt_device_tree(b"linux,dummy-virt\0arm,vexpress\0"));
        assert!(!qemu_virt_device_tree(b"linux,dummy-virtual\0"));
        assert!(!qemu_virt_device_tree(b"prefix-linux,dummy-virt\0"));
        assert!(!qemu_virt_device_tree(b"linux,dummy-virt"));
        assert!(!qemu_virt_device_tree(b"raspberrypi,5-model-b\0"));
        let mut oversized = vec![b'x'; 4097];
        oversized.extend_from_slice(b"\0linux,dummy-virt\0");
        assert!(!qemu_virt_device_tree(&oversized));
    }
}
