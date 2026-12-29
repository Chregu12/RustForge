//! Application filters applied to normalized, authenticated bot messages.

use std::sync::Arc;

use super::{
    Binding, BindingKey, Capability, Converse, ConverseError, InboundMessage, Principal,
    WebhookEvent,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnSource {
    Webhook,
    Subscribed,
    Interaction,
    Programmatic,
    Scheduled,
}

pub(super) type Filter =
    dyn Fn(TurnSource, &Principal, &str, &mut String) -> bool + Send + Sync + 'static;

impl Converse {
    /// Inspect, transform or reject a prompt after webhook authentication.
    /// The application can alter text, while the verified principal,
    /// destination, event ID and conversation key stay immutable.
    pub fn with_event_middleware(
        mut self,
        bot: &str,
        connection: &str,
        filter: impl Fn(TurnSource, &Principal, &str, &mut String) -> bool + Send + Sync + 'static,
    ) -> Result<Self, ConverseError> {
        let binding = self
            .bindings
            .get_mut(&(bot.into(), connection.into()))
            .ok_or(ConverseError::Configuration)?;
        if binding.middleware.len() >= 16 {
            return Err(ConverseError::Configuration);
        }
        binding.middleware.push(Arc::new(filter));
        Ok(self)
    }

    /// Only admit inbound user turns from a platform identity linked by this
    /// service. The application can issue link codes through its account page.
    pub fn require_linked_account(
        mut self,
        bot: &str,
        connection: &str,
    ) -> Result<Self, ConverseError> {
        if !self.account_linking
            || !(self.supports(bot, connection, Capability::PrivateAccountLink)?
                || self.supports(bot, connection, Capability::OAuthAccountLink)?)
        {
            return Err(ConverseError::Configuration);
        }
        let binding = self
            .bindings
            .get_mut(&(bot.into(), connection.into()))
            .ok_or(ConverseError::Configuration)?;
        binding.require_linked_account = true;
        Ok(self)
    }

    pub(super) async fn screen_webhook(
        &self,
        route: &BindingKey,
        binding: &Binding,
        event: &mut WebhookEvent,
    ) -> Result<bool, ConverseError> {
        let (source, message) = match event {
            WebhookEvent::Message(message)
            | WebhookEvent::BrowserMessage { event: message, .. } => (TurnSource::Webhook, message),
            WebhookEvent::Followup(message) => (TurnSource::Subscribed, message),
            WebhookEvent::NativeFiles {
                event: message,
                require_subscription,
                ..
            } => {
                let source = if *require_subscription {
                    TurnSource::Subscribed
                } else {
                    TurnSource::Webhook
                };
                (source, message)
            }
            WebhookEvent::Interaction { event: message, .. } => (TurnSource::Interaction, message),
            _ => return Ok(true),
        };
        if binding.require_linked_account
            && self
                .linked_account(&route.0, &route.1, &message.principal)
                .await?
                .is_none()
        {
            return Ok(false);
        }
        Ok(binding.filter(source, message))
    }
}

impl Binding {
    pub(super) fn filter(&self, source: TurnSource, event: &mut InboundMessage) -> bool {
        self.middleware.iter().all(|filter| {
            filter(
                source,
                &event.principal,
                &event.thread_key,
                &mut event.prompt,
            )
        })
    }
}
