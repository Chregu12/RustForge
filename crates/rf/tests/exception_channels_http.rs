use axum::{extract::Path, http::StatusCode, response::IntoResponse, routing::get, Router};
use rf::{
    prelude::AppError, services::logging::LogRecord, Application, Context, Exceptions, Log,
    LogChannels, Severity,
};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;

async fn checkout(Path(shop): Path<String>) -> Result<(), AppError> {
    assert!(Context::all().is_empty());
    Context::add("shop", &shop).unwrap();
    Context::add_hidden("local", "private-data").unwrap();
    Context::add("credentials", "private-data").unwrap();
    tokio::task::yield_now().await;
    Log::field("details", json!({"nested": [{"api_key": "private-data"}]}))
        .info("entry")
        .unwrap();
    match shop.as_str() {
        "sold" => Err(AppError::Conflict {
            message: "sold".into(),
        }),
        "paused" => Err(AppError::ServiceUnavailable {
            service: "private-data".into(),
        }),
        "panic" => panic!("fixture panic"),
        _ => Err(AppError::from("private-data")),
    }
}

#[tokio::test]
async fn request_local_channels_and_callback_order_cover_errors_and_panics() {
    let records = Arc::new(Mutex::new(Vec::<LogRecord>::new()));
    let alerts = Arc::new(Mutex::new(Vec::<LogRecord>::new()));
    let log = records.clone();
    let alert = alerts.clone();
    let channels = LogChannels::new()
        .channel("requests", Severity::Debug, move |event| {
            log.lock().unwrap().push(event.clone());
            Ok(())
        })
        .unwrap()
        .channel("alerts", Severity::Error, move |event| {
            alert.lock().unwrap().push(event.clone());
            Ok(())
        })
        .unwrap()
        .default_stack(&["requests", "alerts", "requests"])
        .unwrap();
    let exceptions = Exceptions::new()
        .dont_report(409)
        .report(|error, request| {
            assert_eq!(request.path(), "/checkout/{shop}");
            assert_eq!(request.method(), "GET");
            Log::field("status", error.status_code())
                .error("failed")
                .unwrap();
        })
        .render(|error, _| match error {
            AppError::Conflict { .. } => {
                Some((StatusCode::CONFLICT, "unavailable").into_response())
            }
            _ => None,
        })
        .respond(|mut response, _| {
            response
                .headers_mut()
                .insert("x-rendered", "true".parse().unwrap());
            response
        });
    let app = Application::from_router(Router::new().route("/checkout/{shop}", get(checkout)))
        .with_exceptions(exceptions)
        .with_log_channels(channels)
        .into_router();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = rf_tls::http_client_builder()
        .unwrap()
        .timeout(Duration::from_secs(20))
        .no_proxy()
        .build()
        .unwrap();
    let call = |shop| {
        client
            .get(format!("http://{address}/checkout/{shop}?key=private-data"))
            .header("x-trace-id", "private-data")
            .send()
    };
    let (first, second, third, fourth) =
        tokio::join!(call("normal"), call("sold"), call("paused"), call("panic"));
    for (result, shop, status) in [
        (first, "normal", 500),
        (second, "sold", 409),
        (third, "paused", 503),
        (fourth, "panic", 500),
    ] {
        let response = result.unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["x-rendered"], "true");
        let trace = response.headers()["x-trace-id"]
            .to_str()
            .unwrap()
            .to_owned();
        assert_ne!(trace, "private-data");
        let body = response.text().await.unwrap();
        assert!(!body.contains("private-data"));
        if status == 409 {
            assert_eq!(body, "unavailable");
        } else {
            let problem: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(problem["instance"], "/checkout/{shop}");
            assert_eq!(problem["trace_id"], trace);
            assert!(problem.get("backtrace").is_none());
        }
        let records = records.lock().unwrap();
        let events: Vec<_> = records
            .iter()
            .filter(|event| event.trace_id.unwrap().to_string() == trace)
            .collect();
        assert_eq!(events.len(), if status == 409 { 1 } else { 2 });
        for event in events {
            assert_eq!(event.context["shop"], shop);
            assert!(!serde_json::to_string(event)
                .unwrap()
                .contains("private-data"));
        }
    }
    assert_eq!(alerts.lock().unwrap().len(), 3);
    assert!(Context::all().is_empty());
    assert!(Log::channel("requests").info("outside").is_err());
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn channel_failure_still_delivers_and_scopes_do_not_escape() {
    let events = Arc::new(Mutex::new(Vec::<LogRecord>::new()));
    let collect = events.clone();
    let channels = LogChannels::new()
        .channel("broken", Severity::Info, |_| {
            Err(std::io::Error::other("unavailable"))
        })
        .unwrap()
        .channel("healthy", Severity::Info, move |record| {
            collect.lock().unwrap().push(record.clone());
            Ok(())
        })
        .unwrap();
    channels
        .scope(Context::scope(async {
            Context::add("phase", "outer").unwrap();
            Context::isolate(async {
                Context::add("phase", "inner").unwrap();
                assert!(Log::stack(&["broken", "healthy"])
                    .warning("partial failure")
                    .is_err());
            })
            .await;
            assert_eq!(Context::get("phase"), Some(json!("outer")));
            Log::channel("healthy").info("continued").unwrap();
            assert!(Log::stack(&["healthy", "missing"]).info("invalid").is_err());
        }))
        .await;
    assert!(Context::all().is_empty());
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].context["phase"], "inner");
    assert_eq!(events[1].context["phase"], "outer");
}
