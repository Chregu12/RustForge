//! Application-owned modules. Installing files does not run package commands.
//! A program explicitly mounts its trusted modules when building a Runtime.
use crate::{
    manifest::{contents, invalid},
    AssetType, Package, PackageError, PackageResult, PublishPlan,
};
use axum::Router;
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, RwLock},
};
use tera::{Context, Tera};
use tokio::sync::Mutex;

type Output = Pin<Box<dyn Future<Output = anyhow::Result<Value>> + Send>>;
type Handler = Arc<dyn Fn(Vec<String>) -> Output + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PackageEvent {
    Optimize,
    Clear,
    Reload,
}

pub struct Module {
    package: Package,
    routes: Router,
    commands: BTreeMap<String, Handler>,
    hooks: BTreeMap<PackageEvent, Vec<Handler>>,
    about: BTreeMap<String, String>,
}
impl Module {
    pub fn new(package: Package) -> Self {
        Self {
            package,
            routes: Router::new(),
            commands: Default::default(),
            hooks: Default::default(),
            about: Default::default(),
        }
    }
    pub fn routes(mut self, router: Router) -> Self {
        self.routes = self.routes.merge(router);
        self
    }
    pub fn about(mut self, label: impl Into<String>, value: impl Into<String>) -> Self {
        self.about.insert(label.into(), value.into());
        self
    }
    /// Commands are addressed as `package-name:command`. Arguments are passed
    /// directly as data and are never expanded by a shell.
    pub fn command<F, Fut>(mut self, name: &str, run: F) -> PackageResult<Self>
    where
        F: Fn(Vec<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<Value>> + Send + 'static,
    {
        Package::validate_name(name)?;
        if self.commands.contains_key(name) {
            return Err(invalid("duplicate package command"));
        }
        self.commands
            .insert(name.into(), Arc::new(move |args| Box::pin(run(args))));
        Ok(self)
    }
    pub fn on<F, Fut>(mut self, event: PackageEvent, run: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        self.hooks
            .entry(event)
            .or_default()
            .push(Arc::new(move |_| {
                let task = run();
                Box::pin(async move {
                    task.await?;
                    Ok(Value::Null)
                })
            }));
        self
    }
}

struct Snapshot {
    config: BTreeMap<String, Value>,
    views: Tera,
}
impl Snapshot {
    fn build(root: &Path, modules: &BTreeMap<String, Module>) -> PackageResult<Self> {
        let mut config = BTreeMap::new();
        let mut views = Tera::default();
        views.autoescape_on(vec![".html", ".htm", ".xml", ".tera"]);
        let mut templates = BTreeMap::new();
        for (name, module) in modules {
            let package = &module.package;
            for file in &package.configs {
                let filename = file
                    .file_name()
                    .and_then(|v| v.to_str())
                    .ok_or_else(|| invalid("expected a UTF-8 config filename"))?;
                let key = format!("{name}::{filename}");
                if config
                    .insert(key, package.config_values(root, filename)?)
                    .is_some()
                {
                    return Err(invalid("duplicate config key"));
                }
            }
            if !package.views.is_empty() {
                let prefix = Path::new("resources/views/vendor").join(name);
                let mut plan = PublishPlan::new(root, Default::default())?;
                plan.add(package, AssetType::Views)?;
                for entry in plan.entries() {
                    let resource = entry
                        .path
                        .strip_prefix(&prefix)
                        .map_err(|_| invalid("invalid view prefix"))?;
                    let key = format!("{name}::{}", resource.to_string_lossy().replace('\\', "/"));
                    let source = package.view_file(root, resource)?;
                    templates.insert(key, contents(&source)?);
                }
            }
        }
        views
            .add_raw_templates(templates)
            .map_err(|e| invalid(format!("invalid package templates: {e}")))?;
        Ok(Self { config, views })
    }
}

struct Registry {
    root: PathBuf,
    modules: BTreeMap<String, Module>,
    gate: Mutex<()>,
    snapshot: RwLock<Arc<Snapshot>>,
}

#[derive(Clone)]
pub struct Runtime(Arc<Registry>);
impl Runtime {
    pub fn new(
        root: impl AsRef<Path>,
        modules: impl IntoIterator<Item = Module>,
    ) -> PackageResult<Self> {
        let root = root.as_ref().canonicalize()?;
        if !root.is_dir() {
            return Err(invalid("package runtime needs an application directory"));
        }
        let mut loaded = BTreeMap::new();
        for module in modules {
            let name = module.package.name.clone();
            Package::validate_name(&name)?;
            if loaded.insert(name.clone(), module).is_some() {
                return Err(invalid(format!("duplicate module {name}")));
            }
        }
        let snapshot = RwLock::new(Arc::new(Snapshot::build(&root, &loaded)?));
        Ok(Self(Arc::new(Registry {
            root,
            modules: loaded,
            gate: Mutex::new(()),
            snapshot,
        })))
    }
    fn current(&self) -> PackageResult<Arc<Snapshot>> {
        self.0
            .snapshot
            .read()
            .map(|v| v.clone())
            .map_err(|_| invalid("cannot acquire resource snapshot"))
    }
    pub fn router(&self) -> Router {
        self.0
            .modules
            .values()
            .fold(Router::new(), |router, module| {
                router.merge(module.routes.clone())
            })
    }
    pub fn package(&self, name: &str) -> Option<&Package> {
        self.0.modules.get(name).map(|m| &m.package)
    }
    pub fn config(&self, key: &str) -> PackageResult<Value> {
        self.current()?
            .config
            .get(key)
            .cloned()
            .ok_or_else(|| PackageError::AssetNotFound(key.into()))
    }
    pub fn translations(&self, name: &str, locale: &str) -> PackageResult<Value> {
        self.package(name)
            .ok_or_else(|| PackageError::AssetNotFound(name.into()))?
            .translations(&self.0.root, locale)
    }
    /// Render an application-overridable template or component with its own data.
    pub fn render(&self, key: &str, data: impl Serialize) -> PackageResult<String> {
        let context =
            Context::from_serialize(data).map_err(|_| invalid("invalid template context"))?;
        self.current()?
            .views
            .render(key, &context)
            .map_err(|e| invalid(format!("package view {key}: {e}")))
    }
    pub fn about(&self) -> Value {
        Value::Array(
            self.0
                .modules
                .values()
                .map(|m| {
                    json!({
                        "name":m.package.name,"version":m.package.version,"details":m.about,
                        "commands":m.commands.keys().collect::<Vec<_>>(),
                    })
                })
                .collect(),
        )
    }
    pub fn commands(&self) -> Vec<String> {
        self.0
            .modules
            .iter()
            .flat_map(|(name, m)| m.commands.keys().map(move |cmd| format!("{name}:{cmd}")))
            .collect()
    }
    pub async fn run(&self, command: &str, args: Vec<String>) -> anyhow::Result<Value> {
        let handler = command
            .split_once(':')
            .and_then(|(name, cmd)| self.0.modules.get(name)?.commands.get(cmd))
            .ok_or_else(|| anyhow::anyhow!("unknown package command {command}"))?;
        handler(args).await
    }
    /// Run hooks in stable package order. A reload validates the replacements
    /// before invoking hooks. Readers keep the last good snapshot on failure.
    pub async fn dispatch(&self, event: PackageEvent) -> anyhow::Result<()> {
        let _exclusive = self.0.gate.lock().await;
        let pending = if event == PackageEvent::Reload {
            let registry = self.0.clone();
            Some(
                tokio::task::spawn_blocking(move || {
                    Snapshot::build(&registry.root, &registry.modules)
                })
                .await??,
            )
        } else {
            None
        };
        for module in self.0.modules.values() {
            if let Some(handlers) = module.hooks.get(&event) {
                for hook in handlers {
                    hook(vec![]).await?;
                }
            }
        }
        if let Some(next) = pending {
            *self
                .0
                .snapshot
                .write()
                .map_err(|_| invalid("cannot replace snapshot"))? = Arc::new(next);
        }
        Ok(())
    }
}
