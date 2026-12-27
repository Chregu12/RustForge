//! Project-local tools and editor setup for RustForge coding assistants.
//!
//! Boost tools are local by default. The caller supplies a trusted project
//! root, explicit application metadata, and opt-in write permissions.

use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use serde_json::{json, Value};
use uuid::Uuid;

use crate::{McpConfig, McpError, McpResult, McpServer, ToolBuilder};

const MAX_DOC_BYTES: usize = 256 * 1024;
const MAX_DOC_FILES: usize = 256;
const MAX_DOC_ENTRIES: usize = 4096;
const MAX_RULE_BYTES: usize = 32 * 1024;
const SERVER_NAME: &str = "rustforge-boost";

/// Supported editor-specific MCP configuration formats.
#[derive(Debug, Clone, Copy)]
pub enum Editor {
    ClaudeCode,
    VsCode,
    Cursor,
    Codex,
    Junie,
}

enum EditorConfig {
    Json(PathBuf, &'static str),
    Toml(PathBuf),
}

impl Editor {
    fn config(self, project: &Path) -> McpResult<EditorConfig> {
        let config = match self {
            Self::ClaudeCode => EditorConfig::Json(project.join(".mcp.json"), "mcpServers"),
            Self::VsCode => EditorConfig::Json(
                ensure_subdirectory(project, ".vscode")?.join("mcp.json"),
                "servers",
            ),
            Self::Cursor => EditorConfig::Json(
                ensure_subdirectory(project, ".cursor")?.join("mcp.json"),
                "mcpServers",
            ),
            Self::Codex => {
                EditorConfig::Toml(ensure_subdirectory(project, ".codex")?.join("config.toml"))
            }
            Self::Junie => {
                let junie = ensure_subdirectory(project, ".junie")?;
                EditorConfig::Json(
                    ensure_subdirectory(&junie, "mcp")?.join("mcp.json"),
                    "mcpServers",
                )
            }
        };
        Ok(config)
    }

    fn guideline(self, project: &Path) -> McpResult<PathBuf> {
        Ok(match self {
            Self::ClaudeCode => project.join("CLAUDE.md"),
            Self::Cursor | Self::Codex => project.join("AGENTS.md"),
            Self::VsCode => {
                ensure_subdirectory(project, ".github")?.join("copilot-instructions.md")
            }
            Self::Junie => ensure_subdirectory(project, ".junie")?.join("guidelines.md"),
        })
    }
}

pub struct Boost {
    project: Arc<PathBuf>,
    application_url: Option<reqwest::Url>,
    write_rules: bool,
    search_docs: bool,
    routes: Option<Arc<Vec<RouteMetadata>>>,
}

impl Boost {
    pub fn open(project: impl AsRef<Path>) -> McpResult<Self> {
        let project = project.as_ref().canonicalize()?;
        let manifest = project.join("Cargo.toml");
        if !regular(&manifest)? {
            return Err(McpError::InvalidInput(
                "a Rust project Cargo.toml is required".into(),
            ));
        }
        Ok(Self {
            project: Arc::new(project),
            application_url: None,
            write_rules: false,
            search_docs: false,
            routes: None,
        })
    }

    pub fn application_url(mut self, url: &str) -> McpResult<Self> {
        let parsed = reqwest::Url::parse(url)
            .map_err(|_| McpError::InvalidInput("invalid application URL".into()))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(McpError::InvalidInput("invalid application URL".into()));
        }
        self.application_url = Some(parsed);
        Ok(self)
    }

    pub fn allow_rule_writes(mut self, permit: bool) -> Self {
        self.write_rules = permit;
        self
    }

    pub fn allow_document_search(mut self, permit: bool) -> Self {
        self.search_docs = permit;
        self
    }

    /// Publish a local application-supplied JSON route inventory.
    /// Only method, route template and optional internal name enter the catalog.
    pub fn route_inventory(mut self, path: impl AsRef<Path>) -> McpResult<Self> {
        let path = self.project.join(path);
        let bytes = read_optional(&path, MAX_DOC_BYTES)?
            .ok_or_else(|| McpError::InvalidInput("route inventory file is unavailable".into()))?;
        let routes: Vec<RouteMetadata> = serde_json::from_slice(&bytes)
            .map_err(|_| McpError::InvalidInput("invalid route inventory JSON".into()))?;
        if routes.len() > 256 || routes.iter().any(|route| !route.valid()) {
            return Err(McpError::InvalidInput(
                "invalid or oversized route inventory".into(),
            ));
        }
        self.routes = Some(Arc::new(routes));
        Ok(self)
    }

    /// Merge the server entry into the selected editor's project configuration
    /// and install RustForge guidance. Paths and commands remain local.
    pub fn install(&self, editor: Editor, command: &Path) -> McpResult<PathBuf> {
        self.install_with_args(editor, command, &[])
    }

    /// Install editor configuration with explicitly selected local diagnostics.
    pub fn install_with_args(
        &self,
        editor: Editor,
        command: &Path,
        diagnostics: &[String],
    ) -> McpResult<PathBuf> {
        let command = command
            .to_str()
            .ok_or_else(|| McpError::InvalidInput("editor command needs a Unicode path".into()))?;
        let project = self.project.to_str().ok_or_else(|| {
            McpError::InvalidInput("editor setup needs a Unicode project path".into())
        })?;
        let mut args = vec!["serve", "--project", project];
        if self.write_rules {
            args.push("--allow-rule-writes");
        }
        if let Some(url) = &self.application_url {
            args.extend(["--app-url", url.as_str()]);
        }
        if self.search_docs {
            args.push("--allow-doc-search");
        }
        args.extend(diagnostics.iter().map(String::as_str));
        self.configure(editor, command, Some(&args))
    }

    /// Update the executable and managed guidance while preserving editor arguments.
    pub fn upgrade(&self, editor: Editor, command: &Path) -> McpResult<PathBuf> {
        let command = command
            .to_str()
            .ok_or_else(|| McpError::InvalidInput("editor command needs a Unicode path".into()))?;
        self.configure(editor, command, None)
    }

    fn configure(
        &self,
        editor: Editor,
        command: &str,
        install: Option<&[&str]>,
    ) -> McpResult<PathBuf> {
        let (target, bytes) = match editor.config(&self.project)? {
            EditorConfig::Json(path, field) => {
                let bytes = json_configuration(&path, field, command, install)?;
                (path, bytes)
            }
            EditorConfig::Toml(path) => {
                let bytes = toml_configuration(&path, command, install)?;
                (path, bytes)
            }
        };
        let guideline = editor.guideline(&self.project)?;
        let prior = read_optional(&guideline, MAX_DOC_BYTES)?.unwrap_or_default();
        let guide = managed_guideline(
            std::str::from_utf8(&prior)
                .map_err(|_| McpError::InvalidInput("editor guidance must be UTF-8".into()))?,
        )?;
        if bytes.len() > MAX_DOC_BYTES || guide.len() > MAX_DOC_BYTES {
            return Err(invalid_configuration("generated file exceeds size limit"));
        }
        write_if_changed(&target, &bytes)?;
        write_if_changed(&guideline, guide.as_bytes())?;
        self.refresh_guidelines()?;
        Ok(target)
    }

    fn refresh_guidelines(&self) -> McpResult<()> {
        let rules = ensure_subdirectory(&self.project, ".ai")?;
        let guidelines = ensure_subdirectory(&rules, "guidelines")?.join("rustforge.md");
        match read_optional(&guidelines, MAX_DOC_BYTES)? {
            None => {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(guidelines)?;
                file.write_all(GUIDELINES.as_bytes())?;
            }
            Some(bytes) if bytes == LEGACY_GUIDELINES.as_bytes() => {
                atomic_write(&guidelines, GUIDELINES.as_bytes())?;
            }
            Some(_) => {}
        }
        Ok(())
    }

    /// Construct a dedicated MCP server for an editor. Applications may add
    /// their own tools using `server.tools().register(...)`.
    pub fn server(&self) -> McpResult<McpServer> {
        let server = McpServer::isolated(McpConfig::new(SERVER_NAME));
        self.install_tools(&server)?;
        Ok(server)
    }

    fn install_tools(&self, server: &McpServer) -> McpResult<()> {
        let name = self
            .project
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("rust-project")
            .to_owned();
        let docs_root = self.project.join("docs");
        let readme = self.project.join("README.md");
        let has_docs = real_directory(&docs_root)?;
        let metadata = Arc::new(application_info(&self.project, &name, has_docs)?);
        server.tools().register(
            ToolBuilder::new("application_info", move |_| {
                let metadata = metadata.clone();
                Box::pin(async move { Ok(metadata.as_ref().clone()) })
            })
            .description("Inspect allowlisted metadata of the local Rust project")
            .build(),
        );
        if let Some(routes) = &self.routes {
            let routes = routes.clone();
            server.tools().register(ToolBuilder::new("list_routes", move |args| {
                let routes = routes.clone();
                Box::pin(async move {
                    let method = args["method"].as_str();
                    if method.is_some_and(|method| !http_method(method)) {
                        return Err(McpError::InvalidInput("invalid route method".into()));
                    }
                    Ok(json!({"routes": routes.iter().filter(|route| method.is_none_or(|method| route.method == method))
                        .collect::<Vec<_>>() }))
                })
            }).description("List route templates from the application-owned local inventory")
                .string_param("method", "Optional uppercase HTTP method", false).build());
        }

        if self.search_docs {
            let index_root = docs_root.clone();
            let index_readme = readme.clone();
            server.tools().register(
                ToolBuilder::new("documentation_index", move |_| {
                    let docs_root = index_root.clone();
                    let readme = index_readme.clone();
                    Box::pin(async move {
                        tokio::task::spawn_blocking(move || {
                            documentation_index(&docs_root, &readme)
                        })
                        .await
                        .map_err(|_| McpError::Internal("documentation index task failed".into()))?
                    })
                })
                .description("List titles and project-relative paths for the local documentation")
                .build(),
            );
            server.tools().register(
                ToolBuilder::new("search_docs", move |arguments| {
                    let docs_root = docs_root.clone();
                    let readme = readme.clone();
                    Box::pin(async move {
                        let query = arguments["query"]
                            .as_str()
                            .unwrap_or_default()
                            .trim()
                            .to_owned();
                        if query.is_empty() || query.len() > 256 {
                            return Err(McpError::InvalidInput(
                                "documentation query must contain 1 to 256 bytes".into(),
                            ));
                        }
                        tokio::task::spawn_blocking(move || {
                            search_docs(&docs_root, &readme, &query)
                        })
                        .await
                        .map_err(|_| {
                            McpError::Internal("documentation search task failed".into())
                        })?
                    })
                })
                .description("Search local Markdown documentation by keyword")
                .string_param(
                    "query",
                    "Words to match against the local documentation",
                    true,
                )
                .build(),
            );
        }
        if let Some(base) = &self.application_url {
            let base = base.clone();
            server.tools().register(
                ToolBuilder::new("get_absolute_url", move |args| {
                    let base = base.clone();
                    Box::pin(async move {
                        let path = args["path"].as_str().unwrap_or_default();
                        let url = base
                            .join(path)
                            .map_err(|_| McpError::InvalidInput("invalid relative URL".into()))?;
                        if path.starts_with("//")
                            || path.contains('\\')
                            || reqwest::Url::parse(path).is_ok()
                            || url.origin() != base.origin()
                        {
                            return Err(McpError::InvalidInput(
                                "relative application URL required".into(),
                            ));
                        }
                        Ok(json!({"url":url.as_str()}))
                    })
                })
                .description("Resolve a path on the configured application origin")
                .string_param("path", "Relative application path", true)
                .build(),
            );
        }

        let project = self.project.clone();
        server.resources().register(
            crate::ResourceBuilder::new("rustforge://guidelines")
                .name("RustForge guidelines")
                .mime_type("text/markdown")
                .handler(move |uri| {
                    let project = project.clone();
                    async move {
                        let ai = project.join(".ai");
                        let guidelines = ai.join("guidelines");
                        let bytes = if real_directory(&ai)? && real_directory(&guidelines)? {
                            read_optional(&guidelines.join("rustforge.md"), MAX_DOC_BYTES)?
                        } else {
                            None
                        };
                        let text = bytes
                            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                            .unwrap_or_else(|| GUIDELINES.to_owned());
                        Ok(crate::ResourceContent::markdown(uri, text))
                    }
                })
                .build()?,
        );
        let rules = self.project.clone();
        server.resources().register(
            crate::ResourceBuilder::new("rustforge://rules/{name}")
                .name("Project rules")
                .mime_type("text/markdown")
                .handler(move |uri| {
                    let rules = rules.clone();
                    async move {
                        let name = uri.strip_prefix("rustforge://rules/").unwrap_or_default();
                        if !valid_name(name) {
                            return Err(McpError::InvalidInput("invalid rule name".into()));
                        }
                        let ai = rules.join(".ai");
                        let directory = ai.join("rules");
                        if !real_directory(&ai)? || !real_directory(&directory)? {
                            return Err(McpError::ResourceNotFound(uri));
                        }
                        let path = directory.join(format!("{name}.md"));
                        let limit = if name.eq_ignore_ascii_case("index") {
                            MAX_DOC_BYTES
                        } else {
                            MAX_RULE_BYTES + 256
                        };
                        let bytes = read_optional(&path, limit)?
                            .ok_or_else(|| McpError::ResourceNotFound(uri.clone()))?;
                        Ok(crate::ResourceContent::markdown(
                            uri,
                            String::from_utf8_lossy(&bytes).into_owned(),
                        ))
                    }
                })
                .build()?,
        );
        if self.write_rules {
            let project = self.project.clone();
            let serialized = Arc::new(tokio::sync::Mutex::new(()));
            server.tools().register(
                ToolBuilder::new("record_rule", move |arguments| {
                    let project = project.clone();
                    let serialized = serialized.clone();
                    Box::pin(async move {
                        let _guard = serialized.lock().await;
                        let name = arguments["name"].as_str().unwrap_or_default();
                        let body = arguments["markdown"].as_str().unwrap_or_default();
                        let glob = arguments["glob"].as_str();
                        if name.eq_ignore_ascii_case("index")
                            || !valid_name(name)
                            || glob.is_some_and(|glob| !valid_rule_glob(glob))
                            || body.trim().is_empty()
                            || body.len() > MAX_RULE_BYTES
                        {
                            return Err(McpError::InvalidInput(
                                "invalid rule name or Markdown body".into(),
                            ));
                        }
                        let ai = ensure_subdirectory(&project, ".ai")?;
                        let rules = ensure_subdirectory(&ai, "rules")?;
                        let target = rules.join(format!("{name}.md"));
                        let contents = match glob {
                            Some(glob) => format!("---\npaths:\n  - {glob}\n---\n{body}"),
                            None => body.to_owned(),
                        };
                        match read_optional(&target, MAX_RULE_BYTES + 256)? {
                            Some(existing) if existing == contents.as_bytes() => {}
                            Some(_) => {
                                return Err(McpError::InvalidInput(
                                    "project rule already exists".into(),
                                ))
                            }
                            None => {
                                let mut file = OpenOptions::new()
                                    .create_new(true)
                                    .write(true)
                                    .open(target)?;
                                file.write_all(contents.as_bytes())?;
                                file.sync_all()?;
                            }
                        }
                        refresh_rule_index(&rules)?;
                        Ok(json!({"path":format!(".ai/rules/{name}.md")}))
                    })
                })
                .description("Create a new durable project rule")
                .string_param("name", "Safe relative rule identifier", true)
                .string_param("markdown", "Guidance to record", true)
                .string_param("glob", "Optional project-relative path glob", false)
                .build(),
            );
        }
        Ok(())
    }
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct RouteMetadata {
    method: String,
    path: String,
    name: Option<String>,
}

impl RouteMetadata {
    fn valid(&self) -> bool {
        http_method(&self.method)
            && self.path.starts_with('/')
            && !self.path.starts_with("//")
            && self.path.len() <= 160
            && self
                .path
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/-_{}:.*".contains(&byte))
            && self.name.as_ref().is_none_or(|name| {
                name.len() <= 80
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-:".contains(&byte))
            })
    }
}

fn http_method(method: &str) -> bool {
    matches!(
        method,
        "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS"
    )
}

fn application_info(project: &Path, name: &str, has_docs: bool) -> McpResult<Value> {
    // A virtual Cargo workspace can have no package table.
    let bytes = read_optional(&project.join("Cargo.toml"), MAX_DOC_BYTES)?
        .ok_or_else(|| McpError::InvalidInput("project manifest unavailable".into()))?;
    let document = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|manifest| manifest.parse::<toml_edit::DocumentMut>().ok())
        .ok_or_else(|| McpError::InvalidInput("invalid Cargo manifest".into()))?;
    let package = document
        .get("package")
        .and_then(|item| item.as_table_like());
    let field = |key| {
        package
            .and_then(|package| package.get(key))
            .and_then(|value| value.as_str())
            .filter(|value| value.len() <= 128 && !value.chars().any(char::is_control))
    };
    Ok(json!({
        "project":field("name").unwrap_or(name),
        "language":"Rust",
        "manifest":"Cargo.toml",
        "version":field("version"),
        "edition":field("edition"),
        "rust_version":field("rust-version"),
        "workspace":document.get("workspace").is_some(),
        "local_documentation":has_docs,
        "recommended_checks":["cargo check --locked", "cargo test --locked"],
    }))
}

fn json_configuration(
    path: &Path,
    field: &str,
    command: &str,
    install: Option<&[&str]>,
) -> McpResult<Vec<u8>> {
    let mut document = match read_optional(path, MAX_DOC_BYTES)? {
        Some(bytes) => serde_json::from_slice::<Value>(&bytes)?,
        None if install.is_some() => json!({}),
        None => return Err(not_installed()),
    };
    let root = document
        .as_object_mut()
        .ok_or_else(|| invalid_configuration("root"))?;
    let servers = root
        .entry(field)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| invalid_configuration("server list"))?;
    if install.is_none() && !servers.contains_key(SERVER_NAME) {
        return Err(not_installed());
    }
    let entry = servers
        .entry(SERVER_NAME)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| invalid_configuration("managed server"))?;
    entry.insert("command".into(), json!(command));
    if let Some(args) = install {
        entry.insert("args".into(), json!(args));
        if field == "servers" || entry.contains_key("type") {
            entry.insert("type".into(), json!("stdio"));
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&document)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn toml_configuration(path: &Path, command: &str, install: Option<&[&str]>) -> McpResult<Vec<u8>> {
    use toml_edit::{value, Array, DocumentMut, Item, Table, TableLike};

    fn table<'a>(parent: &'a mut dyn TableLike, key: &str) -> McpResult<&'a mut dyn TableLike> {
        if !parent.contains_key(key) {
            parent.insert(key, Item::Table(Table::new()));
        }
        parent
            .get_mut(key)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| invalid_configuration(key))
    }

    let mut document = match read_optional(path, MAX_DOC_BYTES)? {
        Some(bytes) => std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| text.parse::<DocumentMut>().ok())
            .ok_or_else(|| invalid_configuration("Codex TOML"))?,
        None if install.is_some() => DocumentMut::new(),
        None => return Err(not_installed()),
    };
    let servers = table(document.as_table_mut(), "mcp_servers")?;
    if install.is_none() && !servers.contains_key(SERVER_NAME) {
        return Err(not_installed());
    }
    let entry = table(servers, SERVER_NAME)?;
    if entry.get("command").and_then(Item::as_str) != Some(command) {
        entry.insert("command", value(command));
    }
    if let Some(args) = install {
        // Inline TOML tables cannot contain nested tables. Array and scalar
        // values work for both standard and inline server configurations.
        let args_match = entry
            .get("args")
            .and_then(Item::as_array)
            .is_some_and(|old| {
                old.len() == args.len()
                    && old
                        .iter()
                        .zip(args)
                        .all(|(value, arg)| value.as_str() == Some(arg))
            });
        if !args_match {
            let args: Array = args.iter().copied().collect();
            entry.insert("args", value(args));
        }
    }
    Ok(document.to_string().into_bytes())
}

fn not_installed() -> McpError {
    McpError::InvalidInput("Boost is not installed for this editor".into())
}

fn invalid_configuration(part: &str) -> McpError {
    McpError::InvalidInput(format!("invalid editor configuration {part}"))
}

fn managed_guideline(prior: &str) -> McpResult<String> {
    managed_block(prior, GUIDE_START, GUIDE_END, GUIDELINES)
}

fn managed_block(prior: &str, opening: &str, closing: &str, contents: &str) -> McpResult<String> {
    let block = format!("{opening}\n{contents}{closing}");
    let starts: Vec<_> = prior.match_indices(opening).collect();
    let ends: Vec<_> = prior.match_indices(closing).collect();
    match (starts.as_slice(), ends.as_slice()) {
        ([], []) if prior.is_empty() => Ok(format!("{block}\n")),
        ([], []) => Ok(format!(
            "{prior}{}\n{block}\n",
            if prior.ends_with('\n') { "" } else { "\n" }
        )),
        ([(start, _)], [(end, _)]) if start < end => Ok(format!(
            "{}{block}{}",
            &prior[..*start],
            &prior[end + closing.len()..]
        )),
        _ => Err(McpError::InvalidInput(
            "invalid managed Boost markers".into(),
        )),
    }
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> McpResult<()> {
    if read_optional(path, MAX_DOC_BYTES)?.as_deref() != Some(bytes) {
        atomic_write(path, bytes)?;
    }
    Ok(())
}

fn search_docs(docs: &Path, readme: &Path, query: &str) -> McpResult<Value> {
    let terms = query
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>();
    let files = documentation_files(docs, readme)?;
    let mut matches = Vec::new();
    for file in files {
        let Some(bytes) = read_optional(&file, MAX_DOC_BYTES)? else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for (index, line) in text.lines().enumerate() {
            let lowercase = line.to_lowercase();
            let score = terms
                .iter()
                .filter(|term| lowercase.contains(term.as_str()))
                .count();
            if score == 0 {
                continue;
            }
            let path = file
                .strip_prefix(readme.parent().unwrap_or(docs))
                .unwrap_or(&file);
            matches.push((
                score,
                json!({
                    "path":path.to_string_lossy(),
                    "line":index + 1,
                    "excerpt":line.trim().chars().take(320).collect::<String>(),
                }),
            ));
            if matches.len() > 40 {
                matches.sort_by_key(|entry| std::cmp::Reverse(entry.0));
                matches.truncate(20);
            }
        }
    }
    matches.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    Ok(json!({"matches":matches.into_iter().take(20).map(|(_, hit)| hit).collect::<Vec<_>>() }))
}

fn documentation_files(docs: &Path, readme: &Path) -> McpResult<Vec<PathBuf>> {
    let mut files = Vec::new();
    if regular(readme)? {
        files.push(readme.to_owned());
    }
    if real_directory(docs)? {
        let mut remaining = MAX_DOC_ENTRIES;
        collect_docs(docs, 0, &mut files, &mut remaining)?;
    }
    files.sort();
    Ok(files)
}

fn documentation_index(docs: &Path, readme: &Path) -> McpResult<Value> {
    let mut entries = Vec::new();
    for path in documentation_files(docs, readme)? {
        let Some(bytes) = read_optional(&path, MAX_DOC_BYTES)? else {
            continue;
        };
        let path = path
            .strip_prefix(readme.parent().unwrap_or(docs))
            .unwrap_or(&path);
        let text = String::from_utf8_lossy(&bytes);
        let title = text
            .lines()
            .take(50)
            .find_map(|line| line.strip_prefix("# "))
            .map(|title| {
                title
                    .chars()
                    .filter(|value| !value.is_control())
                    .take(120)
                    .collect::<String>()
            });
        entries.push(json!({"path":path.to_string_lossy(),"title":title}));
    }
    Ok(json!({"documents":entries}))
}

fn collect_docs(
    directory: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
    remaining: &mut usize,
) -> McpResult<()> {
    if depth > 4 || *remaining == 0 {
        return Ok(());
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)?.take(*remaining) {
        *remaining -= 1;
        entries.push(entry?);
    }
    entries.sort_unstable_by_key(|entry| entry.file_name());
    for entry in entries {
        if out.len() >= MAX_DOC_FILES {
            break;
        }
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let ty = entry.file_type()?;
        let path = entry.path();
        if ty.is_dir() {
            collect_docs(&path, depth + 1, out, remaining)?;
        } else if ty.is_file()
            && path.extension().is_some_and(|extension| extension == "md")
            && entry.metadata()?.len() <= MAX_DOC_BYTES as u64
        {
            out.push(path);
        }
    }
    Ok(())
}

fn valid_rule_glob(glob: &str) -> bool {
    !glob.is_empty()
        && glob.len() <= 160
        && !glob.starts_with('/')
        && !glob.split('/').any(|part| part == "..")
        && glob
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-*?".contains(&byte))
}

fn refresh_rule_index(rules: &Path) -> McpResult<()> {
    let mut managed = String::from("# Project rules\n\n| Applies to | Rule |\n| --- | --- |\n");
    let mut files = fs::read_dir(rules)?
        .take(MAX_DOC_FILES)
        .collect::<std::io::Result<Vec<_>>>()?;
    files.sort_unstable_by_key(|file| file.file_name());
    for file in files {
        let path = file.path();
        let Some(name) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.eq_ignore_ascii_case("index")
            || !valid_name(name)
            || path.extension().is_none_or(|ext| ext != "md")
        {
            continue;
        }
        let Some(bytes) = read_optional(&path, MAX_RULE_BYTES + 256)? else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let glob = text
            .strip_prefix("---\npaths:\n  - ")
            .and_then(|text| text.split_once("\n"))
            .map(|(glob, _)| glob)
            .filter(|glob| valid_rule_glob(glob))
            .unwrap_or("**");
        managed.push_str(&format!("| `{glob}` | [{name}]({name}.md) |\n"));
    }
    let index = rules.join("index.md");
    let bytes = read_optional(&index, MAX_DOC_BYTES)?.unwrap_or_default();
    let index_text = std::str::from_utf8(&bytes)
        .map_err(|_| McpError::InvalidInput("rule index must be UTF-8".into()))?;
    let updated = managed_block(
        index_text,
        "<!-- rustforge-rules:begin -->",
        "<!-- rustforge-rules:end -->",
        &managed,
    )?;
    write_if_changed(&index, updated.as_bytes())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

fn real_directory(path: &Path) -> McpResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.file_type().is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn regular(path: &Path) -> McpResult<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.file_type().is_file()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn ensure_subdirectory(parent: &Path, name: &str) -> McpResult<PathBuf> {
    let directory = parent.join(name);
    match fs::create_dir(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    if !real_directory(&directory)? {
        return Err(McpError::InvalidInput(
            "Boost directory must be a real project directory".into(),
        ));
    }
    Ok(directory)
}

fn read_optional(path: &Path, limit: usize) -> McpResult<Option<Vec<u8>>> {
    if !regular(path)? {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(McpError::InvalidInput(
            "Boost file exceeds configured size limit".into(),
        ));
    }
    Ok(Some(bytes))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> McpResult<()> {
    if fs::symlink_metadata(path).is_ok() && !regular(path)? {
        return Err(McpError::InvalidInput(
            "editor configuration must be a regular project file".into(),
        ));
    }
    let temp = path.with_file_name(format!(".rf-boost-{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    Ok(result?)
}

const GUIDE_START: &str = "<!-- rustforge-boost:begin -->";
const GUIDE_END: &str = "<!-- rustforge-boost:end -->";

const LEGACY_GUIDELINES: &str = "# RustForge development\n\n\
    - Inspect the relevant crate and existing extension points before changing an API.\n\
    - Use typed request inputs, parameterized SQL, and application authentication.\n\
    - Run scoped Cargo checks and tests for the crates you change.\n\
    - Use the project's `.ai/rules` resources for local conventions.\n";

const GUIDELINES: &str = "# RustForge development\n\n\
    - Inspect the crate and its extension points before changing an API.\n\
    - Use typed request inputs, parameterized SQL, and application authentication.\n\
    - Run scoped Cargo checks and tests for the crates you change.\n\
    - Read project conventions from the .ai/rules resources.\n\
    - Configure local diagnostic targets explicitly before exposing their metadata.\n";
