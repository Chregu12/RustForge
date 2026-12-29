use rf_validation::{
    rules::{BooleanRule, FieldRule, RequiredRule, ScalarRule},
    Rule, ValidationModifier, Validator,
};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};

fn data(input: Value) -> HashMap<String, Value> {
    serde_json::from_value(input).unwrap()
}

async fn validate(input: Value, field: &'static str, rules: Vec<Box<dyn Rule>>) -> Vec<String> {
    Validator::quick_validate_nested(data(input), HashMap::from([(field, rules)]))
        .await
        .err()
        .and_then(|mut errors| errors.errors.remove(field))
        .unwrap_or_default()
        .into_iter()
        .map(|error| error.code)
        .collect()
}

struct Case {
    rule: Box<dyn Rule>,
    accepted: Value,
    rejected: Value,
}

impl Case {
    fn new(rule: impl Rule + 'static, accepted: Value, rejected: Value) -> Self {
        Self {
            rule: Box::new(rule),
            accepted,
            rejected,
        }
    }
}

#[tokio::test]
async fn documented_rule_contracts_have_passing_and_failing_values() {
    use ScalarRule::*;
    let cases = [
        Case::new(BooleanRule::new(), json!("1"), json!("true")),
        Case::new(BooleanRule::strict(), json!(true), json!(1)),
        Case::new(Accepted, json!("yes"), json!("YES")),
        Case::new(Declined, json!(false), json!("yes")),
        Case::new(AlphaDash { ascii: true }, json!("a_-0"), json!("é")),
        Case::new(AlphaDash { ascii: false }, json!("Abé-1"), json!("a.b")),
        Case::new(Ascii, json!("abc"), json!("你好")),
        Case::new(Decimal { min: 2, max: 3 }, json!("0.20"), json!("0.2")),
        Case::new(
            DoesntStartWith(vec!["internal".into()]),
            json!("public-x"),
            json!("internal-x"),
        ),
        Case::new(
            DoesntEndWith(vec![".bak".into()]),
            json!("report.log"),
            json!("report.bak"),
        ),
        Case::new(HexColor, json!("#aBc14dFF"), json!("#01234G")),
        Case::new(Json, json!("{\"nested\":true}"), json!("{broken}")),
        Case::new(Array, json!({"id": 1}), json!("scalar")),
        Case::new(List, json!([1, 2]), json!({"0": 1})),
        Case::new(
            Contains(vec![json!(1), json!("active")]),
            json!([1, "active", 9]),
            json!(["1", "active"]),
        ),
        Case::new(
            DoesntContain(vec![json!("archived")]),
            json!(["active"]),
            json!(["archived"]),
        ),
        Case::new(
            RequiredArrayKeys(vec!["id".into()]),
            json!({"id": null}),
            json!({"code": 7}),
        ),
        Case::new(
            AllowedArrayKeys(vec!["id".into()]),
            json!({"id": 2}),
            json!({"id": 2, "admin": true}),
        ),
        Case::new(
            NotRegex(regex::Regex::new("^test-").unwrap()),
            json!("live-1"),
            json!("test-1"),
        ),
        Case::new(
            Ulid,
            json!("01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            json!("81ARZ3NDEKTSV4RRFFQ69G5FAV"),
        ),
        Case::new(
            MacAddress,
            json!("aa:bb:cc:dd:ee:ff"),
            json!("aa-bb:cc-dd-ee-ff"),
        ),
        Case::new(MultipleOf { divisor: 7 }, json!("-21"), json!(1)),
        Case::new(MinDigits(3), json!("001"), json!("-10")),
        Case::new(MaxDigits(3), json!(23), json!(1234)),
    ];
    let mut exercised = BTreeSet::new();
    for case in cases {
        let name = case.rule.name().to_owned();
        let context = data(json!({}));
        assert!(
            case.rule.validate(&case.accepted, &context).await.is_ok(),
            "{name}"
        );
        assert!(
            case.rule.validate(&case.rejected, &context).await.is_err(),
            "{name}"
        );
        exercised.insert(name);
    }

    use FieldRule::*;
    let cases = [
        ("value", Present, json!({"value": null}), json!({})),
        ("value", Missing, json!({}), json!({"value": null})),
        ("value", Filled, json!(null), json!({"value": "  "})),
        (
            "value",
            Prohibited,
            json!({"value": null}),
            json!({"value": false}),
        ),
        (
            "value",
            Confirmed { confirmation: None },
            json!({"value": "match", "value_confirmation": "match"}),
            json!({"value": "match"}),
        ),
        (
            "value",
            RequiredWithAll(vec!["a".into(), "b".into()]),
            json!({"a": true}),
            json!({"a": true, "b": false}),
        ),
        (
            "value",
            RequiredWithoutAll(vec!["a".into(), "b".into()]),
            json!({"b": false}),
            json!({"a": null}),
        ),
        (
            "value",
            Prohibits(vec!["other".into()]),
            json!({"value": true, "other": null}),
            json!({"value": true, "other": 0}),
        ),
        (
            "value",
            PresentIf {
                field: "plan".into(),
                values: vec![json!("pro")],
            },
            json!({"plan": "pro", "value": null}),
            json!({"plan": "pro"}),
        ),
        (
            "value",
            MissingIf {
                field: "plan".into(),
                values: vec![json!("pro")],
            },
            json!({"plan": "pro"}),
            json!({"plan": "pro", "value": null}),
        ),
        (
            "value",
            ProhibitedIf {
                field: "plan".into(),
                values: vec![json!("pro")],
            },
            json!({"plan": "pro", "value": ""}),
            json!({"plan": "pro", "value": true}),
        ),
        (
            "value",
            AcceptedIf {
                field: "plan".into(),
                values: vec![json!("pro")],
            },
            json!({"plan": "pro", "value": "yes"}),
            json!({"plan": "pro", "value": false}),
        ),
        (
            "value",
            DeclinedIf {
                field: "plan".into(),
                values: vec![json!("pro")],
            },
            json!({"plan": "pro", "value": "no"}),
            json!({"plan": "pro", "value": true}),
        ),
        (
            "value",
            PresentUnless {
                field: "plan".into(),
                values: vec![json!("pro")],
            },
            json!({"plan": "pro"}),
            json!({"plan": "other"}),
        ),
        (
            "value",
            MissingUnless {
                field: "plan".into(),
                values: vec![json!("pro")],
            },
            json!({"plan": "pro", "value": true}),
            json!({"plan": "other", "value": true}),
        ),
        (
            "value",
            ProhibitedUnless {
                field: "plan".into(),
                values: vec![json!("pro")],
            },
            json!({"plan": "pro", "value": true}),
            json!({"plan": "other", "value": true}),
        ),
        (
            "value",
            PresentWith(vec!["other".into()]),
            json!({"other": null, "value": null}),
            json!({"other": null}),
        ),
        (
            "value",
            PresentWithAll(vec!["other".into(), "extra".into()]),
            json!({"other": null}),
            json!({"other": null, "extra": null}),
        ),
        (
            "value",
            MissingWith(vec!["other".into()]),
            json!({"other": null}),
            json!({"other": null, "value": null}),
        ),
        (
            "value",
            MissingWithAll(vec!["other".into(), "extra".into()]),
            json!({"other": null, "value": null}),
            json!({"other": null, "extra": null, "value": null}),
        ),
        (
            "value",
            RequiredIfAccepted(vec!["other".into()]),
            json!({"other": "yes", "value": 0}),
            json!({"other": "yes", "value": ""}),
        ),
        (
            "value",
            RequiredIfDeclined(vec!["other".into()]),
            json!({"other": "no", "value": false}),
            json!({"other": "no"}),
        ),
        (
            "value",
            ProhibitedIfAccepted(vec!["other".into()]),
            json!({"other": "yes", "value": []}),
            json!({"other": "yes", "value": 0}),
        ),
        (
            "value",
            ProhibitedIfDeclined(vec!["other".into()]),
            json!({"other": "no"}),
            json!({"other": "no", "value": false}),
        ),
    ];
    for (field, rule, accepted, rejected) in cases {
        let name = rule.name().to_owned();
        let accepted = if accepted.is_null() {
            json!({})
        } else {
            accepted
        };
        assert!(
            validate(accepted, field, vec![Box::new(rule.clone())])
                .await
                .is_empty(),
            "{name}"
        );
        assert_eq!(
            validate(rejected, field, vec![Box::new(rule)]).await,
            [name.as_str()]
        );
        exercised.insert(name);
    }

    assert_eq!(
        validate(
            json!({"value": "x"}),
            "value",
            vec![
                Box::new(BooleanRule::strict()),
                Box::new(ValidationModifier::Bail),
                Box::new(Accepted),
            ]
        )
        .await,
        ["boolean"]
    );
    assert!(validate(
        json!({"value": null}),
        "value",
        vec![
            Box::new(BooleanRule::strict()),
            Box::new(ValidationModifier::Nullable)
        ]
    )
    .await
    .is_empty());
    assert_eq!(
        validate(
            json!({"value": null}),
            "value",
            vec![
                Box::new(ValidationModifier::Nullable),
                Box::new(RequiredRule)
            ]
        )
        .await,
        ["required"]
    );
    assert!(validate(
        json!({}),
        "value",
        vec![
            Box::new(RequiredRule),
            Box::new(ValidationModifier::Sometimes)
        ]
    )
    .await
    .is_empty());
    assert_eq!(
        validate(
            json!({"value": null}),
            "value",
            vec![
                Box::new(RequiredRule),
                Box::new(ValidationModifier::Sometimes)
            ]
        )
        .await,
        ["required"]
    );
    exercised.extend(["bail", "nullable", "sometimes"].map(str::to_owned));

    let index: Value = serde_json::from_str(include_str!("../laravel-13-rules.json")).unwrap();
    let rules = index["rules"].as_object().unwrap();
    let official_groups = index["groups"].as_object().unwrap();
    let listed = official_groups
        .values()
        .flat_map(|group| group.as_array().unwrap())
        .map(|item| item.as_str().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(listed, rules.keys().map(String::as_str).collect());
    let indexed = rules
        .iter()
        .filter(|(_, rule)| rule["probe"] == "foundation")
        .map(|(name, _)| name.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(exercised, indexed);
    for rule in rules.values() {
        assert!(matches!(rule["status"].as_str(), Some("verified")));
        assert!(rule["evidence_or_gap"]
            .as_str()
            .is_some_and(|value| !value.is_empty()));
    }
}

#[tokio::test]
async fn concrete_nested_paths_compare_values_within_the_same_array_entry() {
    let rules = HashMap::from([(
        "tasks.*.secret",
        vec![Box::new(FieldRule::Confirmed {
            confirmation: Some("tasks.*.confirmed".into()),
        }) as Box<dyn Rule>],
    )]);
    let errors = Validator::quick_validate_nested(
        data(
            json!({"tasks.1.confirmed": "beta", "tasks.*.confirmed": "beta", "tasks": [
                {"secret": "alpha", "confirmed": "alpha"},
                {"secret": "beta", "confirmed": "alpha"},
            ]}),
        ),
        rules,
    )
    .await
    .unwrap_err();
    assert!(errors.get("tasks.0.secret").is_none());
    assert_eq!(errors.get("tasks.1.secret").unwrap()[0].code, "confirmed");
}
