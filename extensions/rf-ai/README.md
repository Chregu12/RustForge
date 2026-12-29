# rf-ai

Use common Rust request and message types for Anthropic Messages, OpenAI
Chat Completions, and Gemini Generate Content. OpenAI provides embeddings
and native image generation and editing. Gemini provides embeddings.
OpenAI and ElevenLabs provide speech and transcription. Cohere provides
native reranking. Set a provider model explicitly and use
a compatible endpoint or the loopback fixtures during development.

```rust,no_run
use rf_ai::prelude::*;

async fn use_openai(api_key: String, input: Media) -> AiResult<()> {
    let provider = OpenAiProvider::new(api_key);
    let agent = Agent::new(provider.clone()).model("gpt-5-mini");
    let answer = agent.prompt("Summarize this document.")
        .text_document("Quarterly operating notes").run().await?;
    let embeddings = provider.embed(&[answer]).await?;
    let images = provider.generate_images(
        &ImageRequest::new("gpt-image-2.6-flare", "An ink drawing of a mountain"),
    ).await?;
    let transcript = provider.transcribe(
        &TranscriptionRequest::new("gpt-transcribe", "recording.wav", input),
    ).await?;
    println!("{} vectors, {} images, {} transcript bytes",
        embeddings.len(), images.len(), transcript.text.len());
    Ok(())
}
```

`SpeechProvider::synthesize` sends an explicit `SpeechRequest` and returns
binary audio with its MIME type. Select a model supported by the configured
provider. `Media` values stay in memory, so applications choose file storage
and access policy. `Agent::async_tool` supports handlers that perform async I/O.
Each tool must validate arguments and enforce the application's permissions.
Use `Conversations::approval_tool` when the user should approve the exact
arguments first.

The local HTTP fixtures verify the wire formats, including tool call IDs,
base64 image data, embedding order, speech bytes, and multipart audio upload.
`ImageEditProvider::edit_images` sends local PNG, JPEG, or WebP sources
and an optional PNG mask to the configured OpenAI edit endpoint.
`StreamingProvider::stream_text` reads native SSE for OpenAI, Anthropic
and Gemini. Use `Agent::execute_with_events` for tool chains with progress.
OpenAI, Anthropic and Gemini stream text and tool calls, execute each
completed tool call, and send its result on the next streamed turn. Other
providers use completed chat turns and emit tool progress and final text.
The returned transcript includes tool calls and results. A failed tool sends
a generic error result, keeping the underlying error within the application.

For SQLite-backed conversations, configure `Conversations<Agent<_>>` and
call `send_with_events(thread, revision, prompt, sink)` from the authenticated
user scope. The async sink can forward provisional events to application SSE
or WebSocket clients. Confirm the returned committed revision before treating
the turn as durable. After a disconnect, recover the committed conversation
with `history`. Tools with external side effects should provide their own
idempotency because a failure before commit can still have executed a tool.

`cargo test --locked -p rf-ai --test provider_stream_http` verifies split SSE
frames, streamed tool failures, continuation, revision protection and recovery
by reopening SQLite. The HTTP fixture uses a disposable loopback server.

`Fallback` tries explicit compatible provider and model pairs after transport
or transient HTTP failures. It preserves authentication, input, and model
validation errors for the caller. Tool-enabled requests stay with their
original provider. Gemini's native tool continuations hold provider state in
a bounded process-local cache for up to ten minutes. Keep the same client
instance for those turns. Once a streaming response is opened, interruption returns
an error to the caller. Approve each configured provider for the prompt data
before using fallback. [Laravel 13 AI SDK](https://laravel.com/docs/13.x/ai-sdk)

## Converse webhook service

Create a file-backed `ConversationStore`, then register a model and an adapter
for each bot route on `converse::Converse`. Mount `service.router()` on Axum and
start `service.run_until(shutdown)` in a worker. Each bot is available via
`POST /converse/{bot}/{connection}`. The [Agent Kit](../rf-mcp/README.md#agent-kit)
wires these components together as a standalone app.

| Adapter | Incoming events | Outgoing transport |
| --- | --- | --- |
| `Slack` | Signed app mentions and direct messages in one workspace | Slack Web API, threaded replies |
| `Telegram` | Secret-token authentication, private messages, and opt-in group mentions | Bot API replies with optional topic and link card |
| `GitHub` | Signed issues and issue comments mentioning the bot in one repository | GitHub issue comments |
| `Teams` | Bot Connector JWT, single tenant, pinned service URL, personal chat and opt-in mentioned group messages | Microsoft Bot Connector and optional Adaptive Card |
| `WebChat` | Application-authenticated user, thread ID and idempotency ID | Authenticated job polling |

For `WebChat`, supply an authentication callback returning a trusted
`Principal`. Send `{"event_id":"…","thread_id":"…","text":"…"}` and
poll `GET /converse/{bot}/{connection}/jobs/{id}`. Stable event IDs deduplicate
webhook re-delivery. The bot, connection, tenant and sender scope each thread.
Workers claim jobs in thread order, save the model response and queued reply
in one SQLite transaction, then deliver it separately. A failed delivery
retries from the saved reply. A disconnect after the provider accepts a
delivery can cause a duplicate on platforms that lack idempotency.

For a human-reviewed web tool flow, mount
`WebChat::review_router(conversations)` under an application prefix. Start a
thread at `POST /threads`. Send a revision and prompt to
`POST /threads/{id}/turns`, display pending arguments from the reply or
`GET /threads/{id}/approval`, then post the decision to
`/threads/{id}/approvals/{approval}/decision` and finish at
`/threads/{id}/approvals/{approval}/resume`. Read committed history at
`GET /threads/{id}/turns?after=0`. Authentication is required on every route.
Session-backed applications can apply their CSRF middleware to the router.

Keep the SQLite database and WAL sidecars in a directory protected by the
application's file permissions. The queue and transcript support processes
sharing the same local file. Hosted-platform delivery is exercised against
local HTTP fixtures. Slack, Telegram and Teams can include one application-configured HTTPS
link card. Explicitly allow the Telegram and Teams group conversations.
Group replies are visible to group members, while agent history is isolated
by sender. Use `Converse::supports(bot, connection, Capability::...)` before exposing
native actions. Actual delivery depends on the platform permissions and
conversation policy.

| Adapter | Native operations |
| --- | --- |
| Slack | Channel inventory, direct conversation creation, posting, edits, deletion, reactions, channel or thread history, ephemeral messages and assistant-thread status |
| Telegram | Posting, edits, deletion, reactions and topic-aware typing for chats available to the bot |
| GitHub | Posting, edits, deletion, reaction management and paginated issue comment history in the configured repository |
| Teams | Posting, edits, deletion and typing at the pinned Connector endpoint |

Slack, Telegram and Teams can send application-owned raw message payloads
through a fixed platform method. The adapter supplies addressing from the
authorized recipient configured by the application. Do not
give a model or an untrusted client control of raw payloads.

Slack and Telegram support bounded native file transfer. Enable
`receive_attachments` on both the receiver and worker when inbound payloads
should include files. The signed webhook queues a file reference. The worker
fetches it from an authorized platform origin, applies the file limits and
sends it as a model attachment. Slack's raw upload step uses its file
transfer URL without an API bearer.

The live and queued WebChat routes stage one file per authenticated multipart
upload. Stage at `/threads/{id}/attachments` on the live/review router, or
`/converse/{bot}/{connection}/threads/{key}/attachments` on the queued router.
Send the returned IDs in the `attachments` array. The routes limit uploads to
two MiB per file, four files and four MiB per turn. Accepted formats are PNG,
JPEG, WebP, PDF and UTF-8 text. Downloads and deletions use the same thread
scope. Staged files expire after 24 hours and queued jobs pin their files
until model completion or terminal failure. A committed SSE response can
be replayed with its original attachment IDs after a file is deleted or
expires. The browser UI exposes uploads and thread selection in both modes.

Use `ActionButton` and `ActionMenu` for registered actions on Slack, Telegram
and Teams. Slack and Telegram accept configured slash commands and emoji
additions. Verified actions map to application prompts. Telegram acknowledges
a callback after the job commits. The application supplies any additional
business authorization through `with_event_middleware`, which can inspect
source, identity and thread, transform the prompt or drop the event. Each
webhook is checked before any debounce grouping.

Use `Converse::set_subscribed` to accept follow-ups without another mention.
Subscriptions are persistent and sender-scoped. Slack receives replies in an
allowed channel thread. Telegram and Teams receive messages in allowed groups
or topics. `debounce` groups authenticated conversation text into one bounded
turn with a stable job receipt for each incoming event. Schedule
`prune_inactive_threads` for explicit retention of a platform principal's
finished conversations. In-flight jobs and unresolved approvals protect their
thread during pruning. Pruning removes the saved delivery receipts. Set the
retention period longer than the platform's event retry window. Existing
databases measure retention from the activity-timestamp migration until each
thread receives new activity.

Enable `with_account_linking` to issue one-time private codes for Slack,
Telegram or Teams. A linked platform identity can be required for a bot
connection with `require_linked_account`. GitHub uses a browser authorization
flow through `GitHubIdentity` and `Converse::{begin_github_link,complete_github_link}`.
Authenticate the same application account on both calls. The callback verifies
one-time account-scoped state, PKCE and the numeric GitHub user ID. Application
code can look up or revoke a link while retaining existing transcript scope.
The host controls browser authorization navigation and callback authentication.
RustForge applies its TLS policy to the token exchange and identity request.

Call `Converse::prompt` for an application-triggered turn using a stable
idempotency key and an authorized destination. Register `ScheduledTurn`s with
a daily or weekday `ScheduleCadence` and an IANA time zone. List them with
`schedules`, dispatch manually with `run_schedule`, or call
`dispatch_schedules_now` once per minute. Competing schedulers queue one turn
per schedule and local date. Repeated daylight-saving minutes share an
occurrence. Use your application scheduler and a stable invocation ID for
other cadences or downtime recovery.

Converse applies platform retry advice to outbound delivery. Short waits can
retry inside the current worker iteration. Longer waits persist a new
eligibility time without repeating a committed model turn.

[Laravel 13 Converse](https://laravel.com/php/docs/13.x/converse)

```sh
cargo test --offline --locked -p rf-ai
```

## Rerank search results

Give `Reranker` the candidates already retrieved and authorized by your
application. Each candidate keeps its original ID and metadata. The scoring
provider receives the query, candidate texts in input order, and the result
limit. The ranked entries borrow the original candidates.

```rust,no_run
use rf_ai::{LoopbackRerankProvider, RerankDocument, RerankError, Reranker};

async fn rerank() -> Result<(), RerankError> {
    let documents = [
        RerankDocument {
            id: 42_u64,
            text: "Keep database connections in a pool".into(),
            metadata: "operations",
        },
        RerankDocument {
            id: 73_u64,
            text: "Rotate deployment credentials after use".into(),
            metadata: "security",
        },
    ];
    let provider = LoopbackRerankProvider::new(([127, 0, 0, 1], 9090).into())?;
    let results = Reranker::new(provider)
        .rerank("database connection reuse", &documents, 2)
        .await?;
    for result in results {
        println!("{} {} {}", result.document.id, result.index, result.score);
    }
    Ok(())
}
```

This implements the positional scoring and result-limit subset of the
[Laravel 13 AI SDK reranking workflow](https://laravel.com/docs/13.x/ai-sdk#reranking).
Scores sort from highest to lowest. Tied scores retain the original order.
Providers may return a subset. Each position must be in range and appear at most
once, and each score must be finite. An invalid response fails the whole call.

Implement `RerankProvider` to use a scorer of your choice or a test double.
`LoopbackRerankProvider` expects an application-managed scoring server on a
literal IPv4 or IPv6 loopback address. It posts to `/rerank` with no credentials,
proxy, redirects, or retries. Its JSON request is
`{"query":"…","documents":["…"],"limit":2}` and its JSON response is
`{"results":[{"index":0,"score":0.91}]}`. Extra response fields do not replace
original IDs, metadata or text. Use `CohereRerankProvider::new(key, model)` for the same positional validation
over Cohere's native API.

Limits are 128 candidates, a 4 KiB query, 16 KiB per candidate, and 256 KiB of
combined UTF-8 input text before JSON encoding. The requested result count is
1–128 and is capped at the candidate count. A valid query with no candidates
returns an empty list without contacting the provider. The loopback adapter
bounds the successful response body at 64 KiB, including streamed responses.
The provider deadline defaults to 30 seconds and can be adjusted to a positive
duration up to 120 seconds with `with_timeout`. The application decides which
document text it can share with the scorer.

Run the integration tests against disposable loopback fixtures and test
providers with no keys or external services.

```bash
cargo test --offline --locked -p rf-ai --test rerank_http
```

For OpenAI and Anthropic conversations, opt in with
`Conversations::retain_tool_context(true)`. The conversation commits bounded
tool transcripts atomically with the user/assistant turn and replays them on
subsequent prompts, including after a restart. Enable this only for tools whose
arguments and outputs may be stored in the confidential SQLite database. Gemini
uses process-local tool signatures, so its durable history contains the prompts
and final replies.

## Index application files for retrieval

Open `knowledge::KnowledgeStore::open(path)` with a private SQLite database.
Bind an application-owned scope with `store.scoped(scope)`. Extract plain text
from trusted files separately, then call `put(id, title, contents)` to index
or replace the document and `remove(id)` to delete it. Use `search(query, limit)`
for literal full-text matching, or `scope.register(agent)` for the read-only
`search_knowledge` agent tool. Provide distinct authenticated scopes for tenants
and users with different document access. The tool receives a query only, and
returns labeled excerpts from the bound scope.

This local mode indexes text with SQLite FTS5. The application supplies file
extraction and decides whether excerpts may be sent to its configured provider.
The loopback test exercises a tool search after reopening the database, checks
scope isolation, and verifies document replacement and deletion.

## Live web conversations

Mount `converse::WebChat::streaming_router(conversations)` for
`Conversations<Agent<_>>` behind application authentication and CSRF controls.
Create a thread with `POST /threads` and send a JSON request containing
`{"prompt":"…","revision":0}` to `POST /threads/{id}/stream`. Read the response
as SSE. It emits `progress` events for text and tool state and one terminal
`commit` event with the durable revision or an `error` event.

Send an `Idempotency-Key` header to recover the committed revision after a
lost response, including after a process restart. Retry using the same key,
prompt and starting revision. The retry returns the existing commit without
replaying progress or executing tools again. Read `GET /threads/{id}/turns`
for the committed answer. Keys are scoped to the authorized thread. The
service uses SQLite leases to serialize concurrent turns. This path executes
only tools registered on the agent. Mount the separate review router for tools
that require human approval.

OpenAI, Anthropic and Gemini stream tool-aware turns over their native APIs.
Use `GeminiProvider::with_streamed_tool_arguments(true)` for models that
support incremental arguments. The adapter accepts simple JSONPath field
names, double-quoted fields and array indices and waits for a complete
tool call and terminal candidate before execution. Gemini keeps provider
signatures in the running process for the continuation and omits them
from application events and public transcripts.

Cross-provider fallback applies only before a stream opens and where the
request carries no provider-specific tool context. Provider integration tests
use loopback fixtures. For an additional real-model check, point
`RF_AI_TEST_OLLAMA_URL` to a loopback OpenAI-compatible Ollama endpoint
including `/v1`, and set `RF_AI_TEST_OLLAMA_MODEL` to a preloaded small model.

```sh
cargo test --locked -p rf-ai --test provider_stream_http local_ollama -- --ignored
```

[Gemini streamed function-call arguments](https://docs.cloud.google.com/gemini/platform/models/tools/function-calling) ·
[Ollama OpenAI compatibility](https://docs.ollama.com/api/openai-compatibility)

### Use a provider-hosted file index

For explicitly authorized uploads, `OpenAiProvider::upload_vector_file`
accepts document bytes. Use `create_vector_store` or bind an authorized
existing ID with `vector_store(id)`. Attach an upload with `store.attach`
and poll `store.file` until processing completes. Retrieve semantic chunks
with `search` or call `answer` for a hosted file-search answer with citations.
Use the filtered variants for exact metadata matching. `detach` removes a
file from one store. `delete_vector_file` removes the underlying upload and
may affect other stores. These provider operations have their own storage
and billing. The integration test uses only a loopback fixture.

[Laravel AI SDK file search](https://laravel.com/docs/13.x/ai-sdk#file-search) ·
[OpenAI hosted file search](https://developers.openai.com/api/docs/guides/tools-file-search)


## HTTPS transport

Provider and Converse webhook HTTP clients use RustForge's TLS 1.3 transport with pure
ML-KEM-768 key exchange and WebPKI certificate verification. HTTPS peers
must support the same group. The clients disable redirects and preserve
explicit loopback HTTP endpoints for local fixtures.

Converse's streaming router uses the committed revision as the SSE event ID.
After a restart, request `GET /threads/{id}/events` with `Last-Event-ID` set
to the last revision received. The authenticated route returns up to 100
committed turns as SSE events. Advance the cursor to fetch another page.
Provisional text and tool events remain transient.

Gemini replays the original visible model parts and opaque signatures in
their original order during a tool chain, including signatures attached
to visible text. A modified or expired tool turn fails closed. Signatures
remain process-local and stay outside the public transcript.

### Media providers

| Adapter | Images / edits | Speech | Transcription |
| --- | --- | --- | --- |
| `OpenAiProvider` | Yes | Yes | Yes |
| `GroqTranscriptionProvider` | | | Compatible file transcription |
| `GeminiProvider` | Native generateContent and inline edits | 24 kHz PCM or WAV | Native inline audio |
| `AzureImageProvider` | GPT Image deployment, Foundry v1 preview | | |
| `XaiImageProvider` | JPEG generation and inline JSON edits | | |
| `ElevenLabsProvider` | | Yes | Yes |
| `MistralAudioProvider` | | Voxtral | Voxtral |
| `OpenRouterMediaProvider` | Chat-based images and inline edits | Compatible endpoint | Compatible endpoint |
| `BedrockImageProvider` with `bedrock-media` | Titan PNG generation, variations, inpainting | | |

The result is binary `Media`. Use `ImageEditRequest` for common source bytes,
with a PNG mask only where the adapter supports masks. The
[Laravel 13 media contract](../../docs/LARAVEL_13_MEDIA.md) lists formats,
configuration, limits and the loopback evidence.

Hosted file search uses an application-authorized resource handle. Use
`OpenAiProvider::with_azure_endpoint` for Azure vector stores, Gemini's
`file_search_store` for resumable ingestion and cited Interactions, or
`knowledge::XaiCollection` for Grok collection search. Grok management keys
are configured separately. See [hosted file-search contracts](../../docs/LARAVEL_13_MEDIA.md#hosted-file-search).
