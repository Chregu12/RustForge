//! Exact numeric, string-length and collection-count comparisons.

use crate::{
    field_path::associated_value,
    validator::{Rule, RuleResult},
};
use async_trait::async_trait;
use rust_decimal::Decimal;
use serde_json::Value;
use std::{cmp::Ordering, collections::HashMap};

/// The measure against which limits or comparisons apply. Numeric strings
/// only take on numeric semantics with `Number`.
#[derive(Clone, Copy, Debug)]
pub enum Measure {
    Number,
    Characters,
    Items,
}

impl Measure {
    fn measure(self, value: &Value) -> Option<Decimal> {
        match self {
            Self::Number => decimal(value),
            Self::Characters => Some(Decimal::from(value.as_str()?.chars().count())),
            Self::Items => Some(Decimal::from(match value {
                Value::Array(items) => items.len(),
                Value::Object(items) => items.len(),
                _ => return None,
            })),
        }
    }
}

pub(super) fn decimal(value: &Value) -> Option<Decimal> {
    let number = value.as_number().map(ToString::to_string);
    let text = value.as_str().or(number.as_deref())?;
    Decimal::from_str_exact(text)
        .or_else(|_| Decimal::from_scientific(text))
        .ok()
}

#[derive(Clone, Copy, Debug)]
pub enum MeasureLimit {
    Size(Decimal),
    Min(Decimal),
    Max(Decimal),
    Between { min: Decimal, max: Decimal },
}

/// Validate a field's exact measure or inclusive bounds.
#[derive(Clone, Copy, Debug)]
pub struct MeasureRule {
    pub measure: Measure,
    pub limit: MeasureLimit,
}

#[derive(Clone, Copy, Debug)]
pub enum MeasurementOrder {
    Greater,
    GreaterOrEqual,
    Less,
    LessOrEqual,
}

/// Compare matching measures with another field, including relative wildcard paths.
#[derive(Clone, Debug)]
pub struct CompareMeasureRule {
    pub measure: Measure,
    pub order: MeasurementOrder,
    pub field: String,
}

/// Test decimal divisibility without a floating point round trip.
#[derive(Clone, Copy, Debug)]
pub struct DecimalMultipleRule(pub Decimal);

#[async_trait]
impl Rule for MeasureRule {
    fn name(&self) -> &str {
        match self.limit {
            MeasureLimit::Size(_) => "size",
            MeasureLimit::Min(_) => "min",
            MeasureLimit::Max(_) => "max",
            MeasureLimit::Between { .. } => "between",
        }
    }

    async fn validate(&self, value: &Value, _: &HashMap<String, Value>) -> RuleResult {
        let Some(amount) = self.measure.measure(value) else {
            return Err(self.message());
        };
        let valid = match self.limit {
            MeasureLimit::Size(expected) => amount == expected,
            MeasureLimit::Min(min) => amount >= min,
            MeasureLimit::Max(max) => amount <= max,
            MeasureLimit::Between { min, max } => (min..=max).contains(&amount),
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
        format!("This field failed the {} size check", self.name())
    }
}

#[async_trait]
impl Rule for CompareMeasureRule {
    fn name(&self) -> &str {
        match self.order {
            MeasurementOrder::Greater => "gt",
            MeasurementOrder::GreaterOrEqual => "gte",
            MeasurementOrder::Less => "lt",
            MeasurementOrder::LessOrEqual => "lte",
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
        let Some(value) = value else {
            return Ok(());
        };
        let values = self.measure.measure(value).zip(
            associated_value(data, field, &self.field)
                .and_then(|other| self.measure.measure(other)),
        );
        let Some((left, right)) = values else {
            return Err(self.message());
        };
        let order = left.cmp(&right);
        let valid = match self.order {
            MeasurementOrder::Greater => order == Ordering::Greater,
            MeasurementOrder::GreaterOrEqual => order != Ordering::Less,
            MeasurementOrder::Less => order == Ordering::Less,
            MeasurementOrder::LessOrEqual => order != Ordering::Greater,
        };
        valid.then_some(()).ok_or_else(|| self.message())
    }

    fn message(&self) -> String {
        format!("This field failed the {} comparison", self.name())
    }
}

#[async_trait]
impl Rule for DecimalMultipleRule {
    fn name(&self) -> &str {
        "multiple_of"
    }

    async fn validate(&self, value: &Value, _: &HashMap<String, Value>) -> RuleResult {
        (decimal(value).and_then(|number| number.checked_rem(self.0)) == Some(Decimal::ZERO))
            .then_some(())
            .ok_or_else(|| self.message())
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
        format!("This field must be a multiple of {}", self.0)
    }
}
