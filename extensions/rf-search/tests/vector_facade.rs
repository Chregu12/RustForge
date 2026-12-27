#![cfg(feature = "semantic-orm")]

use rf_orm::DB;
use rf_search::semantic::{SemanticSearchError, VectorQueryExt};
use rf_vector::Vector;
use serde_json::json;

// The DB facade selects a process-wide connection. Serialize both test
// bodies so --include-ignored also tests the intended drivers.
static DATABASE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn vector_predicates_reject_invalid_thresholds_and_non_postgres_drivers() {
    let _database = DATABASE.lock().await;
    DB::connection(":memory:").unwrap();
    let vector = Vector::new(vec![1.0, 0.0]);
    for threshold in [f64::NAN, f64::INFINITY, -0.01, 1.01] {
        assert!(matches!(
            DB::table("docs").where_vector_similar_to("embedding", &vector, threshold),
            Err(SemanticSearchError::InvalidQuery(
                "minimum similarity must be between 0 and 1"
            ))
        ));
    }
    assert!(DB::table("docs")
        .where_vector_distance_less_than("embedding", &vector, f64::NAN)
        .is_err());
    assert!(DB::table("docs")
        .order_by_vector_distance("embedding", &vector)
        .is_err());
}

#[tokio::test]
#[ignore = "requires RF_SEARCH_TEST_POSTGRES_URL on loopback with pgvector installed"]
async fn postgres_vector_facade_binds_scope_distance_and_order_across_pages() {
    let _database = DATABASE.lock().await;
    let url = std::env::var("RF_SEARCH_TEST_POSTGRES_URL").expect("missing pgvector URL");
    let parsed = reqwest::Url::parse(&url).unwrap();
    assert!(matches!(parsed.scheme(), "postgres" | "postgresql"));
    assert_eq!(parsed.host_str(), Some("127.0.0.1"));
    DB::connection(&url).unwrap();
    DB::transaction(|| async {
        DB::statement(
            r#"CREATE TEMP TABLE rf_vector_docs (
                id BIGINT PRIMARY KEY, tenant TEXT NOT NULL, "Vector" vector(2)
            ) ON COMMIT DROP"#,
        )?;
        let scope = "laboratory's private collection";
        for (id, tenant, vector) in [
            (1, scope, Some("[1,0]")),
            (2, scope, Some("[1,1]")),
            (3, scope, Some("[2,0]")),
            (4, scope, Some("[0,1]")),
            (5, scope, None),
            (6, scope, Some("[0,0]")),
            (7, "another tenant", Some("[1,0]")),
            (8, scope, Some("[-1,0]")),
        ] {
            DB::update(
                "INSERT INTO rf_vector_docs VALUES (?, ?, ?::text::vector)",
                &[json!(id), json!(tenant), json!(vector)],
            )?;
        }
        tokio::task::yield_now().await;
        let query = || DB::table("rf_vector_docs").where_eq("tenant", scope);
        let vector = Vector::new(vec![1.0, 0.0]);
        let ranked = query()
            .select(&["id"])
            .select_vector_distance("Vector", &vector, "Distance")
            .unwrap()
            .where_vector_similar_to("Vector", &vector, 0.5)
            .unwrap()
            .order_by_asc("id");
        let (sql, bindings) = ranked.build_sql();
        assert!(!sql.contains(scope));
        assert!(!sql.contains("[1,0]"));
        assert_eq!(
            json!(bindings),
            json!(["[1,0]", scope, "[1,0]", 0.5, "[1,0]"])
        );
        let first = ranked.clone().paginate(2, 1).await?;
        assert_eq!(first.total, 3);
        assert_eq!(
            first.data,
            [
                json!({"id": 1, "Distance": 0.0}),
                json!({"id": 3, "Distance": 0.0}),
            ]
        );
        let second = ranked.paginate(2, 2).await?;
        assert_eq!(second.total, 3);
        assert_eq!(second.data.len(), 1);
        assert_eq!(second.data[0]["id"], 2);
        let distance = second.data[0]["Distance"].as_f64().unwrap();
        assert!((distance - (1.0 - 0.5_f64.sqrt())).abs() < 1.0e-6);

        let exact = query()
            .where_vector_similar_to_unordered("Vector", &vector, 1.0)
            .unwrap()
            .order_by_desc("id")
            .get()
            .await?;
        assert_eq!(exact.len(), 2);
        assert_eq!(exact[0]["id"], 3);
        assert_eq!(exact[0]["Vector"], json!([2.0, 0.0]));
        assert_eq!(exact[1]["id"], 1);
        assert_eq!(
            query().where_eq("id", 5).first().await?.unwrap()["Vector"],
            json!(null)
        );
        let limited = query()
            .select(&["id"])
            .where_vector_distance_less_than("Vector", &vector, 1.0)
            .unwrap()
            .order_by_vector_distance("Vector", &vector)
            .unwrap()
            .order_by_asc("id")
            .get()
            .await?;
        assert_eq!(json!(limited), json!([{"id":1},{"id":3},{"id":2}]));
        assert!(query()
            .select_vector_distance("Vector", &vector, "bad alias")
            .is_err());
        assert!(query()
            .order_by_vector_distance("Vector + amount", &vector)
            .is_err());
        for invalid in [vec![], vec![0.0, 0.0], vec![1.0, f32::NAN]] {
            assert!(query()
                .order_by_vector_distance("Vector", &Vector::new(invalid))
                .is_err());
        }
        Ok(())
    })
    .await
    .unwrap();
}
