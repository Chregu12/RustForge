//! Run the local workspace verification steps without a shell on any platform.
use std::env;
use std::io;
use std::path::Path;
use std::process::{Command, ExitCode};

// These arguments are constants, never user input. Keep the stable package
// list in sync with the workspace-gate job in .github/workflows/ci.yml.
const CI: &[&str] = &[
    "check --locked --workspace",
    "check --locked --workspace --all-targets --all-features",
    "clippy --locked -p rf-config -p rf-core -p rf-web -p rf-request -p rf-response \
     -p rf-validation -p rf-orm -p rf-eloquent -p rf-auth -p rf-cache -p rf-queue \
     -p rf-mail -p rf-storage -p rf-facades -- -D warnings",
    "test --locked --workspace --no-fail-fast",
    "test --locked --workspace --all-features --no-fail-fast",
    "doc --locked --workspace --all-features --no-deps",
];

const PRODUCTION: &[&str] = &[
    "check --locked --workspace --all-features --release",
    "clippy --locked --workspace --all-features --all-targets -- -D warnings",
    "fmt --all -- --check",
    "build --locked --release -p forge-cli -p reference-app -p rf-transport",
    "audit",
    "deny --locked check",
];

fn run(steps: &[&str], mut invoke: impl FnMut(&str) -> io::Result<bool>) -> ExitCode {
    for step in steps {
        eprintln!("> cargo {step}");
        match invoke(step) {
            Ok(true) => {}
            Ok(false) => return ExitCode::FAILURE,
            Err(error) => {
                eprintln!("Could not start cargo {step}. {error}");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}

// Reusing the binary through CARGO_TARGET_DIR must not send a new checkout
// back to the directory where the helper happened to be compiled.
fn workspace_root(start: &Path) -> Option<&Path> {
    if !start.is_absolute() {
        return None;
    }
    start.ancestors().find(|path| {
        path.join("Cargo.toml").is_file()
            && path.join("scripts/quality/Cargo.toml").is_file()
            && path.join("crates/rf-core/Cargo.toml").is_file()
    })
}

fn run_python(root: &Path, script: &str, args: &[String]) -> ExitCode {
    // Try the native Python launcher first on Windows. Only fall back if an
    // interpreter is missing. A failed test must stop the release check.
    let interpreters: &[&str] = if cfg!(windows) {
        &["py", "python", "python3"]
    } else {
        &["python3", "python"]
    };
    for interpreter in interpreters {
        let mut command = Command::new(interpreter);
        if *interpreter == "py" {
            command.arg("-3");
        }
        let result = command
            .current_dir(root)
            .arg("-B")
            .arg(root.join("scripts").join(script))
            .args(args)
            .status();
        match result {
            Ok(status) if status.success() => return ExitCode::SUCCESS,
            Ok(_) => return ExitCode::FAILURE,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                eprintln!("Could not start {interpreter}. {error}");
                return ExitCode::FAILURE;
            }
        }
    }
    eprintln!("Install Python 3.8+ to run this command.");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    let Ok(current) = env::current_dir() else {
        eprintln!("Could not read the working directory");
        return ExitCode::FAILURE;
    };
    let Some(root) = workspace_root(&current) else {
        eprintln!("Run the quality checks from the RustForge checkout");
        return ExitCode::FAILURE;
    };
    eprintln!("RustForge workspace {}", root.display());
    let production = match args.first().map(String::as_str) {
        Some("e2e") => return run_python(root, "release-e2e.py", &args[1..]),
        Some("staging") => return run_python(root, "staging.py", &args[1..]),
        Some("staging-vm") => return run_python(root, "staging-vm/manage.py", &args[1..]),
        Some("production") => true,
        Some("ci") => false,
        _ => return ExitCode::from(2),
    };
    if args.len() > 2 || args.get(1).is_some_and(|arg| arg != "--list") {
        eprintln!("Use cargo ci-check [--list] or cargo production-check [--list]");
        return ExitCode::from(2);
    }
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut steps = CI.to_vec();
    if production {
        steps.extend_from_slice(PRODUCTION);
    }
    run(&steps, |step| {
        if args.len() == 2 {
            return Ok(true);
        }
        Command::new(&cargo)
            .current_dir(root)
            .args(step.split_ascii_whitespace())
            .status()
            .map(|status| status.success())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_the_running_checkout_and_rejects_unrelated_directories() {
        let current = env::current_dir().unwrap();
        let root = workspace_root(&current).unwrap();
        assert_eq!(workspace_root(&root.join("crates/rf-core")), Some(root));
        assert_eq!(workspace_root(Path::new("")), None);
    }

    #[test]
    fn stops_after_first_nonzero_exit_or_spawn_failure() {
        let mut calls = Vec::new();
        let status = run(&["one", "two", "three"], |step| {
            calls.push(step.to_owned());
            Ok(step != "two")
        });
        assert_eq!(calls, ["one", "two"]);
        assert_eq!(status, ExitCode::FAILURE);
        assert_eq!(
            run(&["missing"], |_| Err(io::ErrorKind::NotFound.into())),
            ExitCode::FAILURE
        );
    }

    #[test]
    fn workspace_commands_are_locked_and_do_not_use_a_shell() {
        for step in CI.iter().chain(PRODUCTION) {
            assert!(!step.contains("&&"));
            if !matches!(step.split_whitespace().next(), Some("fmt" | "audit")) {
                assert!(step.contains("--locked"), "{step}");
            }
        }
        assert_eq!(run(CI, |_| Ok(true)), ExitCode::SUCCESS);
    }
}
