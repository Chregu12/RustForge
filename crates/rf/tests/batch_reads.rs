//! An interrupted database scan must propagate its error through the facade.
#![cfg(feature = "sqlite")]
#![deny(warnings)]

use rf::prelude::*;
use serde_json::Value;

struct Posts;

#[controller]
impl Posts {
    pub fn scan() -> Result<Vec<Value>, String> {
        let mut posts = DB::table("posts").orderByAsc("id").lazy(1)?;
        let mut result = Vec::new();
        if let Some(first) = posts.try_next()? {
            result.push(first);
        }
        result.extend(posts.try_collect().await?);
        Ok(result)
    }
}

#[auto_await]
fn interrupted() -> Result<Vec<Value>, String> {
    let mut rows = DB::table("posts").orderByAsc("id").lazy(1).await?;
    assert!(rows.try_next().await?.is_some());
    DB::statement("DROP TABLE posts")?;
    rows.try_collect()
}

#[tokio::test]
async fn implicit_and_explicit_batch_reads_preserve_order_and_report_errors() {
    DB::connection(":memory:").unwrap();
    DB::statement("CREATE TABLE posts (id INTEGER PRIMARY KEY)").unwrap();
    assert!(Posts::scan().await.unwrap().is_empty());
    DB::statement("INSERT INTO posts (id) VALUES (3), (1), (2)").unwrap();
    assert_eq!(
        Value::Array(Posts::scan().await.unwrap()),
        serde_json::json!([{"id": 1}, {"id": 2}, {"id": 3}])
    );
    assert!(interrupted().await.is_err());
    assert!(Posts::scan().await.is_err());
}
