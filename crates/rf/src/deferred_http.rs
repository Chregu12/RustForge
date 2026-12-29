//! Keep queued callbacks attached to the HTTP body until its final frame.
//! A response is complete from the server's perspective, with no promise
//! that the client (or an intermediary) acknowledged the bytes.

use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::{header, Method, StatusCode},
    middleware::Next,
    response::Response,
};
use http_body::{Body as HttpBody, Frame, SizeHint};
use rf_queue::deferred::{DeferredBatch, DeferredExecutor};
use std::{
    pin::Pin,
    task::{Context, Poll},
};

pub(crate) async fn collect(
    State(executor): State<DeferredExecutor>,
    request: Request,
    next: Next,
) -> Response {
    let head = request.method() == Method::HEAD;
    let (response, jobs) = executor
        .collect(rf_cache::with_memo_scope(next.run(request)))
        .await;
    on_completion(response, head, jobs)
}

fn on_completion(response: Response, head: bool, jobs: DeferredBatch) -> Response {
    let status = response.status();
    if jobs.is_empty() || status.is_client_error() || status.is_server_error() {
        return response;
    }
    if head
        || status.is_informational()
        || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED)
        || response.body().is_end_stream()
    {
        jobs.start();
        return response;
    }
    // Hyper may stop polling immediately after the declared number of bytes.
    let remaining = if response.headers().contains_key(header::TRAILER) {
        None
    } else {
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
            .or_else(|| response.body().size_hint().exact())
    };
    response.map(move |body| {
        Body::new(DeferredBody {
            body,
            remaining,
            jobs: Some(jobs),
        })
    })
}

struct DeferredBody {
    body: Body,
    remaining: Option<u64>,
    jobs: Option<DeferredBatch>,
}

impl DeferredBody {
    fn finish(&mut self) {
        if let Some(jobs) = self.jobs.take() {
            // A short read on a known-length response is incomplete.
            if self.remaining.unwrap_or(0) == 0 {
                jobs.start();
            }
        }
    }
}

impl HttpBody for DeferredBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let frame = std::task::ready!(Pin::new(&mut self.body).poll_frame(cx));
        match &frame {
            Some(Err(_)) => self.jobs = None,
            Some(Ok(frame)) => {
                if let (Some(remaining), Some(data)) = (self.remaining, frame.data_ref()) {
                    self.remaining = remaining.checked_sub(data.len() as u64);
                    if self.remaining.is_none() {
                        self.jobs = None;
                    }
                }
                if frame.is_trailers() || self.body.is_end_stream() {
                    self.finish();
                }
            }
            None => self.finish(),
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for DeferredBody {
    fn drop(&mut self) {
        if self.remaining == Some(0) && !std::thread::panicking() {
            self.finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rf_queue::{async_trait, Job, Jobs, QueueError};
    use serde::{Deserialize, Serialize};
    use std::{
        collections::VecDeque,
        future::poll_fn,
        io,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::Duration,
    };

    #[derive(Serialize, Deserialize)]
    struct Count {
        #[serde(skip)]
        counter: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Job for Count {
        fn job_type(&self) -> &'static str {
            "count"
        }
        async fn handle(&self) -> Result<(), QueueError> {
            self.counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct Frames(VecDeque<Result<Frame<Bytes>, io::Error>>);

    impl HttpBody for Frames {
        type Data = Bytes;
        type Error = io::Error;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    async fn tracked(
        executor: &DeferredExecutor,
        counter: &Arc<AtomicUsize>,
        mut response: Response,
        frames: Vec<Result<Frame<Bytes>, io::Error>>,
    ) -> Body {
        *response.body_mut() = Body::new(Frames(frames.into()));
        let (_, jobs) = executor
            .collect(async {
                Jobs::dispatch_after_response(Count {
                    counter: counter.clone(),
                })
                .unwrap();
            })
            .await;
        on_completion(response, false, jobs).into_body()
    }

    async fn next(body: &mut Body) -> Option<Result<Frame<Bytes>, axum::Error>> {
        poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await
    }

    async fn drain(executor: &DeferredExecutor) {
        tokio::time::timeout(Duration::from_secs(5), executor.drain())
            .await
            .unwrap();
    }

    fn chunk() -> Result<Frame<Bytes>, io::Error> {
        Ok(Frame::data(Bytes::from_static(b"abc")))
    }

    #[tokio::test]
    async fn deferred_work_is_cancelled_on_drop_body_error_short_read_or_http_error() {
        let executor = DeferredExecutor::default();
        let count = Arc::new(AtomicUsize::new(0));
        let mut cancelled = tracked(
            &executor,
            &count,
            Response::default(),
            vec![chunk(), chunk()],
        )
        .await;
        assert!(next(&mut cancelled).await.unwrap().is_ok());
        drop(cancelled);
        let mut failed = tracked(
            &executor,
            &count,
            Response::default(),
            vec![chunk(), Err(io::Error::other("failed"))],
        )
        .await;
        assert!(next(&mut failed).await.unwrap().is_ok());
        assert!(next(&mut failed).await.unwrap().is_err());
        assert!(next(&mut failed).await.is_none());
        drop(failed);
        for size in [2, 4] {
            let response = Response::builder()
                .header(header::CONTENT_LENGTH, size)
                .body(Body::empty())
                .unwrap();
            let mut short = tracked(&executor, &count, response, vec![chunk()]).await;
            assert!(next(&mut short).await.unwrap().is_ok());
            assert!(next(&mut short).await.is_none());
        }
        let response = Response::builder().status(503).body(Body::empty()).unwrap();
        let mut error = tracked(&executor, &count, response, vec![]).await;
        assert!(next(&mut error).await.is_none());
        drain(&executor).await;
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn deferred_work_preserves_trailers_and_handles_exact_lengths_without_an_extra_poll() {
        let executor = DeferredExecutor::default();
        let count = Arc::new(AtomicUsize::new(0));
        let mut trailers = axum::http::HeaderMap::new();
        trailers.insert("x-finished", "yes".parse().unwrap());
        let response = Response::builder()
            .header(header::TRAILER, "x-finished")
            .body(Body::empty())
            .unwrap();
        let mut body = tracked(
            &executor,
            &count,
            response,
            vec![chunk(), Ok(Frame::trailers(trailers.clone()))],
        )
        .await;
        assert_eq!(
            next(&mut body).await.unwrap().unwrap().into_data().unwrap(),
            "abc"
        );
        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert_eq!(
            next(&mut body)
                .await
                .unwrap()
                .unwrap()
                .into_trailers()
                .unwrap(),
            trailers
        );
        assert!(next(&mut body).await.is_none());
        drop(body);
        drain(&executor).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let response = Response::builder()
            .header(header::CONTENT_LENGTH, 3)
            .body(Body::empty())
            .unwrap();
        let mut body = tracked(&executor, &count, response, vec![chunk()]).await;
        assert!(next(&mut body).await.unwrap().is_ok());
        drop(body);
        drain(&executor).await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }
}
