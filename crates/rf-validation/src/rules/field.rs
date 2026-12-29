//! Field presence and cross-field rules.

use super::scalar::{is_accepted, is_declined};

use crate::{
    field_path::associated_value,
    validator::{Rule, RuleResult, ValidationModifier},
};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;

#[async_trait]
impl Rule for ValidationModifier {
    fn name(&self) -> &str {
        match self {
            Self::Bail => "bail",
            Self::Nullable => "nullable",
            Self::Sometimes => "sometimes",
        }
    }

    async fn validate(&self, _: &Value, _: &HashMap<String, Value>) -> RuleResult {
        Ok(())
    }

    fn modifier(&self) -> Option<ValidationModifier> {
        Some(*self)
    }

    fn message(&self) -> String {
        String::new()
    }
}

/// Presence rules distinguish omitted fields, explicit nulls and empty values.
#[derive(Clone, Debug)]
pub enum FieldRule {
    Present,
    Missing,
    Filled,
    Prohibited,
    Confirmed { confirmation: Option<String> },
    RequiredWithAll(Vec<String>),
    RequiredWithoutAll(Vec<String>),
    Prohibits(Vec<String>),
    PresentIf { field: String, values: Vec<Value> },
    MissingIf { field: String, values: Vec<Value> },
    ProhibitedIf { field: String, values: Vec<Value> },
    AcceptedIf { field: String, values: Vec<Value> },
    DeclinedIf { field: String, values: Vec<Value> },
    PresentUnless { field: String, values: Vec<Value> },
    MissingUnless { field: String, values: Vec<Value> },
    ProhibitedUnless { field: String, values: Vec<Value> },
    PresentWith(Vec<String>),
    PresentWithAll(Vec<String>),
    MissingWith(Vec<String>),
    MissingWithAll(Vec<String>),
    RequiredIfAccepted(Vec<String>),
    RequiredIfDeclined(Vec<String>),
    ProhibitedIfAccepted(Vec<String>),
    ProhibitedIfDeclined(Vec<String>),
}

#[async_trait]
impl Rule for FieldRule {
    fn name(&self) -> &str {
        match self {
            Self::Present => "present",
            Self::Missing => "missing",
            Self::Filled => "filled",
            Self::Prohibited => "prohibited",
            Self::Confirmed { .. } => "confirmed",
            Self::RequiredWithAll(_) => "required_with_all",
            Self::RequiredWithoutAll(_) => "required_without_all",
            Self::Prohibits(_) => "prohibits",
            Self::PresentIf { .. } => "present_if",
            Self::MissingIf { .. } => "missing_if",
            Self::ProhibitedIf { .. } => "prohibited_if",
            Self::AcceptedIf { .. } => "accepted_if",
            Self::DeclinedIf { .. } => "declined_if",
            Self::PresentUnless { .. } => "present_unless",
            Self::MissingUnless { .. } => "missing_unless",
            Self::ProhibitedUnless { .. } => "prohibited_unless",
            Self::PresentWith(_) => "present_with",
            Self::PresentWithAll(_) => "present_with_all",
            Self::MissingWith(_) => "missing_with",
            Self::MissingWithAll(_) => "missing_with_all",
            Self::RequiredIfAccepted(_) => "required_if_accepted",
            Self::RequiredIfDeclined(_) => "required_if_declined",
            Self::ProhibitedIfAccepted(_) => "prohibited_if_accepted",
            Self::ProhibitedIfDeclined(_) => "prohibited_if_declined",
        }
    }

    async fn validate(&self, value: &Value, data: &HashMap<String, Value>) -> RuleResult {
        self.validate_field("", Some(value), data).await
    }

    async fn validate_field(
        &self,
        field: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        let related = |other: &str| associated_value(data, field, other);
        let matches =
            |other: &str, values: &[Value]| related(other).is_some_and(|val| values.contains(val));
        let filled = value.is_some_and(is_filled);
        let valid = match self {
            Self::Present => value.is_some(),
            Self::Missing => value.is_none(),
            Self::Filled => value.is_none() || filled,
            Self::Prohibited => !filled,
            Self::Confirmed { confirmation } => {
                if let Some(value) = value {
                    let default;
                    let other = if let Some(name) = confirmation {
                        name
                    } else {
                        default = format!("{field}_confirmation");
                        &default
                    };
                    related(other) == Some(value)
                } else {
                    true
                }
            }
            Self::RequiredWithAll(fields) => {
                filled
                    || !fields
                        .iter()
                        .all(|other| related(other).is_some_and(is_filled))
            }
            Self::RequiredWithoutAll(fields) => {
                filled
                    || fields
                        .iter()
                        .any(|other| related(other).is_some_and(is_filled))
            }
            Self::Prohibits(fields) => {
                !filled
                    || fields
                        .iter()
                        .all(|other| related(other).is_none_or(|value| !is_filled(value)))
            }
            Self::PresentIf { field, values } => value.is_some() || !matches(field, values),
            Self::MissingIf { field, values } => value.is_none() || !matches(field, values),
            Self::ProhibitedIf { field, values } => !filled || !matches(field, values),
            Self::AcceptedIf { field, values } => {
                !matches(field, values) || value.is_some_and(is_accepted)
            }
            Self::DeclinedIf { field, values } => {
                !matches(field, values) || value.is_some_and(is_declined)
            }
            Self::PresentUnless { field, values } => value.is_some() || matches(field, values),
            Self::MissingUnless { field, values } => value.is_none() || matches(field, values),
            Self::ProhibitedUnless { field, values } => !filled || matches(field, values),
            Self::PresentWith(fields) => {
                value.is_some() || fields.iter().all(|name| related(name).is_none())
            }
            Self::PresentWithAll(fields) => {
                value.is_some() || fields.iter().any(|name| related(name).is_none())
            }
            Self::MissingWith(fields) => {
                value.is_none() || fields.iter().all(|name| related(name).is_none())
            }
            Self::MissingWithAll(fields) => {
                value.is_none() || fields.iter().any(|name| related(name).is_none())
            }
            Self::RequiredIfAccepted(fields) => {
                filled
                    || !fields
                        .iter()
                        .any(|name| related(name).is_some_and(is_accepted))
            }
            Self::RequiredIfDeclined(fields) => {
                filled
                    || !fields
                        .iter()
                        .any(|name| related(name).is_some_and(is_declined))
            }
            Self::ProhibitedIfAccepted(fields) => {
                !filled
                    || !fields
                        .iter()
                        .any(|name| related(name).is_some_and(is_accepted))
            }
            Self::ProhibitedIfDeclined(fields) => {
                !filled
                    || !fields
                        .iter()
                        .any(|name| related(name).is_some_and(is_declined))
            }
        };
        valid.then_some(()).ok_or_else(|| self.message())
    }

    fn is_implicit(&self) -> bool {
        !matches!(self, Self::Confirmed { .. })
    }

    fn message(&self) -> String {
        match self {
            Self::Confirmed { .. } => "This field does not match its confirmation".to_owned(),
            _ => format!("This field failed the {} rule", self.name()),
        }
    }
}

pub(crate) fn is_filled(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(value) => !value.trim().is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
        _ => true,
    }
}

/// Remove fields before running the other rules and before returning data.
#[derive(Clone, Debug)]
pub enum ExcludeRule {
    Always,
    If { field: String, values: Vec<Value> },
    Unless { field: String, values: Vec<Value> },
    With(String),
    Without(String),
}

#[async_trait]
impl Rule for ExcludeRule {
    fn name(&self) -> &str {
        match self {
            Self::Always => "exclude",
            Self::If { .. } => "exclude_if",
            Self::Unless { .. } => "exclude_unless",
            Self::With(_) => "exclude_with",
            Self::Without(_) => "exclude_without",
        }
    }

    async fn validate(&self, _: &Value, _: &HashMap<String, Value>) -> RuleResult {
        Ok(())
    }

    fn is_exclusion(&self) -> bool {
        true
    }

    fn excludes(&self, subject: &str, data: &HashMap<String, Value>) -> bool {
        let related = |field: &str| associated_value(data, subject, field);
        match self {
            Self::Always => true,
            Self::If { field, values } => {
                related(field).is_some_and(|value| values.contains(value))
            }
            Self::Unless { field, values } => {
                !values.contains(related(field).unwrap_or(&Value::Null))
            }
            Self::With(field) => related(field).is_some(),
            Self::Without(field) => related(field).is_none(),
        }
    }

    fn message(&self) -> String {
        String::new()
    }
}
