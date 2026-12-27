use super::*;

#[test]
fn normalized_receipt_time_matches_existing_fractional_timestamp_bytes() {
    let value = OffsetDateTime::parse(
        "2026-12-27T18:30:00.1234+01:00",
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let change = SubscriptionChange {
        id: "subscription".into(),
        customer_id: "customer".into(),
        status: PaddleStatus::Active,
        current_period_ends_at: Some(receipt_utc(value).unwrap()),
        scheduled_cancellation_at: None,
    };
    let json = serde_json::to_value(change).unwrap();
    assert_eq!(
        json["current_period_ends_at"],
        "2026-12-27T17:30:00.123400Z"
    );
    assert!(json["scheduled_cancellation_at"].is_null());
}
use crate::paddle::models::{receipt, transaction};
use axum::Router;
use sea_orm::{
    ColumnTrait, ConnectOptions, Database, DatabaseConnection, EntityTrait, PaginatorTrait,
    QueryFilter,
};
use serde_json::json;
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

const SECRET: &str = "pdl_ntfset_test_destination_only";
const OTHER_SECRET: &str = "pdl_ntfset_second_test_destination";

fn id(prefix: &str, number: u64) -> String {
    format!("{prefix}_{number:026}")
}

struct Fixture {
    addr: SocketAddr,
    database: DatabaseConnection,
    billing: PaddleBilling,
    secondary: PaddleBilling,
    server: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new() -> Self {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1).sqlx_logging(false);
        let database = Database::connect(options).await.unwrap();
        Self::with_database(database).await
    }

    async fn with_database(database: DatabaseConnection) -> Self {
        Self::with_merchant(database, "test-merchant").await
    }

    async fn with_merchant(database: DatabaseConnection, merchant: &str) -> Self {
        let billing = PaddleBilling::new(database.clone(), merchant).unwrap();
        let secondary = PaddleBilling::new(database.clone(), "other-merchant").unwrap();
        billing.create_tables().await.unwrap();
        billing.create_tables().await.unwrap();
        let app = Router::new()
            .route("/paddle", billing.webhook(SECRET).unwrap())
            .route("/secondary", secondary.webhook(OTHER_SECRET).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            addr,
            database,
            billing,
            secondary,
            server,
        }
    }

    async fn post(&self, path: &str, body: &[u8], signatures: &[String]) -> u16 {
        tokio::time::timeout(Duration::from_secs(8), async {
            let mut socket = TcpStream::connect(self.addr).await.unwrap();
            let headers: String = signatures.iter()
                .map(|value| format!("Paddle-Signature: {value}\r\n")).collect();
            let request = format!(
                "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n",
                self.addr, body.len(),
            );
            socket.write_all(request.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).await.unwrap();
            assert!(!response.contains(SECRET));
            response.lines().next().unwrap().split_ascii_whitespace().nth(1).unwrap().parse().unwrap()
        }).await.expect("Paddle fixture completed")
    }

    async fn send(&self, event: &Value) -> u16 {
        self.send_for("/paddle", SECRET, event).await
    }

    async fn send_for(&self, path: &str, secret: &str, event: &Value) -> u16 {
        let bytes = serde_json::to_vec(event).unwrap();
        self.post(
            path,
            &bytes,
            &[signed(
                &bytes,
                secret,
                OffsetDateTime::now_utc().unix_timestamp(),
            )],
        )
        .await
    }

    async fn receipts(&self, namespace: &str) -> u64 {
        receipt::Entity::find()
            .filter(receipt::Column::Merchant.eq(namespace))
            .count(&self.database)
            .await
            .unwrap()
    }
}

fn signed(body: &[u8], secret: &str, timestamp: i64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{timestamp}:").as_bytes());
    mac.update(body);
    format!(
        "ts={timestamp};h1={}",
        hex::encode(mac.finalize().into_bytes())
    )
}

fn transaction_event(
    event: u64,
    transaction: u64,
    customer: u64,
    subscription: Option<u64>,
) -> Value {
    json!({
        "event_id": id("evt", event),
        "notification_id": id("ntf", event + 100),
        "event_type": "transaction.completed",
        "occurred_at": "2026-04-12T10:40:00.123456Z",
        "data": {
            "id": id("txn", transaction),
            "customer_id": id("ctm", customer),
            "subscription_id": subscription.map(|number| id("sub", number)),
            "status": "completed",
            "currency_code": "USD",
            "details": {"totals": {"grand_total": "12000", "currency_code": "USD"}},
            "custom_data": {"billable_type": "foreign", "billable_id": 999},
        },
    })
}

fn subscription_event(event: u64, customer: u64, when: &str, status: &str) -> Value {
    json!({
        "event_id": id("evt", event),
        "notification_id": id("ntf", event + 200),
        "event_type": "subscription.updated",
        "occurred_at": when,
        "data": {
            "id": id("sub", 1), "customer_id": id("ctm", customer),
            "status": status, "current_billing_period": {"ends_at": "2026-05-12T00:00:00Z"},
            "scheduled_change": null, "custom_data": {"billable_id": 999},
        },
    })
}

#[tokio::test]
async fn sqlite_paddle_books_once_and_retries_after_customer_link() {
    let fixture = Fixture::new().await;
    let event = transaction_event(21, 1, 1, Some(1));
    assert_eq!(fixture.send(&event).await, 503);
    assert_eq!(fixture.receipts("test-merchant").await, 0);

    fixture
        .billing
        .link_customer(&id("ctm", 1), "workspace", 42)
        .await
        .unwrap();
    assert!(fixture
        .billing
        .link_customer(&id("ctm", 1), "individual", 42)
        .await
        .is_err());

    let mut redelivery = event.clone();
    redelivery["notification_id"] = json!(id("ntf", 202));
    let (first, second) = tokio::join!(fixture.send(&event), fixture.send(&redelivery));
    assert_eq!((first, second), (200, 200));
    assert_eq!(fixture.receipts("test-merchant").await, 1);
    assert_eq!(
        transaction::Entity::find()
            .count(&fixture.database)
            .await
            .unwrap(),
        1
    );

    let booked = fixture
        .billing
        .transaction_for("workspace", 42, &id("txn", 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(booked.grand_total_minor, 12_000);
    assert_eq!(booked.currency, "USD");
    assert_eq!(
        booked.subscription_id.as_deref(),
        Some(id("sub", 1).as_str())
    );
    assert!(fixture
        .billing
        .transaction_for("individual", 42, &id("txn", 1))
        .await
        .unwrap()
        .is_none());
    assert!(fixture
        .billing
        .transaction_for("foreign", 999, &id("txn", 1))
        .await
        .unwrap()
        .is_none());

    let pending = fixture
        .billing
        .subscription_for("workspace", 42, &id("sub", 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.status, None);

    let duplicate_object = transaction_event(22, 1, 1, Some(1));
    assert_eq!(fixture.send(&duplicate_object).await, 200);
    let mut conflicting_object = transaction_event(23, 1, 1, Some(1));
    conflicting_object["data"]["details"]["totals"]["grand_total"] = json!("1");
    assert_eq!(fixture.send(&conflicting_object).await, 400);
    assert_eq!(fixture.receipts("test-merchant").await, 2);

    let conflicting_event = transaction_event(21, 10, 1, Some(1));
    assert_eq!(fixture.send(&conflicting_event).await, 400);
    assert!(fixture
        .billing
        .transaction_for("workspace", 42, &id("txn", 10))
        .await
        .unwrap()
        .is_none());

    let mut conflicting_identical_id = event.clone();
    conflicting_identical_id["data"]["details"]["totals"]["grand_total"] = json!("999");
    assert_eq!(fixture.send(&conflicting_identical_id).await, 400);
    assert_eq!(fixture.receipts("test-merchant").await, 2);

    fixture
        .secondary
        .link_customer(&id("ctm", 1), "workspace", 55)
        .await
        .unwrap();
    assert_eq!(fixture.send_for("/secondary", SECRET, &event).await, 400);
    assert_eq!(
        fixture.send_for("/secondary", OTHER_SECRET, &event).await,
        200
    );
    assert_eq!(fixture.receipts("other-merchant").await, 1);
    assert!(fixture
        .secondary
        .transaction_for("workspace", 42, &id("txn", 1))
        .await
        .unwrap()
        .is_none());
    assert!(fixture
        .secondary
        .transaction_for("workspace", 55, &id("txn", 1))
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn sqlite_paddle_orders_snapshots_and_refuses_foreign_subscription_links() {
    let fixture = Fixture::new().await;
    fixture
        .billing
        .link_customer(&id("ctm", 1), "workspace", 42)
        .await
        .unwrap();
    fixture
        .billing
        .link_customer(&id("ctm", 2), "individual", 42)
        .await
        .unwrap();
    fixture
        .billing
        .link_subscription(&id("sub", 1), &id("ctm", 1))
        .await
        .unwrap();
    assert!(fixture
        .billing
        .link_subscription(&id("sub", 1), &id("ctm", 2))
        .await
        .is_err());

    let mut newer = subscription_event(31, 1, "2026-04-12T10:00:00.000002Z", "paused");
    newer["data"]["current_billing_period"] = Value::Null;
    assert_eq!(fixture.send(&newer).await, 200);
    let older = subscription_event(32, 1, "2026-04-12T10:00:00.000001Z", "active");
    assert_eq!(fixture.send(&older).await, 200);
    let paused = fixture
        .billing
        .subscription_for("workspace", 42, &id("sub", 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paused.status, Some(PaddleStatus::Paused));
    assert_eq!(paused.current_period_ends_at, None);

    let mut resume = subscription_event(33, 1, "2026-04-12T12:00:00Z", "active");
    resume["data"]["scheduled_change"] =
        json!({"action":"cancel","effective_at":"2026-05-12T00:00:00Z"});
    assert_eq!(fixture.send(&resume).await, 200);
    let active = fixture
        .billing
        .subscription_for("workspace", 42, &id("sub", 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.status, Some(PaddleStatus::Active));
    assert_eq!(
        active.scheduled_cancellation_at,
        active.current_period_ends_at
    );

    let foreign = subscription_event(34, 2, "2026-04-13T10:00:00Z", "active");
    assert_eq!(fixture.send(&foreign).await, 400);
    let foreign_payment = transaction_event(35, 1, 2, Some(1));
    assert_eq!(fixture.send(&foreign_payment).await, 400);
    assert_eq!(fixture.receipts("test-merchant").await, 3);
    assert!(fixture
        .billing
        .subscription_for("individual", 42, &id("sub", 1))
        .await
        .unwrap()
        .is_none());

    let mut canceled = subscription_event(36, 1, "2026-04-12T12:00:00Z", "canceled");
    canceled["event_type"] = json!("subscription.canceled");
    let mut inconsistent = canceled.clone();
    inconsistent["data"]["status"] = json!("active");
    assert_eq!(fixture.send(&inconsistent).await, 400);
    assert_eq!(fixture.send(&canceled).await, 200);
    assert_eq!(
        fixture
            .send(&subscription_event(37, 1, "2026-04-13T10:10:00Z", "active"))
            .await,
        200
    );
    let canceled = fixture
        .billing
        .subscription_for("workspace", 42, &id("sub", 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(canceled.status, Some(PaddleStatus::Canceled));
}

#[tokio::test]
async fn sqlite_paddle_rejects_missing_duplicate_stale_and_tampered_signatures() {
    let fixture = Fixture::new().await;
    fixture
        .billing
        .link_customer(&id("ctm", 1), "workspace", 42)
        .await
        .unwrap();
    let event = transaction_event(51, 1, 1, None);
    let bytes = serde_json::to_vec(&event).unwrap();
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let valid = signed(&bytes, SECRET, now);

    let mut tampered = bytes.clone();
    tampered.push(b' ');
    for (body, headers) in [
        (bytes.as_slice(), vec![]),
        (bytes.as_slice(), vec![valid.clone(), valid.clone()]),
        (bytes.as_slice(), vec![signed(&bytes, OTHER_SECRET, now)]),
        (bytes.as_slice(), vec![signed(&bytes, SECRET, now - 90)]),
        (bytes.as_slice(), vec![signed(&bytes, SECRET, now + 90)]),
        (bytes.as_slice(), vec![format!("{valid};ts={now}")]),
        (tampered.as_slice(), vec![valid]),
    ] {
        assert_eq!(fixture.post("/paddle", body, &headers).await, 400);
    }
    assert_eq!(fixture.receipts("test-merchant").await, 0);

    let bad_signed_payload = b"not-json";
    assert_eq!(
        fixture
            .post(
                "/paddle",
                bad_signed_payload,
                &[signed(
                    bad_signed_payload,
                    SECRET,
                    OffsetDateTime::now_utc().unix_timestamp()
                )]
            )
            .await,
        400
    );
    assert_eq!(fixture.receipts("test-merchant").await, 0);

    let mut unknown = event.clone();
    unknown["event_type"] = json!("transaction.paid");
    assert_eq!(fixture.send(&unknown).await, 200);
    assert_eq!(fixture.receipts("test-merchant").await, 0);

    let refreshed = signed(&bytes, SECRET, OffsetDateTime::now_utc().unix_timestamp());
    let rotated_header = format!("{refreshed};h1={}", "00".repeat(32));
    assert_eq!(
        fixture.post("/paddle", &bytes, &[rotated_header]).await,
        200
    );
    assert_eq!(fixture.receipts("test-merchant").await, 1);
}

mod postgres {
    use super::*;
    use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait};

    async fn wait_for_lock_waiters(admin: &DatabaseConnection, application: &str, expected: i64) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let waiting = admin
                    .query_one_raw(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "SELECT COUNT(*) AS waiting FROM pg_stat_activity
                         WHERE datname = current_database() AND application_name = $1
                           AND wait_event_type = 'Lock'",
                        [application.into()],
                    ))
                    .await
                    .unwrap()
                    .unwrap()
                    .try_get::<i64>("", "waiting")
                    .unwrap();
                if waiting == expected {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both webhook transactions reach real PostgreSQL lock waits");
    }

    #[tokio::test]
    #[ignore = "requires RF_CASHIER_TEST_POSTGRES_URL with a loopback PostgreSQL database"]
    async fn postgres_paddle_serializes_duplicate_deliveries_and_out_of_order_snapshots() {
        let url = std::env::var("RF_CASHIER_TEST_POSTGRES_URL").unwrap();
        let authority = url.split_once("://").unwrap().1.split('/').next().unwrap();
        assert!(authority
            .rsplit('@')
            .next()
            .unwrap()
            .starts_with("127.0.0.1:"));
        let admin = Database::connect(&url).await.unwrap();
        let schema = format!("rf_paddle_{}", uuid::Uuid::new_v4().simple());
        admin
            .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap();
        let mut options = ConnectOptions::new(&url);
        options
            .set_schema_search_path(schema.clone())
            .set_application_name(schema.clone())
            .max_connections(4)
            .sqlx_logging(false);
        let fixture = Fixture::with_database(Database::connect(options).await.unwrap()).await;
        fixture
            .billing
            .link_customer(&id("ctm", 1), "workspace", 42)
            .await
            .unwrap();

        // Pause the first delivery at its insert into the ledger after it has
        // acquired the unique receipt. The duplicate must wait for that receipt.
        let ledger_blocker = fixture.database.begin().await.unwrap();
        ledger_blocker
            .execute_unprepared("LOCK TABLE cashier_paddle_transactions IN SHARE MODE")
            .await
            .unwrap();
        let payment = transaction_event(71, 1, 1, Some(1));
        let mut redelivery = payment.clone();
        redelivery["notification_id"] = json!(id("ntf", 305));
        let (original, duplicate, ()) = tokio::join!(
            fixture.send(&payment),
            async {
                wait_for_lock_waiters(&admin, &schema, 1).await;
                fixture.send(&redelivery).await
            },
            async {
                wait_for_lock_waiters(&admin, &schema, 2).await;
                ledger_blocker.commit().await.unwrap();
            }
        );
        assert_eq!((original, duplicate), (200, 200));
        assert_eq!(fixture.receipts("test-merchant").await, 1);
        assert_eq!(
            transaction::Entity::find()
                .count(&fixture.database)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            fixture
                .billing
                .transaction_for("workspace", 42, &id("txn", 1))
                .await
                .unwrap()
                .unwrap()
                .grand_total_minor,
            12000,
        );

        // Hold the subscription row so both transactions reach their writes before
        // release. Submit the new snapshot first, then the delayed older snapshot.
        let subscription_blocker = fixture.database.begin().await.unwrap();
        subscription_blocker
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT subscription_id FROM cashier_paddle_subscriptions
             WHERE merchant = $1 AND subscription_id = $2 FOR UPDATE",
                ["test-merchant".into(), id("sub", 1).into()],
            ))
            .await
            .unwrap()
            .expect("the completed transaction reserved the subscription");
        let newer = subscription_event(72, 1, "2026-04-12T12:00:00.000002Z", "paused");
        let older = subscription_event(73, 1, "2026-04-12T12:00:00.000001Z", "active");
        let (new_status, old_status, ()) = tokio::join!(
            fixture.send(&newer),
            async {
                wait_for_lock_waiters(&admin, &schema, 1).await;
                fixture.send(&older).await
            },
            async {
                wait_for_lock_waiters(&admin, &schema, 2).await;
                subscription_blocker.commit().await.unwrap();
            }
        );
        assert_eq!((new_status, old_status), (200, 200));
        assert_eq!(fixture.receipts("test-merchant").await, 3);
        let stored = fixture
            .billing
            .subscription_for("workspace", 42, &id("sub", 1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, Some(PaddleStatus::Paused));
        assert_eq!(
            stored.occurred_at,
            Some(
                OffsetDateTime::parse(
                    "2026-04-12T12:00:00.000002Z",
                    &time::format_description::well_known::Rfc3339,
                )
                .unwrap()
            )
        );
        assert!(fixture
            .billing
            .subscription_for("user", 42, &id("sub", 1))
            .await
            .unwrap()
            .is_none());

        exercise_paddle_checkout(
            Fixture::with_merchant(fixture.database.clone(), "checkout-merchant").await,
            "checkout-merchant",
        )
        .await;
        drop(fixture);
        admin
            .execute_unprepared(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
    }
}

struct Workspace(i64);

#[async_trait::async_trait]
impl crate::Billable for Workspace {
    fn billable_id(&self) -> i64 {
        self.0
    }
    fn billable_type(&self) -> &'static str {
        "workspace"
    }
    fn billable_email(&self) -> &str {
        "local@example.test"
    }
    fn stripe_id(&self) -> Option<&str> {
        None
    }
    async fn set_stripe_id(&mut self, _: &str) -> CashierResult<()> {
        Ok(())
    }
    fn pm_type(&self) -> Option<&str> {
        None
    }
    fn pm_last_four(&self) -> Option<&str> {
        None
    }
    fn trial_ends_at(&self) -> Option<OffsetDateTime> {
        None
    }
}

#[tokio::test]
async fn paddle_checkout_cancellation_and_replay_over_http() {
    exercise_paddle_checkout(Fixture::new().await, "test-merchant").await;
}

async fn exercise_paddle_checkout(fixture: Fixture, merchant: &str) {
    use crate::paddle::{PaddleApi, PaddleCancellation, PaddlePrice};
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let provider = MockServer::start().await;
    let api = PaddleApi::with_endpoint(&provider.uri(), "local_fixture_key").unwrap();
    let customer = id("ctm", 1);
    let transaction = id("txn", 21);
    let subscription = id("sub", 1);
    let price = id("pri", 8);
    let owner = Workspace(42);
    let other = Workspace(43);
    fixture
        .billing
        .link_billable(&customer, &owner)
        .await
        .unwrap();

    Mock::given(method("POST"))
        .and(path("/transactions"))
        .and(header("authorization", "Bearer local_fixture_key"))
        .and(header("paddle-version", "1"))
        .and(body_json(json!({
            "customer_id": customer,
            "collection_mode": "automatic",
            "items": [{"price_id": price, "quantity": 2}],
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "data": {"id": transaction, "customer_id": customer,
                     "checkout": {"url": "https://local.example.test/payment?_ptxn=fixture"}}
        })))
        .expect(1)
        .mount(&provider)
        .await;

    let items = [PaddlePrice {
        price_id: price,
        quantity: 2,
    }];
    assert!(fixture
        .billing
        .checkout(&api, &other, &customer, &items)
        .await
        .is_err());
    let checkout = fixture
        .billing
        .checkout(&api, &owner, &customer, &items)
        .await
        .unwrap();
    assert_eq!(checkout.transaction_id, transaction);
    assert_eq!(
        checkout.url,
        "https://local.example.test/payment?_ptxn=fixture"
    );

    let paid = transaction_event(21, 21, 1, Some(1));
    assert_eq!(fixture.send(&paid).await, 200);
    assert_eq!(fixture.send(&paid).await, 200);
    assert!(fixture
        .billing
        .transaction_for("workspace", 42, &checkout.transaction_id)
        .await
        .unwrap()
        .is_some());
    assert!(fixture
        .billing
        .transaction_for("workspace", 43, &checkout.transaction_id)
        .await
        .unwrap()
        .is_none());
    assert_eq!(fixture.receipts(merchant).await, 1);

    let active = subscription_event(22, 1, "2026-04-12T11:01:00Z", "active");
    assert_eq!(fixture.send(&active).await, 200);
    use crate::paddle::PaddleProration;
    for (verb, url, value) in [
        (
            "POST",
            format!("/customers/{customer}/portal-sessions"),
            json!({"customer_id":customer,"urls":{"general":{"overview":"https://billing.example.test/portal"}}}),
        ),
        (
            "GET",
            format!("/transactions/{transaction}/invoice"),
            json!({"url":"https://billing.example.test/invoice.pdf"}),
        ),
        (
            "POST",
            "/adjustments".into(),
            json!({"id":id("adj",1),"transaction_id":transaction,"status":"pending_approval"}),
        ),
        (
            "PATCH",
            format!("/subscriptions/{subscription}"),
            json!({"id":subscription,"customer_id":customer}),
        ),
    ] {
        let request = Mock::given(method(verb)).and(path(&url));
        let request = if url == "/adjustments" {
            request.and(body_json(
                json!({"action":"refund","type":"full","transaction_id":transaction,
                "reason":"Customer request"}),
            ))
        } else if verb == "PATCH" {
            request.and(body_json(json!({
                "items": items,
                "proration_billing_mode": "prorated_immediately"
            })))
        } else {
            request
        };
        request
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":value})))
            .expect(1)
            .mount(&provider)
            .await;
    }
    assert!(fixture
        .billing
        .portal_url(&api, &other, &customer)
        .await
        .is_err());
    assert_eq!(
        fixture
            .billing
            .portal_url(&api, &owner, &customer)
            .await
            .unwrap(),
        "https://billing.example.test/portal"
    );
    assert!(fixture
        .billing
        .invoice_url(&api, &other, &transaction)
        .await
        .is_err());
    assert_eq!(
        fixture
            .billing
            .invoice_url(&api, &owner, &transaction)
            .await
            .unwrap(),
        "https://billing.example.test/invoice.pdf"
    );
    assert!(fixture
        .billing
        .refund_transaction(&api, &other, &transaction, "Customer request")
        .await
        .is_err());
    assert_eq!(
        fixture
            .billing
            .refund_transaction(&api, &owner, &transaction, "Customer request")
            .await
            .unwrap()
            .status,
        "pending_approval"
    );
    assert!(fixture
        .billing
        .replace_subscription_items(
            &api,
            &other,
            &subscription,
            &items,
            PaddleProration::ProratedImmediately
        )
        .await
        .is_err());
    fixture
        .billing
        .replace_subscription_items(
            &api,
            &owner,
            &subscription,
            &items,
            PaddleProration::ProratedImmediately,
        )
        .await
        .unwrap();

    use crate::paddle::PaddleRefundItem;
    let item = id("txnitm", 9);
    Mock::given(method("POST"))
        .and(path("/adjustments"))
        .and(body_json(
            json!({"action":"refund","type":"partial","transaction_id":transaction,
            "reason":"Partial return","items":[{"item_id":item,"type":"partial","amount":"150"}]}),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"data":{
            "id":id("adj",2),"transaction_id":transaction,"status":"pending_approval",
        }})))
        .expect(1)
        .mount(&provider)
        .await;
    let refund_items = [PaddleRefundItem {
        item_id: item,
        amount_minor: 150,
    }];
    assert!(fixture
        .billing
        .refund_items(&api, &other, &transaction, "Partial return", &refund_items)
        .await
        .is_err());
    assert_eq!(
        fixture
            .billing
            .refund_items(&api, &owner, &transaction, "Partial return", &refund_items)
            .await
            .unwrap()
            .id,
        id("adj", 2)
    );

    let adjustment = id("adj", 1);
    Mock::given(method("GET"))
        .and(path(format!("/adjustments/{adjustment}")))
        .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&provider)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/adjustments/{adjustment}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{
            "id":adjustment, "transaction_id":transaction, "status":"approved",
        }})))
        .expect(1)
        .mount(&provider)
        .await;
    assert!(fixture
        .billing
        .refund_status(&api, &other, &transaction, &adjustment)
        .await
        .is_err());
    assert_eq!(
        fixture
            .billing
            .refund_status(&api, &owner, &transaction, &adjustment)
            .await
            .unwrap()
            .status,
        "approved"
    );

    for (intent, payload) in [
        (PaddleCancellation::NextBillingPeriod, "next_billing_period"),
        (PaddleCancellation::Immediately, "immediately"),
    ] {
        Mock::given(method("POST"))
            .and(path(format!("/subscriptions/{subscription}/cancel")))
            .and(body_json(json!({"effective_from": payload})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": subscription, "customer_id": customer}
            })))
            .expect(1)
            .mount(&provider)
            .await;
        assert!(fixture
            .billing
            .cancel_subscription(&api, &other, &subscription, intent)
            .await
            .is_err());
        fixture
            .billing
            .cancel_subscription(&api, &owner, &subscription, intent)
            .await
            .unwrap();
    }
    assert!(fixture
        .billing
        .remove_scheduled_cancellation(&api, &owner, &subscription)
        .await
        .is_err());
    let mut scheduled = subscription_event(23, 1, "2026-04-12T11:02:00Z", "active");
    scheduled["data"]["scheduled_change"] = json!({"action": "cancel", "effective_at": (time::OffsetDateTime::now_utc() + time::Duration::days(1)).format(&time::format_description::well_known::Rfc3339).unwrap()});
    assert_eq!(fixture.send(&scheduled).await, 200);
    let snapshot = || async {
        fixture
            .billing
            .subscription_for("workspace", 42, &subscription)
            .await
            .unwrap()
            .unwrap()
    };
    assert!(snapshot().await.on_grace_period());

    let request_body = json!({"scheduled_change": null});
    let subscription_path = format!("/subscriptions/{subscription}");
    let failed = Mock::given(method("PATCH"))
        .and(path(&subscription_path))
        .and(body_json(request_body.clone()))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount_as_scoped(&provider)
        .await;
    assert!(fixture
        .billing
        .remove_scheduled_cancellation(&api, &other, &subscription)
        .await
        .is_err());
    assert!(fixture
        .billing
        .remove_scheduled_cancellation(&api, &owner, &subscription)
        .await
        .is_err());
    assert!(snapshot().await.on_grace_period());
    drop(failed);

    Mock::given(method("PATCH"))
        .and(path(&subscription_path))
        .and(body_json(request_body))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"id": subscription, "customer_id": customer, "scheduled_change": null}
        })))
        .expect(1)
        .mount(&provider)
        .await;
    fixture
        .billing
        .remove_scheduled_cancellation(&api, &owner, &subscription)
        .await
        .unwrap();
    assert!(snapshot().await.on_grace_period());
    let resumed = subscription_event(25, 1, "2026-04-12T11:02:30Z", "active");
    assert_eq!(fixture.send(&resumed).await, 200);
    assert!(!snapshot().await.on_grace_period());

    let mut canceled = subscription_event(24, 1, "2026-04-12T11:03:00Z", "canceled");
    canceled["event_type"] = json!("subscription.canceled");
    assert_eq!(fixture.send(&canceled).await, 200);
    assert_eq!(fixture.send(&canceled).await, 200);
    let latest = fixture
        .billing
        .subscription_for("workspace", 42, &subscription)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.status, Some(PaddleStatus::Canceled));
    assert_eq!(fixture.receipts(merchant).await, 5);
}
