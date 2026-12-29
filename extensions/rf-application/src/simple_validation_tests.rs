use super::*;
use crate::{stubs, FoundryApp, StorageConfig};
use rf_domain::{CommandDescriptor, CommandKind};
use rf_plugins::{
    AppError, CommandContext, CommandResult, CommandStatus, ExecutionOptions, FoundryCommand,
    ResponseFormat,
};
use serde_json::json;
use std::sync::Arc;

fn violations(report: &ValidationReport) -> Vec<(&str, &str)> {
    report
        .errors
        .iter()
        .map(|error| (error.field.as_str(), error.code.as_deref().unwrap()))
        .collect()
}

#[test]
fn required_fields_use_dotted_paths_and_keep_false_and_zero() {
    let rules = json!({"required": [
        "missing", "empty", "blank", "tags", "map", "account.enabled", "users.0.score", "users.1.id",
    ]});
    let payload = json!({
        "empty": null,
        "blank": " \t\u{2003}",
        "tags": [],
        "map": {},
        "account": {"enabled": false},
        "users": [{"score":0}],
    });
    let report = validate(&payload, &rules).unwrap();
    assert_eq!(
        violations(&report),
        [
            ("blank", "required"),
            ("empty", "required"),
            ("map", "required"),
            ("missing", "required"),
            ("tags", "required"),
            ("users.1.id", "required"),
        ]
    );
    assert!(!report.valid);
    assert!(validate(&json!(true), &json!(null)).unwrap().valid);
    assert_eq!(
        violations(&validate(&json!([]), &rules).unwrap()),
        [("payload", "object")]
    );
}

#[test]
fn optional_absent_or_null_fields_pass_and_present_values_are_type_checked() {
    let rules = json!({
        "fields": {
            "note": {"max_length":3},
            "country": {"min_length":2, "max_length":2},
            "nickname": {"length_between":[2,3]},
            "slug": {"regex":"^[a-z-]+$"},
            "email": {"email":true}
        }
    });
    let valid = json!({"note":null, "country":"日本", "nickname":"é🙂", "slug":"valid-name", "email":"user+tag@mail.example"});
    assert!(validate(&valid, &rules).unwrap().valid);
    assert!(validate(&json!({}), &rules).unwrap().valid);
    let invalid = json!({"note":7, "country":"z", "nickname":"🙂", "slug":"Bad Slug", "email":"some@@example.com"});
    assert_eq!(
        violations(&validate(&invalid, &rules).unwrap()),
        [
            ("country", "min_length"),
            ("email", "email"),
            ("nickname", "length_between"),
            ("note", "max_length"),
            ("slug", "regex"),
        ]
    );
    for email in [
        "@example.com",
        "some@.com",
        "some@example..com",
        "some @example.com",
        "some@bad-.com",
    ] {
        assert!(
            !validate(&json!({"email":email}), &rules).unwrap().valid,
            "{email}"
        );
    }
}

#[test]
fn numeric_and_choice_rules_do_not_round_integer_limits_or_coerce_enum_types() {
    let rules = json!({
        "fields": {
            "age": {"numeric":true,"between":[18,65]},
            "large": {"min":9007199254740993_u64, "max":9007199254740995_u64},
            "choice": {"in":[1, "one", true]},
            "adjustment": {"between":[-0.0,0.0]}
        }
    });
    let valid = json!({"age":"18", "large":"9007199254740993", "choice":1.0, "adjustment":0});
    assert!(validate(&valid, &rules).unwrap().valid);
    let invalid = json!({"age":"NaN", "large":9007199254740992_u64, "choice":"1"});
    assert_eq!(
        violations(&validate(&invalid, &rules).unwrap()),
        [
            ("age", "between"),
            ("age", "numeric"),
            ("choice", "in"),
            ("large", "min"),
        ]
    );
    let rules = json!({"fields":{"id":{"in":[9007199254740993_u64]}}});
    assert!(
        !validate(&json!({"id":9007199254740992_u64}), &rules)
            .unwrap()
            .valid
    );
    let rules = json!({"fields":{"decimal":{"min":-1.5,"max":0.25}}});
    assert!(validate(&json!({"decimal":-1}), &rules).unwrap().valid);
    assert!(!validate(&json!({"decimal":-2}), &rules).unwrap().valid);
}

#[test]
fn predicates_resolve_other_fields_and_preserve_custom_context_without_echoing_inputs() {
    let rules = json!({
        "fields": {
            "selection": {"custom_predicate":"non_empty_array"},
            "items": {"custom_predicate":"unique_array"},
            "terms": {"custom_predicate":"accepted","custom_message":"Consent is required"},
            "password_confirmation": {"matches_field":"password"},
            "other_address": {"custom_predicate":"matches_field","other":"account.address"},
        }
    });
    let invalid = json!({
        "selection": [], "items": [1,1], "terms": false,
        "password":"private-password-value", "password_confirmation":"different-private-value",
        "account":{"address":"first"}, "other_address":"second",
    });
    let report = validate(&invalid, &rules).unwrap();
    assert_eq!(
        violations(&report),
        [
            ("items", "unique_array"),
            ("other_address", "matches_field"),
            ("password_confirmation", "matches_field"),
            ("selection", "non_empty_array"),
            ("terms", "accepted"),
        ]
    );
    assert_eq!(report.errors.last().unwrap().message, "Consent is required");
    assert!(!serde_json::to_string(&report).unwrap().contains("private"));
}

#[test]
fn malformed_rules_fail_even_if_the_payload_has_no_matching_fields() {
    let cases = [
        (json!(true), "rules"),
        (json!({"unknown":true}), "unknown"),
        (json!({"required":false}), "required"),
        (json!({"required":["profile.*"]}), "required.0"),
        (json!({"fields":[]}), "fields"),
        (json!({"fields":{"name":3}}), "fields.name"),
        (
            json!({"fields":{"name":{"min_lenght":3}}}),
            "fields.name.min_lenght",
        ),
        (
            json!({"fields":{"name":{"min_length":-1}}}),
            "fields.name.min_length",
        ),
        (
            json!({"fields":{"name":{"regex":"["}}}),
            "fields.name.regex",
        ),
        (
            json!({"fields":{"entry":{"matches":"^(?=unsupported).*$"}}}),
            "fields.entry.matches",
        ),
        (
            json!({"fields":{"entry":{"format":"bogus"}}}),
            "fields.entry.format",
        ),
        (
            json!({"fields":{"entry":{"email":"true"}}}),
            "fields.entry.email",
        ),
        (
            json!({"fields":{"entry":{"between":[5,1]}}}),
            "fields.entry.between",
        ),
        (
            json!({"fields":{"entry":{"length_between":[0,"2"]}}}),
            "fields.entry.length_between",
        ),
        (
            json!({"fields":{"entry":{"min":1,"max":0}}}),
            "fields.entry",
        ),
        (
            json!({"fields":{"entry":{"custom_predicate":"unknown"}}}),
            "fields.entry.custom_predicate",
        ),
        (
            json!({"fields":{"entry":{"custom_predicate":"matches_field"}}}),
            "fields.entry.other",
        ),
    ];
    for (schema, location) in cases {
        let failure = validate(&json!({}), &schema).unwrap_err().to_string();
        assert!(failure.contains(location), "{failure}");
    }
}

struct CheckPayload {
    descriptor: CommandDescriptor,
    rules: Value,
}

#[async_trait]
impl FoundryCommand for CheckPayload {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: CommandContext) -> Result<CommandResult, CommandError> {
        let payload = serde_json::from_str(&ctx.args[0])
            .map_err(|_| CommandError::Message("invalid fixture payload".into()))?;
        let report = ctx
            .validate(
                payload,
                ValidationRules {
                    rules: self.rules.clone(),
                },
            )
            .await?;
        if report.valid {
            Ok(CommandResult::success("payload accepted"))
        } else {
            let mut error = AppError::new("VALIDATION_FAILED", "Payload rejected").with_status(422);
            for failure in report.errors {
                error = error.with_context(failure.field, failure.code.unwrap());
            }
            Ok(CommandResult::failure(error))
        }
    }
}

#[tokio::test]
async fn builder_default_validates_rules_emitted_by_the_real_auth_scaffold_and_command_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let app = FoundryApp::builder(
        json!({}),
        Arc::new(stubs::LocalArtifactPort),
        Arc::new(stubs::SeaOrmMigrationService),
        Arc::new(stubs::SeaOrmSeedService),
    )
    .with_storage_config(StorageConfig {
        default_disk: "local".into(),
        base_path: root.path().join("storage"),
    })
    .build()
    .unwrap();
    let scaffold = app
        .dispatch(
            "make:auth",
            vec![],
            ResponseFormat::Json,
            ExecutionOptions {
                dry_run: true,
                force: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(scaffold.status, CommandStatus::Success);
    let plan = scaffold.data.unwrap();
    let artifacts = plan["plan"]["artifacts"].as_array().unwrap();
    let rules_for = |suffix: &str| -> Value {
        let preview = artifacts
            .iter()
            .find(|artifact| artifact["path"].as_str().unwrap().ends_with(suffix))
            .unwrap()["preview"]
            .as_str()
            .unwrap();
        let rules = preview.split_once("rules: serde_json::json!(").unwrap().1;
        let rules = rules.split_once("),").unwrap().0;
        serde_json::from_str(rules).unwrap()
    };

    let login = rules_for("login_request.rs");
    let report = app
        .validation()
        .validate(
            json!({"email":"not-an-email","password":"short"}),
            ValidationRules { rules: login },
        )
        .await
        .unwrap();
    assert_eq!(
        violations(&report),
        [("email", "email"), ("password", "min_length")]
    );

    let registration = rules_for("register_request.rs");
    app.registry()
        .register(Arc::new(CheckPayload {
            descriptor: CommandDescriptor::builder(
                "test.validate_registration",
                "test:validate-registration",
            )
            .category(CommandKind::Utility)
            .build(),
            rules: registration,
        }))
        .unwrap();
    let dispatch = |payload: Value| {
        app.dispatch(
            "test:validate-registration",
            vec![payload.to_string()],
            ResponseFormat::Json,
            ExecutionOptions::default(),
        )
    };
    let accepted = dispatch(json!({
        "email":"person@example.com","password":"testpass4","password_confirmation":"testpass4","name":null,
    })).await.unwrap();
    assert_eq!(accepted.status, CommandStatus::Success);
    let rejected = dispatch(json!({
        "email":"person@example.com","password":"abcdefff","password_confirmation":"different",
    }))
    .await
    .unwrap();
    assert_eq!(rejected.status, CommandStatus::Failure);
    let error = rejected.error.unwrap();
    assert_eq!(error.status, 422);
    let context: Vec<_> = error
        .context()
        .iter()
        .map(|field| (field.key.as_str(), field.value.as_str()))
        .collect();
    assert_eq!(
        context,
        [
            ("password", "matches"),
            ("password_confirmation", "matches_field")
        ]
    );
}
