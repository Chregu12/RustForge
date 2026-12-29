//! Named schedules and programmatic, idempotent turns.

use jiff::{civil::Time, tz::TimeZone, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    queue, valid_event, valid_route, Converse, ConverseError, InboundMessage, Principal,
    TurnSource, WebhookReceipt,
};

pub(super) const INTERNAL_PREFIX: &str = "rf-converse:";

#[derive(Clone)]
pub struct TurnTarget {
    pub principal: Principal,
    pub thread_key: String,
    pub destination: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleDays {
    Daily,
    Weekdays,
}

/// A local wall-clock cadence with a bundled IANA time zone.
#[derive(Clone)]
pub struct ScheduleCadence {
    pub time: Time,
    pub time_zone: TimeZone,
    pub days: ScheduleDays,
}

impl ScheduleCadence {
    pub fn parse(time: &str, zone: &str, days: ScheduleDays) -> Result<Self, ConverseError> {
        Ok(Self {
            time: time.parse().map_err(|_| ConverseError::Configuration)?,
            time_zone: TimeZone::get(zone).map_err(|_| ConverseError::Configuration)?,
            days,
        })
    }
}

pub struct ScheduledTurn {
    pub name: String,
    pub bot: String,
    pub connection: String,
    pub target: TurnTarget,
    pub prompt: String,
    pub cadence: ScheduleCadence,
}

fn event(target: TurnTarget, event_id: String, prompt: String) -> InboundMessage {
    InboundMessage {
        principal: target.principal,
        event_id,
        thread_key: target.thread_key,
        prompt,
        destination: target.destination,
    }
}

impl Converse {
    /// Queue an application-triggered turn. Only trusted application code
    /// should supply the authenticated target and platform destination.
    pub async fn prompt(
        &self,
        bot: &str,
        connection: &str,
        target: TurnTarget,
        idempotency_key: &str,
        prompt: impl Into<String>,
    ) -> Result<WebhookReceipt, ConverseError> {
        if idempotency_key.trim().is_empty() {
            return Err(ConverseError::Configuration);
        }
        let event = event(
            target,
            format!("{INTERNAL_PREFIX}prompt:{idempotency_key}"),
            prompt.into(),
        );
        self.enqueue_turn(bot, connection, event, TurnSource::Programmatic)
            .await
    }

    /// Register a named, minute-granularity turn with a daily or weekday cadence.
    pub fn schedule(mut self, turn: ScheduledTurn) -> Result<Self, ConverseError> {
        let key = (turn.bot.clone(), turn.name.clone());
        let route = (turn.bot.clone(), turn.connection.clone());
        if !valid_route(&turn.name)
            || !self.bindings.contains_key(&route)
            || self.schedules.contains_key(&key)
            || self.schedules.len() >= super::MAX_BINDINGS
            || turn.cadence.time.second() != 0
            || turn.cadence.time.subsec_nanosecond() != 0
            || !valid_event(&event(
                turn.target.clone(),
                "validation".into(),
                turn.prompt.clone(),
            ))
        {
            return Err(ConverseError::Configuration);
        }
        self.schedules.insert(key, turn);
        Ok(self)
    }

    pub fn schedules(&self) -> impl Iterator<Item = &ScheduledTurn> {
        self.schedules.values()
    }

    /// Dispatch schedules for the current wall-clock minute.
    pub async fn dispatch_schedules_now(&self) -> Result<Vec<WebhookReceipt>, ConverseError> {
        self.dispatch_schedules_at(Timestamp::now()).await
    }

    /// Manually dispatch a registered schedule. Supply a stable invocation
    /// token to make retries of this application command idempotent.
    pub async fn run_schedule(
        &self,
        bot: &str,
        name: &str,
        invocation: &str,
    ) -> Result<WebhookReceipt, ConverseError> {
        let turn = self
            .schedules
            .get(&(bot.to_owned(), name.to_owned()))
            .ok_or(ConverseError::Configuration)?;
        if invocation.trim().is_empty() {
            return Err(ConverseError::Configuration);
        }
        self.enqueue_schedule(turn, &format!("manual:{invocation}"))
            .await
    }

    /// Dispatch eligible named occurrences for an instant supplied by the
    /// application's scheduler. A repeated wall-clock minute on a daylight
    /// savings transition dispatches one turn for that schedule's local date.
    pub async fn dispatch_schedules_at(
        &self,
        instant: Timestamp,
    ) -> Result<Vec<WebhookReceipt>, ConverseError> {
        let mut receipts = Vec::new();
        for turn in self.schedules() {
            let cadence = &turn.cadence;
            let wall = instant.to_zoned(cadence.time_zone.clone());
            if wall.hour() != cadence.time.hour()
                || wall.minute() != cadence.time.minute()
                || (cadence.days == ScheduleDays::Weekdays
                    && wall.weekday().to_monday_one_offset() > 5)
            {
                continue;
            }
            match self
                .enqueue_schedule(turn, &format!("day:{}", wall.date()))
                .await
            {
                Ok(receipt) => receipts.push(receipt),
                Err(ConverseError::Filtered) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(receipts)
    }

    async fn enqueue_schedule(
        &self,
        turn: &ScheduledTurn,
        occurrence: &str,
    ) -> Result<WebhookReceipt, ConverseError> {
        let event = event(
            turn.target.clone(),
            format!("{INTERNAL_PREFIX}schedule:{}:{occurrence}", turn.name),
            turn.prompt.clone(),
        );
        self.enqueue_turn(&turn.bot, &turn.connection, event, TurnSource::Scheduled)
            .await
    }

    async fn enqueue_turn(
        &self,
        bot: &str,
        connection: &str,
        mut event: InboundMessage,
        source: TurnSource,
    ) -> Result<WebhookReceipt, ConverseError> {
        let route = (bot.to_owned(), connection.to_owned());
        let binding = self
            .bindings
            .get(&route)
            .ok_or(ConverseError::Configuration)?;
        if !binding.filter(source, &mut event) {
            return Err(ConverseError::Filtered);
        }
        if !valid_event(&event) {
            return Err(ConverseError::Configuration);
        }
        queue::enqueue(&self.store.pool, &route, event).await
    }
}
