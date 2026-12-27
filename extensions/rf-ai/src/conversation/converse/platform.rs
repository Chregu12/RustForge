use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use axum::http::HeaderMap;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Sha256;
use subtle::ConstantTimeEq;

mod card;
mod files;
pub use files::PlatformAttachment;
mod github_identity;
pub use github_identity::GitHubIdentity;
mod interactions;
pub use interactions::{ActionButton, ActionMenu};
mod operations;
pub use card::LinkCard;
pub use operations::{
    GitHubComment, GitHubReaction, SlackChannel, SlackChannelKind, SlackChannelPage,
    SlackHistoryPage, SlackMessage, SlackMessageId, TelegramMessageId,
};
mod teams;
pub use teams::{Teams, TeamsActivityId, TeamsTarget};

use super::{
    AdapterError, Capability, InboundMessage, OutboundReply, Principal, WebhookAdapter,
    WebhookEvent,
};

/// An application-authenticated web chat. Authenticate a session or user
/// token in the callback and return its stable tenant and user IDs.
pub struct WebChat {
    authenticate: Arc<dyn Fn(&HeaderMap) -> Option<Principal> + Send + Sync>,
}

pub type WebChatPrincipal = Principal;

impl WebChat {
    pub fn new(
        authenticate: impl Fn(&HeaderMap) -> Option<Principal> + Send + Sync + 'static,
    ) -> Self {
        Self {
            authenticate: Arc::new(authenticate),
        }
    }
    /// A single-user bearer endpoint for a local starter kit. Multi-user
    /// applications can supply an authenticated session through the callback.
    pub fn bearer_token(token: String, principal: Principal) -> Result<Self, AdapterError> {
        if token.len() < 16 || token.bytes().any(|byte| !byte.is_ascii_graphic()) {
            return Err(AdapterError::Invalid);
        }
        Ok(Self::new(move |headers| {
            let (scheme, supplied) = header(headers, "authorization")?.split_once(' ')?;
            if scheme.eq_ignore_ascii_case("bearer")
                && bool::from(token.as_bytes().ct_eq(supplied.as_bytes()))
            {
                Some(principal.clone())
            } else {
                None
            }
        }))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebMessage {
    event_id: String,
    thread_id: String,
    text: String,
    #[serde(default)]
    attachments: Vec<uuid::Uuid>,
}

#[async_trait]
impl WebhookAdapter for WebChat {
    async fn receive(
        &self,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<WebhookEvent, AdapterError> {
        let principal = self.status_principal(headers).await?;
        let message: WebMessage =
            serde_json::from_slice(body).map_err(|_| AdapterError::Invalid)?;
        let event = InboundMessage {
            principal,
            event_id: message.event_id,
            thread_key: message.thread_id,
            prompt: message.text,
            destination: json!({}),
        };
        Ok(if message.attachments.is_empty() {
            WebhookEvent::Message(event)
        } else {
            WebhookEvent::BrowserMessage {
                event,
                attachments: message.attachments,
            }
        })
    }

    async fn deliver(&self, _reply: OutboundReply<'_>) -> Result<(), AdapterError> {
        // The reply is already available via the authenticated polling endpoint.
        Ok(())
    }

    async fn status_principal(&self, headers: &HeaderMap) -> Result<Principal, AdapterError> {
        (self.authenticate)(headers).ok_or(AdapterError::Unauthorized)
    }
}

struct PlatformHttp {
    client: reqwest::Client,
    base: reqwest::Url,
}

impl PlatformHttp {
    fn new(base: &str) -> Result<Self, AdapterError> {
        let base = Self::parse_url(base)?;
        let client = rf_tls::http_client_builder()
            .map_err(|_| AdapterError::Invalid)?
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| AdapterError::Invalid)?;
        Ok(Self { client, base })
    }

    fn parse_url(value: &str) -> Result<reqwest::Url, AdapterError> {
        let base = reqwest::Url::parse(value).map_err(|_| AdapterError::Invalid)?;
        let loopback = base.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
        });
        if base.host().is_none()
            || !(base.scheme() == "https" || base.scheme() == "http" && loopback)
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(AdapterError::Invalid);
        }
        Ok(base)
    }

    fn post(&self, segments: &[&str]) -> Result<reqwest::RequestBuilder, AdapterError> {
        self.request(reqwest::Method::POST, segments)
    }

    fn request(
        &self,
        method: reqwest::Method,
        segments: &[&str],
    ) -> Result<reqwest::RequestBuilder, AdapterError> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| AdapterError::Delivery)?
            .pop_if_empty()
            .extend(segments);
        Ok(self.client.request(method, url))
    }
}

async fn outbound(request: reqwest::RequestBuilder) -> Result<reqwest::Response, AdapterError> {
    let mut response = request.send().await.map_err(|_| AdapterError::Delivery)?;
    if response.status().is_success() {
        return Ok(response);
    }
    let exhausted = response.status() == reqwest::StatusCode::FORBIDDEN
        && header(response.headers(), "x-ratelimit-remaining") == Some("0");
    if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS || exhausted {
        if let Some(seconds) = retry_seconds(response.headers()) {
            return Err(AdapterError::RateLimited(Duration::from_secs(
                seconds.min(86_400),
            )));
        }
        if let Ok(bytes) = bounded_body(&mut response, 32 * 1024).await {
            if let Ok(body) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(seconds) = body["parameters"]["retry_after"].as_u64() {
                    return Err(AdapterError::RateLimited(Duration::from_secs(
                        seconds.min(86_400),
                    )));
                }
            }
        }
    }
    Err(AdapterError::Delivery)
}

fn retry_seconds(headers: &HeaderMap) -> Option<u64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    if let Some(advice) = header(headers, "retry-after") {
        if let Ok(seconds) = advice.parse() {
            return Some(seconds);
        }
        if let Ok(date) = jiff::civil::DateTime::strptime("%a, %d %b %Y %H:%M:%S GMT", advice) {
            if let Ok(time) = date.to_zoned(jiff::tz::TimeZone::UTC) {
                return u64::try_from(time.timestamp().as_second())
                    .ok()
                    .map(|then| then.saturating_sub(now));
            }
        }
    }
    header(headers, "x-ratelimit-reset")
        .and_then(|value| value.parse::<u64>().ok())
        .map(|then| then.saturating_sub(now))
}

async fn bounded_body(
    response: &mut reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, AdapterError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| AdapterError::Delivery)? {
        if chunk.len() > limit - bytes.len() {
            return Err(AdapterError::Delivery);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn send_chat(request: reqwest::RequestBuilder) -> Result<(), AdapterError> {
    chat_json(request).await.map(|_| ())
}

async fn bounded_json(
    request: reqwest::RequestBuilder,
    limit: usize,
) -> Result<Value, AdapterError> {
    let mut response = outbound(request).await?;
    let bytes = bounded_body(&mut response, limit).await?;
    serde_json::from_slice(&bytes).map_err(|_| AdapterError::Delivery)
}

async fn chat_json(request: reqwest::RequestBuilder) -> Result<Value, AdapterError> {
    let body = bounded_json(request, 512 * 1024).await?;
    if body["ok"].as_bool() != Some(true) {
        return Err(AdapterError::Delivery);
    }
    Ok(body)
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str, AdapterError> {
    value[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or(AdapterError::Invalid)
}

fn verify_mac(secret: &str, parts: &[&[u8]], signature: &str) -> Result<(), AdapterError> {
    let mut provided = [0u8; 32];
    let signature = signature.as_bytes();
    if signature.len() != 64 {
        return Err(AdapterError::Unauthorized);
    }
    for (out, pair) in provided.iter_mut().zip(signature.chunks_exact(2)) {
        let high = (pair[0] as char)
            .to_digit(16)
            .ok_or(AdapterError::Unauthorized)?;
        let low = (pair[1] as char)
            .to_digit(16)
            .ok_or(AdapterError::Unauthorized)?;
        *out = (high * 16 + low) as u8;
    }
    let mut hmac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .map_err(|_| AdapterError::Unauthorized)?;
    for part in parts {
        hmac.update(part);
    }
    hmac.verify_slice(&provided)
        .map_err(|_| AdapterError::Unauthorized)
}

fn secret_config(values: &[&str]) -> Result<(), AdapterError> {
    if values.iter().any(|value| value.trim().is_empty()) {
        return Err(AdapterError::Invalid);
    }
    Ok(())
}

/// Slack app mentions and direct messages. Configure an installation per
/// connection and use its workspace ID, signing secret, and bot token.
pub struct Slack {
    received_files: bool,
    buttons: Vec<ActionButton>,
    menus: Vec<ActionMenu>,
    commands: std::collections::BTreeMap<String, String>,
    reactions: std::collections::BTreeMap<String, String>,
    signing_secret: String,
    bot_token: String,
    team: String,
    channels: Option<Vec<String>>,
    card: Option<LinkCard>,
    http: PlatformHttp,
}

impl Slack {
    pub fn new(team: &str, signing_secret: &str, bot_token: &str) -> Result<Self, AdapterError> {
        secret_config(&[team, signing_secret, bot_token])?;
        Ok(Self {
            received_files: false,
            buttons: Vec::new(),
            menus: Vec::new(),
            commands: std::collections::BTreeMap::new(),
            reactions: std::collections::BTreeMap::new(),
            signing_secret: signing_secret.into(),
            bot_token: bot_token.into(),
            team: team.into(),
            channels: None,
            card: None,
            http: PlatformHttp::new("https://slack.com/api")?,
        })
    }

    /// Restrict group mentions to known channel IDs. Direct messages retain
    /// their separate per-owner history.
    pub fn restrict_channels(mut self, channels: Vec<String>) -> Self {
        self.channels = Some(channels);
        self
    }

    pub fn with_card(mut self, card: LinkCard) -> Self {
        self.card = Some(card);
        self
    }

    /// Change the outbound API origin for local tests or an application proxy.
    /// Pass supported native message attachments to the background model turn.
    pub fn receive_attachments(mut self) -> Self {
        self.received_files = true;
        self
    }

    pub fn with_base_url(mut self, url: &str) -> Result<Self, AdapterError> {
        self.http = PlatformHttp::new(url)?;
        Ok(self)
    }
}

#[async_trait]
impl WebhookAdapter for Slack {
    fn supports(&self, capability: Capability) -> bool {
        use Capability::*;
        match capability {
            ActionButtons => !self.buttons.is_empty(),
            ActionMenus => !self.menus.is_empty(),
            EditMessage | DeleteMessage | AddReaction | RemoveReaction | UpdateStatus
            | SendEphemeralMessage | OpenDirectMessage | MessageHistory | ChannelInventory
            | SendAttachment | DownloadAttachment | PrivateAccountLink | RawMessage => true,
            OAuthAccountLink => false,
        }
    }

    async fn download_inbound_file(&self, id: &str) -> Result<PlatformAttachment, AdapterError> {
        if !self.received_files {
            return Err(AdapterError::Unauthorized);
        }
        self.download_attachment(id).await
    }

    async fn receive(
        &self,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<WebhookEvent, AdapterError> {
        let time =
            header(headers, "x-slack-request-timestamp").ok_or(AdapterError::Unauthorized)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AdapterError::Unauthorized)?;
        let supplied: u64 = time.parse().map_err(|_| AdapterError::Unauthorized)?;
        if supplied.abs_diff(now.as_secs()) > 300 {
            return Err(AdapterError::Unauthorized);
        }
        let signature = header(headers, "x-slack-signature")
            .and_then(|value| value.strip_prefix("v0="))
            .ok_or(AdapterError::Unauthorized)?;
        verify_mac(
            &self.signing_secret,
            &[b"v0:", time.as_bytes(), b":", body],
            signature,
        )?;
        if header(headers, "content-type").is_some_and(|value| {
            value.split(';').next().is_some_and(|mime| {
                mime.trim()
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
            })
        }) {
            return self.receive_form(headers, body).await;
        }
        let payload: Value = serde_json::from_slice(body).map_err(|_| AdapterError::Invalid)?;
        match payload["type"].as_str() {
            Some("url_verification") => {
                return Ok(WebhookEvent::Challenge(json!({
                    "challenge":string(&payload, "challenge")?,
                })))
            }
            Some("event_callback") => {}
            _ => return Ok(WebhookEvent::Ignore),
        }
        if payload["team_id"].as_str() != Some(self.team.as_str()) {
            return Err(AdapterError::Unauthorized);
        }
        let event = &payload["event"];
        if event["type"] == "reaction_added" {
            return self.receive_reaction(&payload);
        }
        let files = if self.received_files {
            event["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|file| file["id"].as_str())
                .take(5)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let direct = event["type"] == "message" && event["channel_type"] == "im";
        let mention = event["type"] == "app_mention";
        let followup = !direct
            && event["type"] == "message"
            && self.channels.is_some()
            && (event["thread_ts"].as_str().is_some()
                || event["text"]
                    .as_str()
                    .and_then(super::accounts::link_code)
                    .is_some());
        if (!direct && !mention && !followup)
            || !(event["subtype"].is_null()
                || (event["subtype"] == "file_share" && !files.is_empty()))
            || !event["bot_id"].is_null()
        {
            return Ok(WebhookEvent::Ignore);
        }
        let channel = string(event, "channel")?;
        if (mention || followup)
            && self
                .channels
                .as_ref()
                .is_some_and(|channels| !channels.iter().any(|allowed| allowed == channel))
        {
            return Ok(WebhookEvent::Ignore);
        }
        let thread = event["thread_ts"].as_str().unwrap_or(string(event, "ts")?);
        let prompt = event["text"].as_str().unwrap_or_default();
        let prompt = if mention {
            prompt
                .trim_start()
                .strip_prefix("<@")
                .and_then(|tail| tail.split_once('>').map(|(_, text)| text.trim()))
                .unwrap_or(prompt)
        } else {
            prompt
        };
        let Some(prompt) = attachment_prompt(prompt, &files) else {
            return Ok(WebhookEvent::Ignore);
        };
        let normalized = InboundMessage {
            principal: Principal::new(&self.team, string(event, "user")?),
            event_id: string(&payload, "event_id")?.into(),
            thread_key: if direct {
                channel.into()
            } else {
                format!("{channel}/{thread}")
            },
            prompt: prompt.into(),
            destination: json!({ "channel":channel, "thread_ts":thread }),
        };
        let mut normalized = normalized;
        if let Some(code) = super::accounts::link_code(&normalized.prompt) {
            normalized.prompt = code.to_owned();
            return Ok(WebhookEvent::AccountLink {
                event: normalized,
                private: direct,
            });
        }
        if !files.is_empty() {
            return Ok(WebhookEvent::NativeFiles {
                event: normalized,
                files,
                require_subscription: followup,
            });
        }
        Ok(if followup {
            WebhookEvent::Followup(normalized)
        } else {
            WebhookEvent::Message(normalized)
        })
    }

    async fn deliver(&self, reply: OutboundReply<'_>) -> Result<(), AdapterError> {
        let mut body = json!({
            "channel":string(reply.destination, "channel")?,
            "text":reply.text,
            "mrkdwn":false,
            "unfurl_links":false,
            "unfurl_media":false,
        });
        if let Some(thread) = reply.destination["thread_ts"].as_str() {
            body["thread_ts"] = json!(thread);
        }
        self.apply_markup(&mut body, reply.text);
        let request = self
            .http
            .post(&["chat.postMessage"])?
            .bearer_auth(&self.bot_token)
            .json(&body);
        send_chat(request).await
    }
}

/// Telegram bot webhooks. Incoming updates must carry the configured
/// Bot API secret token. The default adapter handles private chat messages.
pub struct Telegram {
    received_files: bool,
    buttons: Vec<ActionButton>,
    menus: Vec<ActionMenu>,
    commands: std::collections::BTreeMap<String, String>,
    reactions: std::collections::BTreeMap<String, String>,
    bot_token: String,
    webhook_token: String,
    groups: Vec<i64>,
    mention: Option<String>,
    card: Option<LinkCard>,
    http: PlatformHttp,
}

impl Telegram {
    pub fn new(bot_token: &str, webhook_token: &str) -> Result<Self, AdapterError> {
        secret_config(&[bot_token, webhook_token])?;
        if !webhook_token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
            || webhook_token.len() > 256
        {
            return Err(AdapterError::Invalid);
        }
        Ok(Self {
            received_files: false,
            buttons: Vec::new(),
            menus: Vec::new(),
            commands: std::collections::BTreeMap::new(),
            reactions: std::collections::BTreeMap::new(),
            bot_token: bot_token.into(),
            webhook_token: webhook_token.into(),
            groups: Vec::new(),
            mention: None,
            card: None,
            http: PlatformHttp::new("https://api.telegram.org")?,
        })
    }

    /// Enable messages starting with the explicit bot mention in selected
    /// group and forum chats. Each sender keeps a separate thread.
    pub fn allow_groups(mut self, mention: &str, chats: Vec<i64>) -> Result<Self, AdapterError> {
        let valid = mention.strip_prefix('@').is_some_and(|name| {
            (3..=64).contains(&name.len())
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        });
        if !valid || chats.is_empty() || chats.iter().any(|id| *id >= 0) {
            return Err(AdapterError::Invalid);
        }
        self.groups = chats;
        self.mention = Some(mention.to_owned());
        Ok(self)
    }

    pub fn with_card(mut self, card: LinkCard) -> Self {
        self.card = Some(card);
        self
    }

    /// Pass supported native message attachments to the background model turn.
    pub fn receive_attachments(mut self) -> Self {
        self.received_files = true;
        self
    }

    pub fn with_base_url(mut self, url: &str) -> Result<Self, AdapterError> {
        self.http = PlatformHttp::new(url)?;
        Ok(self)
    }

    /// Register the HTTPS webhook URL with Telegram using the configured secret.
    pub async fn set_webhook(&self, url: &str) -> Result<(), AdapterError> {
        let parsed = reqwest::Url::parse(url).map_err(|_| AdapterError::Invalid)?;
        if parsed.scheme() != "https"
            || parsed.host().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
        {
            return Err(AdapterError::Invalid);
        }
        let mut allowed_updates = vec!["message"];
        if !self.buttons.is_empty() || !self.menus.is_empty() {
            allowed_updates.push("callback_query");
        }
        if !self.reactions.is_empty() {
            allowed_updates.push("message_reaction");
        }
        let request = self
            .http
            .post(&[&format!("bot{}", self.bot_token), "setWebhook"])?
            .json(&json!({
                "url":parsed.as_str(),
                "secret_token":self.webhook_token,
                "allowed_updates":allowed_updates,
            }));
        send_chat(request).await
    }
}

#[async_trait]
impl WebhookAdapter for Telegram {
    fn supports(&self, capability: Capability) -> bool {
        use Capability::*;
        match capability {
            ActionButtons => !self.buttons.is_empty(),
            ActionMenus => !self.menus.is_empty(),
            EditMessage | DeleteMessage | AddReaction | RemoveReaction | UpdateStatus
            | SendAttachment | DownloadAttachment | PrivateAccountLink | RawMessage => true,
            _ => false,
        }
    }

    async fn download_inbound_file(&self, id: &str) -> Result<PlatformAttachment, AdapterError> {
        if !self.received_files {
            return Err(AdapterError::Unauthorized);
        }
        self.download_attachment(id).await
    }

    async fn receive(
        &self,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<WebhookEvent, AdapterError> {
        let token =
            header(headers, "x-telegram-bot-api-secret-token").ok_or(AdapterError::Unauthorized)?;
        if !bool::from(self.webhook_token.as_bytes().ct_eq(token.as_bytes())) {
            return Err(AdapterError::Unauthorized);
        }
        let payload: Value = serde_json::from_slice(body).map_err(|_| AdapterError::Invalid)?;
        if !payload["callback_query"].is_null() {
            return self.receive_callback(&payload["callback_query"]);
        }
        if !payload["message_reaction"].is_null() {
            return self.receive_reaction(&payload);
        }
        let message = &payload["message"];
        let private = message["chat"]["type"] == "private";
        let group = matches!(
            message["chat"]["type"].as_str(),
            Some("group" | "supergroup")
        );
        if (!private && !group) || message["from"]["is_bot"] == true {
            return Ok(WebhookEvent::Ignore);
        }
        let files = if self.received_files {
            message["document"]["file_id"]
                .as_str()
                .or_else(|| {
                    message["photo"]
                        .as_array()
                        .and_then(|photos| photos.last())
                        .and_then(|photo| photo["file_id"].as_str())
                })
                .map(|id| vec![id.to_owned()])
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let prompt = message["text"]
            .as_str()
            .or_else(|| message["caption"].as_str())
            .unwrap_or_default();
        if prompt.trim().is_empty() && files.is_empty() {
            return Ok(WebhookEvent::Ignore);
        }
        let chat = message["chat"]["id"]
            .as_i64()
            .ok_or(AdapterError::Invalid)?;
        if group && !self.groups.contains(&chat) {
            return Ok(WebhookEvent::Ignore);
        }
        let command = self.command_prompt(prompt);
        let mut followup = false;
        let prompt = if let Some(command) = command {
            command
        } else if group {
            let mut words = prompt.trim_start().splitn(2, char::is_whitespace);
            let mentioned = self
                .mention
                .as_deref()
                .zip(words.next())
                .is_some_and(|(expected, word)| expected.eq_ignore_ascii_case(word));
            if mentioned {
                words.next().map(str::trim).unwrap_or_default()
            } else {
                followup = true;
                prompt
            }
        } else {
            prompt
        };
        let owner = message["from"]["id"]
            .as_i64()
            .ok_or(AdapterError::Invalid)?;
        let event = payload["update_id"].as_i64().ok_or(AdapterError::Invalid)?;
        let reply_to = message["message_id"]
            .as_i64()
            .ok_or(AdapterError::Invalid)?;
        let topic = message["message_thread_id"].as_i64();
        let Some(prompt) = attachment_prompt(prompt, &files) else {
            return Ok(WebhookEvent::Ignore);
        };
        let normalized = InboundMessage {
            principal: Principal::new("telegram", owner.to_string()),
            event_id: event.to_string(),
            thread_key: format!("{chat}/{}", topic.unwrap_or(0)),
            prompt: prompt.into(),
            destination: json!({"chat_id":chat, "topic":topic, "reply_to":reply_to}),
        };
        let mut normalized = normalized;
        if let Some(code) = super::accounts::link_code(&normalized.prompt) {
            normalized.prompt = code.to_owned();
            return Ok(WebhookEvent::AccountLink {
                event: normalized,
                private,
            });
        }
        if command.is_some() {
            return Ok(WebhookEvent::Interaction {
                event: normalized,
                acknowledgement: None,
            });
        }
        if !files.is_empty() {
            return Ok(WebhookEvent::NativeFiles {
                event: normalized,
                files,
                require_subscription: followup,
            });
        }
        Ok(if followup {
            WebhookEvent::Followup(normalized)
        } else {
            WebhookEvent::Message(normalized)
        })
    }

    async fn deliver(&self, reply: OutboundReply<'_>) -> Result<(), AdapterError> {
        let mut body = json!({
            "chat_id":reply.destination["chat_id"],
            "text":reply.text,
            "reply_parameters": {"message_id":reply.destination["reply_to"], "allow_sending_without_reply": true},
        });
        if let Some(topic) = reply.destination["topic"].as_i64() {
            body["message_thread_id"] = json!(topic);
        }
        self.apply_markup(&mut body);
        let request = self
            .http
            .post(&[&format!("bot{}", self.bot_token), "sendMessage"])?
            .json(&body);
        send_chat(request).await
    }
}

/// GitHub issue and pull-request comments delivered as signed webhooks.
/// The configured repository and mention limit which events reach the agent.
/// Provide a token from a credential already authorized for that repository.
pub struct GitHub {
    repository: String,
    mention: String,
    webhook_secret: String,
    api_token: String,
    http: PlatformHttp,
}

impl GitHub {
    pub fn new(
        repository: &str,
        mention: &str,
        webhook_secret: &str,
        api_token: &str,
    ) -> Result<Self, AdapterError> {
        secret_config(&[repository, mention, webhook_secret, api_token])?;
        if !repository
            .split_once('/')
            .is_some_and(|(owner, repo)| valid_github_segment(owner) && valid_github_segment(repo))
            || !mention.strip_prefix('@').is_some_and(valid_github_segment)
        {
            return Err(AdapterError::Invalid);
        }
        Ok(Self {
            repository: repository.into(),
            mention: mention.into(),
            webhook_secret: webhook_secret.into(),
            api_token: api_token.into(),
            http: PlatformHttp::new("https://api.github.com")?,
        })
    }

    pub fn with_base_url(mut self, url: &str) -> Result<Self, AdapterError> {
        self.http = PlatformHttp::new(url)?;
        Ok(self)
    }
}

#[async_trait]
impl WebhookAdapter for GitHub {
    fn supports(&self, capability: Capability) -> bool {
        use Capability::*;
        matches!(
            capability,
            EditMessage
                | DeleteMessage
                | AddReaction
                | RemoveReaction
                | OAuthAccountLink
                | MessageHistory
        )
    }

    async fn receive(
        &self,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<WebhookEvent, AdapterError> {
        let signature = header(headers, "x-hub-signature-256")
            .and_then(|value| value.strip_prefix("sha256="))
            .ok_or(AdapterError::Unauthorized)?;
        verify_mac(&self.webhook_secret, &[body], signature)?;
        let kind = header(headers, "x-github-event").unwrap_or_default();
        if !matches!(kind, "issues" | "issue_comment") {
            return Ok(WebhookEvent::Ignore);
        }
        let payload: Value = serde_json::from_slice(body).map_err(|_| AdapterError::Invalid)?;
        if !string(&payload["repository"], "full_name")?.eq_ignore_ascii_case(&self.repository) {
            return Err(AdapterError::Unauthorized);
        }
        if payload["sender"]["type"] != "User" {
            return Ok(WebhookEvent::Ignore);
        }
        let content = match (kind, payload["action"].as_str()) {
            ("issues", Some("opened")) => &payload["issue"],
            ("issue_comment", Some("created")) => &payload["comment"],
            _ => return Ok(WebhookEvent::Ignore),
        };
        let body = content["body"].as_str().unwrap_or_default().trim_start();
        let mut words = body.splitn(2, char::is_whitespace);
        if !words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case(&self.mention))
        {
            return Ok(WebhookEvent::Ignore);
        }
        let prompt = words.next().unwrap_or_default().trim();
        if prompt.is_empty() {
            return Ok(WebhookEvent::Ignore);
        }
        let issue = payload["issue"]["number"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or(AdapterError::Invalid)?;
        let sender = payload["sender"]["id"]
            .as_u64()
            .ok_or(AdapterError::Invalid)?;
        // Deduplicate on a signed payload ID, independent of unsigned headers.
        let event_id = content["id"].as_u64().ok_or(AdapterError::Invalid)?;
        Ok(WebhookEvent::Message(InboundMessage {
            principal: Principal::new(&self.repository, sender.to_string()),
            event_id: format!("{kind}/{event_id}"),
            thread_key: issue.to_string(),
            prompt: prompt.into(),
            destination: json!({"issue":issue}),
        }))
    }

    async fn deliver(&self, reply: OutboundReply<'_>) -> Result<(), AdapterError> {
        let issue = reply.destination["issue"]
            .as_u64()
            .ok_or(AdapterError::Delivery)?;
        let request = self
            .comment_request(
                reqwest::Method::POST,
                &["issues", &issue.to_string(), "comments"],
            )?
            .json(&json!({ "body":reply.text }));
        outbound(request).await?;
        Ok(())
    }
}

fn attachment_prompt<'a>(prompt: &'a str, files: &[String]) -> Option<&'a str> {
    if !prompt.trim().is_empty() {
        return Some(prompt);
    }
    (!files.is_empty()).then_some("Review the attached file.")
}

fn valid_github_segment(value: &str) -> bool {
    !value.is_empty()
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}
