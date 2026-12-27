use rf_console::prompts::{Key, PromptError, Prompts, Question};
use std::cell::RefCell;
fn keys(value: &str) -> impl Iterator<Item = Key> + '_ {
    value.chars().map(|c| match c {
        '\n' => Key::Enter,
        '\t' => Key::Tab,
        '\u{8}' => Key::Backspace,
        '\u{1b}' => Key::Escape,
        _ => Key::Char(c),
    })
}
#[test]
fn correction_runs_after_transformation_and_unicode_edits() {
    let mut ui = Prompts::scripted(keys("\nA\n Zürich  \nB👋🏽\u{8}erg\n"));
    let name = Question::new("City")
        .required()
        .transform(|s| s.trim().to_lowercase())
        .validate(|s| {
            if s.chars().count() < 2 {
                Err("Too short".into())
            } else {
                Ok(())
            }
        });
    assert_eq!(ui.text(name).unwrap(), "zürich");
    assert_eq!(ui.text("Other").unwrap(), "Berg");
    let output = ui.transcript().unwrap();
    assert!(output.contains("A value is required."));
    assert!(output.contains("Too short"));
    let mut ui = Prompts::scripted([
        Key::Char('x'),
        Key::Char('y'),
        Key::ArrowLeft,
        Key::Char('z'),
        Key::Enter,
    ]);
    assert_eq!(ui.text("Order").unwrap(), "xzy");
}
#[test]
fn answers_can_be_revisited_and_secrets_are_redacted() {
    let mut ui = Prompts::scripted(keys("old\n\u{1b}new\nsecret\nbad\nnot-a-real-password\n"));
    let fields = ui
        .form(2, |form, i, answers| {
            if i == 0 {
                form.text("name")
            } else {
                form.text(&**answers.first().unwrap())
            }
        })
        .unwrap();
    assert_eq!(fields, ["new", "secret"]);
    let secret = ui
        .password(Question::new("Credential").required().validate(|v| {
            if v.len() < 12 {
                Err(format!("Do not log {v}"))
            } else {
                Ok(())
            }
        }))
        .unwrap();
    assert_eq!(secret.expose(), "not-a-real-password");
    assert_eq!(format!("{secret:?}"), "Secret([redacted])");
    assert!(!ui.transcript().unwrap().contains("bad"));
    assert!(!ui.transcript().unwrap().contains(secret.expose()));
    assert_eq!(ui.remaining_keys(), Some(0));
}
#[test]
fn textarea_autocomplete_numeric_and_dynamic_suggestions() {
    let mut ui = Prompts::scripted(keys("first\nsecond\tz\nnon\n0\n7\nNaN\n5.8\nwe\t!\n"));
    assert_eq!(ui.textarea("Body").unwrap(), "first\nsecond");
    assert_eq!(
        ui.autocomplete("Name", &["Basel", "Zurich"]).unwrap(),
        "Zurich"
    );
    assert_eq!(ui.number("Workers", 1..=10).unwrap(), 7);
    assert_eq!(ui.decimal("Capacity", 0.0..=10.0).unwrap(), 5.8);
    assert_eq!(
        ui.suggest("Day", |s| if s == "we" {
            vec!["Wednesday".into()]
        } else {
            vec![]
        })
        .unwrap(),
        "Wednesday!"
    );
}
#[test]
fn selection_search_and_multiple_queries_use_stable_ids() {
    let mut ui = Prompts::scripted(
        [
            Key::ArrowDown,
            Key::Enter,
            Key::Char(' '),
            Key::End,
            Key::Char(' '),
            Key::Enter,
        ]
        .into_iter()
        .chain(keys("b\na\t\u{8}b\t\n")),
    );
    assert_eq!(ui.select("One", &["A", "B"], Some(0)).unwrap(), 1);
    assert_eq!(
        ui.multiselect("Some", &["A", "B", "C"], &[], true).unwrap(),
        [0, 2]
    );
    let seen = RefCell::new(Vec::new());
    let options = |query: &str| {
        seen.borrow_mut().push(query.to_owned());
        [(42, "alpha"), (77, "beta")]
            .into_iter()
            .filter(|(_, name)| name.starts_with(query))
            .map(|(id, name)| (id, String::from(name)))
            .collect()
    };
    assert_eq!(ui.search("Who", options).unwrap(), 77);
    assert_eq!(ui.multisearch("Who else", options, true).unwrap(), [42, 77]);
    assert_eq!(seen.into_inner(), ["", "b", "", "a", "", "b"]);
}
#[test]
fn explicit_noninteractive_policy_never_guesses_a_password_or_required_input() {
    let mut ui = Prompts::defaults();
    assert!(matches!(
        ui.text("No default"),
        Err(PromptError::NonInteractive)
    ));
    assert!(matches!(
        ui.password("Password"),
        Err(PromptError::NonInteractive)
    ));
    assert!(matches!(
        ui.number(Question::new("Count").default("32"), 1..=16),
        Err(PromptError::InvalidDefault(_))
    ));
    assert_eq!(
        ui.text(Question::new("User").default("abc")).unwrap(),
        "abc"
    );
    assert_eq!(ui.select("ID", &["a", "b"], Some(1)).unwrap(), 1);
    assert!(ui.select("ID", &["a"], Some(5)).is_err());
    assert!(!ui.confirm("Approve", false).unwrap());
    assert!(matches!(
        Prompts::scripted([]).text("Q"),
        Err(PromptError::Exhausted)
    ));
    assert!(matches!(
        Prompts::scripted([Key::CtrlC]).text("Q"),
        Err(PromptError::Cancelled)
    ));
}
#[test]
fn tasks_table_progress_and_stream_preserve_output_without_escape_codes() {
    let mut ui = Prompts::scripted(keys("\n"));
    ui.pause("Ready").unwrap();
    ui.callout("warning", "Café", "Body").unwrap();
    ui.table(
        &["Place", "Name"],
        &[vec!["Bern", "太郎"], vec!["Zürich", "E\u{301}va"]],
    )
    .unwrap();
    assert!(ui.table(&["Place"], &[vec![]]).is_err());
    let records = ui.progress("Export", 0..3, |n| n * 2).unwrap();
    assert_eq!(records, [0, 2, 4]);
    assert_eq!(ui.task("Upload", || Err::<(), _>(42)).unwrap(), Err(42));
    ui.stream(["hello", "\u{1b}[35m", "world\n"]).unwrap();
    let out = ui.transcript().unwrap();
    assert!(out.contains("太郎") && out.contains("3/3") && out.contains("[failed] Upload"));
    assert!(!out.contains('\u{1b}'));
}
