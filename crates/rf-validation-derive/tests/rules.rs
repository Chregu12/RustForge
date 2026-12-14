use rf_validation::{ext_validator::ValidationErrorsKind, Validate, ValidateDerive};

#[test]
fn derive_checks_calendar_dates_and_full_timestamps_separately() {
    #[derive(ValidateDerive)]
    struct Booking {
        #[validate(date, between_dates = ["2024-02-28", "2024-02-29"])]
        day: String,
        #[validate(date_format = "%+")]
        submitted: String,
    }

    let leap_day = jiff::civil::date(2024, 2, 29);
    let mut form = Booking {
        day: leap_day.to_string(),
        submitted: "2024-03-01T00:15:00+01:00".into(),
    };
    form.validate().unwrap();
    form.day = form.submitted;
    form.submitted = leap_day.to_string();
    let errors = form.validate().unwrap_err();
    let fields = errors.field_errors();
    assert!(fields["day"].iter().any(|e| e.code == "date"));
    assert_eq!(fields["submitted"][0].code, "date_format");
}

#[derive(ValidateDerive)]
struct Conditional {
    method: Option<String>,
    enabled: bool,
    legacy: u32,
    #[validate(required_if = ["method", "shipping"], message = "Shipping address missing")]
    address: Option<String>,
    #[validate(required_unless = ["enabled", "false"])]
    owner: Option<String>,
    #[validate(required_if = ["legacy", "1"])]
    legacy_code: Option<u32>,
    #[validate(required_with = "address")]
    postal_code: Option<String>,
}

#[test]
fn conditional_rules_check_none_empty_and_typed_control_values() {
    let mut form = Conditional {
        method: None,
        enabled: false,
        legacy: 0,
        address: None,
        owner: None,
        legacy_code: None,
        postal_code: None,
    };
    assert!(form.validate().is_ok());

    form.method = Some("shipping".into());
    form.enabled = true;
    form.legacy = 1;
    let errors = form.validate().unwrap_err();
    assert_eq!(errors.field_errors()["address"][0].code, "required_if");
    assert_eq!(
        errors.field_errors()["address"][0].message.as_deref(),
        Some("Shipping address missing")
    );
    assert_eq!(errors.field_errors()["owner"][0].code, "required_unless");
    assert_eq!(errors.field_errors()["legacy_code"][0].code, "required_if");
    assert!(!errors.field_errors().contains_key("postal_code"));

    form.address = Some("  ".into());
    let errors = form.validate().unwrap_err();
    assert!(errors.field_errors().contains_key("address"));
    assert!(!errors.field_errors().contains_key("postal_code"));

    form.address = Some("20 Example Street".into());
    form.owner = Some("Sample Owner".into());
    form.legacy_code = Some(0);
    let errors = form.validate().unwrap_err();
    assert_eq!(
        errors.field_errors()["postal_code"][0].code,
        "required_with"
    );
    form.postal_code = Some("A1 B2".into());
    assert!(form.validate().is_ok());
}

#[derive(ValidateDerive)]
struct Scalars {
    #[validate(integer)]
    integer: i64,
    #[validate(integer)]
    integer_text: String,
    #[validate(digits_between = [2, 4])]
    sequence: String,
    #[validate(digits = 3)]
    code: u64,
    #[validate(numeric, positive)]
    positive: f64,
    #[validate(negative)]
    negative: Option<String>,
    #[validate(date, after = "2024-01-01", before = "2024-12-31")]
    date: String,
    #[validate(date_format = "%d/%m/%Y")]
    other_date: String,
    #[validate(between_dates = ["2024-02-29", "2024-03-01"])]
    period: String,
    #[validate(required, message = "enter a title")]
    #[validate(between = [2, 4], message = "invalid size")]
    title: String,
    #[validate(nullable, max = 4)]
    optional: Option<String>,
}

#[test]
fn scalar_rules_validate_bounds_and_report_rule_specific_messages() {
    let mut values = Scalars {
        integer: -10,
        integer_text: "-42".into(),
        sequence: "001".into(),
        code: 123,
        positive: 2.5,
        negative: Some("-2.5".into()),
        date: "2024-02-29".into(),
        other_date: "29/02/2024".into(),
        period: "2024-02-29".into(),
        title: "éé".into(),
        optional: None,
    };
    assert!(values.validate().is_ok());

    values.integer_text = "4.2".into();
    values.sequence = "a123".into();
    values.code = 12;
    values.positive = f64::NAN;
    values.negative = Some("0".into());
    values.date = "2024-12-31".into();
    values.other_date = "30/02/2024".into();
    values.period = "2024-03-02".into();
    values.title = String::new();
    values.optional = Some("longer".into());

    let errors = values.validate().unwrap_err();
    let fields = errors.field_errors();
    for (field, code) in [
        ("integer_text", "integer"),
        ("sequence", "digits_between"),
        ("code", "digits"),
        ("positive", "numeric"),
        ("positive", "positive"),
        ("negative", "negative"),
        ("date", "before"),
        ("other_date", "date_format"),
        ("period", "between_dates"),
        ("optional", "max"),
    ] {
        assert!(
            fields[field].iter().any(|error| error.code == code),
            "{field}.{code}"
        );
    }
    assert_eq!(fields["title"][0].message.as_deref(), Some("enter a title"));
    assert_eq!(fields["title"][1].message.as_deref(), Some("invalid size"));
    values.date = "2024-01-01".into();
    let errors = values.validate().unwrap_err();
    assert!(errors.field_errors()["date"]
        .iter()
        .any(|error| error.code == "after"));
    values.date = "2024-02-30".into();
    let errors = values.validate().unwrap_err();
    assert!(errors.field_errors()["date"]
        .iter()
        .any(|error| error.code == "date"));
}

#[derive(ValidateDerive)]
struct Child {
    #[validate(required)]
    name: String,
}

#[derive(ValidateDerive)]
struct Group<T: Validate> {
    #[validate(nested)]
    child: T,
    #[validate(required, nested)]
    list: Option<Vec<T>>,
}

#[test]
fn nested_structs_and_optional_collections_preserve_error_structure() {
    let mut group = Group {
        child: Child {
            name: "valid".into(),
        },
        list: None,
    };
    let errors = group.validate().unwrap_err();
    assert_eq!(errors.field_errors()["list"][0].code, "required");

    group.list = Some(vec![
        Child {
            name: "valid".into(),
        },
        Child { name: "".into() },
    ]);
    group.child.name.clear();
    let errors = group.validate().unwrap_err();
    let ValidationErrorsKind::Struct(child) = &errors.errors()["child"] else {
        panic!("expected structured child errors");
    };
    assert_eq!(child.field_errors()["name"][0].code, "required");
    let ValidationErrorsKind::List(children) = &errors.errors()["list"] else {
        panic!("expected indexed child errors");
    };
    assert_eq!(children.len(), 1);
    assert_eq!(children[&1].field_errors()["name"][0].code, "required");

    group.child.name.push_str("valid");
    group.list.as_mut().unwrap()[1].name.push_str("valid");
    assert!(group.validate().is_ok());
}
