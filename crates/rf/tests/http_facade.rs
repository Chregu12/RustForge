#![cfg(feature = "http-client")]

use rf::{
    http_client::{
        send_batch,
        testing::{FakeResponse, HttpFake},
        ClientError, Method, StatusCode,
    },
    prelude::Http,
};
use std::{num::NonZeroUsize, sync::Arc};
use tokio::sync::Barrier;

const URL: &str = "https://inventory.example.test/stock";

async fn request(label: &'static str, gate: Arc<Barrier>) {
    Http::with_fake(|fake| async move {
        fake.respond(Method::GET, URL, FakeResponse::new(StatusCode::OK, label));
        gate.wait().await;
        tokio::task::yield_now().await;
        let batch = vec![rf::Http::get(URL), rf::facades::Http::get(URL)];
        let results = send_batch(batch, NonZeroUsize::new(2).unwrap()).await;
        for result in results {
            assert_eq!(result.unwrap().text().await.unwrap(), label);
        }
        fake.assert_sent_count(2);
        fake.assert_sent(|request| {
            request.method() == Method::GET && request.url().as_str() == URL
        });
    })
    .await;
}

#[tokio::test]
async fn fake_clients_are_task_local_and_follow_batch_builders() {
    let gate = Arc::new(Barrier::new(2));
    tokio::join!(request("alpha", gate.clone()), request("beta", gate));
}

#[tokio::test]
async fn nested_fakes_cancellation_and_unmatched_requests_cannot_escape() {
    let outer = HttpFake::new();
    outer.respond(Method::GET, URL, FakeResponse::new(StatusCode::OK, "outer"));
    let client = Http::builder()
        .fake(outer.clone())
        .default_header("x-tenant", "outside")
        .build()
        .unwrap();
    Http::with_client(client, async {
        let builder = Http::with_fake(|fake| {
            // The override must already be installed during construction.
            fake.respond(Method::GET, URL, FakeResponse::new(StatusCode::OK, "inner"));
            let builder = Http::get(URL);
            async move {
                let error = Http::delete(URL).send().await.unwrap_err();
                assert!(matches!(
                    error.downcast_ref::<ClientError>(),
                    Some(ClientError::StrayRequest)
                ));
                builder
            }
        })
        .await;
        assert_eq!(builder.send().await.unwrap().text().await.unwrap(), "inner");
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::select! {
            _ = Http::with_fake(|_|async move{
                tx.send(()).unwrap();
                std::future::pending::<()>().await;
            }) => unreachable!(),
            _ = rx => {}
        }
        outer.assert_nothing_sent();
        assert_eq!(
            Http::get(URL).send().await.unwrap().text().await.unwrap(),
            "outer"
        );
        outer.assert_sent_count(1);
        outer.assert_sent(|r| r.headers()["x-tenant"] == "outside");
    })
    .await;
}

#[tokio::test]
async fn facade_posts_json_over_tcp_and_preserves_failure_status() {
    use axum::{routing::post, Json, Router};
    use serde_json::{json, Value};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/checkout", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = Router::new().route(
            "/checkout",
            post(|Json(body): Json<Value>| async move {
                (
                    StatusCode::CONFLICT,
                    Json(json!({"product":body["product"],"remaining":0})),
                )
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });
    Http::with_client(
        Http::builder().no_proxy().timeout(5).build().unwrap(),
        async {
            let response = Http::post(url)
                .json(&json!({"product":"Zürich"}))
                .unwrap()
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                response.json::<Value>().await.unwrap(),
                json!({"product":"Zürich","remaining":0})
            );
        },
    )
    .await;
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}
