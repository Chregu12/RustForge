#![cfg(feature = "sqlite")]

use rf_orm::DB;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::{oneshot, Barrier};

fn register(name: &str) {
    DB::register_connection(name, ":memory:").unwrap();
    DB::using_sync(name, || {
        DB::statement("CREATE TABLE notes (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")?;
        Ok(())
    })
    .unwrap();
}

async fn write_in_scope(name: &'static str, gate: Arc<Barrier>) -> Result<(), String> {
    DB::using(name, || async move {
        assert_eq!(DB::connection_name(), name);
        assert_eq!(DB::driver_name(), "sqlite");
        DB::transaction(|| async move {
            DB::table("notes").insert(json!({"label": name})).await?;
            gate.wait().await;
            tokio::task::yield_now().await;
            assert_eq!(DB::connection_name(), name);
            let row = DB::table("notes").first().await?.unwrap();
            assert_eq!(row["label"], name);
            assert!(DB::using("alpha", || async { Ok(()) }).await.is_err());
            assert!(DB::using_sync("beta", || Ok(())).is_err());
            assert!(DB::connection(":memory:").is_err());
            Ok(())
        })
        .await?;
        // A new task has no implicit tenant assignment.
        assert_eq!(
            tokio::spawn(async { DB::connection_name() }).await.unwrap(),
            "default"
        );
        assert_eq!(DB::table("notes").count().await?, 1);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_connections_pin_queries_and_transactions_to_their_own_pool() {
    register("alpha");
    register("beta");
    let gate = Arc::new(Barrier::new(2));
    let a = tokio::spawn(write_in_scope("alpha", gate.clone()));
    let b = tokio::spawn(write_in_scope("beta", gate));
    let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(a, b)
    })
    .await
    .unwrap();
    a.unwrap().unwrap();
    b.unwrap().unwrap();
    DB::using("alpha", || async {
        let beta = DB::using_sync("beta", || {
            Ok(DB::select("SELECT label FROM notes", &[])?[0]["label"].clone())
        })?;
        assert_eq!(beta, "beta");
        assert_eq!(DB::connection_name(), "alpha");
        assert_eq!(DB::table("notes").first().await?.unwrap()["label"], "alpha");
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(DB::connection_name(), "default");
    DB::unregister_connection("alpha").unwrap();
    DB::unregister_connection("beta").unwrap();
}

#[tokio::test]
async fn named_queries_cannot_escape_or_follow_a_replaced_registration() {
    register("source");
    register("other");
    let stale = DB::using("source", || async { Ok(DB::table("notes")) })
        .await
        .unwrap();
    assert!(stale.clone().get().await.is_err());
    DB::using("other", || async {
        assert!(stale
            .clone()
            .insert(json!({"label":"wrong"}))
            .await
            .is_err());
        assert!(stale.clone().delete().await.is_err());
        assert!(stale
            .clone()
            .update(json!({"label":"wrong"}))
            .await
            .is_err());
        assert!(stale.clone().count().await.is_err());
        assert_eq!(DB::table("notes").count().await?, 0);
        Ok(())
    })
    .await
    .unwrap();
    // A parked request retains its pool while a replacement accepts new work.
    let (ready, active) = oneshot::channel();
    let (changed, resume) = oneshot::channel();
    let inflight = tokio::spawn(DB::using("source", || async move {
        DB::table("notes").insert(json!({"label":"old"})).await?;
        ready.send(()).unwrap();
        resume.await.unwrap();
        DB::table("notes").count().await
    }));
    active.await.unwrap();
    DB::unregister_connection("source").unwrap();
    register("source");
    changed.send(()).unwrap();
    assert_eq!(inflight.await.unwrap().unwrap(), 1);
    DB::using("source", || async {
        assert!(stale.insert(json!({"label":"wrong"})).await.is_err());
        assert_eq!(DB::table("notes").count().await?, 0);
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("source").unwrap();
    DB::unregister_connection("other").unwrap();
}

#[tokio::test]
async fn cancelled_transactions_and_panics_restore_the_original_connection() {
    register("cancel");
    let (ready, active) = oneshot::channel();
    let pending = tokio::spawn(DB::using("cancel", || async {
        DB::transaction(|| async move {
            DB::table("notes")
                .insert(json!({"label":"incomplete"}))
                .await?;
            ready.send(()).unwrap();
            std::future::pending::<Result<(), String>>().await
        })
        .await
    }));
    active.await.unwrap();
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    assert!(std::panic::catch_unwind(|| {
        let _ = DB::using_sync("cancel", || -> Result<(), String> {
            assert!(DB::begin_transaction().is_err());
            panic!("test unwinding");
        });
    })
    .is_err());
    assert_eq!(DB::connection_name(), "default");
    DB::using("cancel", || async {
        assert_eq!(DB::table("notes").count().await?, 0);
        assert!(DB::connection(":memory:").is_err());
        assert!(DB::unregister_connection("cancel").is_err());
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("cancel").unwrap();
}

#[test]
fn invalid_names_sources_and_registration_conflicts_fail_closed() {
    for name in [
        "",
        "default",
        "DEFAULT",
        "a/b",
        "name=private",
        "a b",
        "a\n",
    ] {
        assert!(DB::register_connection(name, ":memory:").is_err());
    }
    let failed =
        DB::register_connection("bad_source", "unknown://private:private@localhost/secret")
            .unwrap_err();
    assert!(!failed.contains("private"));
    assert!(DB::using_sync("unknown", || -> Result<(), String> {
        panic!("missing names must not run on the default")
    })
    .is_err());
    register("duplicate");
    assert!(DB::register_connection("duplicate", ":memory:").is_err());
    assert_eq!(
        DB::using_sync("duplicate", || DB::select("SELECT * FROM notes", &[])).unwrap(),
        Vec::<serde_json::Value>::new()
    );
    DB::unregister_connection("duplicate").unwrap();
    assert!(DB::unregister_connection("duplicate").is_err());
}

fn configure_split(name: &str, sticky: bool) -> tempfile::TempDir {
    let tmp = tempfile::Builder::new()
        .prefix("DB split Zürich %FF ")
        .tempdir()
        .unwrap();
    let path = |label: &str| {
        let path = tmp.path().join(format!("{label}.sqlite"));
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE notes(id INTEGER PRIMARY KEY, label TEXT NOT NULL UNIQUE)",
        )
        .unwrap();
        conn.execute("INSERT INTO notes(label) VALUES (?)", [label])
            .unwrap();
        path.to_str().unwrap().to_string()
    };
    DB::register_read_write(name, &path("primary"), &path("replica"), sticky).unwrap();
    tmp
}

async fn first_label() -> String {
    DB::table("notes")
        .order_by("id", "asc")
        .first()
        .await
        .unwrap()
        .unwrap()["label"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn sticky_reads_follow_committed_writes_without_crossing_scope_boundaries() {
    let _files = configure_split("sticky", true);
    register("nested");
    DB::using("sticky", || async {
        assert_eq!(first_label().await, "replica");
        assert_eq!(
            DB::select_from_write_connection("SELECT label FROM notes", &[])?[0]["label"],
            "primary"
        );
        assert_eq!(
            DB::table("notes")
                .use_write_connection()
                .first()
                .await?
                .unwrap()["label"],
            "primary"
        );
        assert_eq!(first_label().await, "replica");

        let aborted = DB::transaction(|| async {
            assert_eq!(first_label().await, "primary");
            DB::table("notes")
                .insert(json!({"label":"discard"}))
                .await?;
            Err::<(), _>("rollback".into())
        })
        .await;
        assert!(aborted.is_err());
        assert_eq!(first_label().await, "replica");
        // A savepoint rollback inside a successful transaction must not
        // force future reads to the primary.
        DB::transaction(|| async {
            let aborted = DB::savepoint(|| async {
                DB::table("notes")
                    .insert(json!({"label":"discard nested"}))
                    .await?;
                Err::<(), _>("discard".into())
            })
            .await;
            assert!(aborted.is_err());
            Ok(())
        })
        .await?;
        assert_eq!(first_label().await, "replica");
        // A failed unique insert is also not a committed write.
        assert!(DB::table("notes")
            .insert(json!({"label":"primary"}))
            .await
            .is_err());
        assert_eq!(first_label().await, "replica");
        DB::using("nested", || async {
            DB::using("sticky", || async {
                DB::transaction(|| async {
                    DB::savepoint(|| async {
                        DB::table("notes")
                            .insert(json!({"label":"committed"}))
                            .await?;
                        DB::after_commit(|| {
                            assert_eq!(DB::transaction_level(), 0);
                            assert_eq!(DB::connection_name(), "sticky");
                            assert_eq!(
                                DB::select("SELECT label FROM notes ORDER BY id", &[]).unwrap()[1]
                                    ["label"],
                                "committed"
                            );
                        })?;
                        Ok(())
                    })
                    .await?;
                    tokio::task::yield_now().await;
                    assert_eq!(DB::table("notes").count().await?, 2);
                    Ok(())
                })
                .await
            })
            .await?;
            assert_eq!(DB::table("notes").count().await?, 0);
            Ok(())
        })
        .await?;
        assert_eq!(first_label().await, "primary");
        assert_eq!(DB::table("notes").count().await?, 2);
        assert_eq!(
            DB::select("SELECT label FROM notes ORDER BY id", &[])?[1]["label"],
            "committed"
        );
        let other = tokio::spawn(DB::using("sticky", || async { Ok(first_label().await) }));
        assert_eq!(other.await.unwrap()?, "replica");
        Ok(())
    })
    .await
    .unwrap();
    DB::using("sticky", || async {
        assert_eq!(DB::table("notes").count().await?, 1);
        assert_eq!(DB::table("notes").use_write_connection().count().await?, 2);
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("sticky").unwrap();
    DB::unregister_connection("nested").unwrap();
}

#[tokio::test]
async fn nonsticky_reads_and_find_or_create_use_the_expected_connection() {
    let _files = configure_split("readonly", false);
    DB::using("readonly", || async {
        let existing = DB::table("notes")
            .first_or_create(json!({"label":"primary"}), json!({}))
            .await?;
        assert_eq!(existing["id"], 1);
        DB::table("notes")
            .update_or_create(json!({"label":"primary"}), json!({"label":"changed"}))
            .await?;
        assert_eq!(first_label().await, "replica");
        assert_eq!(
            DB::table("notes")
                .use_write_connection()
                .first()
                .await?
                .unwrap()["label"],
            "changed"
        );
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("readonly").unwrap();
    assert!(
        DB::register_read_write("invalid", ":memory:", "postgres://127.0.0.1/database", true)
            .is_err()
    );
    assert!(DB::using_sync("invalid", || Ok(())).is_err());
}

#[tokio::test]
async fn model_helpers_merge_search_values_and_reject_unmatched_scope_changes() {
    use rf_orm::ModelFacade;

    struct Note;
    impl ModelFacade for Note {
        const TABLE: &'static str = "notes";
    }

    register("models");
    DB::using("models", || async {
        let first = Note::first_or_create(json!({"label":"first"}), json!({})).await?;
        let second = Note::update_or_create(json!({"label":"second"}), json!({})).await?;
        assert_ne!(first["id"], second["id"]);
        let update =
            Note::update_or_create(json!({"label":"second"}), json!({"label":"changed"})).await?;
        assert_eq!(update["id"], second["id"]);
        assert_eq!(DB::table("notes").count().await?, 2);
        assert_eq!(
            DB::table("notes").find(first["id"].clone()).await?.unwrap()["label"],
            "first"
        );
        assert!(Note::first_or_create(json!(false), json!({}))
            .await
            .is_err());
        assert!(DB::table("notes")
            .try_first_or_new(json!({"nonexistent":"nonexistent"}), json!({}))
            .await
            .is_err());
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("models").unwrap();
}
