use rf_macros::request;

request! {
    NewAccount {
        email: email,
        nickname: length(2, 4),
        password: length(8) + uppercase + number,
        age: range(18, 120) | optional,
        contact: email | optional,
        note: optional,
    }
}

fn account() -> NewAccount {
    serde_json::from_value(serde_json::json!({
        "email": "case@example.test",
        "nickname": "Müll",
        "password": "Example123",
    }))
    .unwrap()
}

#[test]
fn optional_absence_and_numeric_boundaries() {
    let mut input = account();
    assert!(input.validate().is_ok());
    for age in ["18", "120"] {
        input.age = Some(age.into());
        assert!(input.validate().is_ok());
    }
    for age in ["", "abc", "17", "121", "18.5"] {
        input.age = Some(age.into());
        assert!(input.validate().is_err());
    }
}

#[test]
fn checks_present_optional_fields_and_does_not_debug_passwords() {
    let mut input = account();
    input.email = "@".into();
    input.contact = Some("invalid@".into());
    input.nickname = "ö".into();
    input.password = "hidden-passphrase".into();
    let errors = input.validate().unwrap_err();
    for name in ["email", "contact", "nickname", "password"] {
        assert!(errors.iter().any(|error| error.starts_with(name)));
    }
    assert!(!format!("{input:?} {errors:?}").contains("hidden-passphrase"));
}
