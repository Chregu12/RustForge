#![cfg(feature = "sqlite")]

//! The application must distinguish a refused transaction from a failed commit.
use rf_orm::{TransactionPhase, DB};
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn phases_preserve_rollback_redaction_and_the_legacy_diagnostic() {
    DB::connection(":memory:").unwrap();
    DB::statement("PRAGMA foreign_keys = ON").unwrap();
    DB::statement("CREATE TABLE parent (id INTEGER PRIMARY KEY)").unwrap();
    DB::statement("CREATE TABLE child (parent_id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED)").unwrap();

    let attempts = AtomicUsize::new(0);
    let work = DB::transaction_detailed(|| async {
        let refused = DB::transaction_detailed(|| async {
            attempts.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
        .await
        .unwrap_err();
        assert_eq!(refused.phase(), TransactionPhase::Start);
        DB::statement("INSERT INTO parent VALUES (7)")?;
        Err::<(), _>("private-token".into())
    })
    .await
    .unwrap_err();
    assert_eq!(attempts.load(Ordering::Relaxed), 0);
    assert_eq!(work.phase(), TransactionPhase::Work);
    assert!(!format!("{work:?} {work}").contains("private-token"));
    assert_eq!(work.into_detail(), "private-token");
    assert!(DB::select("SELECT * FROM parent", &[]).unwrap().is_empty());

    let commit = DB::transaction_detailed(|| async {
        DB::after_commit(|| panic!("failed transaction ran its callbacks"))?;
        DB::statement("INSERT INTO child VALUES (7)")?;
        Ok(())
    })
    .await
    .unwrap_err();
    assert_eq!(commit.phase(), TransactionPhase::Commit);
    assert!(DB::select("SELECT * FROM child", &[]).unwrap().is_empty());
    assert_eq!(
        DB::transaction(|| async { Err::<(), _>("exact detail".into()) })
            .await
            .unwrap_err(),
        "exact detail"
    );
    DB::transaction_detailed(|| async { DB::statement("INSERT INTO parent VALUES (7)") })
        .await
        .unwrap();
    assert_eq!(DB::transaction_level(), 0);
}
