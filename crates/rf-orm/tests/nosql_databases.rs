#[cfg(feature = "mongodb")]
#[tokio::test]
#[ignore = "requires a disposable MongoDB server in RF_ORM_TEST_MONGODB_URL"]
async fn mongo_models_round_trip_on_live_database() {
    use rf_orm::mongo::{
        bson::{doc, oid::ObjectId, Bson},
        MongoDatabase, MongoModel,
    };
    use serde::{Deserialize, Serialize};
    use std::num::NonZeroU32;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct Book {
        #[serde(rename = "_id")]
        id: ObjectId,
        title: String,
        tenant: i32,
        rank: i32,
    }

    impl MongoModel for Book {
        const COLLECTION: &'static str = "books";
        type Id = ObjectId;
    }

    let uri = std::env::var("RF_ORM_TEST_MONGODB_URL").expect("set RF_ORM_TEST_MONGODB_URL");
    let fixture = format!("rustforge_test_{}", ObjectId::new().to_hex());
    let db = MongoDatabase::connect(&uri, &fixture).await.unwrap();
    let books = db.collection::<Book>();
    let make_book = |title: &str, tenant, rank| Book {
        id: ObjectId::new(),
        title: title.into(),
        tenant,
        rank,
    };
    let first = make_book("Oxford", 1, 30);
    let second = make_book("Zürich", 1, 40);
    let absent = make_book("Prague", 2, 90);
    assert_eq!(
        books.create(&first).await.unwrap().inserted_id,
        Bson::ObjectId(first.id)
    );
    assert_eq!(
        books
            .create_many([&second, &absent])
            .await
            .unwrap()
            .inserted_ids
            .len(),
        2
    );
    assert_eq!(books.find(first.id).await.unwrap(), Some(first.clone()));
    let page = || {
        books
            .query(doc! { "tenant": 1 })
            .sort(doc! { "rank": -1, "_id": 1 })
    };
    assert_eq!(page().count().await.unwrap(), 2);
    assert_eq!(
        page()
            .skip(1)
            .limit(NonZeroU32::MIN)
            .get()
            .await
            .unwrap()
            .as_slice(),
        std::slice::from_ref(&first)
    );
    assert_eq!(page().first().await.unwrap(), Some(second.clone()));
    assert_eq!(
        books
            .update(first.id, doc! { "$inc": { "rank": 20 } })
            .await
            .unwrap()
            .modified_count,
        1
    );
    let updated = books.find(first.id).await.unwrap().unwrap();
    assert_eq!(updated.rank, 50);
    let replacement = Book {
        title: "Revised".into(),
        ..updated
    };
    assert_eq!(
        books
            .replace(first.id, &replacement)
            .await
            .unwrap()
            .matched_count,
        1
    );
    let reopened = MongoDatabase::connect(&uri, &fixture).await.unwrap();
    assert_eq!(
        reopened.collection::<Book>().find(first.id).await.unwrap(),
        Some(replacement)
    );
    assert_eq!(books.delete(first.id).await.unwrap().deleted_count, 1);
    assert!(books.find(first.id).await.unwrap().is_none());
    assert_eq!(page().count().await.unwrap(), 1);
    db.database().drop().await.unwrap();
}

#[cfg(feature = "redis")]
#[tokio::test]
#[ignore = "requires a disposable Redis server in REDIS_URL"]
async fn redis_commands_transactions_and_database_selection_on_live_server() {
    use rf_orm::redis_db::{cmd, pipe, RedisDatabase};
    use std::time::{SystemTime, UNIX_EPOCH};

    let url = std::env::var("REDIS_URL").expect("set REDIS_URL");
    let mut connection = redis::IntoConnectionInfo::into_connection_info(url).unwrap();
    connection.redis.db = 0;
    let first = RedisDatabase::connect(connection.clone()).await.unwrap();
    connection.redis.db = 1;
    let second = RedisDatabase::connect(connection).await.unwrap();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let key = format!("rustforge:test:{}:{stamp}", std::process::id());
    let members = format!("{key}:members");
    let value: Option<u64> = first.command(cmd("GET").arg(&key)).await.unwrap();
    assert_eq!(value, None);

    let mut transaction = pipe();
    transaction
        .cmd("SET")
        .arg(&key)
        .arg(5)
        .ignore()
        .cmd("INCRBY")
        .arg(&key)
        .arg(2)
        .cmd("SADD")
        .arg(&members)
        .arg("zürich")
        .cmd("EXPIRE")
        .arg(&key)
        .arg(30)
        .ignore()
        .cmd("EXPIRE")
        .arg(&members)
        .arg(30)
        .ignore();
    let results: (u64, u64) = first.transaction(transaction).await.unwrap();
    assert_eq!(results, (7, 1));
    let concurrent_first = first.clone();
    let mut get = cmd("GET");
    get.arg(&key);
    let mut member = cmd("SISMEMBER");
    member.arg(&members).arg("zürich");
    let (first_value, second_value, contains) = tokio::join!(
        first.command::<Option<u64>>(&get),
        second.command::<Option<u64>>(&get),
        concurrent_first.command::<bool>(&member)
    );
    assert_eq!(first_value.unwrap(), Some(7));
    assert_eq!(second_value.unwrap(), None);
    assert!(contains.unwrap());
    let removed: u64 = first
        .command(cmd("DEL").arg(&key).arg(&members))
        .await
        .unwrap();
    assert_eq!(removed, 2);
}

#[cfg(feature = "mongodb")]
#[tokio::test]
async fn mongo_rejects_remote_plaintext_at_configuration_boundary() {
    use rf_orm::mongo::Client;

    for url in [
        "mongodb://192.0.2.1/?tls=false",
        "mongodb://127.0.0.1,127.0.0.2/?tls=false",
    ] {
        let error = Client::with_uri_str(url)
            .await
            .expect_err("a remote or multi-seed plaintext endpoint was accepted");
        assert!(error
            .to_string()
            .contains("one loopback seed or Unix socket"));
    }
}

#[cfg(feature = "mongodb")]
#[tokio::test]
#[ignore = "requires disposable MongoDB TLS peers in RF_MONGO_TLS_* test variables"]
async fn mongo_requires_verified_pure_ml_kem() {
    use rf_orm::mongo::MongoDatabase;

    let endpoint = |name| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
    MongoDatabase::connect(&endpoint("RF_MONGO_TLS_PURE"), "admin")
        .await
        .expect("the trusted pure ML-KEM endpoint must serve authenticated TLS records");
    for name in [
        "RF_MONGO_TLS_CLASSICAL",
        "RF_MONGO_TLS_HYBRID",
        "RF_MONGO_TLS_UNTRUSTED",
        "RF_MONGO_TLS_PLAINTEXT",
    ] {
        assert!(
            MongoDatabase::connect(&endpoint(name), "admin")
                .await
                .is_err(),
            "{name} unexpectedly connected"
        );
    }
    let local = endpoint("RF_MONGO_TLS_PLAINTEXT");
    MongoDatabase::connect(&format!("{local}&tls=false"), "admin")
        .await
        .expect("explicit plaintext remains available for that single loopback fixture");
    let pure = endpoint("RF_MONGO_TLS_PURE");
    assert!(
        MongoDatabase::connect(&format!("{pure}&tlsAllowInvalidCertificates=true"), "admin")
            .await
            .is_err()
    );
}

#[cfg(feature = "redis")]
#[tokio::test]
async fn redis_rejects_remote_plaintext_and_insecure_tls_before_network_access() {
    use rf_orm::redis_db::RedisDatabase;

    for url in ["redis://192.0.2.1/", "rediss://127.0.0.1/#insecure"] {
        let error = match RedisDatabase::connect(url).await {
            Ok(_) => panic!("insecure Redis endpoint was accepted"),
            Err(error) => error,
        };
        assert!(error
            .to_string()
            .contains("require verified pure ML-KEM TLS"));
    }
}
