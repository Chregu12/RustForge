//! Boolean rules for JSON and form submissions.

pub use super::scalar::BooleanRule;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        rules::RequiredRule,
        validator::{rules_from_spec, Rule, Validator},
    };
    use serde_json::json;
    use std::collections::HashMap;

    #[tokio::test]
    async fn boolean_forms_preserve_false_and_check_only_known_encodings() {
        for value in [
            json!(true),
            json!(false),
            json!(1),
            json!(0),
            json!("1"),
            json!("0"),
        ] {
            let mut validator = Validator::new(HashMap::from([("active".into(), value.clone())]));
            validator.rules(HashMap::from([(
                "active",
                vec![
                    Box::new(RequiredRule) as Box<dyn Rule>,
                    Box::new(BooleanRule),
                ],
            )]));
            assert_eq!(
                validator.validate().await.unwrap().get("active"),
                Some(&value)
            );
        }
        for value in [
            json!(null),
            json!(2),
            json!("no"),
            json!([1]),
            json!({"x":1}),
        ] {
            let mut validator = Validator::new(HashMap::from([("active".into(), value)]));
            validator.rules(HashMap::from([(
                "active",
                vec![
                    Box::new(RequiredRule) as Box<dyn Rule>,
                    Box::new(BooleanRule::new()),
                ],
            )]));
            assert!(validator.validate().await.is_err());
        }
    }

    #[tokio::test]
    async fn inferred_model_booleans_keep_the_strict_json_contract() {
        let mut validator = Validator::new(HashMap::from([("active".into(), json!(1))]));
        validator.rules(rules_from_spec(&[("active", "boolean", true)]));
        assert!(validator.validate().await.is_err());
    }
}
