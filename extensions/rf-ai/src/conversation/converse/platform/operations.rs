//! Native operations over application-authorized platform message references.

use reqwest::Method;
use serde_json::{json, Map, Value};

use super::{bounded_json, chat_json, outbound, string, AdapterError, GitHub, Slack, Telegram};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackMessageId {
    channel: String,
    timestamp: String,
}

impl SlackMessageId {
    pub fn new(channel: &str, timestamp: &str) -> Result<Self, AdapterError> {
        let valid_timestamp = timestamp.split_once('.').is_some_and(|(seconds, micros)| {
            !seconds.is_empty()
                && !micros.is_empty()
                && seconds
                    .bytes()
                    .chain(micros.bytes())
                    .all(|byte| byte.is_ascii_digit())
        });
        if !identifier(channel, 64) || !valid_timestamp || timestamp.len() > 32 {
            return Err(AdapterError::Invalid);
        }
        Ok(Self {
            channel: channel.into(),
            timestamp: timestamp.into(),
        })
    }

    pub fn channel(&self) -> &str {
        &self.channel
    }

    pub fn timestamp(&self) -> &str {
        &self.timestamp
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackMessage {
    pub id: SlackMessageId,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackHistoryPage {
    pub messages: Vec<SlackMessage>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlackChannelKind {
    Public,
    Private,
    Direct,
    MultiDirect,
}

impl SlackChannelKind {
    fn api_name(self) -> &'static str {
        match self {
            Self::Public => "public_channel",
            Self::Private => "private_channel",
            Self::Direct => "im",
            Self::MultiDirect => "mpim",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackChannel {
    pub id: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackChannelPage {
    pub channels: Vec<SlackChannel>,
    pub next_cursor: Option<String>,
}

fn next_cursor(payload: &Value) -> Option<String> {
    payload["response_metadata"]["next_cursor"]
        .as_str()
        .filter(|cursor| !cursor.is_empty() && cursor.len() <= 1024)
        .map(str::to_owned)
}

fn bounded_page(payload: &Value, key: &str, limit: u16) -> Result<(), AdapterError> {
    if !(1..=100).contains(&limit)
        || payload[key]
            .as_array()
            .is_none_or(|items| items.len() > usize::from(limit))
    {
        return Err(AdapterError::Delivery);
    }
    Ok(())
}

pub(super) fn raw_message(payload: Value) -> Result<Map<String, Value>, AdapterError> {
    if serde_json::to_vec(&payload)
        .map_err(|_| AdapterError::Invalid)?
        .len()
        > 65_536
    {
        return Err(AdapterError::Invalid);
    }
    match payload {
        Value::Object(fields) => Ok(fields),
        _ => Err(AdapterError::Invalid),
    }
}

pub(super) fn identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

fn message_text(text: &str) -> Result<(), AdapterError> {
    if text.trim().is_empty() || text.chars().take(4097).count() > 4096 {
        return Err(AdapterError::Invalid);
    }
    Ok(())
}

impl Slack {
    pub(super) fn validate_action_target(&self, channel: &str) -> Result<(), AdapterError> {
        if !identifier(channel, 64) {
            return Err(AdapterError::Invalid);
        }
        if !channel.starts_with('D')
            && self
                .channels
                .as_ref()
                .is_some_and(|channels| !channels.iter().any(|id| id == channel))
        {
            return Err(AdapterError::Unauthorized);
        }
        Ok(())
    }

    async fn action(&self, method: &str, body: Value) -> Result<Value, AdapterError> {
        chat_json(
            self.http
                .post(&[method])?
                .bearer_auth(&self.bot_token)
                .json(&body),
        )
        .await
    }

    /// Discover a bounded page of available conversations for this installation.
    /// Apply the configured channel allowlist to returned channel identifiers.
    pub async fn channels(
        &self,
        kind: SlackChannelKind,
        cursor: Option<&str>,
        limit: u16,
    ) -> Result<SlackChannelPage, AdapterError> {
        if !(1..=100).contains(&limit) || cursor.is_some_and(|cursor| cursor.len() > 1024) {
            return Err(AdapterError::Invalid);
        }
        let limit_text = limit.to_string();
        let mut query = vec![
            ("team_id", self.team.as_str()),
            ("types", kind.api_name()),
            ("exclude_archived", "true"),
            ("limit", limit_text.as_str()),
        ];
        if let Some(cursor) = cursor {
            query.push(("cursor", cursor));
        }
        let payload = chat_json(
            self.http
                .request(Method::GET, &["conversations.list"])?
                .bearer_auth(&self.bot_token)
                .query(&query),
        )
        .await?;
        bounded_page(&payload, "channels", limit)?;
        let channels = payload["channels"]
            .as_array()
            .ok_or(AdapterError::Delivery)?
            .iter()
            .filter_map(|channel| {
                let id = channel["id"].as_str()?;
                self.validate_action_target(id).ok()?;
                Some(SlackChannel {
                    id: id.to_owned(),
                    name: channel["name"].as_str().map(str::to_owned),
                })
            })
            .collect();
        Ok(SlackChannelPage {
            channels,
            next_cursor: next_cursor(&payload),
        })
    }

    /// Open a direct conversation with an application-authorized Slack user.
    pub async fn open_direct(&self, user: &str) -> Result<SlackChannel, AdapterError> {
        if !identifier(user, 64) || !(user.starts_with('U') || user.starts_with('W')) {
            return Err(AdapterError::Invalid);
        }
        let payload = self
            .action("conversations.open", json!({"users":user}))
            .await?;
        let id = payload["channel"]["id"]
            .as_str()
            .ok_or(AdapterError::Delivery)?;
        if !id.starts_with('D') || !identifier(id, 64) {
            return Err(AdapterError::Delivery);
        }
        Ok(SlackChannel {
            id: id.into(),
            name: None,
        })
    }

    /// Send an application-owned Block Kit payload to an authorized channel.
    /// The explicit target controls addressing and the adapter supplies authentication.
    pub async fn post_raw_message(
        &self,
        channel: &str,
        thread: Option<&SlackMessageId>,
        payload: Value,
    ) -> Result<SlackMessageId, AdapterError> {
        self.validate_action_target(channel)?;
        let mut fields = raw_message(payload)?;
        fields.remove("token");
        fields.remove("thread_ts");
        fields.insert("channel".into(), json!(channel));
        if let Some(thread) = thread {
            if thread.channel() != channel {
                return Err(AdapterError::Invalid);
            }
            fields.insert("thread_ts".into(), json!(thread.timestamp()));
        }
        let result = self
            .action("chat.postMessage", Value::Object(fields))
            .await?;
        if result["channel"] != channel {
            return Err(AdapterError::Delivery);
        }
        SlackMessageId::new(channel, string(&result, "ts")?).map_err(|_| AdapterError::Delivery)
    }

    /// Send a transient, recipient-specific message. Slack applies channel
    /// membership and recipient presence rules to delivery.
    pub async fn post_ephemeral(
        &self,
        channel: &str,
        user: &str,
        text: &str,
    ) -> Result<(), AdapterError> {
        self.validate_action_target(channel)?;
        message_text(text)?;
        if !identifier(user, 64) || !(user.starts_with('U') || user.starts_with('W')) {
            return Err(AdapterError::Invalid);
        }
        self.action(
            "chat.postEphemeral",
            json!({
                "channel":channel, "user":user, "text":text, "mrkdwn":false,
            }),
        )
        .await
        .map(|_| ())
    }

    /// Set a transient Slack assistant-thread status. Pass an empty status
    /// to clear it. The installation needs the assistant threading scope.
    pub async fn set_status(
        &self,
        thread: &SlackMessageId,
        status: &str,
    ) -> Result<(), AdapterError> {
        self.validate_action_target(thread.channel())?;
        if status.len() > 255 || status.chars().any(char::is_control) {
            return Err(AdapterError::Invalid);
        }
        self.action(
            "assistant.threads.setStatus",
            json!({
                "channel_id":thread.channel(), "thread_ts":thread.timestamp(), "status":status,
            }),
        )
        .await
        .map(|_| ())
    }

    /// Post to an authorized channel or thread, returning its native message reference.
    pub async fn post_message(
        &self,
        channel: &str,
        thread: Option<&SlackMessageId>,
        text: &str,
    ) -> Result<SlackMessageId, AdapterError> {
        self.validate_action_target(channel)?;
        message_text(text)?;
        let mut body = json!({
            "channel":channel, "text":text, "mrkdwn":false,
            "unfurl_links":false, "unfurl_media":false,
        });
        if let Some(thread) = thread {
            if thread.channel() != channel {
                return Err(AdapterError::Invalid);
            }
            body["thread_ts"] = json!(thread.timestamp());
        }
        self.apply_markup(&mut body, text);
        let result = self.action("chat.postMessage", body).await?;
        let id = SlackMessageId::new(string(&result, "channel")?, string(&result, "ts")?)
            .map_err(|_| AdapterError::Delivery)?;
        if id.channel() != channel {
            return Err(AdapterError::Delivery);
        }
        Ok(id)
    }

    pub async fn edit_message(&self, id: &SlackMessageId, text: &str) -> Result<(), AdapterError> {
        self.validate_action_target(id.channel())?;
        message_text(text)?;
        let mut body = json!({
            "channel":id.channel(), "ts":id.timestamp(), "text":text, "mrkdwn":false,
        });
        self.apply_markup(&mut body, text);
        self.action("chat.update", body).await.map(|_| ())
    }

    pub async fn delete_message(&self, id: &SlackMessageId) -> Result<(), AdapterError> {
        self.validate_action_target(id.channel())?;
        self.action(
            "chat.delete",
            json!({"channel":id.channel(), "ts":id.timestamp()}),
        )
        .await
        .map(|_| ())
    }

    /// Add or remove the named Slack emoji from a message.
    pub async fn react(
        &self,
        id: &SlackMessageId,
        emoji: &str,
        present: bool,
    ) -> Result<(), AdapterError> {
        self.validate_action_target(id.channel())?;
        if !identifier(emoji, 64) {
            return Err(AdapterError::Invalid);
        }
        let method = if present {
            "reactions.add"
        } else {
            "reactions.remove"
        };
        self.action(
            method,
            json!({
                "channel":id.channel(), "timestamp":id.timestamp(), "name":emoji,
            }),
        )
        .await
        .map(|_| ())
    }

    /// Fetch a bounded page of channel or direct message history.
    pub async fn history(
        &self,
        channel: &str,
        cursor: Option<&str>,
        limit: u16,
    ) -> Result<SlackHistoryPage, AdapterError> {
        self.history_page(channel, None, cursor, limit).await
    }

    pub async fn thread_history(
        &self,
        thread: &SlackMessageId,
        cursor: Option<&str>,
        limit: u16,
    ) -> Result<SlackHistoryPage, AdapterError> {
        self.history_page(thread.channel(), Some(thread.timestamp()), cursor, limit)
            .await
    }

    async fn history_page(
        &self,
        channel: &str,
        thread: Option<&str>,
        cursor: Option<&str>,
        limit: u16,
    ) -> Result<SlackHistoryPage, AdapterError> {
        self.validate_action_target(channel)?;
        if !(1..=100).contains(&limit) || cursor.is_some_and(|cursor| cursor.len() > 1024) {
            return Err(AdapterError::Invalid);
        }
        let method = if thread.is_some() {
            "conversations.replies"
        } else {
            "conversations.history"
        };
        let limit_text = limit.to_string();
        let mut query = vec![("channel", channel), ("limit", limit_text.as_str())];
        if let Some(thread) = thread {
            query.push(("ts", thread));
        }
        if let Some(cursor) = cursor {
            query.push(("cursor", cursor));
        }
        let payload = chat_json(
            self.http
                .request(Method::GET, &[method])?
                .bearer_auth(&self.bot_token)
                .query(&query),
        )
        .await?;
        let items = payload["messages"]
            .as_array()
            .ok_or(AdapterError::Delivery)?;
        if items.len() > usize::from(limit) {
            return Err(AdapterError::Delivery);
        }
        let messages = items
            .iter()
            .map(|message| {
                let timestamp = message["ts"].as_str().ok_or(AdapterError::Delivery)?;
                Ok(SlackMessage {
                    id: SlackMessageId::new(channel, timestamp)
                        .map_err(|_| AdapterError::Delivery)?,
                    text: message["text"].as_str().unwrap_or_default().to_owned(),
                })
            })
            .collect::<Result<_, AdapterError>>()?;
        Ok(SlackHistoryPage {
            messages,
            next_cursor: next_cursor(&payload),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelegramMessageId {
    pub chat: i64,
    pub message: i64,
}

impl Telegram {
    pub(super) fn validate_action_chat(&self, chat: i64) -> Result<(), AdapterError> {
        if chat == 0 {
            return Err(AdapterError::Invalid);
        }
        if chat < 0 && !self.groups.contains(&chat) {
            return Err(AdapterError::Unauthorized);
        }
        Ok(())
    }

    fn validate_action_message(&self, id: TelegramMessageId) -> Result<(), AdapterError> {
        self.validate_action_chat(id.chat)?;
        if id.message <= 0 {
            return Err(AdapterError::Invalid);
        }
        Ok(())
    }

    async fn action(&self, method: &str, body: Value) -> Result<Value, AdapterError> {
        chat_json(
            self.http
                .post(&[&format!("bot{}", self.bot_token), method])?
                .json(&body),
        )
        .await
    }

    /// Send application-owned native message fields to an authorized chat.
    pub async fn post_raw_message(
        &self,
        chat: i64,
        topic: Option<i64>,
        payload: Value,
    ) -> Result<TelegramMessageId, AdapterError> {
        self.validate_action_chat(chat)?;
        let mut fields = raw_message(payload)?;
        fields.remove("business_connection_id");
        fields.remove("message_thread_id");
        fields.insert("chat_id".into(), json!(chat));
        let mut body = Value::Object(fields);
        add_topic(&mut body, topic)?;
        let response = self.action("sendMessage", body).await?;
        decode_telegram_message(chat, &response)
    }

    pub async fn post_message(
        &self,
        chat: i64,
        topic: Option<i64>,
        text: &str,
    ) -> Result<TelegramMessageId, AdapterError> {
        self.validate_action_chat(chat)?;
        message_text(text)?;
        let mut body = json!({"chat_id":chat, "text":text});
        add_topic(&mut body, topic)?;
        self.apply_markup(&mut body);
        let response = self.action("sendMessage", body).await?;
        decode_telegram_message(chat, &response)
    }

    pub async fn edit_message(
        &self,
        id: TelegramMessageId,
        text: &str,
    ) -> Result<(), AdapterError> {
        self.validate_action_message(id)?;
        message_text(text)?;
        let mut body = json!({"chat_id":id.chat, "message_id":id.message, "text":text});
        self.apply_markup(&mut body);
        self.action("editMessageText", body).await.map(|_| ())
    }

    pub async fn delete_message(&self, id: TelegramMessageId) -> Result<(), AdapterError> {
        self.validate_action_message(id)?;
        self.action(
            "deleteMessage",
            json!({"chat_id":id.chat, "message_id":id.message}),
        )
        .await
        .map(|_| ())
    }

    /// Set the bot's emoji reaction. Pass `None` to clear it.
    pub async fn react(
        &self,
        id: TelegramMessageId,
        emoji: Option<&str>,
    ) -> Result<(), AdapterError> {
        self.validate_action_message(id)?;
        let reactions = match emoji {
            Some(emoji)
                if !emoji.trim().is_empty()
                    && emoji.len() <= 32
                    && !emoji.chars().any(char::is_control) =>
            {
                json!([{"type":"emoji", "emoji":emoji}])
            }
            Some(_) => return Err(AdapterError::Invalid),
            None => json!([]),
        };
        self.action(
            "setMessageReaction",
            json!({
                "chat_id":id.chat, "message_id":id.message, "reaction":reactions,
            }),
        )
        .await
        .map(|_| ())
    }

    pub async fn typing(&self, chat: i64, topic: Option<i64>) -> Result<(), AdapterError> {
        self.validate_action_chat(chat)?;
        let mut body = json!({"chat_id":chat, "action":"typing"});
        add_topic(&mut body, topic)?;
        self.action("sendChatAction", body).await.map(|_| ())
    }
}

fn decode_telegram_message(chat: i64, response: &Value) -> Result<TelegramMessageId, AdapterError> {
    let message = response["result"]["message_id"]
        .as_i64()
        .ok_or(AdapterError::Delivery)?;
    if response["result"]["chat"]["id"].as_i64() != Some(chat) || message <= 0 {
        return Err(AdapterError::Delivery);
    }
    Ok(TelegramMessageId { chat, message })
}

fn add_topic(body: &mut Value, topic: Option<i64>) -> Result<(), AdapterError> {
    if let Some(topic) = topic {
        if topic <= 0 {
            return Err(AdapterError::Invalid);
        }
        body["message_thread_id"] = json!(topic);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubComment {
    pub id: u64,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHubReaction {
    PlusOne,
    MinusOne,
    Laugh,
    Confused,
    Heart,
    Hooray,
    Rocket,
    Eyes,
}

impl GitHubReaction {
    fn api_name(self) -> &'static str {
        match self {
            Self::PlusOne => "+1",
            Self::MinusOne => "-1",
            Self::Laugh => "laugh",
            Self::Confused => "confused",
            Self::Heart => "heart",
            Self::Hooray => "hooray",
            Self::Rocket => "rocket",
            Self::Eyes => "eyes",
        }
    }
}

impl GitHub {
    pub(super) fn comment_request(
        &self,
        method: Method,
        suffix: &[&str],
    ) -> Result<reqwest::RequestBuilder, AdapterError> {
        let (owner, repo) = self
            .repository
            .split_once('/')
            .ok_or(AdapterError::Delivery)?;
        let mut path = vec!["repos", owner, repo];
        path.extend_from_slice(suffix);
        Ok(self
            .http
            .request(method, &path)?
            .header("user-agent", "RustForge-Converse")
            .header("accept", "application/vnd.github+json")
            .bearer_auth(&self.api_token))
    }

    pub async fn post_comment(
        &self,
        issue: u64,
        text: &str,
    ) -> Result<GitHubComment, AdapterError> {
        message_text(text)?;
        let issue = positive(issue)?;
        let request = self
            .comment_request(Method::POST, &["issues", &issue, "comments"])?
            .json(&json!({"body":text}));
        decode_comment(&bounded_json(request, 512 * 1024).await?)
    }

    pub async fn edit_comment(
        &self,
        comment: u64,
        text: &str,
    ) -> Result<GitHubComment, AdapterError> {
        message_text(text)?;
        let comment = positive(comment)?;
        let request = self
            .comment_request(Method::PATCH, &["issues", "comments", &comment])?
            .json(&json!({"body":text}));
        decode_comment(&bounded_json(request, 512 * 1024).await?)
    }

    pub async fn delete_comment(&self, comment: u64) -> Result<(), AdapterError> {
        let comment = positive(comment)?;
        outbound(self.comment_request(Method::DELETE, &["issues", "comments", &comment])?)
            .await
            .map(|_| ())
    }

    /// Read one API page from the configured repository. Advance `page` to
    /// continue; a short page is the end of the current result set.
    pub async fn comment_history(
        &self,
        issue: u64,
        page: u32,
        limit: u16,
    ) -> Result<Vec<GitHubComment>, AdapterError> {
        let issue = positive(issue)?;
        if page == 0 || !(1..=100).contains(&limit) {
            return Err(AdapterError::Invalid);
        }
        let request = self
            .comment_request(Method::GET, &["issues", &issue, "comments"])?
            .query(&[("page", page), ("per_page", u32::from(limit))]);
        let payload = bounded_json(request, 512 * 1024).await?;
        let items = payload.as_array().ok_or(AdapterError::Delivery)?;
        if items.len() > usize::from(limit) {
            return Err(AdapterError::Delivery);
        }
        items.iter().map(decode_comment).collect()
    }

    /// Add a native reaction and return the reaction's server-generated ID.
    pub async fn react(&self, comment: u64, reaction: GitHubReaction) -> Result<u64, AdapterError> {
        let comment = positive(comment)?;
        let request = self
            .comment_request(Method::POST, &["issues", "comments", &comment, "reactions"])?
            .json(&json!({"content":reaction.api_name()}));
        bounded_json(request, 512 * 1024).await?["id"]
            .as_u64()
            .filter(|id| *id != 0)
            .ok_or(AdapterError::Delivery)
    }

    pub async fn remove_reaction(&self, comment: u64, reaction: u64) -> Result<(), AdapterError> {
        let comment = positive(comment)?;
        let reaction = positive(reaction)?;
        outbound(self.comment_request(
            Method::DELETE,
            &["issues", "comments", &comment, "reactions", &reaction],
        )?)
        .await
        .map(|_| ())
    }
}

fn positive(value: u64) -> Result<String, AdapterError> {
    if value == 0 {
        return Err(AdapterError::Invalid);
    }
    Ok(value.to_string())
}

fn decode_comment(value: &Value) -> Result<GitHubComment, AdapterError> {
    Ok(GitHubComment {
        id: value["id"]
            .as_u64()
            .filter(|id| *id != 0)
            .ok_or(AdapterError::Delivery)?,
        body: value["body"]
            .as_str()
            .ok_or(AdapterError::Delivery)?
            .to_owned(),
    })
}
