pub mod about;
pub mod deploy;
pub mod format;
pub mod inspire;
pub mod mail;
pub mod make;
pub mod migrate;
pub mod new;
pub mod octane;
pub mod package;
pub mod project;
pub mod serve;
pub mod tinker;
pub mod tls;

use crate::errors;
use std::path::Path;

/// Check if we're in a RustForge project
pub fn is_forge_project() -> bool {
    Path::new("Cargo.toml").exists() && Path::new("src").exists()
}

/// Ensure we're in a RustForge project, or show error
pub fn ensure_forge_project() -> anyhow::Result<()> {
    if !is_forge_project() {
        let error = errors::not_in_forge_project();
        error.display();
        std::process::exit(1);
    }
    Ok(())
}

fn is_windows_device_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(lower.as_str(), "con" | "prn" | "aux" | "nul") {
        return true;
    }

    lower
        .strip_prefix("com")
        .or_else(|| lower.strip_prefix("lpt"))
        .is_some_and(|suffix| {
            let mut characters = suffix.chars();
            matches!(characters.next(), Some('1'..='9' | '¹' | '²' | '³'))
                && characters.next().is_none()
        })
}

#[cfg(test)]
mod tests {
    use super::is_windows_device_name;

    #[test]
    fn recognizes_windows_device_names_case_insensitively() {
        for reserved in ["con", "PrN", "AUX", "Nul", "CoM1", "COM³", "LpT¹", "lpt9"] {
            assert!(is_windows_device_name(reserved), "{reserved}");
        }
        for available in ["com", "com0", "com10", "connection", "lpt0", "print"] {
            assert!(!is_windows_device_name(available), "{available}");
        }
    }
}
