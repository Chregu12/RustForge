use std::{env, path::PathBuf};

use rf_mcp::{
    boost::{Boost, Editor},
    McpError, McpResult,
};

const USAGE: &str = "rf-boost serve|doctor [--project DIR] [--app-url URL] [--allow-rule-writes] [--allow-doc-search] [--routes FILE]\n\
    rf-boost install|upgrade|update --editor claude|vscode|cursor|codex|junie [--project DIR] [--app-url URL] [--allow-rule-writes] [--allow-doc-search] [--routes FILE]
    Diagnostics feature flags: --sqlite FILE --tables LIST, --chrome-origin URL, --browser-log FILE, --app-log FILE";

#[tokio::main]
async fn main() -> McpResult<()> {
    let mut args = env::args_os().skip(1);
    let operation = args.next().and_then(|value| value.into_string().ok());
    if operation
        .as_deref()
        .is_none_or(|value| matches!(value, "-h" | "--help"))
    {
        println!("{USAGE}");
        return Ok(());
    }
    let mut project = PathBuf::from(".");
    let mut editor = None;
    let mut application = None;
    let mut allow_writes = false;
    let mut allow_docs = false;
    let mut routes = None;
    #[cfg(feature = "diagnostics")]
    let mut chrome: Option<String> = None;
    #[cfg(feature = "diagnostics")]
    let mut browser_log: Option<String> = None;
    #[cfg(feature = "diagnostics")]
    let mut app_log: Option<String> = None;
    #[cfg(feature = "diagnostics")]
    let mut sqlite: Option<String> = None;
    #[cfg(feature = "diagnostics")]
    let mut tables: Option<String> = None;
    while let Some(argument) = args.next() {
        match argument.to_str() {
            Some("--project") => {
                project = args
                    .next()
                    .map(PathBuf::from)
                    .ok_or_else(|| McpError::InvalidInput(USAGE.into()))?
            }
            Some("--app-url") => {
                application = Some(
                    args.next()
                        .and_then(|value| value.into_string().ok())
                        .ok_or_else(|| McpError::InvalidInput(USAGE.into()))?,
                )
            }
            Some("--editor") => {
                editor = match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
                    Some("claude") => Some(Editor::ClaudeCode),
                    Some("vscode") => Some(Editor::VsCode),
                    Some("cursor") => Some(Editor::Cursor),
                    Some("codex") => Some(Editor::Codex),
                    Some("junie") => Some(Editor::Junie),
                    _ => return Err(McpError::InvalidInput(USAGE.into())),
                }
            }
            #[cfg(feature = "diagnostics")]
            Some("--chrome-origin") => chrome = Some(argument_value(&mut args)?),
            #[cfg(feature = "diagnostics")]
            Some("--browser-log") => browser_log = Some(argument_value(&mut args)?),
            #[cfg(feature = "diagnostics")]
            Some("--app-log") => app_log = Some(argument_value(&mut args)?),
            Some("--routes") => routes = Some(argument_value(&mut args)?),
            #[cfg(feature = "diagnostics")]
            Some("--sqlite") => sqlite = Some(argument_value(&mut args)?),
            #[cfg(feature = "diagnostics")]
            Some("--tables") => tables = Some(argument_value(&mut args)?),
            Some("--allow-doc-search") => allow_docs = true,
            Some("--allow-rule-writes") => allow_writes = true,
            _ => return Err(McpError::InvalidInput(USAGE.into())),
        }
    }
    let mut boost = Boost::open(&project)?
        .allow_rule_writes(allow_writes)
        .allow_document_search(allow_docs);
    let explicit_options = application.is_some() || allow_writes || allow_docs || routes.is_some();
    if let Some(routes) = &routes {
        boost = boost.route_inventory(routes)?;
    }
    if let Some(application) = application {
        boost = boost.application_url(&application)?;
    }
    #[cfg(feature = "diagnostics")]
    if sqlite.is_some() != tables.is_some() {
        return Err(McpError::InvalidInput(
            "--sqlite and --tables must be specified together".into(),
        ));
    }
    #[cfg(feature = "diagnostics")]
    let diagnostics = {
        let mut diagnostics = rf_mcp::diagnostics::Diagnostics::default();
        if let Some((file, tables)) = sqlite.as_deref().zip(tables.as_deref()) {
            let tables = tables.split(',').map(str::trim).collect::<Vec<_>>();
            diagnostics = diagnostics.sqlite(project.join(file), &tables).await?;
        }
        if let Some(origin) = &chrome {
            diagnostics = diagnostics.browser(origin)?;
        }
        if let Some(path) = &browser_log {
            diagnostics = diagnostics.browser_log(project.join(path))?;
        }
        if let Some(path) = &app_log {
            diagnostics = diagnostics.application_log(project.join(path))?;
        }
        diagnostics
    };
    match (operation.as_deref(), editor) {
        (Some("serve" | "doctor"), None) => {
            let server = boost.server()?;
            #[cfg(feature = "diagnostics")]
            diagnostics.register(&server);
            if operation.as_deref() == Some("doctor") {
                let mut enabled = server
                    .tools()
                    .list()
                    .into_iter()
                    .map(|tool| tool.name)
                    .collect::<Vec<_>>();
                enabled.sort_unstable();
                println!(
                    "{}",
                    serde_json::json!({"status":"ready","transport":"stdio","tools":enabled})
                );
                Ok(())
            } else {
                server.run().await
            }
        }
        (Some("install" | "upgrade" | "update"), Some(editor)) => {
            #[cfg(feature = "diagnostics")]
            let mut options: Vec<String> = [
                ("--chrome-origin", chrome),
                ("--app-log", app_log),
                ("--browser-log", browser_log),
                ("--sqlite", sqlite),
                ("--tables", tables),
            ]
            .into_iter()
            .filter_map(|(flag, value)| value.map(|value| [flag.to_owned(), value]))
            .flatten()
            .collect();
            #[cfg(not(feature = "diagnostics"))]
            let mut options = Vec::new();
            if let Some(routes) = routes {
                options.extend(["--routes".into(), routes]);
            }
            let command = env::current_exe()?;
            let config = if matches!(operation.as_deref(), Some("upgrade" | "update"))
                && !explicit_options
                && options.is_empty()
            {
                boost.upgrade(editor, &command)?
            } else {
                boost.install_with_args(editor, &command, &options)?
            };
            println!("{}", config.display());
            Ok(())
        }
        _ => Err(McpError::InvalidInput(USAGE.into())),
    }
}

fn argument_value(args: &mut impl Iterator<Item = std::ffi::OsString>) -> McpResult<String> {
    args.next()
        .and_then(|value| value.into_string().ok())
        .ok_or_else(|| McpError::InvalidInput(USAGE.into()))
}
