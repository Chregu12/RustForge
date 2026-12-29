#[path = "agent_kit/configure.rs"]
mod configure;

#[path = "agent_kit/init.rs"]
mod init;

#[path = "agent_kit/schedules.rs"]
mod schedules;

#[path = "agent_kit/web.rs"]
mod web;

use std::{env, io::Write, net::SocketAddr, path::PathBuf, sync::Arc};

use rf_ai::{
    converse::{
        Converse, GitHub, LinkCard, Principal, ScheduledTurn, Slack, Teams, Telegram, WebChat,
    },
    mock::text_response,
    Agent, AiResult, AnthropicProvider, ChatProvider, ChatRequest, ChatResponse, ConversationStore,
    Conversations, GeminiProvider, OpenAiProvider, ThreadId,
};
use rf_mcp::{agent::AgentTools, McpClient};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::watch,
};

const USAGE: &str =
    "rf-agent-kit init DIRECTORY [--editor claude|vscode|cursor|codex|junie]\n\
    rf-agent-kit serve | serve-live | serve-review | serve-http | worker | chat [THREAD_ID] | doctor | setup CONNECTION PUBLIC_URL [--json]\n\
    rf-agent-kit schedule list | schedule tick | schedule run NAME INVOCATION_ID\n\
    Set RF_AGENT_PROVIDER=local for an offline agent or configure openai/anthropic.\n\
    Set RF_AGENT_WEB_TOKEN to enable the authenticated web chat.";

type KitResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::main]
async fn main() -> KitResult<()> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] | ["--help"] | ["-h"] => println!("{USAGE}"),
        ["init", directory] => init::run(directory.as_ref(), None).await?,
        ["init", directory, "--editor", editor] => {
            init::run(directory.as_ref(), Some(editor)).await?
        }
        ["setup", connection, url] => setup(connection, url, false)?,
        ["setup", connection, url, "--json"] => setup(connection, url, true)?,
        ["doctor"] => configure::doctor()?,
        ["schedule", "list"] => schedules::list()?,
        ["schedule", "tick"] => schedules::enqueue(None).await?,
        ["schedule", "run", name, invocation] => {
            schedules::enqueue(Some((name, invocation))).await?
        }
        ["serve"] => serve(true).await?,
        ["serve-http"] => serve(false).await?,
        ["serve-live"] => serve_live().await?,
        ["serve-review"] => serve_review().await?,
        ["worker"] => {
            let (service, _) = service().await?;
            service.run_until(shutdown_signal()).await?;
        }
        ["chat"] => chat(None).await?,
        ["chat", id] => chat(Some(id.parse()?)).await?,
        _ => return Err(invalid(USAGE).into()),
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct LocalAgent;

#[async_trait::async_trait]
impl ChatProvider for LocalAgent {
    async fn chat(&self, request: &ChatRequest) -> AiResult<ChatResponse> {
        let message = request
            .messages
            .last()
            .and_then(|message| message.content.first());
        let prompt = match message {
            Some(rf_ai::ContentBlock::Text { text }) => text.as_str(),
            _ => "",
        };
        let turns = request
            .messages
            .iter()
            .filter(|message| message.role == rf_ai::Role::User)
            .count();
        Ok(text_response(&format!("Local reply {turns}: {prompt}")))
    }
}

type ConfiguredAgent = Agent<Arc<dyn ChatProvider>>;

async fn base_provider() -> KitResult<(Arc<dyn ChatProvider>, String, String)> {
    let choice = env::var("RF_AGENT_PROVIDER").unwrap_or_else(|_| "local".to_owned());
    let base = env::var("RF_AGENT_BASE_URL").ok();
    if let Some(url) = &base {
        validate_provider_base(url)?;
    }
    let instructions = env::var("RF_AGENT_INSTRUCTIONS")
        .unwrap_or_else(|_| "You are a concise support assistant.".into());
    let (provider, default_model): (Arc<dyn ChatProvider>, &str) = match choice.as_str() {
        "local" => (Arc::new(LocalAgent), "local"),
        "openai" | "compatible" => {
            let api_key = if choice == "openai" {
                required("OPENAI_API_KEY")?
            } else {
                env::var("OPENAI_API_KEY").unwrap_or_default()
            };
            let mut provider = OpenAiProvider::try_new(api_key)?;
            if let Some(base) = base {
                provider = provider.with_base_url(base);
            } else if choice == "compatible" {
                return Err(
                    invalid("RF_AGENT_BASE_URL is required for a compatible provider").into(),
                );
            }
            (Arc::new(provider), "gpt-5-mini")
        }
        "gemini" => {
            let mut provider =
                GeminiProvider::try_new(required("GEMINI_API_KEY")?, "gemini-embedding-001")?;
            if env::var("RF_AGENT_GEMINI_STREAM_TOOL_ARGS").as_deref() == Ok("1") {
                provider = provider.with_streamed_tool_arguments(true);
            }
            if let Some(url) = base {
                provider = provider.with_base_url(url);
            }
            (Arc::new(provider), "gemini-2.5-flash")
        }
        "anthropic" => {
            let mut provider = AnthropicProvider::try_new(required("ANTHROPIC_API_KEY")?)?;
            if let Some(base) = base {
                provider = provider.with_base_url(base);
            }
            (Arc::new(provider), rf_ai::DEFAULT_MODEL)
        }
        _ => {
            return Err(invalid(
                "RF_AGENT_PROVIDER must be local, openai, compatible, gemini or anthropic",
            )
            .into())
        }
    };
    let model = env::var("RF_AGENT_MODEL").unwrap_or_else(|_| default_model.to_owned());
    Ok((provider, model, instructions))
}

async fn provider() -> KitResult<(ConfiguredAgent, String, String)> {
    let (provider, model, instructions) = base_provider().await?;
    let mut agent = Agent::new(provider).model(&model).system(&instructions);
    for source in configure::mcp_sources()? {
        let client = McpClient::connect(&source.url, source.token.as_deref()).await?;
        let names = source.tools.iter().map(String::as_str).collect::<Vec<_>>();
        let tools = AgentTools::discover(client, source.prefix, &names).await?;
        agent = tools.attach(agent);
    }
    Ok((agent, model, instructions))
}

fn database_path() -> PathBuf {
    env::var_os("RF_AGENT_DATABASE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("agent-kit.sqlite"))
}

async fn open_store() -> KitResult<ConversationStore> {
    Ok(ConversationStore::open(database_path()).await?)
}

async fn service() -> KitResult<(Arc<Converse>, bool)> {
    configured_service(Vec::new()).await
}

async fn configured_service(schedules: Vec<ScheduledTurn>) -> KitResult<(Arc<Converse>, bool)> {
    let (agent, model, instructions) = provider().await?;
    let provider: Arc<dyn ChatProvider> = Arc::new(agent);
    let mut service = Converse::new(open_store().await?).await?;
    let web = env::var("RF_AGENT_WEB_TOKEN").ok();
    let web_enabled = web.is_some();
    let mut connections = usize::from(web_enabled);
    let card = optional_group(configure::CARD_ENV)?
        .map(|[title, button, url]| LinkCard::new(&title, &button, &url))
        .transpose()?;
    if let Some(token) = web {
        let web = web_auth(token)?;
        service = service.register(
            "assistant",
            "web",
            provider.clone(),
            &model,
            &instructions,
            web,
        )?;
    }
    if let Some([team, secret, token]) = optional_group(configure::SLACK_ENV)? {
        let mut slack = Slack::new(&team, &secret, &token)?;
        if let Some(card) = card.clone() {
            slack = slack.with_card(card);
        }
        service = service.register(
            "assistant",
            "slack",
            provider.clone(),
            &model,
            &instructions,
            slack,
        )?;
        connections += 1;
    }
    if let Some([token, secret]) = optional_group(configure::TELEGRAM_ENV)? {
        let mut telegram = Telegram::new(&token, &secret)?;
        if let Some([mention, ids]) =
            optional_group(["RF_TELEGRAM_MENTION", "RF_TELEGRAM_GROUP_IDS"])?
        {
            let groups = ids
                .split(',')
                .map(|id| id.trim().parse::<i64>())
                .collect::<Result<Vec<_>, _>>()?;
            telegram = telegram.allow_groups(&mention, groups)?;
        }
        if let Some(card) = card.clone() {
            telegram = telegram.with_card(card);
        }
        service = service.register(
            "assistant",
            "telegram",
            provider.clone(),
            &model,
            &instructions,
            telegram,
        )?;
        connections += 1;
    }
    if let Some([repo, mention, secret, token]) = optional_group(configure::GITHUB_ENV)? {
        let github = GitHub::new(&repo, &mention, &secret, &token)?;
        service = service.register(
            "assistant",
            "github",
            provider.clone(),
            &model,
            &instructions,
            github,
        )?;
        connections += 1;
    }
    if let Some([app_id, secret, tenant, url]) = optional_group(configure::TEAMS_ENV)? {
        let mut teams = Teams::new(&app_id, &secret, &tenant, &url)?;
        if let Ok(chats) = env::var("RF_TEAMS_GROUP_IDS") {
            teams = teams.allow_groups(
                chats
                    .split(',')
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .collect(),
            );
        }
        if let Some(card) = card {
            teams = teams.with_card(card);
        }
        service = service.register("assistant", "teams", provider, &model, &instructions, teams)?;
        connections += 1;
    }
    if connections == 0 {
        return Err(
            invalid("configure at least one connection before starting the agent kit").into(),
        );
    }
    for turn in schedules {
        service = service.schedule(turn)?;
    }
    Ok((Arc::new(service), web_enabled))
}

async fn serve(with_worker: bool) -> KitResult<()> {
    let (service, web_enabled) = service().await?;
    let address = env::var("RF_AGENT_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8090".to_owned())
        .parse::<SocketAddr>()?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    let mut router = service.router().merge(configure::health_router(false));
    if web_enabled {
        router = router
            .merge(web::router(false))
            .merge(web::history_router(web_auth(required(
                "RF_AGENT_WEB_TOKEN",
            )?)?));
    }
    println!("Listening on {}", listener.local_addr()?);
    if !with_worker {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown_signal())
            .await?;
        return Ok(());
    }
    let (stop, worker_stop) = watch::channel(false);
    let server = axum::serve(listener, router).with_graceful_shutdown(async move {
        shutdown_signal().await;
        let _ = stop.send(true);
    });
    let worker = async {
        service
            .run_until(async {
                let mut worker_stop = worker_stop;
                let _ = worker_stop.wait_for(|stop| *stop).await;
            })
            .await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    };
    tokio::try_join!(
        async {
            server.await?;
            Ok(())
        },
        worker
    )?;
    Ok(())
}

fn web_auth(token: String) -> Result<WebChat, rf_ai::converse::AdapterError> {
    WebChat::bearer_token(token, Principal::new("starter-kit", "web-admin"))
}

async fn serve_review() -> KitResult<()> {
    let auth = web_auth(required("RF_AGENT_WEB_TOKEN")?)?;
    let sources = configure::mcp_review_sources()?;
    let (provider, model, instructions) = base_provider().await?;
    let mut conversations =
        Conversations::new(provider, open_store().await?, "starter-kit/review")?
            .model(&model)
            .system(&instructions);
    if !sources.is_empty() {
        let version = required("RF_AGENT_MCP_REVIEW_VERSION")?;
        for source in sources {
            let client = McpClient::connect(&source.url, source.token.as_deref()).await?;
            let names = source.tools.iter().map(String::as_str).collect::<Vec<_>>();
            conversations = AgentTools::discover(client, source.prefix, &names)
                .await?
                .attach_with_approval(conversations, &version)?;
        }
    }
    let router = web::review_router()
        .merge(configure::health_router(true))
        .nest("/review", auth.review_router(conversations));
    let address = env::var("RF_AGENT_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8090".to_owned())
        .parse::<SocketAddr>()?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    println!("Listening on {}", listener.local_addr()?);
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn serve_live() -> KitResult<()> {
    let token = required("RF_AGENT_WEB_TOKEN")?;
    let auth = web_auth(token)?;
    let (agent, model, instructions) = provider().await?;
    let conversations = Conversations::new(agent, open_store().await?, "starter-kit/live")?
        .model(model)
        .system(instructions);
    let router = web::router(true)
        .merge(configure::health_router(true))
        .nest("/live", auth.streaming_router(conversations));
    let address = env::var("RF_AGENT_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8090".to_owned())
        .parse::<SocketAddr>()?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    println!("Listening on {}", listener.local_addr()?);
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn chat(thread_id: Option<ThreadId>) -> KitResult<()> {
    let (provider, model, instructions) = provider().await?;
    let store = open_store().await?;
    let conversations = Conversations::new(provider, store, "converse/assistant/cli")?
        .model(model)
        .system(instructions);
    let user = conversations.for_user("local-admin")?;
    let thread = match thread_id {
        Some(id) => user.thread(id).await?,
        None => user.start().await?,
    };
    println!("Thread {}", thread.id);
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    while let Some(prompt) = input.next_line().await? {
        if prompt.trim().is_empty() {
            continue;
        }
        let turn = user.send(thread.id, prompt).await?;
        println!("{}", turn.response.text());
        std::io::stdout().flush()?;
    }
    Ok(())
}

fn validate_provider_base(url: &str) -> KitResult<()> {
    let parsed = reqwest::Url::parse(url).map_err(|_| invalid("invalid RF_AGENT_BASE_URL"))?;
    let loopback = parsed.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    });
    if parsed.host().is_none()
        || !(parsed.scheme() == "https" || parsed.scheme() == "http" && loopback)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(invalid("RF_AGENT_BASE_URL must be HTTPS or a loopback HTTP URL").into());
    }
    Ok(())
}

fn setup(connection: &str, public_url: &str, json: bool) -> KitResult<()> {
    let required = configure::connection_settings(connection)
        .ok_or_else(|| invalid("connection must be slack, telegram, github, teams or web"))?;
    let url = reqwest::Url::parse(public_url)
        .map_err(|_| invalid("public URL must be an HTTPS base URL"))?;
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid("public URL must be an HTTPS base URL").into());
    }
    let callback = format!(
        "{}/converse/assistant/{connection}",
        url.as_str().trim_end_matches('/')
    );
    if json {
        println!(
            "{}",
            serde_json::json!({
                "connection": connection, "callback_url": callback, "method": "POST",
                "required_environment": required,
            })
        );
    } else {
        println!("{callback}");
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message.into())
}

fn required(name: &str) -> Result<String, std::io::Error> {
    env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid(format!("{name} is required")))
}

fn optional_group<const N: usize>(names: [&str; N]) -> Result<Option<[String; N]>, std::io::Error> {
    if !names.iter().any(|name| env::var_os(name).is_some()) {
        return Ok(None);
    }
    let values = names
        .into_iter()
        .map(required)
        .collect::<Result<Vec<_>, _>>()?;
    values
        .try_into()
        .map(Some)
        .map_err(|_| invalid("incomplete connection settings"))
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        if let Ok(mut terminate) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
