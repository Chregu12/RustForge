//! Explicitly registered, authenticated button and command handlers.

use axum::{
    body::Body,
    extract::{FromRequest, Request},
    http::{header::CONTENT_TYPE, HeaderMap, Method},
    Form,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{string, AdapterError, InboundMessage, Principal, Slack, Telegram, WebhookEvent};

const ACTION_PREFIX: &str = "rf_action_";
const MAX_ACTIONS: usize = 8;

#[derive(Clone)]
pub struct ActionButton {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) prompt: String,
}

impl ActionButton {
    /// Link a native button to an application-defined prompt. Button clicks
    /// only identify an action and supply no untrusted values to its prompt.
    pub fn new(id: &str, label: &str, prompt: &str) -> Result<Self, AdapterError> {
        if id.is_empty()
            || id.len() > 48
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            || label.trim().is_empty()
            || label.len() > 64
            || prompt.trim().is_empty()
            || prompt.len() > 32_768
        {
            return Err(AdapterError::Invalid);
        }
        Ok(Self {
            id: format!("{ACTION_PREFIX}{id}"),
            label: label.into(),
            prompt: prompt.into(),
        })
    }
}

/// Select one of several application-registered turn prompts.
#[derive(Clone)]
pub struct ActionMenu {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) options: Vec<ActionButton>,
}

impl ActionMenu {
    pub fn new(id: &str, label: &str, options: Vec<ActionButton>) -> Result<Self, AdapterError> {
        if id.is_empty()
            || id.len() > 48
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            || label.trim().is_empty()
            || label.len() > 64
            || options.is_empty()
        {
            return Err(AdapterError::Invalid);
        }
        validate_buttons(&options)?;
        Ok(Self {
            id: format!("rf_menu_{id}"),
            label: label.into(),
            options,
        })
    }
}

pub(super) fn validate_menus(menus: &[ActionMenu]) -> Result<(), AdapterError> {
    if menus.len() > 4
        || menus
            .iter()
            .enumerate()
            .any(|(index, menu)| menus[..index].iter().any(|earlier| earlier.id == menu.id))
    {
        return Err(AdapterError::Invalid);
    }
    Ok(())
}

#[derive(Deserialize)]
struct SlackForm {
    payload: Option<String>,
    command: Option<String>,
    team_id: Option<String>,
    channel_id: Option<String>,
    user_id: Option<String>,
    trigger_id: Option<String>,
}

impl Slack {
    /// Accept configured action buttons in direct messages or explicitly listed channels.
    pub fn with_action_buttons(mut self, buttons: Vec<ActionButton>) -> Result<Self, AdapterError> {
        validate_buttons(&buttons)?;
        self.buttons = buttons;
        Ok(self)
    }

    /// Add fixed-choice Slack Block Kit select menus.
    pub fn with_action_menus(mut self, menus: Vec<ActionMenu>) -> Result<Self, AdapterError> {
        validate_menus(&menus)?;
        self.menus = menus;
        Ok(self)
    }

    /// Map a signed slash command to a fixed prompt. Only direct messages and
    /// explicitly allowed channels can use it. Command text and callback URLs are ignored.
    pub fn with_command(mut self, command: &str, prompt: &str) -> Result<Self, AdapterError> {
        let name = command.strip_prefix('/').ok_or(AdapterError::Invalid)?;
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            || prompt.trim().is_empty()
            || prompt.len() > 32_768
            || self.commands.len() >= 32
            || self
                .commands
                .insert(command.into(), prompt.into())
                .is_some()
        {
            return Err(AdapterError::Invalid);
        }
        Ok(self)
    }

    /// Handle a named emoji reaction through a fixed application prompt.
    pub fn with_reaction(mut self, emoji: &str, prompt: &str) -> Result<Self, AdapterError> {
        if !emoji
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_+".contains(&byte))
        {
            return Err(AdapterError::Invalid);
        }
        register_reaction(&mut self.reactions, emoji, prompt)?;
        Ok(self)
    }

    pub(super) fn receive_reaction(&self, payload: &Value) -> Result<WebhookEvent, AdapterError> {
        let event = &payload["event"];
        if event["item"]["type"] != "message" {
            return Ok(WebhookEvent::Ignore);
        }
        let Some(prompt) = event["reaction"]
            .as_str()
            .and_then(|emoji| self.reactions.get(emoji))
        else {
            return Ok(WebhookEvent::Ignore);
        };
        let channel = string(&event["item"], "channel")?;
        if !self.allows_interaction(channel) {
            return Ok(WebhookEvent::Ignore);
        }
        let thread = string(&event["item"], "ts")?;
        Ok(WebhookEvent::Interaction {
            event: InboundMessage {
                principal: Principal::new(&self.team, string(event, "user")?),
                event_id: string(payload, "event_id")?.into(),
                thread_key: if channel.starts_with('D') {
                    channel.into()
                } else {
                    format!("{channel}/{thread}")
                },
                prompt: prompt.clone(),
                destination: json!({"channel":channel, "thread_ts":thread}),
            },
            acknowledgement: None,
        })
    }

    fn allows_interaction(&self, channel: &str) -> bool {
        channel.starts_with('D')
            || self
                .channels
                .as_ref()
                .is_some_and(|channels| channels.iter().any(|id| id == channel))
    }

    pub(super) async fn receive_form(
        &self,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<WebhookEvent, AdapterError> {
        if self.buttons.is_empty() && self.menus.is_empty() && self.commands.is_empty() {
            return Ok(WebhookEvent::Ignore);
        }
        let mut request = Request::new(Body::from(body.to_vec()));
        *request.method_mut() = Method::POST;
        request.headers_mut().insert(
            CONTENT_TYPE,
            headers
                .get(CONTENT_TYPE)
                .ok_or(AdapterError::Invalid)?
                .clone(),
        );
        let Form(form) = Form::<SlackForm>::from_request(request, &())
            .await
            .map_err(|_| AdapterError::Invalid)?;
        if let Some(payload) = form.payload {
            if form.command.is_some() {
                return Err(AdapterError::Invalid);
            }
            let payload: Value =
                serde_json::from_str(&payload).map_err(|_| AdapterError::Invalid)?;
            return self.receive_action(&payload);
        }
        let Some(prompt) = form
            .command
            .as_deref()
            .and_then(|command| self.commands.get(command))
        else {
            return Ok(WebhookEvent::Ignore);
        };
        if form.team_id.as_deref() != Some(self.team.as_str()) {
            return Err(AdapterError::Unauthorized);
        }
        let channel = form.channel_id.ok_or(AdapterError::Invalid)?;
        if !self.allows_interaction(&channel) {
            return Ok(WebhookEvent::Ignore);
        }
        let user = form.user_id.ok_or(AdapterError::Invalid)?;
        let trigger = form.trigger_id.ok_or(AdapterError::Invalid)?;
        if trigger.is_empty() || trigger.len() > 256 {
            return Err(AdapterError::Invalid);
        }
        Ok(WebhookEvent::Interaction {
            event: InboundMessage {
                principal: Principal::new(&self.team, user),
                event_id: format!("slack-command:{trigger}"),
                thread_key: channel.clone(),
                prompt: prompt.clone(),
                destination: json!({"channel":channel}),
            },
            acknowledgement: None,
        })
    }

    fn receive_action(&self, payload: &Value) -> Result<WebhookEvent, AdapterError> {
        if payload["type"] != "block_actions" || payload["container"]["type"] != "message" {
            return Ok(WebhookEvent::Ignore);
        }
        if payload["team"]["id"] != self.team {
            return Err(AdapterError::Unauthorized);
        }
        let actions = payload["actions"].as_array().ok_or(AdapterError::Invalid)?;
        let [action] = actions.as_slice() else {
            return Ok(WebhookEvent::Ignore);
        };
        let button = match action["type"].as_str() {
            Some("button") => self
                .buttons
                .iter()
                .find(|button| action["action_id"] == button.id),
            Some("static_select") => self
                .menus
                .iter()
                .find(|menu| action["action_id"] == menu.id)
                .and_then(|menu| {
                    menu.options
                        .iter()
                        .find(|option| action["selected_option"]["value"] == option.id)
                }),
            _ => None,
        };
        let Some(button) = button else {
            return Ok(WebhookEvent::Ignore);
        };
        let channel = string(&payload["channel"], "id")?;
        if !self.allows_interaction(channel) {
            return Ok(WebhookEvent::Ignore);
        }
        let trigger = string(action, "action_ts")?;
        if trigger.len() > 64 {
            return Err(AdapterError::Invalid);
        }
        let thread = payload["message"]["thread_ts"]
            .as_str()
            .unwrap_or(string(&payload["container"], "message_ts")?);
        let user = string(&payload["user"], "id")?;
        Ok(WebhookEvent::Interaction {
            event: InboundMessage {
                principal: Principal::new(&self.team, user),
                event_id: format!("slack-action:{}:{channel}:{thread}:{trigger}", button.id),
                thread_key: if channel.starts_with('D') {
                    channel.into()
                } else {
                    format!("{channel}/{thread}")
                },
                prompt: button.prompt.clone(),
                destination: json!({"channel":channel, "thread_ts":thread}),
            },
            acknowledgement: None,
        })
    }

    pub(super) fn apply_markup(&self, body: &mut Value, text: &str) {
        if let Some(card) = &self.card {
            body["blocks"] = card.slack(text);
        }
        if self.buttons.is_empty() && self.menus.is_empty() {
            return;
        }
        if self.card.is_none() {
            let text: String = text.chars().take(2800).collect();
            body["blocks"] = json!([{"type":"section","text":{"type":"plain_text","text":text}}]);
        }
        let elements = self.buttons.iter().map(|button| json!({
            "type":"button", "action_id":button.id, "text":{"type":"plain_text", "text":button.label},
        })).collect::<Vec<_>>();
        if let Some(blocks) = body["blocks"].as_array_mut() {
            if !elements.is_empty() {
                blocks.push(json!({"type":"actions", "elements":elements}));
            }
            blocks.extend(self.menus.iter().map(|menu| {
                let options = menu
                    .options
                    .iter()
                    .map(|option| {
                        json!({
                            "text":{"type":"plain_text","text":option.label}, "value":option.id,
                        })
                    })
                    .collect::<Vec<_>>();
                json!({"type":"actions","elements":[{
                    "type":"static_select", "action_id":menu.id,
                    "placeholder":{"type":"plain_text","text":menu.label}, "options":options,
                }]})
            }));
        }
    }
}

impl Telegram {
    pub fn with_action_buttons(mut self, buttons: Vec<ActionButton>) -> Result<Self, AdapterError> {
        validate_buttons(&buttons)?;
        self.buttons = buttons;
        Ok(self)
    }

    /// Represent registered choices as Telegram inline buttons.
    pub fn with_action_menus(mut self, menus: Vec<ActionMenu>) -> Result<Self, AdapterError> {
        validate_menus(&menus)?;
        if menus.iter().any(|menu| {
            menu.options
                .iter()
                .any(|choice| menu.id.len() + 1 + choice.id.len() > 64)
        }) {
            return Err(AdapterError::Invalid);
        }
        self.menus = menus;
        Ok(self)
    }

    /// Map a Telegram slash command to a fixed prompt.
    pub fn with_command(mut self, command: &str, prompt: &str) -> Result<Self, AdapterError> {
        let name = command.strip_prefix('/').ok_or(AdapterError::Invalid)?;
        if name.is_empty()
            || name.len() > 32
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
            || prompt.trim().is_empty()
            || prompt.len() > 32_768
            || self.commands.len() >= 32
            || self
                .commands
                .insert(command.into(), prompt.into())
                .is_some()
        {
            return Err(AdapterError::Invalid);
        }
        Ok(self)
    }

    pub(super) fn command_prompt(&self, message: &str) -> Option<&str> {
        let command = message.split_whitespace().next()?;
        let name = if let Some((name, bot)) = command.split_once('@') {
            if !self
                .mention
                .as_deref()
                .and_then(|name| name.strip_prefix('@'))
                .is_some_and(|name| name.eq_ignore_ascii_case(bot))
            {
                return None;
            }
            name
        } else {
            command
        };
        self.commands.get(name).map(String::as_str)
    }

    /// Handle a newly added emoji reaction through a fixed application prompt.
    pub fn with_reaction(mut self, emoji: &str, prompt: &str) -> Result<Self, AdapterError> {
        register_reaction(&mut self.reactions, emoji, prompt)?;
        Ok(self)
    }

    pub(super) fn receive_reaction(&self, payload: &Value) -> Result<WebhookEvent, AdapterError> {
        let reaction = &payload["message_reaction"];
        let chat = &reaction["chat"];
        let Some(chat_id) = chat["id"].as_i64() else {
            return Ok(WebhookEvent::Ignore);
        };
        if !matches!(chat["type"].as_str(), Some("group" | "supergroup"))
            || !self.groups.contains(&chat_id)
            || reaction["user"]["is_bot"] == true
        {
            return Ok(WebhookEvent::Ignore);
        }
        let Some(owner) = reaction["user"]["id"].as_i64() else {
            return Ok(WebhookEvent::Ignore);
        };
        let Some(reactions) = reaction["new_reaction"].as_array() else {
            return Ok(WebhookEvent::Ignore);
        };
        let old = reaction["old_reaction"].as_array();
        let prompt = reactions.iter().find_map(|candidate| {
            if candidate["type"] != "emoji" || old.is_some_and(|old| old.contains(candidate)) {
                return None;
            }
            candidate["emoji"]
                .as_str()
                .and_then(|emoji| self.reactions.get(emoji))
        });
        let Some(prompt) = prompt else {
            return Ok(WebhookEvent::Ignore);
        };
        let message_id = reaction["message_id"]
            .as_i64()
            .ok_or(AdapterError::Invalid)?;
        let update_id = payload["update_id"].as_i64().ok_or(AdapterError::Invalid)?;
        Ok(WebhookEvent::Interaction {
            event: InboundMessage {
                principal: Principal::new("telegram", owner.to_string()),
                event_id: format!("telegram-reaction:{update_id}"),
                thread_key: format!("{chat_id}/reaction/{message_id}"),
                prompt: prompt.clone(),
                destination: json!({"chat_id":chat_id, "reply_to":message_id}),
            },
            acknowledgement: None,
        })
    }

    pub(super) fn receive_callback(&self, query: &Value) -> Result<WebhookEvent, AdapterError> {
        if query["from"]["is_bot"] == true {
            return Ok(WebhookEvent::Ignore);
        }
        let Some(data) = query["data"].as_str() else {
            return Ok(WebhookEvent::Ignore);
        };
        let button = if let Some((menu, option)) = data.split_once('/') {
            self.menus
                .iter()
                .find(|candidate| candidate.id == menu)
                .and_then(|menu| menu.options.iter().find(|candidate| candidate.id == option))
        } else {
            self.buttons.iter().find(|button| button.id == data)
        };
        let Some(button) = button else {
            return Ok(WebhookEvent::Ignore);
        };
        let message = &query["message"];
        let chat_kind = message["chat"]["type"].as_str();
        let chat = message["chat"]["id"]
            .as_i64()
            .ok_or(AdapterError::Invalid)?;
        if !matches!(chat_kind, Some("private" | "group" | "supergroup"))
            || (chat_kind != Some("private") && !self.groups.contains(&chat))
        {
            return Ok(WebhookEvent::Ignore);
        }
        let sender = query["from"]["id"].as_i64().ok_or(AdapterError::Invalid)?;
        let reply_to = message["message_id"]
            .as_i64()
            .ok_or(AdapterError::Invalid)?;
        let topic = message["message_thread_id"].as_i64();
        let id = string(query, "id")?;
        Ok(WebhookEvent::Interaction {
            event: InboundMessage {
                principal: Principal::new("telegram", sender.to_string()),
                event_id: format!("telegram-callback:{id}"),
                thread_key: format!("{chat}/{}", topic.unwrap_or(0)),
                prompt: button.prompt.clone(),
                destination: json!({"chat_id":chat, "topic":topic, "reply_to":reply_to}),
            },
            acknowledgement: Some(json!({"method":"answerCallbackQuery", "callback_query_id":id})),
        })
    }

    pub(super) fn apply_markup(&self, body: &mut Value) {
        if let Some(card) = &self.card {
            body["reply_markup"] = card.telegram();
        }
        if self.buttons.is_empty() && self.menus.is_empty() {
            return;
        }
        if self.card.is_none() {
            body["reply_markup"] = json!({"inline_keyboard":[]});
        }
        if let Some(rows) = body["reply_markup"]["inline_keyboard"].as_array_mut() {
            rows.extend(self.buttons.iter().map(|button| {
                json!([
                    {"text":button.label, "callback_data":button.id}
                ])
            }));
            for menu in &self.menus {
                rows.extend(menu.options.iter().map(|choice| {
                    json!([
                        {"text":choice.label, "callback_data":format!("{}/{}", menu.id, choice.id)}
                    ])
                }));
            }
        }
    }
}

pub(super) fn validate_buttons(buttons: &[ActionButton]) -> Result<(), AdapterError> {
    if buttons.len() > MAX_ACTIONS
        || buttons.iter().enumerate().any(|(index, button)| {
            buttons[..index]
                .iter()
                .any(|earlier| earlier.id == button.id)
        })
    {
        return Err(AdapterError::Invalid);
    }
    Ok(())
}

fn register_reaction(
    reactions: &mut std::collections::BTreeMap<String, String>,
    emoji: &str,
    prompt: &str,
) -> Result<(), AdapterError> {
    if emoji.trim().is_empty()
        || emoji.len() > 64
        || emoji.chars().any(char::is_control)
        || prompt.trim().is_empty()
        || prompt.len() > 32_768
        || reactions.len() >= 32
        || reactions.insert(emoji.into(), prompt.into()).is_some()
    {
        return Err(AdapterError::Invalid);
    }
    Ok(())
}
