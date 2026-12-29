# rf-mcp

RustForge MCP servers expose tools, prompts, and resources over stdio or
stateless Streamable HTTP. Use `McpServer::isolated` to give each server its
own registries. Supply a host and port through `HttpOptions` and mount
`server.http_router(options)` on Axum. Browser origins are denied by default. Use `HttpOptions::authorized` to
authenticate the request and grant an explicit catalog on the server.
The standalone HTTP transport binds to loopback.

`McpClient` negotiates the protocol version, reads JSON or SSE replies,
preserves the server's session header, and follows tool catalog pagination.
Enable the `agent` feature for `AgentTools`. It discovers only explicitly
named tools for exposure to the model. Use `attach_with_approval` with
`rf_ai::Conversations` for tools that require human review.

For protected HTTP routes, return `Some(McpAccess::new(principal))` from your
application authenticator and add the permitted names with `allow_tool`,
`allow_prompt`, and `allow_resource`. Returning `None` rejects the request.
The granted catalog also governs invocation. Tool and resource handlers can
read `rf_mcp::current_principal()` and enforce application object-level
permissions. For resumable sessions, configure a stable tenant/account
identity in `resumable_sessions` or `durable_sessions` as well. A changed grant
invalidates the previous cursor, including an already completed response.
Increment the grant's `revision` when an entitlement changes inside the same
tool, prompt or resource name.

- [Laravel 13 MCP](https://laravel.com/docs/13.x/mcp)
- [MCP transport specification](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports)

## Boost

Install the project-local stdio tools and a managed guidance section for
the client you choose. Existing client settings and prose outside the
managed guidance section stay in place.

| Editor argument | Project configuration | Guideline file |
| --- | --- | --- |
| `claude` | `.mcp.json` | `CLAUDE.md` |
| `vscode` | `.vscode/mcp.json` | `.github/copilot-instructions.md` |
| `cursor` | `.cursor/mcp.json` | `AGENTS.md` |
| `codex` | `.codex/config.toml` | `AGENTS.md` |
| `junie` | `.junie/mcp/mcp.json` | `.junie/guidelines.md` |

```sh
cargo run --locked -p rf-mcp --bin rf-boost -- install --editor claude --project .
cargo run --locked -p rf-mcp --bin rf-boost -- update --editor claude --project .
cargo run --locked -p rf-mcp --bin rf-boost -- doctor --project .
```

Install and update merge the `rustforge-boost` entry into the selected project
configuration. Update without additional settings keeps the existing
arguments and refreshes the executable and managed guidance. Apply your
editor's project trust and MCP approval procedures before starting it.

The stdio server exposes application metadata and local guidance. With
`--allow-doc-search`, it exposes a bounded Markdown documentation index and
keyword search. Use `--routes FILE` to publish an explicit JSON array of
`{"method":"GET","path":"/reports/{id}","name":"reports.show"}` route templates
from the application. Add `--app-url https://app.example.test` for relative
URL resolution. The supplied base accepts only an HTTP(S) origin and optional
base path without credentials, query or fragment.

Enable `--allow-rule-writes` only for trusted local editor sessions. Use
`record_rule` to create a rule in `.ai/rules`, with an optional project-relative
path glob. Boost refreshes the managed index section and preserves existing
rules. Repeating a rule with the same name and contents is safe. Existing
approval flows for privileged tools still apply.

With the `diagnostics` feature, explicitly select the local sources:

| Source flags | Tools |
| --- | --- |
| `--sqlite FILE --tables orders,products` | Read-only connection alias, allowed SQLite schema and predefined `database_query` row-count reports capped at 10,000 rows |
| `--chrome-origin http://127.0.0.1:9222` | Browser version and aggregate target counts from an isolated Chrome session |
| `--browser-log FILE` | Severity counts from an exported browser JSONL log snapshot |
| `--app-log FILE` | Counts from recent application log entries and severity/ordinal of the last error in a bounded window |

Use the same flags with `install` to validate and carry those selections into
the editor. Relative diagnostic paths are resolved from `--project`.
The database report accepts a predefined report name and allowlisted
table. Browser URLs, log messages and database rows stay within their
configured sources. The `doctor` command validates configured sources and
prints the enabled tool names. The opt-in real Chrome test uses
`RF_MCP_TEST_CHROME_ORIGIN` and `--test diagnostics_http -- --include-ignored`.

[Laravel 13 Boost](https://laravel.com/docs/13.x/boost) ·
[Codex project MCP configuration](https://learn.chatgpt.com/docs/extend/mcp) ·
[Junie project MCP configuration](https://junie.jetbrains.com/docs/junie-cli-mcp-configuration.html)

## Agent Kit

Use the installed `rf-agent-kit` binary to initialize a new local project.
The optional editor setup uses an installed `rf-boost` executable beside
`rf-agent-kit`.

```sh
rf-agent-kit init my-agent --editor cursor
cd my-agent
rf-agent-kit doctor
rf-agent-kit chat
```

The starter creates a SQLite database with conversation and queue migrations,
an environment example and a project guide. The example settings are
exported explicitly when choosing another provider or connection. Choose a
fresh directory. Editor configuration is created only when `--editor` is set.

Run the starter locally without API credentials. Set `RF_AGENT_WEB_TOKEN` to
a random bearer token of 16 or more characters and save it in a secure place.
The browser uses it only to verify requests. The starter uses file-backed
SQLite and listens on `127.0.0.1:8090` by default.

```bash
RF_AGENT_PROVIDER=local cargo run --locked -p rf-mcp --features agent --bin rf-agent-kit -- serve
```

Open `http://127.0.0.1:8090` and enter the token. `local` returns a deterministic
reply containing the conversation turn number. Set `RF_AGENT_PROVIDER` to
`openai` or `anthropic` for a live model, and supply `OPENAI_API_KEY` or
`ANTHROPIC_API_KEY` as appropriate. The `gemini` choice uses
`GEMINI_API_KEY`. `compatible` accepts
`RF_AGENT_BASE_URL` for an application-configured OpenAI-compatible server.
`RF_AGENT_MODEL` and `RF_AGENT_INSTRUCTIONS` configure the agent.
Use `RF_AGENT_DATABASE` to select the SQLite path.

`serve` starts the HTTP and queue workers. `serve-http` starts only the
receiver. Start one or more `worker` processes with the same database
and configuration. A local process test exercises worker races, durable
inbox replay, and conversation continuation. Reply delivery can repeat
after uncertain acknowledgement on platforms without idempotency. `chat [THREAD_ID]` prompts the
agent locally and uses the saved thread on subsequent runs. To generate a
callback URL for your bot without transmitting credentials, run
`rf-agent-kit setup <connection> https://your-app.example`. Configure the
webhook on the platform to use the printed URL. Add `--json` for a
machine-readable callback, HTTP method and required environment names.
Run `rf-agent-kit doctor` for a local configuration check without contacting
a provider or creating database state. HTTP servers expose `GET /health`
for liveness and `GET /ready` for the local durable SQLite schema. The latter
returns 503 when the expected storage tables are unavailable.

| Connection | Runtime configuration |
| --- | --- |
| Web | `RF_AGENT_WEB_TOKEN` |
| Slack | `RF_SLACK_TEAM`, `RF_SLACK_SIGNING_SECRET`, `RF_SLACK_BOT_TOKEN` |
| Telegram | `RF_TELEGRAM_BOT_TOKEN`, `RF_TELEGRAM_WEBHOOK_TOKEN` |
| GitHub | `RF_GITHUB_REPOSITORY`, `RF_GITHUB_MENTION`, `RF_GITHUB_WEBHOOK_SECRET`, `RF_GITHUB_API_TOKEN` |
| Microsoft Teams | `RF_TEAMS_APP_ID`, `RF_TEAMS_APP_SECRET`, `RF_TEAMS_TENANT`, `RF_TEAMS_SERVICE_URL` |

An application may point `RF_AGENT_MCP_URL` at a trusted MCP server and set
`RF_AGENT_MCP_TOOLS` to a comma-separated list of tool names.
`RF_AGENT_MCP_READ_ONLY=1` opts into unattended calls to those tools. Use a
read-only MCP account scoped to the bot's data. Supply a bearer token through
`RF_AGENT_MCP_TOKEN` if required. For user-reviewed tools, use
`AgentTools::attach_with_approval` and `WebChat::review_router` in the
application.

For named GitHub, Linear or Playwright clients, set the corresponding
`RF_AGENT_MCP_GITHUB_URL`, `RF_AGENT_MCP_LINEAR_URL` or
`RF_AGENT_MCP_PLAYWRIGHT_URL`, along with that profile's `_TOOLS` allowlist
and optional `_TOKEN`. Every endpoint is supplied by the application.
The shared `RF_AGENT_MCP_READ_ONLY=1` setting is still required for the
starter's unattended access. `doctor` lists configured profiles without
connecting. Interactive review remains available through
`AgentTools::attach_with_approval`.

Set `RF_AGENT_CARD_TITLE`, `RF_AGENT_CARD_BUTTON` and `RF_AGENT_CARD_URL`
to enable an application-defined link card for Slack, Telegram and Teams.
Set `RF_TELEGRAM_MENTION` and comma-separated `RF_TELEGRAM_GROUP_IDS` for
selected Telegram groups. Use `RF_TEAMS_GROUP_IDS` for explicitly allowed
Teams conversation IDs. Group adapters require a bot mention.

The starter web interface is single-user. For a multi-user deployment, mount
Converse with your application's session authentication and tenant identity.
Set `RF_AGENT_LISTEN` explicitly when deploying behind a TLS reverse proxy.
The starter stores its job queue and history in a shared local file.
[Laravel 13 Agent Kit](https://laravel.com/php/docs/13.x/agent-kit)

Run the API, process, editor installation and restart tests with loopback
fixtures and no external service credentials.

```bash
cargo test --offline --locked -p rf-mcp --features agent
```

`HttpOptions::prefer_events(true)` sends the JSON-RPC reply as an SSE message
when the client accepts `text/event-stream`. A client that only accepts SSE
can use the same POST endpoint. JSON remains available and notifications
return HTTP 202. This stateless mode sends a single terminal event per RPC.
The transport suite negotiates SSE and invokes an actual server tool through
`McpClient` over loopback.

```sh
cargo test --locked -p rf-mcp --features agent,diagnostics --test transport_http
```

Use `rf-agent-kit serve-live` for the starter's authenticated streaming web
chat. It uses the same provider settings and SQLite database setting and gives
live chat its own conversation namespace. The UI receives tool state and text
updates, confirms the committed answer, and can retry a lost response by key
within the active page. Use `serve` or `serve-http` for the durable inbound
webhooks and queue workers. The queued browser can resume a job once it has
received and stored its receipt, even after a reload.

Both browser modes support loading committed history, reading older messages
in pages of 100 and starting another thread. The browser's session storage
keeps opaque thread and pending-job references. Enter the bearer token again
after reloading. In queued mode the starter exposes the authenticated,
read-only `GET /web/threads/{key}/turns?before={sequence}` endpoint scoped to
its WebChat principal. The live mode uses the scoped Converse timeline.

The offline browser journey runs both modes with fixture credentials, real
SQLite and a private Chrome profile. Build the binary, set
`RF_AGENT_KIT_TEST_BIN` to its path and `RF_AGENT_KIT_TEST_CHROME` to a Chrome
executable, then run the Node 22+ test:

```sh
cargo build --locked -p rf-mcp --features agent --bin rf-agent-kit
node extensions/rf-mcp/tests/agent_kit_browser.mjs
```


## HTTPS transport

MCP and browser-diagnostics HTTP clients use RustForge's TLS 1.3 transport with pure
ML-KEM-768 key exchange and WebPKI certificate verification. HTTPS peers
must support the same group. The clients disable redirects and preserve
explicit loopback HTTP endpoints for local fixtures.


### Authenticated MCP sessions and resume

Use `HttpOptions::resumable_sessions(|headers| authenticated_principal(headers))`
to enable in-process sessions. The callback must authenticate every request
and return a stable principal scoped to its account and tenant. The server
issues a session ID on initialize and binds it to that principal and the
negotiated protocol version. Session-backed tools use SSE, with each POST
getting a unique priming cursor on protocol revision 2025-11-25. A client can
reconnect using GET with both `Mcp-Session-Id` and `Last-Event-ID`. The reply
continues from that stream without re-executing the tool.

The replay store lives in one running process. It keeps up to 32 sessions,
eight streams per session, and expires idle sessions after 15 minutes. A
client can explicitly close a session using DELETE. Use session affinity
when running several replicas. Reopen the session after a server restart or
expiration. The MCP client attempts a bounded GET resume after a disconnect
and does not replay the original tool POST.

Agent Kit supports `RF_AGENT_GEMINI_STREAM_TOOL_ARGS=1` for Gemini models
that accept incremental tool arguments when running `serve-live`.

[Streamable HTTP resumption and sessions](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports)

Enable `diagnostics` and use
`HttpOptions::durable_sessions(sqlite_pool, authenticated_principal).await`
to survive a server restart. Use an application-owned SQLite database with a
busy timeout and WAL enabled. The handler persists each request and its cursor
before opening the stream, then persists the final reply before delivering it.
A client can reconnect with the original session ID and cursor after restart.
An interrupted tool with an unknown outcome becomes an explicit error after
its request deadline. The server never re-executes that tool automatically.
Authenticate replay requests with the same stable principal. Responses may
contain confidential tool output and belong in restricted storage.

```sh
cargo test --locked -p rf-mcp --features diagnostics --test transport_http durable_mcp_replays
```


### Agent Kit scheduled turns

Set `RF_AGENT_SCHEDULE_FILE` to an application-owned JSON file and configure
the connection and worker as for other Converse turns. For example, a schedule
for the single-user WebChat profile can use:

```json
[
  {
    "name": "daily",
    "connection": "web",
    "tenant": "starter-kit",
    "owner": "web-admin",
    "thread": "daily-summary",
    "destination": {},
    "prompt": "Summarize open tasks.",
    "time": "09:00",
    "zone": "Europe/Zurich",
    "days": "weekdays"
  }
]
```

Run `rf-agent-kit schedule list` for the configured names, connection names, times and zones. It omits prompts and recipient data.
Configure your scheduler to invoke `rf-agent-kit schedule tick` each minute,
or run `rf-agent-kit schedule run daily <invocation-id>` for manual dispatch.
Reuse the invocation ID when retrying. A separate `rf-agent-kit worker` or
`serve` process consumes jobs from the same SQLite database. Manual
invocations and automatic daily occurrences have independent idempotency keys.


The bundled queued and live browser pages support private multipart uploads,
thread selection and authenticated history. The queue pins staged attachments
until the model turn finishes. Live SSE responses can replay a committed turn
using its original attachment IDs. The built-in UI uses one authenticated
principal. Start `rf-agent-kit serve-review` for a browser that displays each waiting
tool request and its exact arguments. The authenticated owner can approve,
reject or reopen a pending turn after reload. Expose only expressly
allowlisted MCP tools and set `RF_AGENT_MCP_REVIEW=1` plus a deployment-specific
`RF_AGENT_MCP_REVIEW_VERSION` when configuring a review MCP profile. Update
the version when changing the tool endpoint, account or approved behavior.
A rejection provides a tool result to the model without calling MCP. The
review mode retains the attachment-bearing prompt until the reviewed turn is
completed or abandoned.

The browser fixture exercises queued, live and approval journeys with an
existing Chrome binary, a temporary profile and loopback-only providers.
`RF_AGENT_KIT_TEST_BIN` and `RF_AGENT_KIT_TEST_CHROME` select the binaries.


Application pages can listen for `rustforge:turn-committed`,
`rustforge:tool-finished` in live mode, and `rustforge:tool-decision` in
review mode to update application state. These browser events contain IDs and
lifecycle metadata. The authenticated API serves the transcript and tool
arguments where appropriate.
