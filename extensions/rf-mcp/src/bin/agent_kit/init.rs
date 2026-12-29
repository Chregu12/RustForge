use std::{env, fs, path::Path};

use rf_ai::{converse::Converse, ConversationStore};
use rf_mcp::boost::{Boost, Editor};

use super::{invalid, KitResult};

const README: &str =
    "# Agent Kit\n\nRun `rf-agent-kit chat` from this directory to try the offline agent.\n\n\
    The local SQLite database is ready. Export the settings you need from\n\
    `.env.example` into your environment before selecting an external provider\n\
    or enabling a connection. See `rf-agent-kit doctor` and\n\
    `rf-agent-kit setup CONNECTION PUBLIC_URL` for local checks and setup.\n";
const ENV_EXAMPLE: &str = "RF_AGENT_PROVIDER=local\nRF_AGENT_DATABASE=agent-kit.sqlite\n\
    # Set a private RF_AGENT_WEB_TOKEN to enable the web connection.\n";

pub(super) async fn run(directory: &Path, editor: Option<&str>) -> KitResult<()> {
    let boost = editor
        .map(|editor| -> KitResult<_> {
            let editor = match editor {
                "claude" => Editor::ClaudeCode,
                "vscode" => Editor::VsCode,
                "cursor" => Editor::Cursor,
                "codex" => Editor::Codex,
                "junie" => Editor::Junie,
                _ => return Err(invalid("unknown Boost editor").into()),
            };
            let command =
                env::current_exe()?.with_file_name(format!("rf-boost{}", env::consts::EXE_SUFFIX));
            if !command.is_file() {
                return Err(
                    invalid("install rf-boost beside rf-agent-kit to configure an editor").into(),
                );
            }
            Ok((editor, command))
        })
        .transpose()?;

    fs::create_dir(directory)?;
    let directory = directory.canonicalize()?;
    fs::write(directory.join("README.md"), README)?;
    fs::write(directory.join(".env.example"), ENV_EXAMPLE)?;
    fs::write(directory.join(".gitignore"), "/.env\n/agent-kit.sqlite*\n")?;
    fs::write(
        directory.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = []\n",
    )?;
    let store = ConversationStore::open(directory.join("agent-kit.sqlite")).await?;
    drop(Converse::new(store).await?);
    if let Some((editor, command)) = boost {
        Boost::open(&directory)?.install(editor, &command)?;
    }
    println!("{}", directory.display());
    Ok(())
}
