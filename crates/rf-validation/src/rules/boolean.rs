//! Boolean values in JSON and form submissions.
use crate::validator::{Rule, RuleResult};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;

/// Accept booleans, integer 0/1 and the form strings "0"/"1".
/// Combine with `RequiredRule` to reject missing or null values.
pub struct BooleanRule;

#[async_trait]
impl Rule for BooleanRule {
    fn name(&self) -> &str {
        "boolean"
    }

    async fn validate(&self, value: &Value, _data: &HashMap<String, Value>) -> RuleResult {
        match value {
            Value::Null | Value::Bool(_) => Ok(()),
            Value::Number(n) if matches!(n.as_i64(), Some(0 | 1)) => Ok(()),
            Value::String(s) if matches!(s.as_str(), "0" | "1") => Ok(()),
            _ => Err(self.message()),
        }
    }

    fn message(&self) -> String {
        "This field must be a boolean".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validator::{rules_from_spec, Validator};
    use serde_json::json;

    #[tokio::test]
    async fn boolean_spec_checks_values_and_preserves_false() {
        let spec = [("active", "boolean", true)];
        for value in [
            json!(true),
            json!(false),
            json!(1),
            json!(0),
            json!("1"),
            json!("0"),
        ] {
            let data = HashMap::from([("active".to_owned(), value.clone())]);
            let mut validator = Validator::new(data);
            let result = validator
                .rules(rules_from_spec(&spec))
                .validate()
                .await
                .unwrap();
            assert_eq!(result.get("active"), Some(&value));
        }
        for value in [
            json!(null),
            json!(2),
            json!("no"),
            json!([1]),
            json!({"x":1}),
        ] {
            let mut validator = Validator::new(HashMap::from([("active".to_owned(), value)]));
            assert!(validator
                .rules(rules_from_spec(&spec))
                .validate()
                .await
                .is_err());
        }
    }
}
