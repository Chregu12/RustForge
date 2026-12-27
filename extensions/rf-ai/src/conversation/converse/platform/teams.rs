//! Microsoft Teams Bot Connector adapter for personal chat.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::http::HeaderMap;
use jsonwebtoken::{decode, decode_header, jwk::Jwk, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::{
    bounded_json, header,
    interactions::{validate_buttons, validate_menus},
    outbound, string, ActionButton, ActionMenu, LinkCard, PlatformHttp,
};
use crate::converse::{
    AdapterError, Capability, InboundMessage, OutboundReply, Principal, WebhookAdapter,
    WebhookEvent,
};

const ISSUER: &str = "https://api.botframework.com";
const SIGNING_KEYS: &str = "https://login.botframework.com/v1/.well-known/keys";
const KEY_REFRESH_INTERVAL: Duration = Duration::from_secs(86_400);
const UNKNOWN_KEY_COOLDOWN: Duration = Duration::from_secs(30);

/// A single-tenant Microsoft Teams connection. Pin the Connector service URL
/// advertised for the bot so outbound OAuth credentials stay on that endpoint.
pub struct Teams {
    app_id: String,
    app_secret: String,
    tenant: String,
    connector: PlatformHttp,
    signing_keys: reqwest::Url,
    oauth_endpoint: reqwest::Url,
    keys: Mutex<Option<CachedKeys>>,
    access_token: Mutex<Option<CachedToken>>,
    groups: Vec<String>,
    card: Option<LinkCard>,
    buttons: Vec<ActionButton>,
    menus: Vec<ActionMenu>,
}

/// The participant and conversation of a trusted Teams activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamsTarget {
    pub conversation: String,
    pub bot: String,
    pub recipient: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamsActivityId {
    pub conversation: String,
    pub activity: String,
}

fn activity_identifier(value: &str) -> Result<&str, AdapterError> {
    if value.is_empty()
        || value.len() > 512
        || matches!(value, "." | "..")
        || value.chars().any(|ch| ch.is_control() || ch == '/')
    {
        return Err(AdapterError::Invalid);
    }
    Ok(value)
}

#[derive(Deserialize)]
struct SigningKeys {
    keys: Vec<SigningKey>,
}

#[derive(Deserialize)]
struct SigningKey {
    #[serde(flatten)]
    jwk: Jwk,
    #[serde(default)]
    endorsements: Vec<String>,
}

struct CachedKeys {
    document: SigningKeys,
    fetched_at: Instant,
}

#[derive(Deserialize)]
struct ConnectorClaims {
    #[serde(rename = "serviceurl", alias = "serviceUrl")]
    service_url: String,
}

struct CachedToken {
    token: String,
    expires_at: Instant,
}

#[derive(Deserialize)]
struct OAuthResponse {
    access_token: String,
    expires_in: u64,
    token_type: String,
}

impl Teams {
    pub fn new(
        app_id: &str,
        app_secret: &str,
        tenant: &str,
        service_url: &str,
    ) -> Result<Self, AdapterError> {
        if uuid::Uuid::parse_str(app_id).is_err()
            || uuid::Uuid::parse_str(tenant).is_err()
            || app_secret.trim().is_empty()
        {
            return Err(AdapterError::Invalid);
        }
        let oauth_endpoint =
            format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token");
        Ok(Self {
            app_id: app_id.into(),
            app_secret: app_secret.into(),
            tenant: tenant.to_ascii_lowercase(),
            connector: PlatformHttp::new(service_url)?,
            signing_keys: PlatformHttp::parse_url(SIGNING_KEYS)?,
            oauth_endpoint: PlatformHttp::parse_url(&oauth_endpoint)?,
            keys: Mutex::new(None),
            access_token: Mutex::new(None),
            groups: Vec::new(),
            card: None,
            buttons: Vec::new(),
            menus: Vec::new(),
        })
    }

    /// Replace trusted authentication endpoints for a local HTTP fixture.
    /// Required issuer, audience and service URL claims still apply.
    pub fn with_auth_endpoints(
        mut self,
        jwks_url: &str,
        oauth_url: &str,
    ) -> Result<Self, AdapterError> {
        self.signing_keys = PlatformHttp::parse_url(jwks_url)?;
        self.oauth_endpoint = PlatformHttp::parse_url(oauth_url)?;
        Ok(self)
    }

    /// Allow addressed messages in explicitly named group-chat or channel
    /// conversations. Inbound messages must include the bot mention entity.
    pub fn allow_groups(mut self, conversations: Vec<String>) -> Self {
        self.groups = conversations;
        self
    }

    pub fn with_card(mut self, card: LinkCard) -> Self {
        self.card = Some(card);
        self
    }

    /// Register fixed prompts for authenticated Adaptive Card submissions.
    pub fn with_action_buttons(mut self, buttons: Vec<ActionButton>) -> Result<Self, AdapterError> {
        validate_buttons(&buttons)?;
        self.buttons = buttons;
        Ok(self)
    }

    pub fn with_action_menus(mut self, menus: Vec<ActionMenu>) -> Result<Self, AdapterError> {
        validate_menus(&menus)?;
        self.menus = menus;
        Ok(self)
    }

    fn apply_markup(&self, body: &mut Value) {
        if let Some(card) = &self.card {
            body["attachments"] = card.teams();
        }
        if self.buttons.is_empty() && self.menus.is_empty() {
            return;
        }
        if self.card.is_none() {
            body["attachments"] = json!([]);
        }
        if let Some(attachments) = body["attachments"].as_array_mut() {
            let actions = self.buttons.iter().map(|button| json!({
                "type":"Action.Submit", "title":button.label, "data":{"rf_action":button.id},
            })).collect::<Vec<_>>();
            if !actions.is_empty() {
                attachments.push(json!({
                    "contentType":"application/vnd.microsoft.card.adaptive",
                    "content":{"type":"AdaptiveCard", "version":"1.4", "actions":actions}
                }));
            }
            attachments.extend(self.menus.iter().map(|menu| {
                let choices = menu.options.iter().map(|choice| json!({
                    "title":choice.label, "value":choice.id,
                })).collect::<Vec<_>>();
                json!({
                    "contentType":"application/vnd.microsoft.card.adaptive",
                    "content":{"type":"AdaptiveCard", "version":"1.4",
                        "body":[{"type":"Input.ChoiceSet","id":menu.id,"label":menu.label,
                            "choices":choices, "isRequired":true, "errorMessage":"Choose an option"}],
                        "actions":[{"type":"Action.Submit","title":"Select","data":{"rf_menu":menu.id}}]}
                })
            }));
        }
    }

    fn receive_action(&self, activity: &Value) -> Result<WebhookEvent, AdapterError> {
        let value = &activity["value"];
        let button = if let Some(id) = value["rf_menu"].as_str() {
            self.menus
                .iter()
                .find(|menu| menu.id == id)
                .and_then(|menu| {
                    menu.options
                        .iter()
                        .find(|option| value[&menu.id] == option.id)
                })
        } else {
            self.buttons
                .iter()
                .find(|button| value["rf_action"] == button.id)
        };
        let Some(button) = button else {
            return Ok(WebhookEvent::Ignore);
        };
        let conversation = string(&activity["conversation"], "id")?;
        let kind = activity["conversation"]["conversationType"].as_str();
        if kind != Some("personal")
            && (!matches!(kind, Some("channel" | "groupChat"))
                || !self.groups.iter().any(|allowed| allowed == conversation))
        {
            return Ok(WebhookEvent::Ignore);
        }
        let from = string(&activity["from"], "id")?;
        let bot = string(&activity["recipient"], "id")?;
        if from == bot {
            return Ok(WebhookEvent::Ignore);
        }
        let message = string(activity, "id")?;
        let reply_to = activity["replyToId"].as_str().unwrap_or(message);
        Ok(WebhookEvent::Interaction {
            event: InboundMessage {
                principal: Principal::new(&self.tenant, from),
                event_id: format!("teams-action:{conversation}/{message}"),
                thread_key: conversation.into(),
                prompt: button.prompt.clone(),
                destination: json!({"conversation":conversation, "message":reply_to, "owner":from, "bot":bot}),
            },
            acknowledgement: None,
        })
    }

    fn activity(&self, target: &TeamsTarget, kind: &str) -> Result<Value, AdapterError> {
        Ok(json!({
            "type":kind,
            "from":{"id":activity_identifier(&target.bot)?},
            "recipient":{"id":activity_identifier(&target.recipient)?},
            "conversation":{"id":activity_identifier(&target.conversation)?},
        }))
    }

    fn text_activity(&self, target: &TeamsTarget, text: &str) -> Result<Value, AdapterError> {
        if text.trim().is_empty() || text.len() > 32_768 {
            return Err(AdapterError::Invalid);
        }
        let mut body = self.activity(target, "message")?;
        body["text"] = json!(text);
        body["textFormat"] = json!("plain");
        self.apply_markup(&mut body);
        Ok(body)
    }

    /// Send an application-owned Adaptive Card or other native message payload.
    pub async fn post_raw_message(
        &self,
        target: &TeamsTarget,
        payload: Value,
    ) -> Result<TeamsActivityId, AdapterError> {
        let mut fields = super::operations::raw_message(payload)?;
        fields.remove("serviceUrl");
        fields.remove("replyToId");
        if let Value::Object(addressing) = self.activity(target, "message")? {
            fields.extend(addressing);
        }
        self.post_activity(target, Value::Object(fields)).await
    }

    /// Send to a Teams target already authorized by the application.
    pub async fn post_message(
        &self,
        target: &TeamsTarget,
        text: &str,
    ) -> Result<TeamsActivityId, AdapterError> {
        self.post_activity(target, self.text_activity(target, text)?)
            .await
    }

    async fn post_activity(
        &self,
        target: &TeamsTarget,
        body: Value,
    ) -> Result<TeamsActivityId, AdapterError> {
        let request = self
            .connector
            .post(&["v3", "conversations", &target.conversation, "activities"])?
            .bearer_auth(self.token().await?)
            .json(&body);
        let response = bounded_json(request, 512 * 1024).await?;
        Ok(TeamsActivityId {
            conversation: target.conversation.clone(),
            activity: activity_identifier(string(&response, "id")?)?.into(),
        })
    }

    pub async fn edit_message(
        &self,
        target: &TeamsTarget,
        id: &TeamsActivityId,
        text: &str,
    ) -> Result<(), AdapterError> {
        if target.conversation != id.conversation {
            return Err(AdapterError::Invalid);
        }
        let activity = activity_identifier(&id.activity)?;
        let body = self.text_activity(target, text)?;
        outbound(
            self.connector
                .request(
                    reqwest::Method::PUT,
                    &[
                        "v3",
                        "conversations",
                        &id.conversation,
                        "activities",
                        activity,
                    ],
                )?
                .bearer_auth(self.token().await?)
                .json(&body),
        )
        .await
        .map(|_| ())
    }

    pub async fn delete_message(&self, id: &TeamsActivityId) -> Result<(), AdapterError> {
        let conversation = activity_identifier(&id.conversation)?;
        let activity = activity_identifier(&id.activity)?;
        outbound(
            self.connector
                .request(
                    reqwest::Method::DELETE,
                    &["v3", "conversations", conversation, "activities", activity],
                )?
                .bearer_auth(self.token().await?),
        )
        .await
        .map(|_| ())
    }

    pub async fn typing(&self, target: &TeamsTarget) -> Result<(), AdapterError> {
        let body = self.activity(target, "typing")?;
        outbound(
            self.connector
                .post(&["v3", "conversations", &target.conversation, "activities"])?
                .bearer_auth(self.token().await?)
                .json(&body),
        )
        .await
        .map(|_| ())
    }

    async fn verify(&self, headers: &HeaderMap) -> Result<ConnectorClaims, AdapterError> {
        let (_, token) = header(headers, "authorization")
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, token)| {
                scheme.eq_ignore_ascii_case("bearer") && token.len() <= 16_384
            })
            .ok_or(AdapterError::Unauthorized)?;
        let jwt_header = decode_header(token).map_err(|_| AdapterError::Unauthorized)?;
        if jwt_header.alg != Algorithm::RS256 {
            return Err(AdapterError::Unauthorized);
        }
        let kid = jwt_header.kid.ok_or(AdapterError::Unauthorized)?;
        let key = self.decoding_key(&kid).await?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[&self.app_id]);
        validation.set_issuer(&[ISSUER]);
        validation.set_required_spec_claims(&["iss", "aud", "exp", "nbf"]);
        validation.validate_nbf = true;
        validation.leeway = 300;
        decode::<ConnectorClaims>(token, &key, &validation)
            .map(|verified| verified.claims)
            .map_err(|_| AdapterError::Unauthorized)
    }

    async fn decoding_key(&self, kid: &str) -> Result<DecodingKey, AdapterError> {
        if kid.is_empty() || kid.len() > 256 {
            return Err(AdapterError::Unauthorized);
        }
        let mut cache = self.keys.lock().await;
        let needs_refresh = match cache.as_ref() {
            None => true,
            Some(cached) => {
                let age = cached.fetched_at.elapsed();
                age >= KEY_REFRESH_INTERVAL
                    || age >= UNKNOWN_KEY_COOLDOWN
                        && !cached
                            .document
                            .keys
                            .iter()
                            .any(|key| key.jwk.common.key_id.as_deref() == Some(kid))
            }
        };
        if needs_refresh {
            let response = outbound(self.connector.client.get(self.signing_keys.clone())).await?;
            let document = response.json().await.map_err(|_| AdapterError::Delivery)?;
            *cache = Some(CachedKeys {
                document,
                fetched_at: Instant::now(),
            });
        }
        let key = cache
            .as_ref()
            .and_then(|cached| {
                cached
                    .document
                    .keys
                    .iter()
                    .find(|key| key.jwk.common.key_id.as_deref() == Some(kid))
            })
            .filter(|key| key.endorsements.iter().any(|channel| channel == "msteams"))
            .ok_or(AdapterError::Unauthorized)?;
        DecodingKey::from_jwk(&key.jwk).map_err(|_| AdapterError::Unauthorized)
    }

    async fn token(&self) -> Result<String, AdapterError> {
        let mut cache = self.access_token.lock().await;
        if let Some(cached) = cache
            .as_ref()
            .filter(|cached| Instant::now() < cached.expires_at)
        {
            return Ok(cached.token.clone());
        }
        let form = [
            ("grant_type", "client_credentials"),
            ("scope", "https://api.botframework.com/.default"),
            ("client_id", &self.app_id),
            ("client_secret", &self.app_secret),
        ];
        let response = outbound(
            self.connector
                .client
                .post(self.oauth_endpoint.clone())
                .form(&form),
        )
        .await?;
        let oauth: OAuthResponse = response.json().await.map_err(|_| AdapterError::Delivery)?;
        if !oauth.token_type.eq_ignore_ascii_case("bearer")
            || oauth.access_token.trim().is_empty()
            || oauth.expires_in == 0
        {
            return Err(AdapterError::Delivery);
        }
        let expires = oauth.expires_in.saturating_sub(60).min(86_400);
        *cache = Some(CachedToken {
            token: oauth.access_token.clone(),
            expires_at: Instant::now() + Duration::from_secs(expires),
        });
        Ok(oauth.access_token)
    }

    fn matching_service(&self, url: &str) -> bool {
        PlatformHttp::parse_url(url).is_ok_and(|mut url| {
            let mut connector = self.connector.base.clone();
            let path = url.path().trim_end_matches('/').to_owned();
            url.set_path(&path);
            let path = connector.path().trim_end_matches('/').to_owned();
            connector.set_path(&path);
            url == connector
        })
    }
}

#[async_trait]
impl WebhookAdapter for Teams {
    fn supports(&self, capability: Capability) -> bool {
        match capability {
            Capability::ActionButtons => !self.buttons.is_empty(),
            Capability::ActionMenus => !self.menus.is_empty(),
            Capability::EditMessage
            | Capability::DeleteMessage
            | Capability::UpdateStatus
            | Capability::PrivateAccountLink
            | Capability::RawMessage => true,
            _ => false,
        }
    }

    async fn receive(
        &self,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<WebhookEvent, AdapterError> {
        let claims = self.verify(headers).await?;
        let activity: Value = serde_json::from_slice(body).map_err(|_| AdapterError::Invalid)?;
        let service_url = string(&activity, "serviceUrl")?;
        let tenant = string(&activity["channelData"]["tenant"], "id")?;
        if activity["channelId"] != "msteams"
            || service_url != claims.service_url
            || !self.matching_service(service_url)
            || !tenant.eq_ignore_ascii_case(&self.tenant)
        {
            return Err(AdapterError::Unauthorized);
        }
        if activity["type"] != "message" {
            return Ok(WebhookEvent::Ignore);
        }
        if !activity["value"]["rf_action"].is_null() || !activity["value"]["rf_menu"].is_null() {
            return self.receive_action(&activity);
        }
        let Some(text) = activity["text"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
        else {
            return Ok(WebhookEvent::Ignore);
        };
        let conversation = string(&activity["conversation"], "id")?;
        let from = string(&activity["from"], "id")?;
        let bot = string(&activity["recipient"], "id")?;
        let kind = activity["conversation"]["conversationType"].as_str();
        let mut followup = false;
        let text = if kind == Some("personal") {
            text
        } else {
            if !matches!(kind, Some("channel" | "groupChat"))
                || !self.groups.iter().any(|allowed| allowed == conversation)
            {
                return Ok(WebhookEvent::Ignore);
            }
            let mention = activity["entities"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|entity| entity["type"] == "mention" && entity["mentioned"]["id"] == bot)
                .and_then(|entity| entity["text"].as_str());
            match mention {
                Some(mention) => {
                    let Some(text) = text
                        .trim_start()
                        .strip_prefix(mention)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                    else {
                        return Ok(WebhookEvent::Ignore);
                    };
                    text
                }
                None => {
                    followup = true;
                    text
                }
            }
        };
        let message = string(&activity, "id")?;
        if from == bot {
            return Ok(WebhookEvent::Ignore);
        }
        let normalized = InboundMessage {
            principal: Principal::new(&self.tenant, from),
            event_id: format!("{conversation}/{message}"),
            thread_key: conversation.into(),
            prompt: text.into(),
            destination: json!({"conversation":conversation, "message":message, "owner":from, "bot":bot}),
        };
        let mut normalized = normalized;
        if let Some(code) = super::super::accounts::link_code(&normalized.prompt) {
            normalized.prompt = code.to_owned();
            return Ok(WebhookEvent::AccountLink {
                event: normalized,
                private: kind == Some("personal"),
            });
        }
        Ok(if followup {
            WebhookEvent::Followup(normalized)
        } else {
            WebhookEvent::Message(normalized)
        })
    }

    async fn deliver(&self, reply: OutboundReply<'_>) -> Result<(), AdapterError> {
        let destination = reply.destination;
        let conversation = string(destination, "conversation")?;
        let message = string(destination, "message")?;
        let mut body = json!({
            "type":"message", "textFormat":"plain", "text":reply.text,
            "from":{"id":string(destination, "bot")?},
            "recipient":{"id":string(destination, "owner")?},
            "conversation":{"id":conversation},
            "replyToId":message,
        });
        self.apply_markup(&mut body);
        let request = self
            .connector
            .post(&["v3", "conversations", conversation, "activities", message])?
            .bearer_auth(self.token().await?)
            .json(&body);
        outbound(request).await?;
        Ok(())
    }
}
