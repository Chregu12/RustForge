use serde_json::{json, Value};

use crate::converse::AdapterError;

/// Application-configured link card. Only HTTPS links are accepted. Model
/// responses remain plain text and cannot set card actions or destinations.
#[derive(Clone)]
pub struct LinkCard {
    title: String,
    button: String,
    url: String,
}

impl LinkCard {
    pub fn new(title: &str, button: &str, url: &str) -> Result<Self, AdapterError> {
        let parsed = reqwest::Url::parse(url).map_err(|_| AdapterError::Invalid)?;
        if title.trim().is_empty()
            || title.len() > 120
            || button.trim().is_empty()
            || button.len() > 64
            || url.len() > 1024
            || parsed.scheme() != "https"
            || parsed.host().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(AdapterError::Invalid);
        }
        Ok(Self {
            title: title.into(),
            button: button.into(),
            url: parsed.into(),
        })
    }

    pub(super) fn slack(&self, text: &str) -> Value {
        let text: String = text.chars().take(2800).collect();
        json!([
            {"type":"header","text":{"type":"plain_text","text":self.title}},
            {"type":"section","text":{"type":"plain_text","text":text}},
            {"type":"actions","elements":[{"type":"button","text":{"type":"plain_text","text":self.button},
                "url":self.url,"action_id":"converse_open_link"}]}
        ])
    }

    pub(super) fn telegram(&self) -> Value {
        json!({"inline_keyboard":[[{"text":self.button,"url":self.url}]]})
    }

    pub(super) fn teams(&self) -> Value {
        json!([{
            "contentType":"application/vnd.microsoft.card.adaptive",
            "content":{"type":"AdaptiveCard","version":"1.2",
                "body":[{"type":"TextBlock","text":self.title,"wrap":true}],
                "actions":[{"type":"Action.OpenUrl","title":self.button,"url":self.url}]
            }
        }])
    }
}
