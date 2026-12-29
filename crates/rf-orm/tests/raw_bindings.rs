#![cfg(feature = "sqlite")]

use rf_orm::DB;
use serde_json::json;

#[tokio::test]
async fn raw_predicates_bind_values_and_preserve_grouping() {
    DB::statement(
        "CREATE TABLE articles (id INTEGER PRIMARY KEY, author INTEGER, title TEXT);
         INSERT INTO articles VALUES (1, 9, 'Hello'), (2, 7, 'Hello'), (3, 3, 'World')",
    )
    .unwrap();
    let query = DB::table("articles")
        .filter("author", 9)
        .whereRaw("id = ? OR title = ?", vec![2.into(), "Hello".into()])
        .orWhereRaw("id = ?", vec![3.into()])
        .order_by("id", "asc");
    let (sql, bindings) = query.build_sql();
    assert_eq!(query.to_sql(), sql);
    assert!(sql.contains("author = ? AND (id = ? OR title = ?) OR (id = ?)"));
    assert_eq!(bindings, vec![json!(9), json!(2), json!("Hello"), json!(3)]);
    let rows = query.get().await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], 1);
    assert_eq!(rows[1]["id"], 3);

    let updated = DB::table("articles")
        .where_raw("id = ?", vec![2.into()])
        .update(json!({"title":"Today's news"}))
        .await
        .unwrap();
    assert_eq!(updated, 1);
    let row = DB::table("articles")
        .where_raw("title = ?", vec!["Today's news".into()])
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row["id"], 2);
}
