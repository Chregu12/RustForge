//! Named remote tasks. The agent selects all executable code from its own
//! configuration. The client can transmit only a task name and a confirmation.
use crate::{Envoy, EnvoyError, EnvoyResult, TaskResult, TemplateEngine};
use http_body_util::Full;
use hyper::{
    body::{Body, Bytes, Incoming},
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use rf_tls::rustls::{
    client::Resumption,
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    server::WebPkiClientVerifier,
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    convert::Infallible,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::Semaphore, task::JoinSet};
use tokio_rustls::TlsAcceptor;

const RUN_TIMEOUT: Duration = Duration::from_secs(900);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

fn config(error: impl std::fmt::Display) -> EnvoyError {
    EnvoyError::ConfigError(error.to_string())
}

fn connection(error: impl std::fmt::Display) -> EnvoyError {
    EnvoyError::ConnectionError(error.to_string())
}

fn certificates(path: &Path) -> EnvoyResult<Vec<CertificateDer<'static>>> {
    let chain = CertificateDer::pem_file_iter(path)
        .map_err(config)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(config)?;
    if chain.is_empty() {
        return Err(config("missing certificate"));
    }
    Ok(chain)
}

pub(crate) fn valid_name(name: &str) -> bool {
    (1..=100).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Endpoint {
    url: String,
    ca: PathBuf,
    certificate: PathBuf,
    key: PathBuf,
}

pub(crate) struct Target {
    origin: reqwest::Url,
    client: reqwest::Client,
}

impl Target {
    pub(crate) fn load(endpoint: Endpoint, base: &Path) -> EnvoyResult<Self> {
        let origin = reqwest::Url::parse(&endpoint.url).map_err(config)?;
        if origin.scheme() != "https"
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.host().is_none()
            || origin.query().is_some()
            || origin.fragment().is_some()
            || origin.path() != "/"
        {
            return Err(config("agent URL must be an HTTPS origin"));
        }
        let roots = rf_tls::roots_from_pem(&fs::read(base.join(endpoint.ca))?).map_err(config)?;
        let mut tls = rf_tls::client_config_builder(Default::default())
            .map_err(config)?
            .with_root_certificates(roots)
            .with_client_auth_cert(
                certificates(&base.join(endpoint.certificate))?,
                PrivateKeyDer::from_pem_file(base.join(endpoint.key)).map_err(config)?,
            )
            .map_err(config)?;
        tls.resumption = Resumption::disabled();
        let client = reqwest::Client::builder()
            .no_proxy()
            .https_only(true)
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(RUN_TIMEOUT + Duration::from_secs(30))
            .use_preconfigured_tls(tls)
            .build()
            .map_err(config)?;
        Ok(Self { origin, client })
    }

    pub(crate) async fn run(
        &self,
        name: &str,
        server: &str,
        confirmed: bool,
    ) -> EnvoyResult<TaskResult> {
        if !valid_name(name) {
            return Err(config("invalid task name"));
        }
        let now = Instant::now();
        let mut endpoint = self.origin.clone();
        endpoint.set_path(&format!("/v1/tasks/{name}"));
        let response = self
            .client
            .post(endpoint)
            .header("x-envoy-confirm", if confirmed { "yes" } else { "no" })
            .send()
            .await
            .map_err(connection)?;
        if response.status() != StatusCode::NO_CONTENT {
            return Err(EnvoyError::ExecutionError(format!(
                "remote agent returned {}",
                response.status()
            )));
        }
        let exit_code = response
            .headers()
            .get("x-envoy-exit")
            .and_then(|header| header.to_str().ok())
            .and_then(|s| s.parse::<i32>().ok())
            .ok_or_else(|| connection("missing task exit status"))?;
        Ok(TaskResult {
            task: name.to_owned(),
            server: server.to_owned(),
            success: exit_code == 0,
            exit_code,
            stdout: String::new(),
            stderr: String::new(),
            duration: now.elapsed(),
        })
    }
}

/// These paths are local to the host running the agent. The pinned client
/// must also pass normal chain, lifetime, usage and proof-of-possession checks.
pub struct Identity {
    pub ca: PathBuf,
    pub certificate: PathBuf,
    pub key: PathBuf,
    pub client_certificate: PathBuf,
}

struct LocalTask {
    script: String,
    confirm: bool,
}

struct Registry {
    shell: PathBuf,
    tasks: HashMap<String, LocalTask>,
    active: Semaphore,
}

/// A bounded HTTPS listener for a fixed set of operator-approved tasks.
pub struct Agent {
    tls: TlsAcceptor,
    client_pin: CertificateDer<'static>,
    registry: Arc<Registry>,
}

impl Agent {
    /// Load the TLS identity and pre-render all approved tasks before listening.
    pub fn new(envoy: &Envoy, identity: Identity, allow: &[String]) -> EnvoyResult<Self> {
        if allow.is_empty() || !envoy.before_hooks.is_empty() || !envoy.after_hooks.is_empty() {
            return Err(config(
                "agent requires explicit local tasks without implicit hooks",
            ));
        }
        let mut tasks = HashMap::new();
        let template = TemplateEngine::new(envoy.variables.clone());
        for name in allow {
            let task = envoy
                .tasks
                .get(name)
                .ok_or_else(|| EnvoyError::TaskNotFound(name.clone()))?;
            if !valid_name(name)
                || !task.servers.is_empty()
                || task.commands.is_empty()
                || envoy.stories.contains_key(name)
                || tasks.contains_key(name)
            {
                return Err(config("expected a unique, local, named agent task"));
            }
            let commands = task
                .commands
                .iter()
                .map(|cmd| template.render(cmd))
                .collect::<Result<Vec<_>, _>>()?;
            tasks.insert(
                name.clone(),
                LocalTask {
                    script: format!("set -e\n{}", commands.join("\n")),
                    confirm: task.confirm,
                },
            );
        }

        let shell = std::env::var_os("RF_ENVOY_BASH")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if cfg!(windows) {
                    PathBuf::from(r"C:\Program Files\Git\bin\bash.exe")
                } else {
                    PathBuf::from("/bin/bash")
                }
            });
        if !shell.is_absolute() || !shell.is_file() {
            return Err(config(
                "set RF_ENVOY_BASH to a trusted absolute path to Bash",
            ));
        }
        let roots = rf_tls::roots_from_pem(&fs::read(identity.ca)?).map_err(config)?;
        let client_pin = certificates(&identity.client_certificate)?.remove(0);
        let certs = certificates(&identity.certificate)?;
        if client_pin == certs[0] {
            return Err(config("agent and client require distinct identities"));
        }
        let verifier = WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::new(rf_tls::pure_crypto_provider(Default::default())),
        )
        .build()
        .map_err(config)?;
        let mut tls = rf_tls::server_config_builder(Default::default())
            .map_err(config)?
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                certs,
                PrivateKeyDer::from_pem_file(identity.key).map_err(config)?,
            )
            .map_err(config)?;
        rf_tls::disable_server_resumption(&mut tls);
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            tls: TlsAcceptor::from(Arc::new(tls)),
            client_pin,
            registry: Arc::new(Registry {
                shell: shell.canonicalize()?,
                tasks,
                active: Semaphore::new(1),
            }),
        })
    }

    /// Serve a private interface. The operator controls network access separately.
    pub async fn bind(self, address: SocketAddr) -> EnvoyResult<()> {
        self.serve(TcpListener::bind(address).await?).await
    }

    /// Serve on a pre-bound listener. Dropping this future closes the connections.
    pub async fn serve(self, listener: TcpListener) -> EnvoyResult<()> {
        let mut pending = JoinSet::new();
        loop {
            let (stream, _) = tokio::select! {
                item = listener.accept(), if pending.len() < 32 => item?,
                _ = pending.join_next(), if !pending.is_empty() => continue,
            };
            let acceptor = self.tls.clone();
            let pin = self.client_pin.clone();
            let registry = self.registry.clone();
            pending.spawn(async move {
                let Ok(Ok(stream)) =
                    tokio::time::timeout(CONNECT_TIMEOUT, acceptor.accept(stream)).await
                else {
                    return;
                };
                if stream
                    .get_ref()
                    .1
                    .peer_certificates()
                    .and_then(|c| c.first())
                    != Some(&pin)
                {
                    return;
                }
                let service = hyper::service::service_fn(move |req| {
                    let state = registry.clone();
                    async move { Ok::<_, Infallible>(state.handle(req).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .timer(TokioTimer::new())
                    .header_read_timeout(CONNECT_TIMEOUT)
                    .max_buf_size(16 * 1024)
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    }
}

impl Registry {
    async fn handle(&self, req: Request<Incoming>) -> Response<Full<Bytes>> {
        let fail = |status| {
            let mut response = Response::new(Full::default());
            *response.status_mut() = status;
            response
        };
        if req.method() != Method::POST
            || req.uri().query().is_some()
            || req.uri().authority().is_some()
            || !req.body().is_end_stream()
            || req.headers().contains_key("transfer-encoding")
        {
            return fail(StatusCode::BAD_REQUEST);
        }
        let Some(name) = req.uri().path().strip_prefix("/v1/tasks/") else {
            return fail(StatusCode::NOT_FOUND);
        };
        let Some(task) = self.tasks.get(name) else {
            return fail(StatusCode::NOT_FOUND);
        };
        if task.confirm
            && req
                .headers()
                .get("x-envoy-confirm")
                .is_none_or(|h| h != "yes")
        {
            return fail(StatusCode::PRECONDITION_REQUIRED);
        }
        let Ok(_permission) = self.active.try_acquire() else {
            return fail(StatusCode::CONFLICT);
        };
        // No task output, client headers, URL or caller-controlled arguments
        // cross this boundary. The task receives only its local project environment.
        let result = rf_core::process::Process::new(&self.shell)
            .env_remove("BASH_ENV")
            .env_remove("ENV")
            .arg("--noprofile")
            .arg("--norc")
            .arg("-c")
            .arg(&task.script)
            .arg("envoy")
            .managed_tree()
            .timeout(RUN_TIMEOUT)
            .output_limit(0)
            .run()
            .await;
        match result {
            Ok(output) => {
                let exit = output.exit_code().unwrap_or(-1);
                tracing::info!(task = name, exit, "deployment task exited");
                let mut response = fail(StatusCode::NO_CONTENT);
                response.headers_mut().insert("x-envoy-exit", exit.into());
                response
            }
            Err(rf_core::process::ProcessError::TimedOut(_)) => fail(StatusCode::GATEWAY_TIMEOUT),
            Err(_) => fail(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }
}
