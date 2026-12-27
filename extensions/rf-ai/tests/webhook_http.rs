#[allow(dead_code)]
mod support;

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{http::StatusCode, response::IntoResponse, Json};
use hmac::{Hmac, Mac};
use rf_ai::{
    converse::{
        Converse, GitHub, JobPhase, JobStatus, Principal, Slack, Telegram, WebChat, WebhookReceipt,
        WorkOutcome, WorkerOptions,
    },
    ConversationStore, OpenAiProvider,
};
use serde_json::{json, Value};
use sha2::Sha256;

use support::{HttpFixture, Scratch, Server};

const TEAM: &str = "TEST_TEAM";
const SLACK_SECRET: &str = "local-test-slack-secret";
const TG_SECRET: &str = "only_test_telegram";
const GH_SECRET: &str = "local-test-github-secret";
const AUTH: &str = "local-test-alice-token";
const BOB_AUTH: &str = "local-test-bob-token";

async fn service(database: &std::path::Path, fixture: &str) -> Arc<Converse> {
    let store = ConversationStore::open(database).await.unwrap();
    let provider = OpenAiProvider::new("test-ai-token").with_base_url(format!("{fixture}/ai"));
    let web = WebChat::new(
        |headers| match headers.get("authorization")?.to_str().ok()? {
            value if value == format!("Bearer {AUTH}") => Some(Principal::new("tenant", "alice")),
            value if value == format!("Bearer {BOB_AUTH}") => Some(Principal::new("tenant", "bob")),
            _ => None,
        },
    );
    Arc::new(
        Converse::new(store)
            .await
            .unwrap()
            .worker_options(WorkerOptions {
                retry_delay: Duration::ZERO,
                ..WorkerOptions::default()
            })
            .unwrap()
            .register(
                "assistant",
                "web",
                provider.clone(),
                "chat-model",
                "Be brief.",
                web,
            )
            .unwrap()
            .register(
                "assistant",
                "slack",
                provider.clone(),
                "chat-model",
                "Be brief.",
                Slack::new(TEAM, SLACK_SECRET, "test-slack-token")
                    .unwrap()
                    .with_base_url(&format!("{fixture}/slack"))
                    .unwrap(),
            )
            .unwrap()
            .register(
                "assistant",
                "telegram",
                provider.clone(),
                "chat-model",
                "Be brief.",
                Telegram::new("12345:test-bot", TG_SECRET)
                    .unwrap()
                    .with_base_url(&format!("{fixture}/telegram"))
                    .unwrap(),
            )
            .unwrap()
            .register(
                "assistant",
                "github",
                provider,
                "chat-model",
                "Be brief.",
                GitHub::new(
                    "fixtures/repository",
                    "@rustbot",
                    GH_SECRET,
                    "test-github-token",
                )
                .unwrap()
                .with_base_url(&format!("{fixture}/github"))
                .unwrap(),
            )
            .unwrap(),
    )
}

fn assistant_response(text: &str) -> axum::response::Response {
    Json(json!({"id":"response","model":"chat-model","choices":[{"finish_reason":"stop","message":{"content":text}}]}))
        .into_response()
}

fn signature(key: &str, bytes: &[&[u8]]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).unwrap();
    for part in bytes {
        mac.update(part);
    }
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn slack_request(
    http: &reqwest::Client,
    base: &str,
    payload: Value,
    timestamp: u64,
) -> reqwest::RequestBuilder {
    let payload = payload.to_string();
    let timestamp = timestamp.to_string();
    let signature = signature(
        SLACK_SECRET,
        &[b"v0:", timestamp.as_bytes(), b":", payload.as_bytes()],
    );
    http.post(format!("{base}/converse/assistant/slack"))
        .header("x-slack-request-timestamp", timestamp)
        .header("x-slack-signature", format!("v0={signature}"))
        .body(payload)
}

async fn accepted(response: reqwest::Response) -> WebhookReceipt {
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    response.json().await.unwrap()
}

#[tokio::test]
async fn slack_replay_and_outbound_retry_keep_one_durable_turn_across_restarts() {
    let mut fixture = HttpFixture::start([
        assistant_response("First answer"),
        (StatusCode::TOO_MANY_REQUESTS, "try again").into_response(),
        Json(json!({"ok":true})).into_response(),
        assistant_response("Second answer"),
        Json(json!({"ok":true})).into_response(),
    ])
    .await;
    let scratch = Scratch::new();
    let database = scratch.path.join("converse.sqlite");
    let app = service(&database, &fixture.server.url).await;
    let listener = Server::start(app.router()).await;
    let http = reqwest::Client::new();
    let tick = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let challenge = slack_request(
        &http,
        &listener.url,
        json!({"type":"url_verification","challenge":"signed"}),
        tick,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(challenge.status(), StatusCode::OK);
    assert_eq!(
        challenge.json::<Value>().await.unwrap()["challenge"],
        "signed"
    );
    let message = json!({"type":"event_callback","team_id":TEAM,"event_id":"first","event":{
        "type":"app_mention","channel":"CHANNEL","user":"ALICE","ts":"1700000000.000021","text":"<@BOT> First question"
    }});
    let expired = slack_request(&http, &listener.url, message.clone(), tick - 600)
        .send()
        .await
        .unwrap();
    assert_eq!(expired.status(), StatusCode::UNAUTHORIZED);
    let fake = http
        .post(format!("{}/converse/assistant/slack", listener.url))
        .header("x-slack-request-timestamp", tick)
        .header("x-slack-signature", "v0=0000")
        .json(&message)
        .send()
        .await
        .unwrap();
    assert_eq!(fake.status(), StatusCode::UNAUTHORIZED);
    let first = accepted(
        slack_request(&http, &listener.url, message.clone(), tick)
            .send()
            .await
            .unwrap(),
    )
    .await;
    let replay = accepted(
        slack_request(&http, &listener.url, message, tick)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert!(!first.duplicate);
    assert!(replay.duplicate);
    assert_eq!(replay.id, first.id);
    fixture.finished();

    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: first.id.clone()
        }
    );
    assert_eq!(
        fixture.request("/ai/chat/completions").json()["messages"][1]["content"][0]["text"],
        "First question"
    );
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::RetryScheduled {
            id: first.id.clone()
        }
    );
    let first_delivery = fixture.request("/slack/chat.postMessage");
    assert_eq!(
        first_delivery.headers["authorization"],
        "Bearer test-slack-token"
    );
    assert_eq!(first_delivery.json()["text"], "First answer");

    listener.stop().await;
    drop(app);
    let restarted = service(&database, &fixture.server.url).await;
    let listener = Server::start(restarted.router()).await;
    assert_eq!(
        restarted.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: first.id }
    );
    assert_eq!(
        fixture.request("/slack/chat.postMessage").json(),
        first_delivery.json()
    );
    let followup = json!({"type":"event_callback","team_id":TEAM,"event_id":"second","event":{
        "type":"app_mention","channel":"CHANNEL","user":"ALICE","ts":"1700000000.000022",
        "thread_ts":"1700000000.000021","text":"<@BOT> Follow-up"
    }});
    let second = accepted(
        slack_request(&http, &listener.url, followup, tick)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        restarted.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: second.id.clone()
        }
    );
    let request = fixture.request("/ai/chat/completions").json();
    assert_eq!(request["messages"].as_array().unwrap().len(), 4);
    assert_eq!(request["messages"][2]["content"][0]["text"], "First answer");
    assert_eq!(request["messages"][3]["content"][0]["text"], "Follow-up");
    assert_eq!(
        restarted.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: second.id }
    );
    assert_eq!(
        fixture.request("/slack/chat.postMessage").json()["thread_ts"],
        "1700000000.000021"
    );
    assert_eq!(restarted.run_once().await.unwrap(), WorkOutcome::Idle);
    fixture.finished();
}

#[tokio::test]
async fn web_status_is_principal_scoped_and_telegram_and_github_route_to_native_apis() {
    let mut fixture = HttpFixture::start([
        assistant_response("Web answer"),
        assistant_response("Telegram answer"),
        Json(json!({"ok":true})).into_response(),
        assistant_response("GitHub answer"),
        Json(json!({"id":41})).into_response(),
    ])
    .await;
    let scratch = Scratch::new();
    let app = service(&scratch.path.join("converse.sqlite"), &fixture.server.url).await;
    let server = Server::start(app.router()).await;
    let http = reqwest::Client::new();

    let endpoint = format!("{}/converse/assistant/web", server.url);
    let incoming = json!({"event_id":"test-web","thread_id":"test-thread","text":"Web question"});
    assert_eq!(
        http.post(&endpoint)
            .json(&incoming)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let web = accepted(
        http.post(&endpoint)
            .bearer_auth(AUTH)
            .json(&incoming)
            .send()
            .await
            .unwrap(),
    )
    .await;
    let status = format!("{endpoint}/jobs/{}", web.id);
    assert_eq!(
        http.get(&status)
            .bearer_auth(BOB_AUTH)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::ReplyStored { id: web.id.clone() }
    );
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: web.id }
    );
    let job: JobStatus = http
        .get(status)
        .bearer_auth(AUTH)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(job.phase, JobPhase::Completed);
    assert_eq!(job.reply.as_deref(), Some("Web answer"));
    fixture.request("/ai/chat/completions");

    let update = json!({"update_id":51,"message":{
        "chat":{"type":"private","id":45},"from":{"id":46,"is_bot":false},
        "message_id":88,"message_thread_id":43,"text":"Telegram question"
    }});
    let telegram = accepted(
        http.post(format!("{}/converse/assistant/telegram", server.url))
            .header("x-telegram-bot-api-secret-token", TG_SECRET)
            .json(&update)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: telegram.id.clone()
        }
    );
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: telegram.id }
    );
    fixture.request("/ai/chat/completions");
    let outgoing = fixture
        .request("/telegram/bot12345:test-bot/sendMessage")
        .json();
    assert_eq!(outgoing["chat_id"], 45);
    assert_eq!(outgoing["message_thread_id"], 43);
    assert_eq!(outgoing["reply_parameters"]["message_id"], 88);

    let payload = json!({"action":"created","repository":{"full_name":"fixtures/repository"},
        "sender":{"type":"User","id":12},"issue":{"number":80},
        "comment":{"id":19,"body":"@rustbot GitHub question"},
    })
    .to_string();
    let signature = signature(GH_SECRET, &[payload.as_bytes()]);
    let github = accepted(
        http.post(format!("{}/converse/assistant/github", server.url))
            .header("x-github-event", "issue_comment")
            .header("x-hub-signature-256", format!("sha256={signature}"))
            .body(payload)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: github.id.clone()
        }
    );
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: github.id }
    );
    fixture.request("/ai/chat/completions");
    let outgoing = fixture.request("/github/repos/fixtures/repository/issues/80/comments");
    assert_eq!(
        outgoing.headers["authorization"],
        "Bearer test-github-token"
    );
    assert_eq!(outgoing.json()["body"], "GitHub answer");
    fixture.finished();
}

#[path = "../../../scripts/fixtures/loopback_signing.rs"]
mod loopback_signing;

#[tokio::test]
async fn teams_verifies_connector_jwt_audience_and_service_url_and_uses_cached_oauth() {
    use jsonwebtoken::{encode, Algorithm, Header};
    use rf_ai::converse::{ActionButton, ActionMenu, Capability, LinkedAccount, Teams};

    const APP: &str = "1a7a6bfd-b272-4f90-bdbb-d79527f12d29";
    const TENANT: &str = "bcb4fda9-d1ed-407e-acba-b02bc779e83c";
    let (key, mut jwk) = loopback_signing::signing_key("local-fixture");
    jwk["endorsements"] = json!(["msteams"]);
    let jwks = json!({"keys":[jwk]});
    let mut fixture = HttpFixture::start([
        Json(jwks).into_response(),
        assistant_response("Teams reply"),
        Json(json!({"access_token":"fixture-oauth-token","expires_in":3600,"token_type":"Bearer"}))
            .into_response(),
        Json(json!({"id":"outgoing"})).into_response(),
        assistant_response("Teams followup"),
        Json(json!({"id":"outgoing-2"})).into_response(),
        assistant_response("Teams action"),
        Json(json!({"id":"outgoing-3"})).into_response(),
        assistant_response("Teams menu"),
        Json(json!({"id":"outgoing-menu"})).into_response(),
        Json(json!({"id":"linked"})).into_response(),
    ])
    .await;
    let host = &fixture.server.url;
    let connector = format!("{host}/connector");
    let teams = Teams::new(APP, "fixture-app-credential", TENANT, &connector)
        .unwrap()
        .with_auth_endpoints(&format!("{host}/keys"), &format!("{host}/oauth"))
        .unwrap()
        .with_action_buttons(vec![ActionButton::new(
            "review",
            "Review",
            "Registered Teams action",
        )
        .unwrap()])
        .unwrap()
        .with_action_menus(vec![ActionMenu::new(
            "urgency",
            "Choose urgency",
            vec![ActionButton::new("urgent", "Urgent", "Registered Teams menu choice").unwrap()],
        )
        .unwrap()])
        .unwrap();
    let scratch = Scratch::new();
    let store = ConversationStore::open(scratch.path.join("teams.sqlite"))
        .await
        .unwrap();
    let provider = OpenAiProvider::new("test-ai-token").with_base_url(format!("{host}/ai"));
    let service = Arc::new(
        Converse::new(store)
            .await
            .unwrap()
            .register(
                "assistant",
                "teams",
                provider,
                "chat-model",
                "Be brief.",
                teams,
            )
            .unwrap()
            .with_account_linking(),
    );
    assert!(service
        .supports("assistant", "teams", Capability::ActionButtons)
        .unwrap());
    assert!(!service
        .supports("assistant", "teams", Capability::AddReaction)
        .unwrap());
    let listener = Server::start(service.router()).await;
    let endpoint = format!("{}/converse/assistant/teams", listener.url);
    let http = reqwest::Client::new();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("local-fixture".into());
    let token_for = |audience: &str| {
        encode(
            &header,
            &json!({
                "iss":"https://api.botframework.com", "aud":audience,
                "nbf": now - 10, "exp":now + 3600, "serviceurl":connector,
            }),
            &key,
        )
        .unwrap()
    };
    let event = json!({
        "type":"message", "channelId":"msteams", "serviceUrl":connector,
        "channelData":{"tenant":{"id":TENANT}},
        "conversation":{"conversationType":"personal","id":"a:private"},
        "from":{"id":"test-user"}, "recipient":{"id":"test-bot"},
        "text":"Teams question","id":"incoming",
    });
    let wrong = http
        .post(&endpoint)
        .bearer_auth(token_for("wrong-app"))
        .json(&event)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    fixture.request("/keys");
    let mut tampered = event.clone();
    tampered["serviceUrl"] = json!("https://foreign.example.test");
    let wrong = http
        .post(&endpoint)
        .bearer_auth(token_for(APP))
        .json(&tampered)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    fixture.finished();
    let first = accepted(
        http.post(&endpoint)
            .bearer_auth(token_for(APP))
            .json(&event)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        service.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: first.id.clone()
        }
    );
    assert_eq!(
        service.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: first.id }
    );
    fixture.request("/ai/chat/completions");
    let oauth = fixture.request("/oauth");
    let form = String::from_utf8_lossy(&oauth.bytes);
    assert!(form.contains("grant_type=client_credentials"));
    assert!(form.contains(&format!("client_id={APP}")));
    let response = fixture.request("/connector/v3/conversations/a:private/activities/incoming");
    assert_eq!(
        response.headers["authorization"],
        "Bearer fixture-oauth-token"
    );
    assert_eq!(response.json()["replyToId"], "incoming");

    let mut followup = event;
    followup["id"] = json!("incoming-2");
    let second = accepted(
        http.post(&endpoint)
            .bearer_auth(token_for(APP))
            .json(&followup)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        service.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: second.id.clone()
        }
    );
    assert_eq!(
        service.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: second.id }
    );
    let request = fixture.request("/ai/chat/completions").json();
    assert_eq!(request["messages"][2]["content"][0]["text"], "Teams reply");
    fixture.request("/connector/v3/conversations/a:private/activities/incoming-2");
    let activity = json!({
        "id":"action-3", "type":"message", "channelId":"msteams", "serviceUrl":connector,
        "channelData":{"tenant":{"id":TENANT}},
        "conversation":{"id":"a:private","conversationType":"personal"},
        "from":{"id":"teams-alice"}, "recipient":{"id":"teams-bot"},
        "replyToId":"outgoing-2", "value":{"rf_action":"rf_action_review","raw":"ignored"}
    });
    for _ in 0..2 {
        let ack = http
            .post(&endpoint)
            .bearer_auth(token_for(APP))
            .json(&activity)
            .send()
            .await
            .unwrap();
        assert_eq!(ack.status(), StatusCode::OK);
    }
    assert!(matches!(
        service.run_once().await.unwrap(),
        WorkOutcome::ReplyStored { .. }
    ));
    let request = fixture.request("/ai/chat/completions").json();
    assert_eq!(
        request["messages"].as_array().unwrap().last().unwrap()["content"][0]["text"],
        "Registered Teams action"
    );
    assert!(matches!(
        service.run_once().await.unwrap(),
        WorkOutcome::Delivered { .. }
    ));
    let reply = fixture
        .request("/connector/v3/conversations/a:private/activities/outgoing-2")
        .json();
    assert_eq!(
        reply["attachments"][0]["content"]["actions"][0]["data"]["rf_action"],
        "rf_action_review"
    );
    assert_eq!(service.run_once().await.unwrap(), WorkOutcome::Idle);
    assert!(service
        .supports("assistant", "teams", Capability::ActionMenus)
        .unwrap());
    let mut selection = activity;
    selection["id"] = json!("menu-selection");
    selection["value"] = json!({"rf_menu":"rf_menu_urgency","rf_menu_urgency":"rf_action_urgent"});
    let ack = http
        .post(&endpoint)
        .bearer_auth(token_for(APP))
        .json(&selection)
        .send()
        .await
        .unwrap();
    assert_eq!(ack.status(), StatusCode::OK);
    assert!(matches!(
        service.run_once().await.unwrap(),
        WorkOutcome::ReplyStored { .. }
    ));
    let request = fixture.request("/ai/chat/completions").json();
    assert_eq!(
        request["messages"].as_array().unwrap().last().unwrap()["content"][0]["text"],
        "Registered Teams menu choice"
    );
    assert!(matches!(
        service.run_once().await.unwrap(),
        WorkOutcome::Delivered { .. }
    ));
    let reply = fixture
        .request("/connector/v3/conversations/a:private/activities/outgoing-2")
        .json();
    assert_eq!(
        reply["attachments"][1]["content"]["body"][0]["type"],
        "Input.ChoiceSet"
    );

    let account = LinkedAccount {
        account_tenant: "fixture-app".into(),
        account_id: "owner".into(),
    };
    let code = service
        .issue_link_code(
            "assistant",
            "teams",
            TENANT,
            &account,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let mut linking = selection;
    linking["value"] = Value::Null;
    linking["text"] = json!(code);
    linking["id"] = json!("linking-message");
    let ack = http
        .post(&endpoint)
        .bearer_auth(token_for(APP))
        .json(&linking)
        .send()
        .await
        .unwrap();
    assert_eq!(ack.status(), StatusCode::OK);
    let reply = fixture
        .request("/connector/v3/conversations/a:private/activities/linking-message")
        .json();
    assert_eq!(reply["text"], "Your account is linked.");
    assert_eq!(
        service
            .linked_account("assistant", "teams", &Principal::new(TENANT, "teams-alice"))
            .await
            .unwrap(),
        Some(account)
    );
    assert_eq!(service.run_once().await.unwrap(), WorkOutcome::Idle);
    fixture.finished();
}

#[tokio::test]
async fn authenticated_web_review_preserves_approval_arguments_and_scopes_history() {
    use rf_ai::{Conversations, ReviewedTurn, Thread, Tool};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut fixture = HttpFixture::start([
        Json(json!({
            "id":"first", "model":"chat-model", "choices":[{"finish_reason":"tool_calls","message":{"content":null,
                "tool_calls":[{"id":"call-review","type":"function","function":{"name":"preview","arguments":"{\"text\":\"original\"}"}}]
            }}]
        })).into_response(),
        assistant_response("The tool read original."),
    ]).await;
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    let scratch = Scratch::new();
    let store = ConversationStore::open(scratch.path.join("reviews.sqlite"))
        .await
        .unwrap();
    let provider = OpenAiProvider::new("fixture").with_base_url(&fixture.server.url);
    let chats = Conversations::new(provider, store, "web-review")
        .unwrap()
        .model("chat-model")
        .approval_tool(
            Tool::new("preview", "Preview text", json!({"type":"object"})),
            "v1",
            move |call| {
                assert_eq!(call.arguments["text"], "original");
                assert_eq!(call.owner, "alice");
                counter.fetch_add(1, Ordering::SeqCst);
                async { Ok("original".into()) }
            },
        )
        .unwrap();
    let web = WebChat::new(|headers| {
        let credential = headers.get("authorization")?.to_str().ok()?;
        match credential {
            "Bearer local-alice" => Some(Principal::new("tenant", "alice")),
            "Bearer local-bob" => Some(Principal::new("tenant", "bob")),
            _ => None,
        }
    });
    let server = Server::start(web.review_router(chats)).await;
    let http = reqwest::Client::new();
    let thread: Thread = http
        .post(format!("{}/threads", server.url))
        .bearer_auth("local-alice")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let thread_url = format!("{}/threads/{}", server.url, thread.id);
    let turn: ReviewedTurn = http
        .post(format!("{thread_url}/turns"))
        .bearer_auth("local-alice")
        .json(&json!({"prompt":"Preview that value","revision":0}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ReviewedTurn::AwaitingApproval(review) = turn else {
        panic!("expected pending review")
    };
    assert_eq!(review.arguments["text"], "original");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture.request("/chat/completions").json()["parallel_tool_calls"],
        false
    );
    let approve = format!("{thread_url}/approvals/{}/decision", review.id);
    let unauthorized = http
        .post(&approve)
        .bearer_auth("local-bob")
        .json(&json!({"decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::NOT_FOUND);
    let accepted = http
        .post(&approve)
        .bearer_auth("local-alice")
        .json(&json!({"decision":"approve"}))
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let resumed = http
        .post(format!("{thread_url}/approvals/{}/resume", review.id))
        .bearer_auth("local-alice")
        .send()
        .await
        .unwrap();
    assert_eq!(resumed.status(), StatusCode::OK);
    let final_turn: Value = resumed.json().await.unwrap();
    assert_eq!(
        final_turn["response"]["content"][0]["text"],
        "The tool read original."
    );
    assert_eq!(
        fixture.request("/chat/completions").json()["tool_choice"],
        "none"
    );
    let history: Value = http
        .get(format!("{thread_url}/turns"))
        .bearer_auth("local-alice")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(history[0]["revision"], 1);
}

#[tokio::test]
async fn telegram_group_requires_allowlisted_chat_and_leading_mention_and_sends_link_card() {
    use rf_ai::converse::LinkCard;

    let mut fixture = HttpFixture::start([
        assistant_response("Group answer"),
        Json(json!({"ok":true})).into_response(),
    ])
    .await;
    let scratch = Scratch::new();
    let store = ConversationStore::open(scratch.path.join("group.sqlite"))
        .await
        .unwrap();
    let adapter = Telegram::new("987:local-bot", TG_SECRET)
        .unwrap()
        .allow_groups("@testbot", vec![-44])
        .unwrap()
        .with_card(
            LinkCard::new(
                "Review the answer",
                "Guide",
                "https://docs.example.test/guide",
            )
            .unwrap(),
        )
        .with_base_url(&fixture.server.url)
        .unwrap();
    let provider = OpenAiProvider::new("").with_base_url(format!("{}/ai", fixture.server.url));
    let service = Arc::new(
        Converse::new(store)
            .await
            .unwrap()
            .register("assistant", "telegram", provider, "test", "Test", adapter)
            .unwrap(),
    );
    let server = Server::start(service.router()).await;
    let http = reqwest::Client::new();
    let message = |id: i64, prompt: &str| {
        http.post(format!("{}/converse/assistant/telegram", server.url))
            .header("x-telegram-bot-api-secret-token", TG_SECRET)
            .json(&json!({"update_id":8,"message":{
                "chat":{"type":"supergroup","id":id},"from":{"id":55,"is_bot":false},
                "message_id":14,"message_thread_id":3,"text":prompt
            }}))
    };
    assert_eq!(
        message(-45, "@testbot question")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        message(-44, "question @testbot")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(service.run_once().await.unwrap(), WorkOutcome::Idle);
    let receipt = accepted(
        message(-44, "@TestBot Group question")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        service.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: receipt.id.clone()
        }
    );
    assert_eq!(
        service.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: receipt.id }
    );
    assert_eq!(
        fixture.request("/ai/chat/completions").json()["messages"][1]["content"][0]["text"],
        "Group question"
    );
    let outbound = fixture.request("/bot987:local-bot/sendMessage").json();
    assert_eq!(outbound["chat_id"], -44);
    assert_eq!(outbound["message_thread_id"], 3);
    assert_eq!(
        outbound["reply_markup"]["inline_keyboard"][0][0]["url"],
        "https://docs.example.test/guide"
    );
    fixture.finished();
}

#[tokio::test]
async fn expired_worker_claim_counts_toward_the_attempt_budget() {
    let mut fixture = HttpFixture::start([]).await;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let store = ConversationStore::from_pool(pool.clone()).await.unwrap();
    let provider = OpenAiProvider::new("").with_base_url(&fixture.server.url);
    let service = Arc::new(
        Converse::new(store)
            .await
            .unwrap()
            .worker_options(WorkerOptions {
                max_attempts: 1,
                ..WorkerOptions::default()
            })
            .unwrap()
            .register(
                "assistant",
                "web",
                provider,
                "fixture",
                "Instructions",
                WebChat::bearer_token(AUTH.into(), Principal::new("fixture", "alice")).unwrap(),
            )
            .unwrap(),
    );
    let server = Server::start(service.router()).await;
    let client = reqwest::Client::new();
    let endpoint = format!("{}/converse/assistant/web", server.url);
    let receipt = accepted(
        client
            .post(&endpoint)
            .bearer_auth(AUTH)
            .json(&json!({"thread_id":"crashed-thread","event_id":"first","text":"task"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    sqlx::query("UPDATE rf_converse_jobs SET token = 'fixture', lease_until = unixepoch() - 1, attempts = 1 WHERE id = ?")
        .bind(&receipt.id).execute(&pool).await.unwrap();
    assert_eq!(
        service.run_once().await.unwrap(),
        WorkOutcome::Failed {
            id: receipt.id.clone()
        }
    );
    assert_eq!(service.run_once().await.unwrap(), WorkOutcome::Idle);
    let status: JobStatus = client
        .get(format!("{endpoint}/jobs/{}", receipt.id))
        .bearer_auth(AUTH)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status.phase, JobPhase::Failed);
    fixture.finished();
}

#[tokio::test]
async fn scheduled_and_programmatic_slack_turns_are_durable_and_idempotent() {
    use rf_ai::converse::{ScheduleCadence, ScheduleDays, ScheduledTurn, TurnTarget};

    let mut fixture = HttpFixture::start([
        assistant_response("Daily answer"),
        Json(json!({"ok":true})).into_response(),
        assistant_response("Manual answer"),
        Json(json!({"ok":true})).into_response(),
        assistant_response("Triggered answer"),
        Json(json!({"ok":true})).into_response(),
    ])
    .await;
    let scratch = Scratch::new();
    let database = scratch.path.join("scheduled-converse.sqlite");
    let target = TurnTarget {
        principal: Principal::new(TEAM, "fixture-scheduler"),
        thread_key: "schedule/CHANNEL".into(),
        destination: json!({"channel":"CHANNEL", "thread_ts":"1500000000.000056"}),
    };
    let open = || async {
        Converse::new(ConversationStore::open(&database).await.unwrap())
            .await
            .unwrap()
            .register(
                "assistant",
                "slack",
                OpenAiProvider::new("test-ai-token")
                    .with_base_url(format!("{}/ai", fixture.server.url)),
                "chat-model",
                "Be brief.",
                Slack::new(TEAM, SLACK_SECRET, "test-slack-token")
                    .unwrap()
                    .with_base_url(&format!("{}/slack", fixture.server.url))
                    .unwrap(),
            )
            .unwrap()
            .schedule(ScheduledTurn {
                name: "morning".into(),
                bot: "assistant".into(),
                connection: "slack".into(),
                target: target.clone(),
                prompt: "Scheduled job".into(),
                cadence: ScheduleCadence::parse("09:00", "Europe/Zurich", ScheduleDays::Weekdays)
                    .unwrap(),
            })
            .unwrap()
    };
    let scheduler = open().await;
    assert_eq!(scheduler.schedules().count(), 1);
    for sometime in ["2026-12-27T08:00:00Z", "2026-12-28T08:01:00Z"] {
        assert!(scheduler
            .dispatch_schedules_at(sometime.parse().unwrap())
            .await
            .unwrap()
            .is_empty());
    }
    let slot = "2026-12-28T08:00:00Z".parse().unwrap();
    let daily = scheduler
        .dispatch_schedules_at(slot)
        .await
        .unwrap()
        .remove(0);
    assert!(!daily.duplicate);
    drop(scheduler);

    let worker = open().await;
    let duplicate = worker.dispatch_schedules_at(slot).await.unwrap().remove(0);
    assert_eq!(daily.id, duplicate.id);
    assert!(duplicate.duplicate);
    let manual = worker
        .run_schedule("assistant", "morning", "manual-1")
        .await
        .unwrap();
    assert!(
        worker
            .run_schedule("assistant", "morning", "manual-1")
            .await
            .unwrap()
            .duplicate
    );
    let prompted = worker
        .prompt(
            "assistant",
            "slack",
            target.clone(),
            "app-event",
            "Application prompt",
        )
        .await
        .unwrap();
    assert!(
        worker
            .prompt(
                "assistant",
                "slack",
                target,
                "app-event",
                "Ignored duplicate"
            )
            .await
            .unwrap()
            .duplicate
    );
    for (receipt, answer) in [
        (daily, "Daily answer"),
        (manual, "Manual answer"),
        (prompted, "Triggered answer"),
    ] {
        assert_eq!(
            worker.run_once().await.unwrap(),
            WorkOutcome::ReplyStored {
                id: receipt.id.clone()
            }
        );
        fixture.request("/ai/chat/completions");
        assert_eq!(
            worker.run_once().await.unwrap(),
            WorkOutcome::Delivered { id: receipt.id }
        );
        let delivered = fixture.request("/slack/chat.postMessage");
        assert_eq!(delivered.json()["channel"], "CHANNEL");
        assert_eq!(delivered.json()["text"], answer);
    }
    assert_eq!(worker.run_once().await.unwrap(), WorkOutcome::Idle);
    fixture.finished();
}

#[tokio::test]
async fn slack_and_telegram_use_native_message_operations() {
    use rf_ai::converse::{AdapterError, SlackMessageId, TelegramMessageId};

    let mut fixture = HttpFixture::start([
        Json(json!({"ok":true,"channel":"CAPP","ts":"1500000000.000001"})).into_response(),
        Json(json!({"ok":true})).into_response(),
        Json(json!({"ok":true})).into_response(),
        Json(
            json!({"ok":true,"messages":[{"ts":"1500000000.000001", "text":"edited"}],
            "response_metadata":{"next_cursor":"token=="}}),
        )
        .into_response(),
        Json(json!({"ok":true,"messages":[{"ts":"1500000000.000002", "text":"second"}]}))
            .into_response(),
        Json(json!({"ok":true})).into_response(),
        Json(json!({"ok":false,"error":"message_not_found"})).into_response(),
        Json(json!({"ok":true,"result":{"message_id":31,"chat":{"id":-700}}})).into_response(),
        Json(json!({"ok":true})).into_response(),
        Json(json!({"ok":true})).into_response(),
        Json(json!({"ok":true})).into_response(),
        Json(json!({"ok":true})).into_response(),
        Json(json!({"ok":true})).into_response(),
    ])
    .await;
    let slack = Slack::new(TEAM, SLACK_SECRET, "test-slack-token")
        .unwrap()
        .restrict_channels(vec!["CAPP".into()])
        .with_base_url(&format!("{}/slack", fixture.server.url))
        .unwrap();
    assert!(matches!(
        slack.post_message("CDENIED", None, "unapproved").await,
        Err(AdapterError::Unauthorized)
    ));
    let thread = SlackMessageId::new("CAPP", "1500000000.000000").unwrap();
    let id = slack
        .post_message("CAPP", Some(&thread), "posted")
        .await
        .unwrap();
    assert_eq!(id.timestamp(), "1500000000.000001");
    assert_eq!(
        fixture.request("/slack/chat.postMessage").json()["thread_ts"],
        thread.timestamp()
    );
    slack.edit_message(&id, "edited").await.unwrap();
    assert_eq!(
        fixture.request("/slack/chat.update").json()["ts"],
        id.timestamp()
    );
    slack.react(&id, "thumbsup", true).await.unwrap();
    assert_eq!(
        fixture.request("/slack/reactions.add").json()["timestamp"],
        id.timestamp()
    );
    let history = slack.history("CAPP", None, 3).await.unwrap();
    assert_eq!(history.messages[0].text, "edited");
    let recorded = fixture.request("/slack/conversations.history");
    assert_eq!(recorded.method, reqwest::Method::GET);
    assert_eq!(recorded.headers["authorization"], "Bearer test-slack-token");
    assert_eq!(recorded.query.unwrap(), "channel=CAPP&limit=3");
    let history = slack
        .thread_history(&thread, history.next_cursor.as_deref(), 3)
        .await
        .unwrap();
    assert_eq!(history.messages[0].text, "second");
    let recorded = fixture.request("/slack/conversations.replies");
    assert_eq!(
        recorded.query.unwrap(),
        "channel=CAPP&limit=3&ts=1500000000.000000&cursor=token%3D%3D"
    );
    slack.react(&id, "thumbsup", false).await.unwrap();
    fixture.request("/slack/reactions.remove");
    assert!(matches!(
        slack.delete_message(&id).await,
        Err(AdapterError::Delivery)
    ));
    fixture.request("/slack/chat.delete");

    let telegram = Telegram::new("12345:test-bot", TG_SECRET)
        .unwrap()
        .allow_groups("@assistant", vec![-700])
        .unwrap()
        .with_base_url(&format!("{}/telegram", fixture.server.url))
        .unwrap();
    assert!(matches!(
        telegram.typing(-123, None).await,
        Err(AdapterError::Unauthorized)
    ));
    let id = telegram
        .post_message(-700, Some(9), "posted")
        .await
        .unwrap();
    assert_eq!(
        id,
        TelegramMessageId {
            chat: -700,
            message: 31
        }
    );
    assert_eq!(
        fixture
            .request("/telegram/bot12345:test-bot/sendMessage")
            .json()["message_thread_id"],
        9
    );
    telegram.edit_message(id, "edited").await.unwrap();
    assert_eq!(
        fixture
            .request("/telegram/bot12345:test-bot/editMessageText")
            .json()["message_id"],
        31
    );
    telegram.react(id, Some("👍")).await.unwrap();
    assert_eq!(
        fixture
            .request("/telegram/bot12345:test-bot/setMessageReaction")
            .json()["reaction"][0]["emoji"],
        "👍"
    );
    telegram.react(id, None).await.unwrap();
    assert_eq!(
        fixture
            .request("/telegram/bot12345:test-bot/setMessageReaction")
            .json()["reaction"],
        json!([])
    );
    telegram.typing(-700, Some(9)).await.unwrap();
    assert_eq!(
        fixture
            .request("/telegram/bot12345:test-bot/sendChatAction")
            .json()["action"],
        "typing"
    );
    telegram.delete_message(id).await.unwrap();
    assert_eq!(
        fixture
            .request("/telegram/bot12345:test-bot/deleteMessage")
            .json()["chat_id"],
        -700
    );
    fixture.finished();
}

#[tokio::test]
async fn signed_slack_commands_and_platform_button_clicks_enqueue_authorized_turns() {
    use rf_ai::converse::{ActionButton, ActionMenu, Capability};

    let mut fixture = HttpFixture::start([
        assistant_response("Slack action complete"),
        Json(json!({"ok":true})).into_response(),
        assistant_response("Slack command complete"),
        Json(json!({"ok":true})).into_response(),
        assistant_response("Slack menu complete"),
        Json(json!({"ok":true})).into_response(),
        assistant_response("Telegram action complete"),
        Json(json!({"ok":true})).into_response(),
    ])
    .await;
    let scratch = Scratch::new();
    let store = ConversationStore::open(scratch.path.join("interactions.sqlite"))
        .await
        .unwrap();
    let provider =
        OpenAiProvider::new("test-ai-token").with_base_url(format!("{}/ai", fixture.server.url));
    let action = ActionButton::new("status", "Get status", "Registered status prompt").unwrap();
    let app = Arc::new(
        Converse::new(store)
            .await
            .unwrap()
            .register(
                "assistant",
                "slack",
                provider.clone(),
                "chat-model",
                "Keep it brief.",
                Slack::new(TEAM, SLACK_SECRET, "test-slack-token")
                    .unwrap()
                    .with_base_url(&format!("{}/slack", fixture.server.url))
                    .unwrap()
                    .restrict_channels(vec!["CAPP".into()])
                    .with_action_buttons(vec![action.clone()])
                    .unwrap()
                    .with_action_menus(vec![ActionMenu::new(
                        "priority",
                        "Choose priority",
                        vec![
                            ActionButton::new("high", "High", "Registered high priority").unwrap(),
                        ],
                    )
                    .unwrap()])
                    .unwrap()
                    .with_command("/summary", "Registered command prompt")
                    .unwrap(),
            )
            .unwrap()
            .register(
                "assistant",
                "telegram",
                provider,
                "chat-model",
                "Keep it brief.",
                Telegram::new("12345:test-bot", TG_SECRET)
                    .unwrap()
                    .with_base_url(&format!("{}/telegram", fixture.server.url))
                    .unwrap()
                    .allow_groups("@assistant", vec![-700])
                    .unwrap()
                    .with_action_buttons(vec![action])
                    .unwrap(),
            )
            .unwrap(),
    );
    assert!(app
        .supports("assistant", "slack", Capability::ActionMenus)
        .unwrap());
    let listener = Server::start(app.router()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let slack_payload = json!({
        "type":"block_actions", "team":{"id":TEAM}, "channel":{"id":"CAPP"}, "user":{"id":"ALICE"},
        "container":{"type":"message","message_ts":"1500000000.000001"},
        "message":{"thread_ts":"1500000000.000000"},
        "actions":[{"type":"button","action_id":"rf_action_status","action_ts":"1500000001.000001","value":"ignore arbitrary value"}],
        "response_url":"https://ignored.invalid/credentials"
    });
    let mut encoded = reqwest::Url::parse("http://fixture.invalid/").unwrap();
    encoded
        .query_pairs_mut()
        .append_pair("payload", &slack_payload.to_string());
    let encoded = encoded.query().unwrap().to_owned();
    let signed_form = |form: String, authentic: bool| {
        let tick = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string();
        let signature = signature(
            SLACK_SECRET,
            &[b"v0:", tick.as_bytes(), b":", form.as_bytes()],
        );
        client
            .post(format!("{}/converse/assistant/slack", listener.url))
            .header("x-slack-request-timestamp", tick)
            .header(
                "x-slack-signature",
                if authentic {
                    format!("v0={signature}")
                } else {
                    "v0=0000".into()
                },
            )
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form)
    };
    assert_eq!(
        signed_form(encoded.clone(), false)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for _ in 0..2 {
        let ack = signed_form(encoded.clone(), true).send().await.unwrap();
        assert_eq!(ack.status(), StatusCode::OK);
        assert!(ack.bytes().await.unwrap().is_empty());
    }
    let command = format!("team_id={TEAM}&channel_id=CAPP&user_id=ALICE&trigger_id=happy-path&command=%2Fsummary&text=ignored");
    assert_eq!(
        signed_form(command, true).send().await.unwrap().status(),
        StatusCode::OK
    );

    for (choice, event_time) in [
        ("not-configured", "1500000001.000002"),
        ("rf_action_high", "1500000001.000003"),
    ] {
        let mut chosen = slack_payload.clone();
        chosen["actions"] = json!([{"type":"static_select","action_id":"rf_menu_priority",
            "action_ts":event_time,"selected_option":{"value":choice}}]);
        let mut encoded = reqwest::Url::parse("http://fixture.invalid/").unwrap();
        encoded
            .query_pairs_mut()
            .append_pair("payload", &chosen.to_string());
        assert_eq!(
            signed_form(encoded.query().unwrap().to_owned(), true)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    let telegram = |chat| {
        json!({
            "update_id":321,
            "callback_query":{
                "id":"query-123", "from":{"id":42},
                "message":{"chat":{"type":"supergroup","id":chat},"message_id":99,"message_thread_id":7},
                "data":"rf_action_status"
            }
        })
    };
    let telegram_request = |chat, secret| {
        client
            .post(format!("{}/converse/assistant/telegram", listener.url))
            .header("x-telegram-bot-api-secret-token", secret)
            .json(&telegram(chat))
    };
    assert_eq!(
        telegram_request(-700, "invalid")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let ignored = telegram_request(-900, TG_SECRET).send().await.unwrap();
    assert_eq!(ignored.status(), StatusCode::OK);
    assert!(ignored.bytes().await.unwrap().is_empty());
    for _ in 0..2 {
        let ack = telegram_request(-700, TG_SECRET).send().await.unwrap();
        assert_eq!(ack.status(), StatusCode::OK);
        assert_eq!(
            ack.json::<Value>().await.unwrap(),
            json!({"method":"answerCallbackQuery","callback_query_id":"query-123"})
        );
    }

    for (prompt, reply_path, answer) in [
        (
            "Registered status prompt",
            "/slack/chat.postMessage",
            "Slack action complete",
        ),
        (
            "Registered command prompt",
            "/slack/chat.postMessage",
            "Slack command complete",
        ),
        (
            "Registered high priority",
            "/slack/chat.postMessage",
            "Slack menu complete",
        ),
        (
            "Registered status prompt",
            "/telegram/bot12345:test-bot/sendMessage",
            "Telegram action complete",
        ),
    ] {
        assert!(matches!(
            app.run_once().await.unwrap(),
            WorkOutcome::ReplyStored { .. }
        ));
        let input = fixture.request("/ai/chat/completions").json();
        assert_eq!(
            input["messages"].as_array().unwrap().last().unwrap()["content"][0]["text"],
            prompt
        );
        assert!(matches!(
            app.run_once().await.unwrap(),
            WorkOutcome::Delivered { .. }
        ));
        let reply = fixture.request(reply_path).json();
        assert_eq!(reply["text"], answer);
        if reply_path.starts_with("/slack") {
            assert_eq!(
                reply["blocks"][1]["elements"][0]["action_id"],
                "rf_action_status"
            );
        } else {
            assert_eq!(
                reply["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
                "rf_action_status"
            );
            assert_eq!(reply["message_thread_id"], 7);
        }
    }
    assert_eq!(app.run_once().await.unwrap(), WorkOutcome::Idle);
    fixture.finished();
}

#[tokio::test]
async fn authenticated_slack_followups_require_a_persistent_owner_scoped_subscription() {
    let mut fixture = HttpFixture::start([
        assistant_response("Follow-up"),
        Json(json!({"ok":true})).into_response(),
    ])
    .await;
    let scratch = Scratch::new();
    let database = scratch.path.join("subscribed.sqlite");
    let open = || async {
        Arc::new(
            Converse::new(ConversationStore::open(&database).await.unwrap())
                .await
                .unwrap()
                .register(
                    "assistant",
                    "slack",
                    OpenAiProvider::new("test-ai-token")
                        .with_base_url(format!("{}/ai", fixture.server.url)),
                    "chat-model",
                    "Be brief.",
                    Slack::new(TEAM, SLACK_SECRET, "test-slack-token")
                        .unwrap()
                        .with_base_url(&format!("{}/slack", fixture.server.url))
                        .unwrap()
                        .restrict_channels(vec!["CAPP".into()]),
                )
                .unwrap(),
        )
    };
    let new_message = |user, event_id| {
        json!({"type":"event_callback","team_id":TEAM,"event_id":event_id,
        "event":{"type":"message","channel":"CAPP","channel_type":"channel",
        "user":user,"thread_ts":"1500000000.000001","ts":"1500000000.000002","text":"Thread follow-up"}})
    };
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let tick = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let principal = Principal::new(TEAM, "ALICE");
    let thread = "CAPP/1500000000.000001";
    let service = open().await;
    let listener = Server::start(service.router()).await;
    let response = slack_request(&client, &listener.url, new_message("ALICE", "first"), tick)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(service.run_once().await.unwrap(), WorkOutcome::Idle);
    service
        .set_subscribed("assistant", "slack", &principal, thread, true)
        .await
        .unwrap();
    drop(listener);
    drop(service);

    let service = open().await;
    assert!(service
        .is_subscribed("assistant", "slack", &principal, thread)
        .await
        .unwrap());
    let listener = Server::start(service.router()).await;
    let response = slack_request(
        &client,
        &listener.url,
        new_message("BOB", "other-owner"),
        tick,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let queued = accepted(
        slack_request(&client, &listener.url, new_message("ALICE", "next"), tick)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        service.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: queued.id.clone()
        }
    );
    fixture.request("/ai/chat/completions");
    assert_eq!(
        service.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: queued.id }
    );
    assert_eq!(
        fixture.request("/slack/chat.postMessage").json()["thread_ts"],
        "1500000000.000001"
    );
    service
        .set_subscribed("assistant", "slack", &principal, thread, false)
        .await
        .unwrap();
    let response = slack_request(
        &client,
        &listener.url,
        new_message("ALICE", "after-removal"),
        tick,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(service.run_once().await.unwrap(), WorkOutcome::Idle);
    fixture.finished();
}

#[tokio::test]
async fn private_telegram_links_are_single_use_tenant_scoped_and_survive_restart() {
    use rf_ai::converse::LinkedAccount;

    let mut fixture = HttpFixture::start([Json(json!({"ok":true})).into_response()]).await;
    let scratch = Scratch::new();
    let database = scratch.path.join("account-link.sqlite");
    let fixture_url = fixture.server.url.clone();
    let open = || async {
        let service = Converse::new(ConversationStore::open(&database).await.unwrap())
            .await
            .unwrap();
        Arc::new(
            service
                .register(
                    "assistant",
                    "telegram",
                    OpenAiProvider::new("test-ai-token").with_base_url(format!("{fixture_url}/ai")),
                    "chat-model",
                    "Be brief.",
                    Telegram::new("12345:test-bot", TG_SECRET)
                        .unwrap()
                        .with_base_url(&format!("{fixture_url}/telegram"))
                        .unwrap()
                        .allow_groups("@assistant", vec![-700])
                        .unwrap(),
                )
                .unwrap()
                .with_account_linking(),
        )
    };
    let app = open().await;
    let listener = Server::start(app.router()).await;
    let account = LinkedAccount {
        account_tenant: "app-tenant".into(),
        account_id: "fixture-app-user".into(),
    };
    let wrong = LinkedAccount {
        account_tenant: "other-tenant".into(),
        account_id: "fixture-app-user".into(),
    };
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let send = |base: String, code: String, user, chat, kind, update_id, secret| {
        client
            .post(format!("{base}/converse/assistant/telegram"))
            .header("x-telegram-bot-api-secret-token", secret)
            .json(&json!({"update_id":update_id, "message":{
                "chat":{"id":chat,"type":kind},"from":{"id":user},"message_id":50,
                "text":format!("/start {code}")
            }}))
    };
    let code = app
        .issue_link_code(
            "assistant",
            "telegram",
            "telegram",
            &account,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let response = send(
        listener.url.clone(),
        code.clone(),
        1,
        -700,
        "supergroup",
        1,
        TG_SECRET,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = send(listener.url.clone(), code, 1, 1, "private", 2, TG_SECRET)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(app
        .linked_account("assistant", "telegram", &Principal::new("telegram", "1"))
        .await
        .unwrap()
        .is_none());

    let code = app
        .issue_link_code(
            "assistant",
            "telegram",
            "telegram",
            &account,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let response = send(
        listener.url.clone(),
        code.clone(),
        2,
        2,
        "private",
        3,
        "forged",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = send(
        listener.url.clone(),
        code.clone(),
        1,
        1,
        "private",
        4,
        TG_SECRET,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let confirmation = fixture
        .request("/telegram/bot12345:test-bot/sendMessage")
        .json();
    assert_eq!(confirmation["chat_id"], 1);
    assert_eq!(confirmation["text"], "Your account is linked.");
    assert!(!confirmation.to_string().contains(&code));
    let response = send(listener.url.clone(), code, 2, 2, "private", 5, TG_SECRET)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(listener);
    drop(app);

    let restarted = open().await;
    let principal = Principal::new("telegram", "1");
    assert_eq!(
        restarted
            .linked_account("assistant", "telegram", &principal)
            .await
            .unwrap(),
        Some(account.clone())
    );
    assert!(restarted
        .linked_account("assistant", "telegram", &Principal::new("telegram", "2"))
        .await
        .unwrap()
        .is_none());
    assert!(!restarted
        .unlink_account("assistant", "telegram", &principal, &wrong)
        .await
        .unwrap());
    assert!(restarted
        .unlink_account("assistant", "telegram", &principal, &account)
        .await
        .unwrap());
    assert_eq!(restarted.run_once().await.unwrap(), WorkOutcome::Idle);
    fixture.finished();
}

#[tokio::test]
async fn authenticated_platform_reaction_callbacks_trigger_only_registered_additions() {
    let mut fixture = HttpFixture::start([
        Json(json!({"ok":true})).into_response(),
        assistant_response("Acknowledged Slack"),
        Json(json!({"ok":true})).into_response(),
        assistant_response("Acknowledged Telegram"),
        Json(json!({"ok":true})).into_response(),
    ])
    .await;
    let scratch = Scratch::new();
    let telegram = Telegram::new("12345:test-bot", TG_SECRET)
        .unwrap()
        .with_base_url(&format!("{}/telegram", fixture.server.url))
        .unwrap()
        .allow_groups("@assistant", vec![-700])
        .unwrap()
        .with_reaction("👍", "Approved group reaction")
        .unwrap();
    telegram
        .set_webhook("https://fixture.invalid/telegram")
        .await
        .unwrap();
    assert_eq!(
        fixture
            .request("/telegram/bot12345:test-bot/setWebhook")
            .json()["allowed_updates"],
        json!(["message", "message_reaction"])
    );
    let store = ConversationStore::open(scratch.path.join("reactions.sqlite"))
        .await
        .unwrap();
    let provider =
        OpenAiProvider::new("test-ai-token").with_base_url(format!("{}/ai", fixture.server.url));
    let app = Arc::new(
        Converse::new(store)
            .await
            .unwrap()
            .register(
                "assistant",
                "slack",
                provider.clone(),
                "chat-model",
                "Be brief.",
                Slack::new(TEAM, SLACK_SECRET, "test-slack-token")
                    .unwrap()
                    .with_base_url(&format!("{}/slack", fixture.server.url))
                    .unwrap()
                    .restrict_channels(vec!["CAPP".into()])
                    .with_reaction("+1", "Approved workspace reaction")
                    .unwrap(),
            )
            .unwrap()
            .register(
                "assistant",
                "telegram",
                provider,
                "chat-model",
                "Be brief.",
                telegram,
            )
            .unwrap(),
    );
    let listener = Server::start(app.router()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let tick = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let slack = json!({"type":"event_callback","team_id":TEAM,"event_id":"reaction",
        "event":{"type":"reaction_added","user":"ALICE","reaction":"+1",
        "item":{"type":"message","channel":"CAPP","ts":"1500000000.000001"}}});
    for _ in 0..2 {
        assert_eq!(
            slack_request(&client, &listener.url, slack.clone(), tick)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    let telegram = |id, old| {
        json!({
            "update_id":id, "message_reaction":{
                "chat":{"id":-700, "type":"supergroup"},"message_id":37,
                "user":{"id":42},"old_reaction":old,"new_reaction":[{"type":"emoji","emoji":"👍"}]
            }
        })
    };
    for event in [
        telegram(9, json!([{"type":"emoji","emoji":"👍"}])),
        telegram(10, json!([])),
        telegram(10, json!([])),
    ] {
        assert_eq!(
            client
                .post(format!("{}/converse/assistant/telegram", listener.url))
                .header("x-telegram-bot-api-secret-token", TG_SECRET)
                .json(&event)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    for (prompt, path) in [
        ("Approved workspace reaction", "/slack/chat.postMessage"),
        (
            "Approved group reaction",
            "/telegram/bot12345:test-bot/sendMessage",
        ),
    ] {
        assert!(matches!(
            app.run_once().await.unwrap(),
            WorkOutcome::ReplyStored { .. }
        ));
        assert_eq!(
            fixture.request("/ai/chat/completions").json()["messages"][1]["content"][0]["text"],
            prompt
        );
        assert!(matches!(
            app.run_once().await.unwrap(),
            WorkOutcome::Delivered { .. }
        ));
        fixture.request(path);
    }
    assert_eq!(app.run_once().await.unwrap(), WorkOutcome::Idle);
    fixture.finished();
}

#[tokio::test]
async fn web_debounce_merges_one_thread_and_keeps_replay_receipts_after_restart() {
    let mut fixture = HttpFixture::start([
        assistant_response("One answer for both messages"),
        assistant_response("Isolated answer"),
    ])
    .await;
    let scratch = Scratch::new();
    let database = scratch.path.join("deferred-batch.sqlite");
    let fixture_url = fixture.server.url.clone();
    let open = || async {
        Arc::new(
            Converse::new(ConversationStore::open(&database).await.unwrap())
                .await
                .unwrap()
                .register(
                    "assistant",
                    "web",
                    OpenAiProvider::new("test-ai-token").with_base_url(format!("{fixture_url}/ai")),
                    "chat-model",
                    "Be brief.",
                    WebChat::new(
                        |headers| match headers.get("authorization")?.to_str().ok()? {
                            "Bearer alice-fixture" => Some(Principal::new("tenant", "alice")),
                            "Bearer bob-fixture" => Some(Principal::new("tenant", "bob")),
                            _ => None,
                        },
                    ),
                )
                .unwrap()
                .debounce("assistant", "web", Duration::from_secs(3))
                .unwrap(),
        )
    };
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let app = open().await;
    let listener = Server::start(app.router()).await;
    let send = |base: String, owner, id, text| {
        client
            .post(format!("{base}/converse/assistant/web"))
            .bearer_auth(owner)
            .json(&json!({"thread_id":"same-thread","event_id":id,"text":text}))
    };
    let first = accepted(
        send(
            listener.url.clone(),
            "alice-fixture",
            "one",
            "First sentence.",
        )
        .send()
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(app.run_once().await.unwrap(), WorkOutcome::Idle);
    let second = accepted(
        send(
            listener.url.clone(),
            "alice-fixture",
            "two",
            "Second sentence.",
        )
        .send()
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(first.id, second.id);
    assert!(!second.duplicate);
    let other = accepted(
        send(
            listener.url.clone(),
            "bob-fixture",
            "two",
            "Isolated sentence.",
        )
        .send()
        .await
        .unwrap(),
    )
    .await;
    assert_ne!(first.id, other.id);
    drop(listener);
    drop(app);

    let restarted = open().await;
    let listener = Server::start(restarted.router()).await;
    let replay = accepted(
        send(
            listener.url.clone(),
            "alice-fixture",
            "two",
            "Mismatched replay.",
        )
        .send()
        .await
        .unwrap(),
    )
    .await;
    assert!(replay.duplicate);
    assert_eq!(replay.id, first.id);

    let run = || async {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let result = restarted.run_once().await.unwrap();
                if result != WorkOutcome::Idle {
                    break result;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap()
    };
    assert_eq!(
        run().await,
        WorkOutcome::ReplyStored {
            id: first.id.clone()
        }
    );
    let combined = fixture.request("/ai/chat/completions").json();
    assert_eq!(
        combined["messages"][1]["content"][0]["text"],
        "First sentence.\n\nSecond sentence."
    );
    assert_eq!(
        run().await,
        WorkOutcome::Delivered {
            id: first.id.clone()
        }
    );
    assert_eq!(
        run().await,
        WorkOutcome::ReplyStored {
            id: other.id.clone()
        }
    );
    let separate = fixture.request("/ai/chat/completions").json();
    assert_eq!(
        separate["messages"][1]["content"][0]["text"],
        "Isolated sentence."
    );
    assert_eq!(run().await, WorkOutcome::Delivered { id: other.id });
    assert_eq!(restarted.run_once().await.unwrap(), WorkOutcome::Idle);
    fixture.finished();
}

#[tokio::test]
async fn authenticated_browser_uploads_reach_model_and_are_removed_after_restart() {
    use reqwest::multipart::{Form, Part};
    use rf_ai::Conversations;

    let mut fixture = HttpFixture::start([assistant_response("Attachment received")]).await;
    let scratch = Scratch::new();
    let database = scratch.path.join("attachment.sqlite");
    let fixture_url = fixture.server.url.clone();
    let open = || async {
        let provider =
            OpenAiProvider::new("test-ai-token").with_base_url(format!("{fixture_url}/ai"));
        let conversations = Conversations::new(
            provider,
            ConversationStore::open(&database).await.unwrap(),
            "web-uploads",
        )
        .unwrap()
        .model("chat-model");
        let web = WebChat::new(
            |headers| match headers.get("authorization")?.to_str().ok()? {
                "Bearer alice-uploads" => Some(Principal::new("tenant", "alice")),
                "Bearer bob-uploads" => Some(Principal::new("tenant", "bob")),
                _ => None,
            },
        );
        Server::start(web.review_router(conversations)).await
    };
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let listener = open().await;
    let thread: Value = client
        .post(format!("{}/threads", listener.url))
        .bearer_auth("alice-uploads")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let thread = thread["id"].as_str().unwrap();
    let second: Value = client
        .post(format!("{}/threads", listener.url))
        .bearer_auth("alice-uploads")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let page: Value = client
        .get(format!("{}/threads?limit=1", listener.url))
        .bearer_auth("alice-uploads")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page["threads"][0]["id"], second["id"]);
    let cursor = page["before"].as_str().unwrap();
    let older = format!("{}/threads?before={cursor}", listener.url);
    let page: Value = client
        .get(&older)
        .bearer_auth("alice-uploads")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page["threads"][0]["id"], thread);
    assert_eq!(
        client
            .get(older)
            .bearer_auth("bob-uploads")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let url = format!("{}/threads/{thread}/attachments", listener.url);
    let upload = |token, body: Vec<u8>, mime| {
        client.post(&url).bearer_auth(token).multipart(
            Form::new().part(
                "file",
                Part::bytes(body)
                    .file_name("fixture.png")
                    .mime_str(mime)
                    .unwrap(),
            ),
        )
    };
    assert_eq!(
        upload("bob-uploads", b"anything".to_vec(), "text/plain")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        upload("alice-uploads", b"not an image".to_vec(), "image/png")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        upload(
            "alice-uploads",
            vec![b'a'; 2 * 1024 * 1024 + 65_537],
            "text/plain"
        )
        .send()
        .await
        .unwrap()
        .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.resize(70_000, 0);
    let uploaded = upload("alice-uploads", png.clone(), "image/png")
        .send()
        .await
        .unwrap();
    assert_eq!(uploaded.status(), StatusCode::CREATED);
    let metadata: Value = uploaded.json().await.unwrap();
    assert_eq!(metadata["size"], 70_000);
    let attachment = metadata["id"].as_str().unwrap();
    drop(listener);

    let listener = open().await;
    let base = format!("{}/threads/{thread}", listener.url);
    let download = format!("{base}/attachments/{attachment}");
    assert_eq!(
        client
            .get(&download)
            .bearer_auth("bob-uploads")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let bytes = client
        .get(&download)
        .bearer_auth("alice-uploads")
        .send()
        .await
        .unwrap();
    assert_eq!(bytes.headers()["content-disposition"], "attachment");
    assert_eq!(bytes.bytes().await.unwrap().as_ref(), png);
    let turn = client
        .post(format!("{base}/turns"))
        .bearer_auth("alice-uploads")
        .json(&json!({"revision":0,"prompt":"Describe this file","attachments":[attachment]}))
        .send()
        .await
        .unwrap();
    assert_eq!(turn.status(), StatusCode::OK);
    let provider = fixture.request("/ai/chat/completions").json();
    assert_eq!(
        provider["messages"][0]["content"][0]["text"],
        "Describe this file"
    );
    assert!(provider["messages"][0]["content"][1]["image_url"]["url"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,iVBOR"));
    let response = client
        .delete(&download)
        .bearer_auth("alice-uploads")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        client
            .get(download)
            .bearer_auth("alice-uploads")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    fixture.finished();
}

#[tokio::test]
async fn slack_conversation_inventory_and_github_comment_actions_use_native_endpoints() {
    use rf_ai::converse::{GitHubReaction, SlackChannelKind};

    let mut fixture = HttpFixture::start([
        Json(json!({"ok":true,"channels":[{"id":"CAPP","name":"allowed"},{"id":"CDENIED","name":"hidden"}],
            "response_metadata":{"next_cursor":"opaque"}})).into_response(),
        Json(json!({"ok":true,"channel":{"id":"DTEAM"}})).into_response(),
        Json(json!({"ok":true})).into_response(),
        Json(json!({"ok":true})).into_response(),
        Json(json!({"id":75,"body":"created"})).into_response(),
        Json(json!({"id":75,"body":"updated"})).into_response(),
        Json(json!([{"id":75,"body":"updated"}])).into_response(),
        Json(json!({"id":99})).into_response(),
        StatusCode::NO_CONTENT.into_response(),
        StatusCode::NO_CONTENT.into_response(),
    ]).await;
    let slack = Slack::new(TEAM, SLACK_SECRET, "test-slack-token")
        .unwrap()
        .with_base_url(&format!("{}/slack", fixture.server.url))
        .unwrap()
        .restrict_channels(vec!["CAPP".into()]);
    let page = slack
        .channels(SlackChannelKind::Public, None, 10)
        .await
        .unwrap();
    assert_eq!(page.channels.len(), 1);
    assert_eq!(page.channels[0].id, "CAPP");
    assert_eq!(page.next_cursor.as_deref(), Some("opaque"));
    let request = fixture.request("/slack/conversations.list");
    assert_eq!(request.method, reqwest::Method::GET);
    assert!(request.query.unwrap().contains("types=public_channel"));
    assert_eq!(slack.open_direct("UFIXTURE").await.unwrap().id, "DTEAM");
    assert_eq!(
        fixture.request("/slack/conversations.open").json()["users"],
        "UFIXTURE"
    );

    slack
        .post_ephemeral("CAPP", "UFIXTURE", "Private message")
        .await
        .unwrap();
    assert_eq!(
        fixture.request("/slack/chat.postEphemeral").json()["user"],
        "UFIXTURE"
    );
    let thread = rf_ai::converse::SlackMessageId::new("CAPP", "1500000000.000001").unwrap();
    slack
        .set_status(&thread, "is preparing a reply")
        .await
        .unwrap();
    assert_eq!(
        fixture.request("/slack/assistant.threads.setStatus").json()["status"],
        "is preparing a reply"
    );

    let github = GitHub::new(
        "fixtures/repository",
        "@rustbot",
        GH_SECRET,
        "test-github-token",
    )
    .unwrap()
    .with_base_url(&format!("{}/github", fixture.server.url))
    .unwrap();
    let id = github.post_comment(8, "created").await.unwrap().id;
    assert_eq!(id, 75);
    let request = fixture.request("/github/repos/fixtures/repository/issues/8/comments");
    assert_eq!(request.headers["authorization"], "Bearer test-github-token");
    assert_eq!(request.json()["body"], "created");
    assert_eq!(
        github.edit_comment(id, "updated").await.unwrap().body,
        "updated"
    );
    assert_eq!(
        fixture
            .request("/github/repos/fixtures/repository/issues/comments/75")
            .method,
        reqwest::Method::PATCH
    );
    assert_eq!(
        github.comment_history(8, 2, 10).await.unwrap()[0].body,
        "updated"
    );
    assert_eq!(
        fixture
            .request("/github/repos/fixtures/repository/issues/8/comments")
            .query
            .unwrap(),
        "page=2&per_page=10"
    );
    let reaction = github.react(id, GitHubReaction::PlusOne).await.unwrap();
    assert_eq!(
        fixture
            .request("/github/repos/fixtures/repository/issues/comments/75/reactions")
            .json()["content"],
        "+1"
    );
    github.remove_reaction(id, reaction).await.unwrap();
    assert_eq!(
        fixture
            .request("/github/repos/fixtures/repository/issues/comments/75/reactions/99")
            .method,
        reqwest::Method::DELETE
    );
    github.delete_comment(id).await.unwrap();
    assert_eq!(
        fixture
            .request("/github/repos/fixtures/repository/issues/comments/75")
            .method,
        reqwest::Method::DELETE
    );
    fixture.finished();
}

#[tokio::test]
async fn teams_native_message_lifecycle_uses_pinned_connector_and_cached_credentials() {
    use rf_ai::converse::{AdapterError, Teams, TeamsTarget};

    let mut fixture = HttpFixture::start([
        Json(json!({"access_token":"fixture-connector-token","expires_in":3600,"token_type":"Bearer"}))
            .into_response(),
        Json(json!({"id":"activity-37"})).into_response(),
        Json(json!({"id":"activity-37"})).into_response(),
        StatusCode::NO_CONTENT.into_response(),
        StatusCode::NO_CONTENT.into_response(),
    ]).await;
    let host = &fixture.server.url;
    let teams = Teams::new(
        "1a7a6bfd-b272-4f90-bdbb-d79527f12d29",
        "fixture-app-credential",
        "bcb4fda9-d1ed-407e-acba-b02bc779e83c",
        &format!("{host}/connector"),
    )
    .unwrap()
    .with_auth_endpoints(&format!("{host}/keys"), &format!("{host}/oauth"))
    .unwrap();
    let target = TeamsTarget {
        conversation: "conversation-id".into(),
        bot: "bot-id".into(),
        recipient: "recipient-id".into(),
    };
    let other = TeamsTarget {
        conversation: "different".into(),
        ..target.clone()
    };
    let id = teams
        .post_message(&target, "Initial activity")
        .await
        .unwrap();
    let oauth = fixture.request("/oauth");
    assert_eq!(oauth.method, reqwest::Method::POST);
    let posted = fixture.request("/connector/v3/conversations/conversation-id/activities");
    assert_eq!(
        posted.headers["authorization"],
        "Bearer fixture-connector-token"
    );
    assert_eq!(posted.json()["recipient"]["id"], "recipient-id");
    assert_eq!(posted.json()["text"], "Initial activity");
    assert!(matches!(
        teams.edit_message(&other, &id, "Invalid scope").await,
        Err(AdapterError::Invalid)
    ));
    teams.edit_message(&target, &id, "Updated").await.unwrap();
    let edited =
        fixture.request("/connector/v3/conversations/conversation-id/activities/activity-37");
    assert_eq!(edited.method, reqwest::Method::PUT);
    assert_eq!(edited.json()["text"], "Updated");

    teams.typing(&target).await.unwrap();
    assert_eq!(
        fixture
            .request("/connector/v3/conversations/conversation-id/activities")
            .json()["type"],
        "typing"
    );
    teams.delete_message(&id).await.unwrap();
    assert_eq!(
        fixture
            .request("/connector/v3/conversations/conversation-id/activities/activity-37")
            .method,
        reqwest::Method::DELETE
    );
    fixture.finished();
}

#[tokio::test]
async fn github_oauth_link_checks_state_pkce_session_and_immutable_identity() {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use rf_ai::converse::{ConverseError, GitHubIdentity, LinkedAccount};
    use sha2::Digest;

    let mut fixture = HttpFixture::start([
        Json(json!({"token_type":"bearer","access_token":"fixture-user-access"})).into_response(),
        Json(json!({"id":123456,"login":"ephemeral-fixture-login"})).into_response(),
        Json(json!({"token_type":"bearer","access_token":"other-fixture-user-access"}))
            .into_response(),
        Json(json!({"id":123456,"login":"renamed-fixture-login"})).into_response(),
    ])
    .await;
    let scratch = Scratch::new();
    let base = fixture.server.url.clone();
    let database = scratch.path.join("github-identity.sqlite");
    let github = GitHubIdentity::new(
        "fixtures/repository",
        "local-fixture-client",
        "local-fixture-secret",
        "https://fixture.invalid/callback",
    )
    .unwrap()
    .with_loopback_fixture(&format!("{base}/oauth"), &format!("{base}/github"))
    .unwrap();
    let open = || async {
        Converse::new(ConversationStore::open(&database).await.unwrap())
            .await
            .unwrap()
            .register(
                "assistant",
                "github",
                OpenAiProvider::new("test-ai-token").with_base_url(format!("{base}/ai")),
                "chat-model",
                "Be brief.",
                GitHub::new(
                    "fixtures/repository",
                    "@rustbot",
                    GH_SECRET,
                    "fixture-installation-token",
                )
                .unwrap()
                .with_base_url(&format!("{base}/github"))
                .unwrap(),
            )
            .unwrap()
            .with_account_linking()
    };
    let alice = LinkedAccount {
        account_tenant: "app".into(),
        account_id: "alice".into(),
    };
    let bob = LinkedAccount {
        account_tenant: "app".into(),
        account_id: "bob".into(),
    };
    let starter = open().await;
    let url = starter
        .begin_github_link("assistant", "github", &alice, &github)
        .await
        .unwrap();
    assert_eq!(url.path(), "/oauth/authorize");
    let args = url
        .query_pairs()
        .into_owned()
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(args["code_challenge_method"], "S256");
    assert_eq!(args["redirect_uri"], "https://fixture.invalid/callback");
    drop(starter);

    let callback = open().await;
    assert!(matches!(
        callback
            .complete_github_link(
                "assistant",
                "github",
                &bob,
                &github,
                &args["state"],
                "foreign-session"
            )
            .await,
        Err(ConverseError::AccountVerification)
    ));
    assert!(matches!(
        callback
            .complete_github_link(
                "assistant",
                "github",
                &alice,
                &github,
                &"1".repeat(64),
                "forged-state"
            )
            .await,
        Err(ConverseError::AccountVerification)
    ));
    let principal = callback
        .complete_github_link(
            "assistant",
            "github",
            &alice,
            &github,
            &args["state"],
            "local-valid-code",
        )
        .await
        .unwrap();
    assert_eq!(principal.owner, "123456");
    assert_eq!(principal.tenant, "fixtures/repository");
    let request = fixture.request("/oauth/access_token");
    let mut encoded = reqwest::Url::parse("http://fixture.invalid").unwrap();
    encoded.set_query(Some(std::str::from_utf8(&request.bytes).unwrap()));
    let form = encoded
        .query_pairs()
        .into_owned()
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(form["code"], "local-valid-code");
    assert_eq!(form["redirect_uri"], "https://fixture.invalid/callback");
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())),
        args["code_challenge"]
    );
    assert_eq!(
        fixture.request("/github/user").headers["authorization"],
        "Bearer fixture-user-access"
    );
    assert!(matches!(
        callback
            .complete_github_link(
                "assistant",
                "github",
                &alice,
                &github,
                &args["state"],
                "replayed"
            )
            .await,
        Err(ConverseError::AccountVerification)
    ));
    let url = callback
        .begin_github_link("assistant", "github", &bob, &github)
        .await
        .unwrap();
    let state = url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    assert!(matches!(
        callback
            .complete_github_link(
                "assistant",
                "github",
                &bob,
                &github,
                &state,
                "valid-other-account"
            )
            .await,
        Err(ConverseError::AccountAlreadyLinked)
    ));
    fixture.request("/oauth/access_token");
    fixture.request("/github/user");
    assert_eq!(
        callback
            .linked_account("assistant", "github", &principal)
            .await
            .unwrap(),
        Some(alice)
    );
    fixture.finished();
}

#[tokio::test]
async fn native_file_transfers_pin_origins_and_keep_credentials_on_the_right_request() {
    use rf_ai::converse::{AdapterError, Capability, WebhookAdapter};

    let mut fixture = HttpFixture::start([]).await;
    let base = fixture.server.url.clone();
    fixture.respond([
        Json(json!({"ok":true,"file_id":"F123","upload_url":format!("{base}/upload/v1/slack-file")})).into_response(),
        (StatusCode::OK, "stored").into_response(),
        Json(json!({"ok":true,"files":[{"id":"F123"}]})).into_response(),
        Json(json!({"ok":true,"file":{"id":"F123","name":"fixture.txt","size":9,
            "url_private_download":format!("{base}/download/slack-file")}})).into_response(),
        (StatusCode::OK, "fixture!!").into_response(),
        Json(json!({"ok":true,"file_id":"FDO_NOT_SEND","upload_url":"https://blocked.invalid/upload/v1/no"})).into_response(),
        Json(json!({"ok":true,"result":{"chat":{"id":-700},"document":{"file_id":"fixture-d11"}}})).into_response(),
        Json(json!({"ok":true,"result":{"file_id":"fixture-d11","file_path":"documents/file.txt","file_size":9}})).into_response(),
        (StatusCode::OK, "fixture!!").into_response(),
        Json(json!({"ok":true,"result":{"file_id":"unsafe","file_path":"../blocked"}})).into_response(),
    ]);
    let slack = Slack::new(TEAM, SLACK_SECRET, "test-slack-token")
        .unwrap()
        .with_base_url(&format!("{base}/slack"))
        .unwrap()
        .restrict_channels(vec!["CAPP".into()]);
    assert!(slack.supports(Capability::SendAttachment));
    assert_eq!(
        slack
            .upload_attachment("CAPP", "fixture.txt", b"fixture!!")
            .await
            .unwrap(),
        "F123"
    );
    let metadata = fixture.request("/slack/files.getUploadURLExternal");
    assert_eq!(metadata.headers["authorization"], "Bearer test-slack-token");
    assert!(std::str::from_utf8(&metadata.bytes)
        .unwrap()
        .contains("length=9"));
    let transfer = fixture.request("/upload/v1/slack-file");
    assert!(transfer.headers.get("authorization").is_none());
    assert_eq!(transfer.bytes.as_ref(), b"fixture!!");
    assert_eq!(
        fixture
            .request("/slack/files.completeUploadExternal")
            .json()["channel_id"],
        "CAPP"
    );
    let file = slack.download_attachment("F123").await.unwrap();
    assert_eq!(file.name, "fixture.txt");
    assert_eq!(file.id, "F123");
    assert_eq!(file.bytes, b"fixture!!");
    fixture.request("/slack/files.info");
    assert_eq!(
        fixture.request("/download/slack-file").headers["authorization"],
        "Bearer test-slack-token"
    );
    assert!(matches!(
        slack
            .upload_attachment("CAPP", "fixture.txt", b"fixture!!")
            .await,
        Err(AdapterError::Delivery)
    ));
    fixture.request("/slack/files.getUploadURLExternal");

    let telegram = Telegram::new("12345:test-bot", TG_SECRET)
        .unwrap()
        .with_base_url(&format!("{base}/telegram"))
        .unwrap()
        .allow_groups("@assistant", vec![-700])
        .unwrap();
    assert!(telegram.supports(Capability::DownloadAttachment));
    assert_eq!(
        telegram
            .upload_attachment(-700, Some(3), "fixture.txt", b"fixture!!")
            .await
            .unwrap(),
        "fixture-d11"
    );
    let request = fixture.request("/telegram/bot12345:test-bot/sendDocument");
    let body = String::from_utf8_lossy(&request.bytes);
    assert!(body.contains("filename=\"fixture.txt\""));
    assert!(body.contains("fixture!!"));
    let file = telegram.download_attachment("fixture-d11").await.unwrap();
    assert_eq!(file.name, "file.txt");
    assert_eq!(file.bytes, b"fixture!!");
    assert_eq!(
        fixture
            .request("/telegram/bot12345:test-bot/getFile")
            .json()["file_id"],
        "fixture-d11"
    );
    fixture.request("/telegram/file/bot12345:test-bot/documents/file.txt");
    assert!(matches!(
        telegram.download_attachment("unsafe").await,
        Err(AdapterError::Delivery)
    ));
    fixture.request("/telegram/bot12345:test-bot/getFile");
    fixture.finished();
}

#[tokio::test]
async fn queued_browser_attachments_remain_pinned_until_the_worker_commits() {
    use reqwest::multipart::{Form, Part};

    let mut fixture = HttpFixture::start([assistant_response("Queued with attachment")]).await;
    let scratch = Scratch::new();
    let database = scratch.path.join("queued-files.sqlite");
    let fixture_url = fixture.server.url.clone();
    let open = || async {
        Arc::new(
            Converse::new(ConversationStore::open(&database).await.unwrap())
                .await
                .unwrap()
                .register(
                    "assistant",
                    "web",
                    OpenAiProvider::new("").with_base_url(format!("{fixture_url}/ai")),
                    "chat-model",
                    "Be brief.",
                    WebChat::new(
                        |headers| match headers.get("authorization")?.to_str().ok()? {
                            "Bearer Alice" => Some(Principal::new("tenant", "alice")),
                            "Bearer Bob" => Some(Principal::new("tenant", "bob")),
                            _ => None,
                        },
                    ),
                )
                .unwrap(),
        )
    };
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let receiver = open().await;
    let listener = Server::start(receiver.router()).await;
    let endpoint = format!("{}/converse/assistant/web", listener.url);
    let files = format!("{endpoint}/threads/queued-thread/attachments");
    let attachment: Value = client
        .post(&files)
        .bearer_auth("Alice")
        .multipart(
            Form::new().part(
                "file",
                Part::text("Queued text attachment")
                    .file_name("fixture.txt")
                    .mime_str("text/plain")
                    .unwrap(),
            ),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let attachment = attachment["id"].as_str().unwrap();
    let request = || {
        client.post(&endpoint).json(&json!({
        "thread_id":"queued-thread", "event_id":"queued-file", "text":"Read this", "attachments":[attachment]
    }))
    };
    assert_eq!(
        request().bearer_auth("Bob").send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let job = accepted(request().bearer_auth("Alice").send().await.unwrap()).await;
    let url = format!("{files}/{attachment}");
    assert_eq!(
        client
            .delete(&url)
            .bearer_auth("Alice")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );

    let connection = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(&database),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE rf_ai_attachments SET expires_at=0 WHERE id=?")
        .bind(attachment)
        .execute(&connection)
        .await
        .unwrap();
    connection.close().await;
    drop(listener);
    drop(receiver);

    let worker = open().await;
    assert_eq!(
        worker.run_once().await.unwrap(),
        WorkOutcome::ReplyStored { id: job.id.clone() }
    );
    let body = fixture.request("/ai/chat/completions").json();
    assert!(body["messages"][1]["content"]
        .to_string()
        .contains("Queued text attachment"));
    assert_eq!(
        worker.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: job.id }
    );
    let listener = Server::start(worker.router()).await;
    let url = format!(
        "{}/converse/assistant/web/threads/queued-thread/attachments/{attachment}",
        listener.url
    );
    assert_eq!(
        client
            .get(url)
            .bearer_auth("Alice")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    fixture.finished();
}

#[tokio::test]
async fn pruning_removes_only_inactive_finished_threads_in_the_authorized_scope() {
    let mut fixture = HttpFixture::start([
        assistant_response("First completion"),
        assistant_response("Other owner completion"),
    ])
    .await;
    let scratch = Scratch::new();
    let database = scratch.path.join("prune-converse.sqlite");
    let receiver = service(&database, &fixture.server.url).await;
    let listener = Server::start(receiver.router()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let endpoint = format!("{}/converse/assistant/web", listener.url);
    let send = |token, thread, event| {
        client
            .post(&endpoint)
            .bearer_auth(token)
            .json(&json!({"thread_id":thread, "event_id":event, "text":"Local prompt"}))
    };
    let finished = accepted(send(AUTH, "pruned", "finished").send().await.unwrap()).await;
    let other = accepted(
        send(BOB_AUTH, "another-owner", "finished")
            .send()
            .await
            .unwrap(),
    )
    .await;
    for id in [finished.id.clone(), other.id.clone()] {
        assert_eq!(
            receiver.run_once().await.unwrap(),
            WorkOutcome::ReplyStored { id: id.clone() }
        );
        fixture.request("/ai/chat/completions");
        assert_eq!(
            receiver.run_once().await.unwrap(),
            WorkOutcome::Delivered { id }
        );
    }
    let pending = accepted(send(AUTH, "pending", "pending").send().await.unwrap()).await;
    let sqlite = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(&database),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE rf_ai_threads SET last_activity=0")
        .execute(&sqlite)
        .await
        .unwrap();
    sqlite.close().await;

    let alice = Principal::new("tenant", "alice");
    receiver
        .set_subscribed("assistant", "web", &alice, "pruned", true)
        .await
        .unwrap();
    assert_eq!(
        receiver
            .prune_inactive_threads("assistant", "web", &alice, Duration::from_secs(3600), 10)
            .await
            .unwrap(),
        1
    );
    assert!(!receiver
        .is_subscribed("assistant", "web", &alice, "pruned")
        .await
        .unwrap());
    let job = |token, id| {
        client
            .get(format!("{endpoint}/jobs/{id}"))
            .bearer_auth(token)
    };
    assert_eq!(
        job(AUTH, finished.id).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        job(AUTH, pending.id).send().await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        job(BOB_AUTH, other.id).send().await.unwrap().status(),
        StatusCode::OK
    );
    fixture.finished();
}

#[tokio::test]
async fn native_attachment_downloads_run_only_in_restarted_workers_and_retry_before_the_model() {
    let mut fixture = HttpFixture::start([]).await;
    let host = fixture.server.url.clone();
    fixture.respond([
        StatusCode::BAD_GATEWAY.into_response(),
        Json(json!({"ok":true,"file":{"id":"FASSET","name":"fixture.txt",
            "url_private_download":format!("{host}/slack-private/file")}}))
        .into_response(),
        (StatusCode::OK, "Slack text attachment").into_response(),
        assistant_response("Slack file response"),
        Json(json!({"ok":true})).into_response(),
        Json(
            json!({"ok":true,"result":{"file_id":"tg_asset","file_path":"documents/fixture.txt"}}),
        )
        .into_response(),
        (StatusCode::OK, "Telegram text attachment").into_response(),
        assistant_response("Telegram file response"),
        Json(json!({"ok":true})).into_response(),
    ]);
    let scratch = Scratch::new();
    let database = scratch.path.join("native-files-inbox.sqlite");
    let open = || async {
        let provider = OpenAiProvider::new("").with_base_url(format!("{host}/ai"));
        Arc::new(
            Converse::new(ConversationStore::open(&database).await.unwrap())
                .await
                .unwrap()
                .worker_options(WorkerOptions {
                    retry_delay: Duration::ZERO,
                    ..WorkerOptions::default()
                })
                .unwrap()
                .register(
                    "assistant",
                    "slack",
                    provider.clone(),
                    "chat-model",
                    "Be brief.",
                    Slack::new(TEAM, SLACK_SECRET, "test-slack-token")
                        .unwrap()
                        .with_base_url(&format!("{host}/slack"))
                        .unwrap()
                        .receive_attachments(),
                )
                .unwrap()
                .register(
                    "assistant",
                    "telegram",
                    provider,
                    "chat-model",
                    "Be brief.",
                    Telegram::new("12345:test-bot", TG_SECRET)
                        .unwrap()
                        .with_base_url(&format!("{host}/telegram"))
                        .unwrap()
                        .receive_attachments(),
                )
                .unwrap(),
        )
    };
    let inbound = open().await;
    let listener = Server::start(inbound.router()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let slack = accepted(slack_request(&client, &listener.url, json!({
        "type":"event_callback","team_id":TEAM,"event_id":"slack-file",
        "event":{"type":"message","subtype":"file_share","user":"ALICE","channel_type":"im","channel":"DAPP",
            "ts":"1500000000.000001","files":[{"id":"FASSET","url_private":"https://ignored.invalid/file"}]}
    }), now).send().await.unwrap()).await;
    let telegram = accepted(client.post(format!("{}/converse/assistant/telegram", listener.url))
        .header("x-telegram-bot-api-secret-token", TG_SECRET)
        .json(&json!({"update_id":75,"message":{"chat":{"type":"private","id":17},"from":{"id":17},
            "message_id":918,"document":{"file_id":"tg_asset"},"caption":"Read the attachment"}}))
        .send().await.unwrap()).await;
    fixture.finished();
    drop(listener);
    drop(inbound);

    let worker = open().await;
    assert_eq!(
        worker.run_once().await.unwrap(),
        WorkOutcome::RetryScheduled {
            id: slack.id.clone()
        }
    );
    fixture.request("/slack/files.info");
    fixture.finished();
    assert_eq!(
        worker.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: slack.id.clone()
        }
    );
    fixture.request("/slack/files.info");
    fixture.request("/slack-private/file");
    let request = fixture.request("/ai/chat/completions").json();
    assert!(request["messages"][1]["content"]
        .to_string()
        .contains("Slack text attachment"));
    assert_eq!(
        worker.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: slack.id }
    );
    fixture.request("/slack/chat.postMessage");
    assert_eq!(
        worker.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: telegram.id.clone()
        }
    );
    fixture.request("/telegram/bot12345:test-bot/getFile");
    fixture.request("/telegram/file/bot12345:test-bot/documents/fixture.txt");
    let request = fixture.request("/ai/chat/completions").json();
    assert!(request["messages"][1]["content"]
        .to_string()
        .contains("Telegram text attachment"));
    assert_eq!(
        worker.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: telegram.id }
    );
    fixture.request("/telegram/bot12345:test-bot/sendMessage");
    fixture.finished();
}

#[tokio::test]
async fn telegram_group_menus_and_addressed_commands_route_fixed_prompts() {
    use rf_ai::converse::{ActionButton, ActionMenu, Capability};

    let mut fixture = HttpFixture::start([
        assistant_response("Menu answer"),
        Json(json!({"ok":true})).into_response(),
        assistant_response("Command answer"),
        Json(json!({"ok":true})).into_response(),
    ])
    .await;
    let scratch = Scratch::new();
    let store = ConversationStore::open(scratch.path.join("telegram-menu.sqlite"))
        .await
        .unwrap();
    let base = fixture.server.url.clone();
    let telegram = Telegram::new("12345:test-bot", TG_SECRET)
        .unwrap()
        .with_base_url(&format!("{base}/telegram"))
        .unwrap()
        .allow_groups("@assistant", vec![-700])
        .unwrap()
        .with_command("/summary", "Registered Telegram command")
        .unwrap()
        .with_action_menus(vec![ActionMenu::new(
            "priority",
            "Priority",
            vec![ActionButton::new("high", "High", "Registered Telegram menu choice").unwrap()],
        )
        .unwrap()])
        .unwrap();
    let app = Arc::new(
        Converse::new(store)
            .await
            .unwrap()
            .register(
                "assistant",
                "telegram",
                OpenAiProvider::new("").with_base_url(format!("{base}/ai")),
                "chat-model",
                "Be brief.",
                telegram,
            )
            .unwrap(),
    );
    assert!(app
        .supports("assistant", "telegram", Capability::ActionMenus)
        .unwrap());
    let listener = Server::start(app.router()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let send = |event: Value| {
        client
            .post(format!("{}/converse/assistant/telegram", listener.url))
            .header("x-telegram-bot-api-secret-token", TG_SECRET)
            .json(&event)
    };
    let message =
        json!({"chat":{"type":"supergroup","id":-700},"message_id":87,"message_thread_id":9});
    let ack = send(
        json!({"update_id":1,"callback_query":{"id":"telegram-menu","message":message,
        "from":{"id":14},"data":"rf_menu_priority/rf_action_high"}}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        ack.json::<Value>().await.unwrap()["method"],
        "answerCallbackQuery"
    );
    let mut command = message;
    command["from"] = json!({"id":14});
    command["text"] = json!("/summary@notthisbot");
    assert_eq!(
        send(json!({"update_id":2, "message":command.clone()}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    command["text"] = json!("/summary@assistant untrusted suffix");
    assert_eq!(
        send(json!({"update_id":3, "message":command}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    for prompt in [
        "Registered Telegram menu choice",
        "Registered Telegram command",
    ] {
        assert!(matches!(
            app.run_once().await.unwrap(),
            WorkOutcome::ReplyStored { .. }
        ));
        let request = fixture.request("/ai/chat/completions").json();
        assert_eq!(
            request["messages"].as_array().unwrap().last().unwrap()["content"][0]["text"],
            prompt
        );
        assert!(matches!(
            app.run_once().await.unwrap(),
            WorkOutcome::Delivered { .. }
        ));
        let result = fixture
            .request("/telegram/bot12345:test-bot/sendMessage")
            .json();
        assert_eq!(
            result["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
            "rf_menu_priority/rf_action_high"
        );
    }
    assert_eq!(app.run_once().await.unwrap(), WorkOutcome::Idle);
    fixture.finished();
}

#[tokio::test]
async fn platform_retry_after_uses_short_retries_and_persists_long_queue_delays() {
    let mut fixture = HttpFixture::start([
        assistant_response("First reply"),
        (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "0")],
            "short",
        )
            .into_response(),
        Json(json!({"ok":true})).into_response(),
        assistant_response("Second reply"),
        (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "30")],
            "long",
        )
            .into_response(),
        Json(json!({"ok":true})).into_response(),
    ])
    .await;
    let scratch = Scratch::new();
    let database = scratch.path.join("rate-limited.sqlite");
    let app = service(&database, &fixture.server.url).await;
    let listener = Server::start(app.router()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let tick = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let event = |id, ts| {
        json!({"type":"event_callback","team_id":TEAM,"event_id":id,
        "event":{"type":"app_mention","channel":"CHANNEL","user":"ALICE","ts":ts,"text":"<@BOT> Local question"}})
    };
    let first = accepted(
        slack_request(
            &client,
            &listener.url,
            event("short", "1500000000.000001"),
            tick,
        )
        .send()
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: first.id.clone()
        }
    );
    fixture.request("/ai/chat/completions");
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: first.id }
    );
    fixture.request("/slack/chat.postMessage");
    fixture.request("/slack/chat.postMessage");
    let second = accepted(
        slack_request(
            &client,
            &listener.url,
            event("long", "1500000000.000002"),
            tick,
        )
        .send()
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: second.id.clone()
        }
    );
    fixture.request("/ai/chat/completions");
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::RetryScheduled {
            id: second.id.clone()
        }
    );
    fixture.request("/slack/chat.postMessage");

    let restarted = service(&database, &fixture.server.url).await;
    assert_eq!(restarted.run_once().await.unwrap(), WorkOutcome::Idle);
    let sqlite = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(&database),
    )
    .await
    .unwrap();
    let wait: i64 =
        sqlx::query_scalar("SELECT next_run-unixepoch() FROM rf_converse_jobs WHERE id=?")
            .bind(&second.id)
            .fetch_one(&sqlite)
            .await
            .unwrap();
    assert!((25..=30).contains(&wait));
    sqlx::query("UPDATE rf_converse_jobs SET next_run=0 WHERE id=?")
        .bind(&second.id)
        .execute(&sqlite)
        .await
        .unwrap();
    sqlite.close().await;
    assert_eq!(
        restarted.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: second.id }
    );
    fixture.request("/slack/chat.postMessage");
    fixture.finished();
}

#[tokio::test]
async fn linked_account_middleware_filters_before_the_model_and_bounds_prompt_rewrite() {
    use rf_ai::converse::{LinkedAccount, TurnSource, TurnTarget};

    let mut fixture = HttpFixture::start([
        Json(json!({"ok":true})).into_response(),
        assistant_response("Authorized answer"),
        Json(json!({"ok":true})).into_response(),
    ])
    .await;
    let scratch = Scratch::new();
    let store = ConversationStore::open(scratch.path.join("filtered.sqlite"))
        .await
        .unwrap();
    let telegram = Telegram::new("12345:test-bot", TG_SECRET)
        .unwrap()
        .with_base_url(&format!("{}/telegram", fixture.server.url))
        .unwrap();
    let app = Arc::new(
        Converse::new(store)
            .await
            .unwrap()
            .register(
                "assistant",
                "telegram",
                OpenAiProvider::new("").with_base_url(format!("{}/ai", fixture.server.url)),
                "chat-model",
                "Be brief.",
                telegram,
            )
            .unwrap()
            .with_account_linking()
            .require_linked_account("assistant", "telegram")
            .unwrap()
            .with_event_middleware("assistant", "telegram", |source, owner, _, text| {
                if source != TurnSource::Webhook || owner.owner != "17" {
                    return false;
                }
                text.insert_str(0, "Authorized: ");
                true
            })
            .unwrap(),
    );
    let listener = Server::start(app.router()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let send = |update, text| {
        client
            .post(format!("{}/converse/assistant/telegram", listener.url))
            .header("x-telegram-bot-api-secret-token", TG_SECRET)
            .json(&json!({
                "update_id":update,"message":{"chat":{"id":17,"type":"private"},
                "from":{"id":17},"message_id":42,"text":text}
            }))
    };
    assert_eq!(
        send(1, "Unlinked query").send().await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(app.run_once().await.unwrap(), WorkOutcome::Idle);
    let account = LinkedAccount {
        account_tenant: "app".into(),
        account_id: "owner".into(),
    };
    let code = app
        .issue_link_code(
            "assistant",
            "telegram",
            "telegram",
            &account,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert_eq!(
        send(2, &code).send().await.unwrap().status(),
        StatusCode::OK
    );
    fixture.request("/telegram/bot12345:test-bot/sendMessage");
    let receipt = accepted(send(3, "Linked query").send().await.unwrap()).await;
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::ReplyStored {
            id: receipt.id.clone()
        }
    );
    let request = fixture.request("/ai/chat/completions").json();
    assert_eq!(
        request["messages"][1]["content"][0]["text"],
        "Authorized: Linked query"
    );
    assert_eq!(
        app.run_once().await.unwrap(),
        WorkOutcome::Delivered { id: receipt.id }
    );
    fixture.request("/telegram/bot12345:test-bot/sendMessage");
    let target = TurnTarget {
        principal: Principal::new("telegram", "17"),
        thread_key: "17/0".into(),
        destination: json!({"chat_id":17,"reply_to":42}),
    };
    assert!(matches!(
        app.prompt(
            "assistant",
            "telegram",
            target,
            "untrusted triggering flow",
            "Don't dispatch"
        )
        .await,
        Err(rf_ai::converse::ConverseError::Filtered)
    ));
    fixture.finished();
}

#[tokio::test]
async fn raw_platform_cards_keep_application_authorized_addressing() {
    use rf_ai::converse::{Capability, SlackMessageId, Teams, TeamsTarget, WebhookAdapter};

    let mut fixture = HttpFixture::start([
        Json(json!({"ok":true,"channel":"CAPP","ts":"1500000000.000003"})).into_response(),
        Json(json!({"ok":true,"result":{"message_id":81,"chat":{"id":17}}})).into_response(),
        Json(json!({"access_token":"fixture-raw-token","expires_in":3600,"token_type":"Bearer"}))
            .into_response(),
        Json(json!({"id":"raw-activity"})).into_response(),
    ])
    .await;
    let base = fixture.server.url.clone();
    let slack = Slack::new(TEAM, SLACK_SECRET, "test-slack-token")
        .unwrap()
        .with_base_url(&format!("{base}/slack"))
        .unwrap()
        .restrict_channels(vec!["CAPP".into()]);
    assert!(slack.supports(Capability::RawMessage));
    let thread = SlackMessageId::new("CAPP", "1500000000.000002").unwrap();
    let id = slack
        .post_raw_message(
            "CAPP",
            Some(&thread),
            json!({
                "channel":"FORGED","token":"not-forwarded","thread_ts":"invalid",
                "blocks":[{"type":"divider"}]
            }),
        )
        .await
        .unwrap();
    assert_eq!(id.channel(), "CAPP");
    let request = fixture.request("/slack/chat.postMessage").json();
    assert_eq!(request["thread_ts"], thread.timestamp());
    assert_eq!(request["blocks"][0]["type"], "divider");
    assert!(request["token"].is_null());

    let telegram = Telegram::new("12345:test-bot", TG_SECRET)
        .unwrap()
        .with_base_url(&format!("{base}/telegram"))
        .unwrap();
    telegram
        .post_raw_message(
            17,
            Some(8),
            json!({"chat_id":91,"text":"native","message_thread_id":14,
        "business_connection_id":"not-forwarded","disable_notification":true}),
        )
        .await
        .unwrap();
    let request = fixture
        .request("/telegram/bot12345:test-bot/sendMessage")
        .json();
    assert_eq!(request["chat_id"], 17);
    assert_eq!(request["message_thread_id"], 8);
    assert!(request["business_connection_id"].is_null());
    assert_eq!(request["disable_notification"], true);

    let teams = Teams::new(
        "1a7a6bfd-b272-4f90-bdbb-d79527f12d29",
        "fixture-app-credential",
        "bcb4fda9-d1ed-407e-acba-b02bc779e83c",
        &format!("{base}/connector"),
    )
    .unwrap()
    .with_auth_endpoints(&format!("{base}/keys"), &format!("{base}/oauth"))
    .unwrap();
    let target = TeamsTarget {
        conversation: "authorized-thread".into(),
        bot: "local-bot".into(),
        recipient: "local-user".into(),
    };
    teams.post_raw_message(&target,json!({"type":"typing","recipient":{"id":"forged"},
        "text":"native","serviceUrl":"https://not-forwarded.invalid","conversation":{"id":"wrong"}})).await.unwrap();
    fixture.request("/oauth");
    let request = fixture
        .request("/connector/v3/conversations/authorized-thread/activities")
        .json();
    assert_eq!(request["type"], "message");
    assert_eq!(request["recipient"]["id"], "local-user");
    assert!(request["serviceUrl"].is_null());
    fixture.finished();
}
