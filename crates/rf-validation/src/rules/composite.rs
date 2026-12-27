//! Declarative compositions and typed enumeration rules.

use crate::{
    field_path::{associated_value, visit_nested_fields_until},
    validator::{Rule, RuleResult, ValidationModifier},
};
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;

/// Accept a value if all the rules in any one alternative pass.
pub struct AnyOfRule {
    alternatives: Vec<Vec<Box<dyn Rule>>>,
}

impl AnyOfRule {
    pub fn new(alternatives: Vec<Vec<Box<dyn Rule>>>) -> Self {
        Self { alternatives }
    }

    async fn check(
        &self,
        field: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
        preview: bool,
    ) -> RuleResult {
        'alternatives: for alternative in &self.alternatives {
            if alternative.is_empty() {
                continue;
            }
            let rules = alternative
                .iter()
                .filter(|rule| !preview || rule.runs_in_precognition());
            let modifier = |expected| rules.clone().any(|rule| rule.modifier() == Some(expected));
            if value.is_none() && modifier(ValidationModifier::Sometimes) {
                return Ok(());
            }
            let nullable = value == Some(&Value::Null) && modifier(ValidationModifier::Nullable);
            for rule in rules {
                if rule.modifier().is_some() || (nullable && !rule.is_implicit()) {
                    continue;
                }
                let result = if preview {
                    rule.validate_precognitive(field, value, data).await
                } else {
                    rule.validate_field(field, value, data).await
                };
                if result.is_err() {
                    continue 'alternatives;
                }
            }
            return Ok(());
        }
        Err(self.message())
    }
}

#[async_trait]
impl Rule for AnyOfRule {
    fn name(&self) -> &str {
        "any_of"
    }

    async fn validate(&self, value: &Value, data: &HashMap<String, Value>) -> RuleResult {
        self.check("", Some(value), data, false).await
    }

    async fn validate_field(
        &self,
        field: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        self.check(field, value, data, false).await
    }

    async fn validate_precognitive(
        &self,
        field: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        self.check(field, value, data, true).await
    }

    fn is_implicit(&self) -> bool {
        self.alternatives
            .iter()
            .flatten()
            .any(|rule| rule.is_implicit())
    }

    fn message(&self) -> String {
        "This field does not match any allowed alternative".to_owned()
    }
}

/// Validate an enum's Serde representation and optionally restrict its variants.
pub struct EnumRule<T> {
    only: Option<Vec<T>>,
    except: Vec<T>,
}

impl<T> Default for EnumRule<T> {
    fn default() -> Self {
        Self {
            only: None,
            except: Vec::new(),
        }
    }
}

impl<T> EnumRule<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn only(mut self, variants: impl IntoIterator<Item = T>) -> Self {
        self.only = Some(variants.into_iter().collect());
        self
    }

    pub fn except(mut self, variants: impl IntoIterator<Item = T>) -> Self {
        self.except = variants.into_iter().collect();
        self
    }
}

#[async_trait]
impl<T: DeserializeOwned + PartialEq + Send + Sync> Rule for EnumRule<T> {
    fn name(&self) -> &str {
        "enum"
    }

    async fn validate(&self, value: &Value, _: &HashMap<String, Value>) -> RuleResult {
        let value: T = serde_json::from_value(value.clone()).map_err(|_| self.message())?;
        if self
            .only
            .as_ref()
            .is_none_or(|allowed| allowed.contains(&value))
            && !self.except.contains(&value)
        {
            Ok(())
        } else {
            Err(self.message())
        }
    }

    async fn validate_field(
        &self,
        _: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        match value {
            Some(value) => self.validate(value, data).await,
            None => Ok(()),
        }
    }

    fn message(&self) -> String {
        "This field is not an allowed enum value".to_owned()
    }
}

/// Test membership in a declared field or whether an object has an allowed key.
#[derive(Clone, Debug)]
pub enum ArrayMembershipRule {
    /// A field path or wildcard pattern such as `users.*.id`.
    InArray(String),
    /// At least one of these keys must be present on the current JSON object.
    InArrayKeys(Vec<String>),
}

#[async_trait]
impl Rule for ArrayMembershipRule {
    fn name(&self) -> &str {
        match self {
            Self::InArray(_) => "in_array",
            Self::InArrayKeys(_) => "in_array_keys",
        }
    }

    async fn validate(&self, value: &Value, data: &HashMap<String, Value>) -> RuleResult {
        let valid = match self {
            Self::InArray(path) if path.split('.').any(|part| part == "*") => {
                use std::ops::ControlFlow;
                visit_nested_fields_until(data, path, &[], |_, candidate| {
                    if candidate == Some(value) {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                })
                .is_break()
            }
            Self::InArray(path) => associated_value(data, "", path).is_some_and(|candidate| {
                candidate
                    .as_array()
                    .map_or(candidate == value, |items| items.contains(value))
            }),
            Self::InArrayKeys(names) => value
                .as_object()
                .is_some_and(|object| names.iter().any(|name| object.contains_key(name))),
        };
        valid.then_some(()).ok_or_else(|| self.message())
    }

    async fn validate_field(
        &self,
        _: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        match value {
            Some(value) => self.validate(value, data).await,
            None => Ok(()),
        }
    }

    fn message(&self) -> String {
        format!("This field failed the {} rule", self.name())
    }
}
