use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use rand::{rngs::OsRng, RngCore};
use rf_domain::CommandDescriptor;
use rf_plugins::{AppError, CommandContext, CommandError, CommandResult, FoundryCommand};
use std::fs;
use std::io::Write;
use std::path::Path;
use tempfile::NamedTempFile;

/// Command to generate application key
pub struct KeyGenerateCommand {
    descriptor: CommandDescriptor,
}

impl KeyGenerateCommand {
    pub fn new() -> Self {
        Self {
            descriptor: CommandDescriptor::builder("key:generate", "key:generate")
                .summary("Generate a new application key")
                .description("Generate a new application key for the application. Use --force to overwrite existing key, --show to only display the generated key.")
                .build(),
        }
    }
}

impl Default for KeyGenerateCommand {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl FoundryCommand for KeyGenerateCommand {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: CommandContext) -> Result<CommandResult, CommandError> {
        let flags = || ctx.args.iter().take_while(|arg| *arg != "--");
        let force = ctx.options.force || flags().any(|arg| arg == "--force");
        let show = flags().any(|arg| arg == "--show");
        let dry_run = ctx.options.dry_run || flags().any(|arg| arg == "--dry-run");
        generate_in(Path::new("."), force, show, dry_run)
    }
}

/// Command to show current application key
pub struct KeyShowCommand {
    descriptor: CommandDescriptor,
}

impl KeyShowCommand {
    pub fn new() -> Self {
        Self {
            descriptor: CommandDescriptor::builder("key:show", "key:show")
                .summary("Display the current application key")
                .description("Show the current application key from environment variables.")
                .build(),
        }
    }
}

impl Default for KeyShowCommand {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl FoundryCommand for KeyShowCommand {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.descriptor
    }

    async fn execute(&self, _ctx: CommandContext) -> Result<CommandResult, CommandError> {
        // Try to get key from environment
        let key = std::env::var("APP_KEY").unwrap_or_default();

        if key.is_empty() {
            return Ok(CommandResult::failure(AppError::new(
                "APP_KEY_NOT_SET",
                "Application key is not set. Run 'key:generate' to generate a new key.",
            )));
        }

        Ok(CommandResult::success(format!(
            "Current application key: {}",
            key
        )))
    }
}

fn app_key(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let key = line.strip_prefix("export ").unwrap_or(line).trim_start();
    let (name, value) = key.split_once('=')?;
    (name.trim() == "APP_KEY").then(|| value.trim())
}

fn io_error(error: std::io::Error) -> CommandError {
    CommandError::Message(format!("Cannot update application key file: {error}"))
}

/// Keep secret material out of normal command results. Only the explicit
/// display mode returns a value. Prepare the complete replacement in the same
/// directory before publishing it, so a partial write leaves the old file intact.
fn generate_in(
    dir: &Path,
    force: bool,
    show: bool,
    dry_run: bool,
) -> Result<CommandResult, CommandError> {
    if dry_run {
        return Ok(CommandResult::skipped(
            "Dry run. No application key was generated.",
        ));
    }
    let mut key = [0_u8; 32];
    OsRng
        .try_fill_bytes(&mut key)
        .map_err(|_| CommandError::Message("Operating system randomness unavailable".into()))?;
    let encoded = format!("base64:{}", STANDARD.encode(key));
    if show {
        return Ok(CommandResult::success(format!("Generated key: {encoded}")));
    }
    let path = dir.join(".env");
    let (contents, existing) = match fs::symlink_metadata(&path) {
        Ok(info) if !info.is_file() => {
            return Err(CommandError::Message(
                "The application environment must be a regular file".into(),
            ))
        }
        Ok(_) => (fs::read_to_string(&path).map_err(io_error)?, true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let example = match fs::read_to_string(dir.join(".env.example")) {
                Ok(template) => template,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(error) => return Err(io_error(error)),
            };
            (example, false)
        }
        Err(error) => return Err(io_error(error)),
    };
    let newline = if contents.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut output = String::new();
    let mut found = false;
    for line in contents.lines() {
        if let Some(value) = app_key(line) {
            if existing && !force && !matches!(value, "" | "\"\"" | "''") {
                return Ok(CommandResult::failure(AppError::new(
                    "APP_KEY_EXISTS",
                    "Application key already exists. Use --force to overwrite.",
                )));
            }
            if found {
                return Err(CommandError::Message(
                    "Duplicate APP_KEY assignments in environment file".into(),
                ));
            }
            found = true;
            output.push_str(&format!("APP_KEY={encoded}"));
        } else {
            output.push_str(line);
        }
        output.push_str(newline);
    }
    if !found {
        output.push_str(&format!("APP_KEY={encoded}{newline}"));
    }

    let mut staged = NamedTempFile::new_in(dir).map_err(io_error)?;
    staged.write_all(output.as_bytes()).map_err(io_error)?;
    staged.as_file().sync_all().map_err(io_error)?;
    if existing {
        staged
            .persist(&path)
            .map_err(|error| io_error(error.error))?;
    } else {
        staged
            .persist_noclobber(&path)
            .map_err(|error| io_error(error.error))?;
    }
    Ok(CommandResult::success("Application key set successfully."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_a_private_key_and_keeps_it_out_of_the_response() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        fs::write(
            dir.path().join(".env.example"),
            "# APP_KEY=comment\r\nOTHER=abc\r\nAPP_KEY=\r\n",
        )
        .unwrap();
        let result = generate_in(dir.path(), false, false, false).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# APP_KEY=comment\r\nOTHER=abc\r\nAPP_KEY=base64:"));
        let key = text.lines().find_map(app_key).unwrap();
        assert_eq!(
            STANDARD
                .decode(key.strip_prefix("base64:").unwrap())
                .unwrap()
                .len(),
            32
        );
        assert!(!serde_json::to_string(&result).unwrap().contains(key));
        let denied = generate_in(dir.path(), false, false, false).unwrap();
        assert_eq!(denied.error.unwrap().code, "APP_KEY_EXISTS");
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        generate_in(dir.path(), true, false, false).unwrap();
        assert_ne!(fs::read_to_string(&path).unwrap(), text);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[test]
    fn explicit_display_and_dry_run_leave_the_directory_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let preview = generate_in(dir.path(), false, true, false).unwrap();
        assert!(preview.message.unwrap().contains("base64:"));
        let dry_run = generate_in(dir.path(), true, true, true).unwrap();
        assert!(!dry_run.message.unwrap().contains("base64:"));
        assert!(!dir.path().join(".env").exists());
    }

    #[test]
    fn protects_existing_quoted_keys_and_reports_ambiguous_assignments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        let content = "export APP_KEY = 'previous'\nAPP_KEY=\n";
        fs::write(&path, content).unwrap();
        assert!(generate_in(dir.path(), false, false, false)
            .unwrap()
            .error
            .is_some());
        assert!(generate_in(dir.path(), true, false, false).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }
}
