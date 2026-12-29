use super::*;
use crate::{Job, Worker};
use aws_sdk_sqs::config::{Credentials, Region};
use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use tokio::{net::TcpListener, sync::mpsc};

#[derive(Serialize, Deserialize)]
struct TestJob;

#[async_trait]
impl Job for TestJob {
    async fn handle(&self) -> QueueResult<()> {
        Err(QueueError::JobFailed("retry me".into()))
    }

    fn job_type(&self) -> &'static str {
        "test_job"
    }
}

fn delivery(job: &JobMetadata, count: u32) -> Value {
    json!({"Messages": [{
        "MessageId":"same-message",
        "ReceiptHandle":format!("handle-{count}"),
        "Body":serde_json::to_string(job).unwrap(),
        "Attributes":{"ApproximateReceiveCount":count.to_string()}
    }]})
}

// Run the actual SDK request/response path without an AWS account.
async fn endpoint(
    replies: Vec<Value>,
) -> (Arc<SqsQueue>, mpsc::UnboundedReceiver<(String, Value)>) {
    let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
    let (tx, rx) = mpsc::unbounded_channel();
    let router = Router::new().fallback(post(move |headers: HeaderMap, body: Bytes| async move {
        let action = headers["x-amz-target"]
            .to_str()
            .unwrap()
            .strip_prefix("AmazonSQS.")
            .unwrap();
        tx.send((action.to_string(), serde_json::from_slice(&body).unwrap()))
            .unwrap();
        let reply = replies
            .lock()
            .await
            .pop_front()
            .expect("unexpected SQS call");
        let status = if reply.get("__type").is_some() {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::OK
        };
        (status, Json(reply))
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = aws_sdk_sqs::Config::builder()
        .behavior_version_latest()
        .region(Region::new("us-east-1"))
        .endpoint_url(&url)
        .http_client(
            rf_tls::aws::http_client_for_endpoint(Some(&url), rf_tls::webpki_roots()).unwrap(),
        )
        .credentials_provider(Credentials::new("local", "local", None, None, "test"))
        .build();
    (
        Arc::new(SqsQueue {
            client: Client::from_conf(config),
            queue_url: format!("{url}/000000000000/test"),
            dead_letter_queue_url: None,
            payload_overflow: None,
            deliveries: Mutex::new(Default::default()),
        }),
        rx,
    )
}

#[tokio::test]
async fn worker_republishes_standard_message_and_stops_at_the_limit() {
    let mut job = JobMetadata::new(&TestJob).unwrap();
    job.max_retries = 1;
    let mut retried = job.clone();
    retried.mark_attempt();
    let mut retry_delivery = delivery(&retried, 1);
    retry_delivery["Messages"][0]["MessageId"] = json!("retried-message");
    retry_delivery["Messages"][0]["ReceiptHandle"] = json!("handle-2");
    let (queue, calls) = endpoint(vec![
        json!({"MessageId":"same-message"}),
        delivery(&job, 1),
        json!({}),
        json!({"MessageId":"retried-message"}),
        json!({}),
        retry_delivery,
        json!({}),
        json!({}),
    ])
    .await;
    let scheduled = time::OffsetDateTime::now_utc() + time::Duration::seconds(300);
    job.execute_at = Some(scheduled);
    assert_eq!(queue.push(job).await.unwrap(), "same-message");
    let remaining = (scheduled - time::OffsetDateTime::now_utc()).whole_seconds();
    let worker = Worker::new(queue.clone()).register::<TestJob>();
    assert!(worker.work_once().await.unwrap());
    assert!(worker.work_once().await.unwrap());
    assert!(queue.deliveries.lock().await.is_empty());
    let calls = recorded(calls);
    assert_eq!(
        calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
        [
            "SendMessage",
            "ReceiveMessage",
            "ChangeMessageVisibility",
            "SendMessage",
            "DeleteMessage",
            "ReceiveMessage",
            "ChangeMessageVisibility",
            "DeleteMessage"
        ]
    );
    let sent_delay = calls[0].1["DelaySeconds"].as_i64().unwrap();
    assert!((remaining..=300).contains(&sent_delay));
    assert_eq!(
        calls[1].1["MessageSystemAttributeNames"],
        json!(["ApproximateReceiveCount"])
    );
    assert_eq!(calls[1].1["VisibilityTimeout"], INITIAL_VISIBILITY);
    assert_eq!(calls[2].1["ReceiptHandle"], "handle-1");
    assert_eq!(calls[3].1["DelaySeconds"], RETRY_DELAY);
    let retry: JobMetadata =
        serde_json::from_str(calls[3].1["MessageBody"].as_str().unwrap()).unwrap();
    assert_eq!(retry.attempts, 1);
    assert_eq!(calls[4].1["ReceiptHandle"], "handle-1");
    assert_eq!(calls[7].1["ReceiptHandle"], "handle-2");
}

fn recorded(mut calls: mpsc::UnboundedReceiver<(String, Value)>) -> Vec<(String, Value)> {
    std::iter::from_fn(|| calls.try_recv().ok()).collect()
}

#[tokio::test]
async fn longer_jobs_extend_visibility_and_failed_ack_can_be_retried() {
    let mut job = JobMetadata::new(&TestJob).unwrap();
    job.timeout_secs = 120;
    let (queue, calls) = endpoint(vec![
        delivery(&job, 1),
        json!({}),
        json!({"__type":"InvalidParameterValue","message":"test"}),
        json!({}),
    ])
    .await;
    let reserved = queue.reserve("default").await.unwrap().unwrap();
    assert_eq!(reserved.attempts, 0);
    assert!(queue.complete(&reserved.id).await.is_err());
    let (one, two) = tokio::join!(queue.complete(&reserved.id), queue.complete(&reserved.id));
    assert!(matches!(
        (one, two),
        (Ok(()), Err(QueueError::JobNotFound(_))) | (Err(QueueError::JobNotFound(_)), Ok(()))
    ));
    let calls = recorded(calls);
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[1].0, "ChangeMessageVisibility");
    assert_eq!(
        calls[1].1["VisibilityTimeout"],
        visibility_for(120, Duration::ZERO).unwrap()
    );
    assert_eq!(calls[2], calls[3]);
}

#[tokio::test]
async fn invalid_or_expired_receipts_cannot_acknowledge_redelivery() {
    let job = JobMetadata::new(&TestJob).unwrap();
    let mut missing = delivery(&job, 1);
    missing["Messages"][0]["ReceiptHandle"] = Value::Null;
    let (queue, calls) = endpoint(vec![
        missing,
        delivery(&job, 0),
        delivery(&job, 1),
        json!({}),
        delivery(&job, 2),
        json!({}),
        json!({}),
    ])
    .await;
    assert!(queue.reserve("default").await.is_err());
    assert!(queue.reserve("default").await.is_err());
    let old = queue.reserve("default").await.unwrap().unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(91)).await;
    tokio::time::resume();
    let new = queue.reserve("default").await.unwrap().unwrap();
    assert_eq!(new.attempts, 1);
    assert!(matches!(
        queue.complete(&old.id).await,
        Err(QueueError::JobNotFound(_))
    ));
    queue.complete(&new.id).await.unwrap();
    assert_eq!(recorded(calls)[6].1["ReceiptHandle"], "handle-2");
}

#[tokio::test]
async fn invalid_delays_and_timeouts_never_send_a_message() {
    assert_eq!(
        message_delay(whole_delay_seconds(Duration::from_nanos(1))).unwrap(),
        1
    );
    assert_eq!(message_delay(900).unwrap(), 900);
    let (queue, calls) = endpoint(vec![]).await;
    let mut job = JobMetadata::new_delayed(&TestJob, Duration::from_secs(1200)).unwrap();
    assert!(matches!(
        queue.push(job.clone()).await,
        Err(QueueError::ConfigError(_))
    ));
    job.execute_at = None;
    job.timeout_secs = u64::MAX;
    assert!(matches!(
        queue.push(job).await,
        Err(QueueError::ConfigError(_))
    ));
    assert!(recorded(calls).is_empty());
}
