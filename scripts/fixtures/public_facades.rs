// No prelude, macro support imports or transitive dependencies available by name.
use kit::facades::{Auth, Cache, Event, Mail, Route, Storage};

fn missing() -> kit::web::ResponseBuilder {
    kit::abort!(404, "Missing")
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--multiply") {
        kit::process::JsonWorker::serve(1024, |pair: [i64; 2]| pair[0] * pair[1]).unwrap();
        return;
    }
    let results = AsyncBridge::new().block_on(async {
        let jobs = [[6, 7], [8, 9], [-1, 11]].map(|pair| {
            kit::Process::new(std::env::current_exe().unwrap())
                .arg("--multiply")
                .json_input(&pair)
                .unwrap()
        });
        kit::Concurrency::new(std::num::NonZeroUsize::new(2).unwrap())
            .json_processes::<i64>(jobs)
            .await
    });
    assert_eq!(
        results.into_iter().map(Result::unwrap).collect::<Vec<_>>(),
        [42, 72, -11]
    );
    kit::Config::set("app.name", "shop");
    assert_eq!(kit::config!("app.name").as_deref(), Some("shop"));
    assert_eq!(kit::config!("app.custom_missing", "fallback"), "fallback");
    assert_eq!(kit::collect![1, 3, 5].count(), 3);
    assert!(!kit::csrf!().is_empty());
    assert!(kit::csrf!(field).contains("_token"));
    assert!(kit::csrf!(meta).contains("csrf-token"));
    assert_eq!(missing().build().status(), 404);
    assert_eq!(kit::response!(status: 201).build().status(), 201);
    assert_eq!(
        kit::response!(status: 42).text("hidden").build().status(),
        500
    );
    assert_eq!(kit::response!(file: "missing.bin").build().status(), 404);
    assert_eq!(
        kit::response!(download: "missing.bin").build().status(),
        404
    );
    let _ = kit::response!(view: "welcome");
    let _ = kit::response!(view: "user", [("id", 42)]);
    let data = vec![2, 3];
    assert_eq!(
        kit::response!(json: data).build().headers()["content-type"],
        "application/json"
    );
    assert_eq!(data.len(), 2);
    let foreign = String::from("//example.test");
    assert_eq!(kit::response!(redirect: foreign).build().status(), 400);

    kit::services::auth::with_auth_scope_sync(|| {
        assert!(kit::auth!(guest));
        kit::auth!(login: std::collections::HashMap::from([("id", 31_u64)])).unwrap();
        assert!(kit::auth!(check));
        assert_eq!(kit::auth!(id), Auth::id());
        assert_eq!(kit::auth!().unwrap()["id"], 31);
        kit::auth!(logout);
        assert!(kit::auth!(user).is_none());
    });

    let key = format!("user:{}", 31);
    let mut defaults = 0;
    let mut fallback = || {
        defaults += 1;
        7_u32
    };
    assert_eq!(kit::cache!(key, fallback()).unwrap(), 7);
    kit::cache!(put: key, 11_u32, 120).unwrap();
    assert!(kit::cache!(has: key).unwrap());
    assert_eq!(kit::cache!(key, fallback()).unwrap(), 11);
    assert_eq!(defaults, 1);
    let cached: Option<u32> = kit::cache!(&key).unwrap();
    assert_eq!(cached, Cache::get(&key).unwrap());
    kit::cache!(forget: key).unwrap();
    assert_eq!(
        kit::cache!(remember: key, 60, || async { Ok(42_u32) }).unwrap(),
        42
    );
    kit::cache!(forget: key).unwrap();

    let disk = Storage::fake().unwrap();
    disk.scope_sync(|| {
        let name = String::from("inbox/Grüsse #1.txt");
        kit::storage!(put: name, b"ok".to_vec()).unwrap();
        kit::storage!(append: name, b"!".to_vec()).unwrap();
        assert!(kit::storage!(exists: name));
        let bytes = kit::storage!(&name).unwrap();
        assert_eq!(bytes, b"ok!");
        assert_eq!(kit::storage!(size: name).unwrap(), 3);
        assert!(kit::storage!(url: name)
            .unwrap()
            .ends_with("/inbox/Gr%C3%BCsse%20%231.txt"));
        kit::storage!(copy: name, "archive.txt").unwrap();
        kit::storage!(delete: name).unwrap();
        disk.assert_missing(&name);
        disk.assert_contents("archive.txt", b"ok!");
    });

    struct Order;
    let events = Event::fake();
    events.scope_sync(|| {
        kit::dispatch!(order.saved, id = 31).unwrap();
        kit::event!(Order);
    });
    events.assert_dispatched_times("order.saved", 1);
    events.assert_typed_times::<Order>(1);

    Route::get("/users/{id}", "UserController@show")
        .name("users.show")
        .register();
    assert_eq!(
        kit::route!("users.show", id = 31).as_deref(),
        Some("/users/31")
    );
    assert_eq!(kit::route!("unknown"), None);
    let _ = kit::view!("welcome");
    let _ = kit::view!("user", [("id", 31)]);
    let _ = kit::redirect!(route: "users.show", id = 31);
    let _ = kit::back!("/");

    let fake = Mail::fake();
    kit::send_mail!(to = "user@example.test", subject = "Order", body = "Paid").unwrap();
    fake.assert_sent_count(1);
    fake.assert_sent(|mail| mail.subject == "Order" && mail.text() == Some("Paid"));

    use kit::services::mail::{templates::register_template, AsyncBridge};
    register_template("receipt", "<p>Hello {{name}}</p>").unwrap();
    let rendered = kit::send_mail!(
        from = "billing@example.test",
        to = "user@example.test",
        template = String::from("receipt"),
        data = std::collections::HashMap::from([("name", "<shop>")]),
        subject = "Receipt",
        body = "Hello",
        attach = "Cargo.toml",
        attach = "src/main.rs",
    );
    rendered.unwrap();
    fake.assert_sent(|mail| {
        mail.from.email == "billing@example.test"
            && mail.html() == Some("<p>Hello &lt;shop&gt;</p>")
            && mail.text() == Some("Hello")
            && mail.attachments.len() == 2
            && mail.attachments[1].filename == "main.rs"
    });
    assert!(kit::send_mail!(
        to = "user@example.test",
        subject = "Unknown",
        template = "absent"
    )
    .is_err());
    assert!(kit::send_mail!(
        to = "user@example.test",
        subject = "Missing",
        attach = "missing.bin"
    )
    .is_err());
    AsyncBridge::new()
        .block_on(kit::send_mail!(
            to = "user@example.test",
            subject = "Pending",
            html = "<b>Queued</b>",
            queue,
        ))
        .unwrap();
    fake.assert_sent_count(2);
    fake.assert_queued_count(1);
    Mail::restore();
    AsyncBridge::new()
        .block_on(public_model_crud::exercise())
        .unwrap();
}

mod public_model_crud {
    kit::Model!(FacadeNote: text);
    kit::Model!(FacadeOrder {
        table = "public_facade_orders",
        timestamps = false,
        guarded,
        validated,
        label: String @ min(2),
        hidden memo: String,
        quantity: i64,
        hasMany lines: FacadeLine,
        scope recent: order_by("id", "DESC") limit(5),
    });
    kit::Model!(FacadeLine {
        timestamps = false,
        description: String,
        facade_order_id: i64,
    });

    pub async fn exercise() -> Result<(), String> {
        // The driver creates a new consumer directory for each invocation,
        // including on Windows. Only the child application uses this file.
        let path = "records.sqlite3";
        const STORE: &str = "public-model-crud-fixture";
        kit::DB::register_connection(STORE, path)?;
        let result = kit::DB::using(STORE, || async {
            kit::DB::statement(
                "CREATE TABLE facade_notes (id INTEGER PRIMARY KEY, text TEXT NOT NULL, created_at TEXT, updated_at TEXT);
                 CREATE TABLE public_facade_orders (id INTEGER PRIMARY KEY, label TEXT NOT NULL, memo TEXT NOT NULL, quantity INTEGER NOT NULL);
                 CREATE TABLE facade_lines (id INTEGER PRIMARY KEY, description TEXT NOT NULL, facade_order_id INTEGER NOT NULL);",
            )?;

            let note = kit::create!(FacadeNote, text = "first")?;
            let note_id = note["id"].as_i64().ok_or("missing note ID")?;
            assert_eq!(kit::update!(FacadeNote, note_id, text = "updated")?, 1);
            let found = kit::find!(FacadeNote, note_id)?.ok_or("note disappeared")?;
            assert_eq!(found["text"], "updated");
            let notes = FacadeNote::all_typed().await?;
            assert_eq!(notes[0].text, "updated");
            assert!(notes[0].created_at.is_none());

            let dto = CreateFacadeOrder {
                label: "Order".into(),
                memo: "synthetic".into(),
                quantity: 2,
            };
            kit::Validate::validate(&dto)
                .map_err(|error| error.to_string())?;
            assert!(kit::create!(FacadeOrder, id = 900, label = "Rejected", memo = "dummy", quantity = 1).is_err());

            let order = kit::create!(FacadeOrder, label = dto.label, memo = dto.memo, quantity = dto.quantity)?;
            let order_id = order["id"].as_i64().ok_or("missing order ID")?;
            let line = kit::create!(FacadeLine, description = "line item", facade_order_id = order_id)?;
            let line_id = line["id"].as_i64().ok_or("missing line ID")?;

            let orders = FacadeOrder::with(&["lines"]).get().await?;
            assert_eq!(orders.len(), 1);
            assert_eq!(orders[0].lines[0].description, "line item");
            assert_eq!(FacadeOrder::recent().get().await?.len(), 1);
            assert_eq!(FacadeOrder::paginate(10, 1).await?.data[0].quantity, 2);
            let json = kit::serde_json::to_value(&orders[0])
                .map_err(|error| error.to_string())?;
            assert!(json.get("memo").is_none());

            assert_eq!(kit::delete!(FacadeLine, line_id)?, 1);
            assert_eq!(kit::delete!(FacadeOrder, order_id)?, 1);
            assert_eq!(kit::delete!(FacadeNote, note_id)?, 1);
            assert!(kit::find!(FacadeNote, note_id)?.is_none());
            assert!(kit::find!(FacadeOrder, order_id)?.is_none());
            Ok(())
        }).await;
        let cleanup = kit::DB::unregister_connection(STORE);
        result.and(cleanup)
    }
}
