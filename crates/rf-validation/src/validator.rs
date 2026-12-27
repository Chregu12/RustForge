//! Core validation system
//!
//! Provides a flexible, rule-based validation system for validating arbitrary data
//! structures with customizable error messages.

use crate::{
    error::{FieldError, ValidationErrors},
    field_path::{
        associated_value, path_prefix_matches, patterns_intersect, remove_field,
        visit_nested_fields,
    },
};
use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use std::{borrow::Cow, collections::HashMap};

/// Result type for validation rules
pub type RuleResult = Result<(), String>;

/// Validated data wrapper
///
/// The wrapper serializes directly as an object. Flat validation retains
/// present fields with rules; nested validation retains the input shape after
/// applying explicit exclusion rules.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct ValidatedData {
    pub data: HashMap<String, Value>,
}

impl ValidatedData {
    /// Create new validated data
    pub fn new(data: HashMap<String, Value>) -> Self {
        Self { data }
    }

    /// Get a field value
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.data.get(key)
    }

    /// Get a field value as a string
    pub fn get_string(&self, key: &str) -> Option<String> {
        self.data.get(key)?.as_str().map(String::from)
    }

    /// Get a field value as an i64
    pub fn get_i64(&self, key: &str) -> Option<i64> {
        self.data.get(key)?.as_i64()
    }

    /// Get a field value as an f64
    pub fn get_f64(&self, key: &str) -> Option<f64> {
        self.data.get(key)?.as_f64()
    }

    /// Get a field value as a boolean
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.data.get(key)?.as_bool()
    }

    /// Get all data
    pub fn all(&self) -> &HashMap<String, Value> {
        &self.data
    }
}

/// Control how the validator runs the rules of a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationModifier {
    Bail,
    Nullable,
    Sometimes,
}

/// Validation rule trait
///
/// Implement this trait to create custom validation rules.
#[async_trait]
pub trait Rule: Send + Sync {
    /// Get the rule name (e.g., "required", "email", "min")
    fn name(&self) -> &str;

    /// Validate a value
    ///
    /// Returns Ok(()) if valid, Err(message) if invalid.
    /// The data parameter contains the original input, allowing
    /// for cross-field validation.
    async fn validate(&self, value: &Value, data: &HashMap<String, Value>) -> RuleResult;

    /// Validate with a concrete field path and distinguish absent values from null.
    async fn validate_field(
        &self,
        _field: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        self.validate(value.unwrap_or(&Value::Null), data).await
    }

    /// Run the rule in a preview, with access to the concrete field path.
    async fn validate_precognitive(
        &self,
        field: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        self.validate_field(field, value, data).await
    }

    /// Presence rules still run for nullable fields.
    fn is_implicit(&self) -> bool {
        matches!(
            self.name(),
            "required" | "required_if" | "required_unless" | "required_with" | "required_without"
        )
    }

    /// Return a modifier to apply independently of its position in the rule list.
    fn modifier(&self) -> Option<ValidationModifier> {
        None
    }

    /// Whether this rule participates in input exclusion before other checks.
    fn is_exclusion(&self) -> bool {
        false
    }

    /// Exclude this field from validation and validated data.
    fn excludes(&self, _field: &str, _data: &HashMap<String, Value>) -> bool {
        false
    }

    /// Get the default error message for this rule.
    fn message(&self) -> String;

    /// Parameters available to localized messages. Do not include submitted secrets.
    fn message_parameters(&self, _value: &Value) -> serde_json::Map<String, Value> {
        serde_json::Map::new()
    }

    /// Whether this rule can run during a validation-only request.
    fn runs_in_precognition(&self) -> bool {
        true
    }
}

/// Run a rule on final submissions, while keeping it out of Precognition.
pub struct SubmitOnlyRule<R>(pub R);

#[async_trait]
impl<R: Rule> Rule for SubmitOnlyRule<R> {
    fn name(&self) -> &str {
        self.0.name()
    }

    async fn validate(&self, value: &Value, data: &HashMap<String, Value>) -> RuleResult {
        self.0.validate(value, data).await
    }

    async fn validate_field(
        &self,
        field: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        self.0.validate_field(field, value, data).await
    }

    fn is_implicit(&self) -> bool {
        self.0.is_implicit()
    }

    fn modifier(&self) -> Option<ValidationModifier> {
        self.0.modifier()
    }

    fn is_exclusion(&self) -> bool {
        self.0.is_exclusion()
    }

    fn excludes(&self, field: &str, data: &HashMap<String, Value>) -> bool {
        self.0.excludes(field, data)
    }

    fn message(&self) -> String {
        self.0.message()
    }

    fn message_parameters(&self, value: &Value) -> serde_json::Map<String, Value> {
        self.0.message_parameters(value)
    }

    fn runs_in_precognition(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy)]
pub(crate) enum FieldMode {
    Flat,
    Nested,
}

struct ValidationTarget<'a> {
    field: Cow<'a, str>,
    rule_field: &'a str,
    value: Option<&'a Value>,
    rules: &'a [Box<dyn Rule>],
}

/// The main validator struct
///
/// # Example
///
/// ```ignore
/// use rf_validation::Validator;
/// use serde_json::json;
/// use std::collections::HashMap;
///
/// let mut data = HashMap::new();
/// data.insert("email".to_string(), json!("user@example.com"));
/// data.insert("age".to_string(), json!(25));
///
/// let mut validator = Validator::new(data);
///
/// validator.rules(hashmap! {
///     "email" => vec![
///         Box::new(RequiredRule),
///         Box::new(EmailRule),
///     ],
///     "age" => vec![
///         Box::new(IntegerRule),
///         Box::new(MinRule::new(18)),
///     ],
/// });
///
/// validator.messages(hashmap! {
///     "email.required" => "Email is required",
///     "age.min" => "You must be at least 18",
/// });
///
/// match validator.validate().await {
///     Ok(validated) => println!("Valid: {:?}", validated.all()),
///     Err(errors) => println!("Errors: {:?}", errors),
/// }
/// ```
pub struct Validator {
    /// The data being validated
    data: HashMap<String, Value>,

    /// Rules for each field
    rules: HashMap<String, Vec<Box<dyn Rule>>>,

    /// Custom error messages
    custom_messages: HashMap<String, String>,
    #[cfg(feature = "localization")]
    translator: Option<rf_i18n::I18n>,
}

impl Validator {
    /// Create a validator with both the input and its rules.
    ///
    /// Call `validate().await` for flat fields or `validate_nested().await` for paths.
    pub fn make(data: HashMap<String, Value>, rules: HashMap<&str, Vec<Box<dyn Rule>>>) -> Self {
        let mut validator = Self::new(data);
        validator.rules(rules);
        validator
    }

    /// Create a new validator with data to validate
    pub fn new(data: HashMap<String, Value>) -> Self {
        Self {
            data,
            rules: HashMap::new(),
            custom_messages: HashMap::new(),
            #[cfg(feature = "localization")]
            translator: None,
        }
    }

    #[cfg(feature = "browser-forms")]
    pub(crate) fn source_value(&self, path: &str) -> Option<&Value> {
        associated_value(&self.data, "", path)
    }

    /// Add validation rules
    ///
    /// The key is the field name, and the value is a vector of rules to apply.
    pub fn rules(&mut self, rules: HashMap<&str, Vec<Box<dyn Rule>>>) -> &mut Self {
        for (field, field_rules) in rules {
            self.rules.insert(field.to_string(), field_rules);
        }
        self
    }

    /// Add custom error messages
    ///
    /// The key format is "field.rule" (e.g., "email.required", "age.min")
    pub fn messages(&mut self, messages: HashMap<&str, &str>) -> &mut Self {
        for (key, message) in messages {
            self.custom_messages
                .insert(key.to_string(), message.to_string());
        }
        self
    }

    /// Choose the catalog view used for this validation run.
    #[cfg(feature = "localization")]
    pub fn localize(&mut self, translator: rf_i18n::I18n) -> &mut Self {
        self.translator = Some(translator);
        self
    }

    /// Validate all configured fields as literal top-level keys.
    pub async fn validate(&self) -> Result<ValidatedData, ValidationErrors> {
        self.validate_all(FieldMode::Flat).await
    }

    /// Validate all configured fields with dotted paths and array wildcards.
    pub async fn validate_nested(&self) -> Result<ValidatedData, ValidationErrors> {
        self.validate_all(FieldMode::Nested).await
    }

    async fn validate_all(&self, mode: FieldMode) -> Result<ValidatedData, ValidationErrors> {
        let (targets, _) = self.targets(mode, &[]);
        let (data, excluded) = self.effective_data(mode, false);
        let targets = self.effective_targets(targets, mode, &data, &excluded);
        self.validate_targets(targets, &data, false).await?;
        let validated = match mode {
            FieldMode::Flat => self
                .rules
                .iter()
                .filter(|(_, rules)| !rules.is_empty())
                .filter_map(|(field, _)| {
                    data.get(field).map(|value| (field.clone(), value.clone()))
                })
                .collect(),
            FieldMode::Nested => data.into_owned(),
        };
        Ok(ValidatedData::new(validated))
    }

    /// Plan validation before running any rules so a bad selector cannot
    /// partially run the checks for the valid selectors that preceded it.
    pub(crate) async fn preview(
        &self,
        mode: FieldMode,
        selected: &[String],
    ) -> Option<Result<(), ValidationErrors>> {
        let (targets, all_selected) = self.targets(mode, selected);
        if !all_selected {
            return None;
        }
        let (data, excluded) = self.effective_data(mode, true);
        let targets = self.effective_targets(targets, mode, &data, &excluded);
        Some(self.validate_targets(targets, &data, true).await)
    }

    fn effective_data(
        &self,
        mode: FieldMode,
        preview: bool,
    ) -> (Cow<'_, HashMap<String, Value>>, Vec<String>) {
        let participates =
            |rule: &dyn Rule| rule.is_exclusion() && (!preview || rule.runs_in_precognition());
        if !self
            .rules
            .values()
            .flatten()
            .any(|rule| participates(rule.as_ref()))
        {
            return (Cow::Borrowed(&self.data), Vec::new());
        }
        let mut data = Cow::Borrowed(&self.data);
        let mut excluded = Vec::new();
        for target in self.targets(mode, &[]).0 {
            if target
                .rules
                .iter()
                .any(|rule| participates(rule.as_ref()) && rule.excludes(&target.field, &self.data))
            {
                remove_field(
                    data.to_mut(),
                    &target.field,
                    matches!(mode, FieldMode::Nested),
                );
                excluded.push(target.field.into_owned());
            }
        }
        (data, excluded)
    }

    fn effective_targets<'a>(
        &'a self,
        targets: Vec<ValidationTarget<'a>>,
        mode: FieldMode,
        data: &'a HashMap<String, Value>,
        excluded: &[String],
    ) -> Vec<ValidationTarget<'a>> {
        if excluded.is_empty() {
            return targets;
        }
        targets
            .into_iter()
            .filter_map(|mut target| {
                if excluded.iter().any(|field| {
                    target.field == field.as_str()
                        || (matches!(mode, FieldMode::Nested)
                            && target
                                .field
                                .strip_prefix(field)
                                .is_some_and(|rest| rest.starts_with('.')))
                }) {
                    return None;
                }
                target.value = match mode {
                    FieldMode::Flat => data.get(target.field.as_ref()),
                    FieldMode::Nested => associated_value(data, "", &target.field),
                };
                Some(target)
            })
            .collect()
    }

    fn targets(&self, mode: FieldMode, selected: &[String]) -> (Vec<ValidationTarget<'_>>, bool) {
        match mode {
            FieldMode::Flat => (
                self.rules
                    .iter()
                    .filter(|(name, _)| selected.is_empty() || selected.contains(name))
                    .map(|(name, rules)| ValidationTarget {
                        field: Cow::Borrowed(name.as_str()),
                        rule_field: name,
                        value: self.data.get(name),
                        rules,
                    })
                    .collect(),
                selected.iter().all(|name| self.rules.contains_key(name)),
            ),
            FieldMode::Nested => self.nested_targets(selected),
        }
    }

    fn nested_targets(&self, selected: &[String]) -> (Vec<ValidationTarget<'_>>, bool) {
        let selectors: Vec<Vec<&str>> = selected
            .iter()
            .map(|path| path.split('.').collect())
            .collect();
        let mut resolved = vec![false; selectors.len()];
        let mut targets = Vec::new();
        for (name, rules) in &self.rules {
            if !selected.is_empty() && !selected.iter().any(|path| patterns_intersect(name, path)) {
                continue;
            }
            visit_nested_fields(&self.data, name, &selectors, |path, value| {
                let mut selected = selectors.is_empty();
                for (selector, matched) in selectors.iter().zip(&mut resolved) {
                    if selector.len() == path.len() && path_prefix_matches(selector, path) {
                        *matched = true;
                        selected = true;
                    }
                }
                if selected {
                    targets.push(ValidationTarget {
                        field: Cow::Owned(path.join(".")),
                        rule_field: name,
                        value,
                        rules,
                    });
                }
            });
        }
        (targets, resolved.into_iter().all(|matched| matched))
    }

    async fn validate_targets(
        &self,
        targets: Vec<ValidationTarget<'_>>,
        data: &HashMap<String, Value>,
        preview: bool,
    ) -> Result<(), ValidationErrors> {
        let mut errors = ValidationErrors::new();
        for target in targets {
            let rules = target
                .rules
                .iter()
                .filter(|rule| !preview || rule.runs_in_precognition());
            let modifiers = |modifier| rules.clone().any(|rule| rule.modifier() == Some(modifier));
            if target.value.is_none() && modifiers(ValidationModifier::Sometimes) {
                continue;
            }
            let nullable =
                target.value == Some(&Value::Null) && modifiers(ValidationModifier::Nullable);
            let bail = modifiers(ValidationModifier::Bail);
            for rule in rules {
                if rule.modifier().is_some()
                    || rule.is_exclusion()
                    || (nullable && !rule.is_implicit())
                {
                    continue;
                }
                let outcome = if preview {
                    rule.validate_precognitive(&target.field, target.value, data)
                        .await
                } else {
                    rule.validate_field(&target.field, target.value, data).await
                };
                if let Err(default_message) = outcome {
                    let rule_name = rule.name();
                    let custom = self
                        .custom_messages
                        .get(&format!("{}.{rule_name}", target.field))
                        .or_else(|| {
                            self.custom_messages
                                .get(&format!("{}.{rule_name}", target.rule_field))
                        });
                    let message = custom.cloned().unwrap_or(default_message);
                    #[cfg(feature = "localization")]
                    let message = match &self.translator {
                        Some(translator) => localized_message(
                            translator,
                            &target,
                            rule.as_ref(),
                            custom.is_some(),
                            &message,
                        ),
                        None => message,
                    };

                    errors.add(target.field.as_ref(), FieldError::new(rule_name, message));
                    // Failed presence checks already explain downstream type and format failures.
                    if bail || rule_name == "required" {
                        break;
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Quick validate - convenience method for simple validation
    pub async fn quick_validate(
        data: HashMap<String, Value>,
        rules: HashMap<&str, Vec<Box<dyn Rule>>>,
    ) -> Result<ValidatedData, ValidationErrors> {
        Self::make(data, rules).validate().await
    }

    /// Validate a submission using the same nested rule paths as Precognition.
    pub async fn quick_validate_nested(
        data: HashMap<String, Value>,
        rules: HashMap<&str, Vec<Box<dyn Rule>>>,
    ) -> Result<ValidatedData, ValidationErrors> {
        let mut validator = Self::new(data);
        validator.rules(rules);
        validator.validate_nested().await
    }
}

/// A convention-inferred field validation spec: `(field_name, type_keyword, required)`.
///
/// This is exactly the shape emitted by the `Model!` macro's
/// `VALIDATION_RULES` / `validation_rules()` (see `rf-macros`). The
/// `type_keyword` is one of `"string"`, `"integer"`, `"numeric"`, `"boolean"`,
/// or `""` (no type rule inferred); `required` reflects whether the declared
/// field was non-`Option`.
pub type FieldSpec = (&'static str, &'static str, bool);

/// Bridge convention-inferred field specs into REAL `rf_validation` rule-sets.
///
/// Translates each seeded `(name, type_keyword, required)` tuple produced by the
/// `Model!` macro into the concrete engine rules:
///   - `required == true`   -> [`RequiredRule`](crate::rules::RequiredRule)
///   - `"string"`           -> [`StringRule`](crate::rules::StringRule)
///   - `"integer"`          -> [`IntegerRule`](crate::rules::IntegerRule)
///   - `"numeric"`          -> [`NumericRule`](crate::rules::NumericRule)
///   - `"boolean"`         -> strict JSON boolean
///   - `""`                -> only requiredness
///
/// The returned map is ready to feed straight into [`Validator::rules`], so a
/// single model declaration drives real validation end to end:
///
/// ```ignore
/// let mut v = Validator::new(payload);
/// v.rules(rf_validation::rules_from_spec(CreateUser::VALIDATION_RULES));
/// v.validate().await?;
/// ```
pub fn rules_from_spec(spec: &[FieldSpec]) -> HashMap<&'static str, Vec<Box<dyn Rule>>> {
    use crate::rules::{BooleanRule, IntegerRule, NumericRule, RequiredRule, StringRule};

    let mut map: HashMap<&'static str, Vec<Box<dyn Rule>>> = HashMap::new();
    for (field, keyword, required) in spec {
        let mut field_rules: Vec<Box<dyn Rule>> = Vec::new();
        if *required {
            field_rules.push(Box::new(RequiredRule));
        }
        match *keyword {
            "string" => field_rules.push(Box::new(StringRule)),
            "integer" => field_rules.push(Box::new(IntegerRule)),
            "numeric" => field_rules.push(Box::new(NumericRule)),
            "boolean" => field_rules.push(Box::new(BooleanRule::strict())),
            // Empty type specifications retain only requiredness.
            _ => {}
        }
        map.insert(*field, field_rules);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{SameRule, StringRule};
    use serde_json::json;

    // Simple test rule
    struct AlwaysFailRule;

    #[async_trait]
    impl Rule for AlwaysFailRule {
        fn name(&self) -> &str {
            "always_fail"
        }

        async fn validate(&self, _value: &Value, _data: &HashMap<String, Value>) -> RuleResult {
            Err("This always fails".to_string())
        }

        fn message(&self) -> String {
            "This always fails".to_string()
        }
    }

    struct AlwaysPassRule;

    #[async_trait]
    impl Rule for AlwaysPassRule {
        fn name(&self) -> &str {
            "always_pass"
        }

        async fn validate(&self, _value: &Value, _data: &HashMap<String, Value>) -> RuleResult {
            Ok(())
        }

        fn message(&self) -> String {
            "This always passes".to_string()
        }
    }

    #[tokio::test]
    async fn test_validator_success() {
        let mut data = HashMap::new();
        data.insert("field1".to_string(), Value::String("test".to_string()));

        let mut validator = Validator::new(data);
        validator.rules(HashMap::from([(
            "field1",
            vec![Box::new(AlwaysPassRule) as Box<dyn Rule>],
        )]));

        let result = validator.validate().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn validated_data_serializes_only_present_fields_checked_by_rules() {
        let mut validator = Validator::new(HashMap::from([
            ("title".to_string(), json!("Draft")),
            ("original_title".to_string(), json!("Draft")),
            ("summary".to_string(), Value::Null),
            ("no_rules".to_string(), json!(true)),
            ("is_published".to_string(), json!(true)),
        ]));
        validator.rules(HashMap::from([
            (
                "title",
                vec![Box::new(SameRule::new("original_title")) as Box<dyn Rule>],
            ),
            ("summary", vec![Box::new(StringRule) as Box<dyn Rule>]),
            ("subtitle", vec![Box::new(StringRule) as Box<dyn Rule>]),
            ("no_rules", vec![]),
        ]));

        let validated = validator.validate().await.unwrap();
        assert_eq!(
            serde_json::to_value(&validated).unwrap(),
            json!({"title": "Draft", "summary": null})
        );
    }

    #[tokio::test]
    async fn test_validator_failure() {
        let mut data = HashMap::new();
        data.insert("field1".to_string(), Value::String("test".to_string()));

        let mut validator = Validator::new(data);
        validator.rules(HashMap::from([(
            "field1",
            vec![Box::new(AlwaysFailRule) as Box<dyn Rule>],
        )]));

        let result = validator.validate().await;
        assert!(result.is_err());

        let errors = result.unwrap_err();
        assert!(!errors.is_empty());
        assert!(errors.get("field1").is_some());
    }

    #[tokio::test]
    async fn test_custom_messages() {
        let mut data = HashMap::new();
        data.insert("field1".to_string(), Value::String("test".to_string()));

        let mut validator = Validator::new(data);
        validator.rules(HashMap::from([(
            "field1",
            vec![Box::new(AlwaysFailRule) as Box<dyn Rule>],
        )]));
        validator.messages(HashMap::from([(
            "field1.always_fail",
            "Custom error message",
        )]));

        let result = validator.validate().await;
        assert!(result.is_err());

        let errors = result.unwrap_err();
        let field_errors = errors.get("field1").unwrap();
        assert_eq!(field_errors[0].message, "Custom error message");
    }

    #[tokio::test]
    async fn test_validated_data_accessors() {
        let mut data = HashMap::new();
        data.insert(
            "string_field".to_string(),
            Value::String("test".to_string()),
        );
        data.insert("int_field".to_string(), Value::Number(42.into()));
        data.insert("bool_field".to_string(), Value::Bool(true));

        let validated = ValidatedData::new(data);

        assert_eq!(
            validated.get_string("string_field"),
            Some("test".to_string())
        );
        assert_eq!(validated.get_i64("int_field"), Some(42));
        assert_eq!(validated.get_bool("bool_field"), Some(true));
    }

    // Bridge from convention-inferred `(name, type_keyword, required)` specs
    // (as emitted by the `Model!` macro) into the real engine rule-sets.
    const CREATE_SPEC: &[FieldSpec] = &[
        ("title", "string", true),
        ("views", "integer", true),
        ("subtitle", "string", false), // Option<String> -> optional
    ];

    #[tokio::test]
    async fn rules_from_spec_accepts_valid_and_skips_optional() {
        let mut data = HashMap::new();
        data.insert("title".to_string(), Value::String("Hello".to_string()));
        data.insert("views".to_string(), Value::Number(42.into()));
        // `subtitle` omitted: optional, so absence is fine.

        let mut v = Validator::new(data);
        v.rules(rules_from_spec(CREATE_SPEC));
        assert!(v.validate().await.is_ok(), "valid data should pass");
    }

    #[tokio::test]
    async fn rules_from_spec_rejects_missing_required_and_wrong_type() {
        // Missing required `title`.
        let mut data = HashMap::new();
        data.insert("views".to_string(), Value::Number(1.into()));
        let mut v = Validator::new(data);
        v.rules(rules_from_spec(CREATE_SPEC));
        let errs = v.validate().await.expect_err("missing required must fail");
        assert!(errs.get("title").is_some());

        // Wrong type for inferred integer field.
        let mut data = HashMap::new();
        data.insert("title".to_string(), Value::String("Ok".to_string()));
        data.insert("views".to_string(), Value::String("nope".to_string()));
        let mut v = Validator::new(data);
        v.rules(rules_from_spec(CREATE_SPEC));
        let errs = v.validate().await.expect_err("wrong type must fail");
        assert!(errs.get("views").is_some());
    }
}

#[cfg(feature = "localization")]
fn localized_message(
    translator: &rf_i18n::I18n,
    target: &ValidationTarget<'_>,
    rule: &dyn Rule,
    explicit: bool,
    fallback: &str,
) -> String {
    let code = rule.name();
    let name = match code {
        "min_length" | "min_array_size" => "min",
        "max_length" | "max_array_size" => "max",
        "between_length" => "between",
        _ => code,
    };
    let kind = match target.value.unwrap_or(&Value::Null) {
        Value::String(_) => "string",
        Value::Number(_) => "numeric",
        Value::Array(_) | Value::Object(_) => "array",
        _ => "string",
    };
    let translated = || {
        [
            format!("validation.custom.{}.{code}", target.field),
            format!("validation.custom.{}.{name}", target.field),
            format!("validation.custom.{}.{code}", target.rule_field),
            format!("validation.custom.{}.{name}", target.rule_field),
            format!("validation.{name}.{kind}"),
            format!("validation.{code}"),
            format!("validation.{name}"),
        ]
        .into_iter()
        .find_map(|key| translator.translation_text(&key))
    };
    let template = if explicit {
        fallback
    } else {
        translated().unwrap_or(fallback)
    };
    let attribute = translator
        .translation_text(&format!("validation.attributes.{}", target.field))
        .or_else(|| {
            translator.translation_text(&format!("validation.attributes.{}", target.rule_field))
        })
        .map(str::to_owned)
        .unwrap_or_else(|| target.field.replace('_', " "));
    let mut params = rule.message_parameters(target.value.unwrap_or(&Value::Null));
    params.insert("attribute".into(), Value::String(attribute));
    let indexes = target
        .rule_field
        .split('.')
        .zip(target.field.split('.'))
        .filter(|(pattern, _)| *pattern == "*")
        .map(|(_, field)| field.parse::<u64>());
    for (prefix, index) in ["", "second-", "third-"].into_iter().zip(indexes) {
        if let Ok(index) = index {
            params.insert(format!("{prefix}index"), Value::from(index));
            if let Some(position) = index.checked_add(1) {
                params.insert(format!("{prefix}position"), Value::from(position));
            }
        }
    }
    rf_i18n::I18n::replace_placeholders(template, &params)
}

#[cfg(feature = "localization")]
pub(crate) async fn request_translator(
    request: axum::extract::Request,
) -> (axum::extract::Request, Option<rf_i18n::I18n>) {
    use axum::extract::FromRequestParts;
    use std::sync::Arc;

    let (mut parts, body) = request.into_parts();
    let configured = parts
        .extensions
        .get::<Arc<rf_i18n::I18n>>()
        .map(|catalog| catalog.as_ref().clone())
        .or_else(|| parts.extensions.get::<rf_i18n::I18n>().cloned());
    let locale = if let Some(configured) = configured {
        let language = rf_i18n::AcceptLanguage::from_request_parts(&mut parts, &())
            .await
            .unwrap();
        Some(configured.for_locale(language.0))
    } else {
        None
    };
    (axum::extract::Request::from_parts(parts, body), locale)
}

#[cfg(all(test, feature = "localization"))]
#[tokio::test]
async fn translated_nested_errors_resolve_wildcards_attributes_and_sizes() {
    use crate::rules::MinLengthRule;
    use rf_i18n::{I18n, TranslationCatalog};
    use serde_json::json;
    let catalog = TranslationCatalog::new("fr")
        .load_json(r#"{"validation":{"custom":{"teams.*.members.*.api_name.min":":Attribute (:position/:second-position) :min"}, "attributes":{"teams.*.members.*.api_name":"nom_api"}}}"#)
        .unwrap();
    let mut validator = Validator::new(HashMap::from([(
        "teams".into(),
        json!([{"members":[{"api_name":"x"}]}]),
    )]));
    validator.localize(I18n::new("fr").add_catalog(catalog));
    validator.rules(HashMap::from([(
        "teams.*.members.*.api_name",
        vec![Box::new(MinLengthRule::new(4)) as Box<dyn Rule>],
    )]));
    let errors = validator.validate_nested().await.unwrap_err();
    let body = serde_json::to_value(errors).unwrap();
    assert_eq!(
        body["errors"]["teams.0.members.0.api_name"][0]["code"],
        "min_length"
    );
    assert_eq!(
        body["errors"]["teams.0.members.0.api_name"][0]["message"],
        "Nom_api (1/1) 4"
    );
}
