#![deny(unused_must_use)]
use rf::script::*;

#[cfg(feature = "sqlite")]
Model!(ScriptMacroUser: name, email);

#[cfg(feature = "sqlite")]
#[test]
fn crud_macros_return_values_without_a_runtime() {
    DB::connection(":memory:");
    DB::statement(
        "CREATE TABLE script_macro_users (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            email TEXT NOT NULL
        )",
    );

    let created: serde_json::Value =
        create!(ScriptMacroUser, name = "Ada", email = "ada@example.test");
    let id = created["id"].as_i64().unwrap();
    assert_eq!(created["name"], "Ada");
    assert_eq!(update!(ScriptMacroUser, id, name = "Ada Lovelace"), 1);
    let read: Option<serde_json::Value> = find!(ScriptMacroUser, id);
    assert_eq!(read.unwrap()["name"], "Ada Lovelace");
    assert_eq!(delete!(ScriptMacroUser, id), 1);
    assert_eq!(find!(ScriptMacroUser, id), None);
    assert!(std::panic::catch_unwind(|| create!(ScriptMacroUser, name = "Ada")).is_err());
}

#[test]
fn validate_macro_uses_the_current_request() {
    let request = rf_request::context::RequestContext {
        fields: [("email".into(), serde_json::json!("ada@example.test"))].into(),
        ..Default::default()
    };
    let request = std::sync::Arc::new(request);
    rf::script::__run_script(rf_request::context::with_request_context(request, async {
        let _: ValidatedData = validate!(email: email);
        assert!(std::panic::catch_unwind(|| validate!(name: string)).is_err());
    }));
}

#[test]
fn other_helper_macros_return_script_values() {
    cache!(put: "script-macro-cache", 41, 60);
    let cached: Option<u32> = cache!("script-macro-cache");
    assert_eq!(cached, Some(41));
    cache!(forget: "script-macro-cache");
    assert_eq!(cache!("script-macro-cache", 42u32), 42);
    assert_eq!(cache!(remember: "script-macro-cache", 60, || 42u32), 42);

    rf_auth::auth_manager::with_auth_scope_sync(|| {
        auth!(login: serde_json::json!({"id": 42}));
        assert_eq!(auth!(id), Some(42));
        auth!(logout);
    });

    let disk = tempfile::tempdir().unwrap();
    Storage::configure_local_disk("script-macro-disk", disk.path());
    storage!(disk: "script-macro-disk").put("info.txt", b"hello".to_vec());
    assert_eq!(
        std::fs::read(disk.path().join("info.txt")).unwrap(),
        b"hello"
    );

    let mailbox = tempfile::tempdir().unwrap();
    Mail::mailbox(mailbox.path());
    send_mail!(
        to = "ada@example.test",
        subject = "Hello",
        body = "Take care"
    );
    assert_eq!(std::fs::read_dir(mailbox.path()).unwrap().count(), 1);

    let deliveries = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let received = deliveries.clone();
    rf_event_facade::Event::listen("script.macro_finished", move |payload| {
        if payload["success"] == true {
            received.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    });
    dispatch!(script.macro_finished, success = true);
    dispatch!("script.macro_finished", success = true);
    assert_eq!(deliveries.load(std::sync::atomic::Ordering::Relaxed), 2);
    rf_event_facade::Event::forget("script.macro_finished");

    struct ScriptMacroEvent;
    let _: usize = dispatch!(ScriptMacroEvent);
}
