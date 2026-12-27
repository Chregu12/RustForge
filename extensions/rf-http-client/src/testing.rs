//! In-process HTTP client fakes and request assertions.

use crate::{headers::parse_header, ClientError};
use reqwest::{header::HeaderMap, Method, Request, Response, ResponseBuilderExt, StatusCode, Url};
use serde::Serialize;
use std::{
    collections::VecDeque,
    fmt,
    future::{ready, Ready},
    io,
    marker::PhantomData,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tower::{Layer, Service};

/// One fake response. Use a typed status and optional headers or JSON.
#[derive(Clone)]
pub struct FakeResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl FakeResponse {
    pub fn new(status: StatusCode, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: HeaderMap::new(),
            body: body.into(),
        }
    }

    pub fn json(status: StatusCode, body: &impl Serialize) -> Result<Self, ClientError> {
        Self::new(
            status,
            serde_json::to_vec(body).map_err(|_| ClientError::Encode)?,
        )
        .header("content-type", "application/json")
    }

    pub fn header(mut self, name: &str, value: &str) -> Result<Self, ClientError> {
        let (name, value) = parse_header(name, value)?;
        self.headers.insert(name, value);
        Ok(self)
    }

    fn into_response(self, url: Url) -> Result<Response, ClientError> {
        let mut response = http::Response::builder()
            .status(self.status)
            .url(url)
            .body(self.body)
            .map_err(|_| ClientError::Build)?;
        *response.headers_mut() = self.headers;
        Ok(response.into())
    }
}

/// Ordered replies for one method and URL pattern.
#[derive(Default)]
pub struct ResponseSequence {
    replies: VecDeque<FakeResponse>,
    fallback: Option<FakeResponse>,
}

impl ResponseSequence {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(mut self, response: FakeResponse) -> Self {
        self.replies.push_back(response);
        self
    }

    /// Return this response after the ordered replies are consumed.
    pub fn when_empty(mut self, response: FakeResponse) -> Self {
        self.fallback = Some(response);
        self
    }
}

/// A dispatched fake attempt, after request middleware and configured defaults.
///
/// This record exposes unredacted values through its accessors for assertions.
/// Its debug representation omits the URL, headers and body.
#[derive(Clone)]
pub struct RecordedRequest {
    method: Method,
    url: Url,
    headers: HeaderMap,
    body: Option<Vec<u8>>,
}

impl RecordedRequest {
    pub fn method(&self) -> &Method {
        &self.method
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Buffered request body, if any. Middleware can supply a streaming body
    /// that is unavailable for inspection. The fake does not read that stream.
    pub fn body(&self) -> Option<&[u8]> {
        self.body.as_deref()
    }
}

impl fmt::Debug for RecordedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordedRequest")
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

/// Fake routes and request history for the clients explicitly using this handle.
///
/// The first matching rule wins. Match an exact absolute URL, or end the URL
/// pattern with `*` for prefix matching. A pattern of `*` matches any URL.
/// Use separate instances for independent tests. Clones share both history and
/// sequence progress, including when sent from different tasks.
#[derive(Clone, Default)]
pub struct HttpFake {
    state: Arc<Mutex<FakeState>>,
}

#[derive(Default)]
struct FakeState {
    rules: Vec<FakeRule>,
    sent: Vec<RecordedRequest>,
}

struct FakeRule {
    method: Method,
    pattern: String,
    reply: Reply,
}

impl FakeRule {
    fn matches(&self, request: &Request) -> bool {
        self.method == *request.method()
            && self.pattern.strip_suffix('*').map_or_else(
                || self.pattern == request.url().as_str(),
                |prefix| request.url().as_str().starts_with(prefix),
            )
    }
}

enum Reply {
    Repeat(FakeResponse),
    Sequence(ResponseSequence),
}

impl HttpFake {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a reusable response.
    pub fn respond(
        &self,
        method: impl Into<Method>,
        url: impl Into<String>,
        response: FakeResponse,
    ) {
        self.register(method.into(), url.into(), Reply::Repeat(response));
    }

    /// Register a sequence for the selected method and URL.
    pub fn sequence(
        &self,
        method: impl Into<Method>,
        url: impl Into<String>,
        sequence: ResponseSequence,
    ) {
        self.register(method.into(), url.into(), Reply::Sequence(sequence));
    }

    fn register(&self, method: Method, pattern: String, reply: Reply) {
        self.state
            .lock()
            .expect("HTTP fake state unavailable")
            .rules
            .push(FakeRule {
                method,
                pattern,
                reply,
            });
    }

    /// Snapshot the attempts dispatched to a fake response, including retries.
    /// Rejected requests have no response and do not count as sent.
    pub fn recorded(&self) -> Vec<RecordedRequest> {
        self.state
            .lock()
            .expect("HTTP fake state unavailable")
            .sent
            .clone()
    }

    #[track_caller]
    pub fn assert_sent(&self, predicate: impl Fn(&RecordedRequest) -> bool) {
        assert!(
            self.recorded().iter().any(predicate),
            "no recorded HTTP request matched"
        );
    }

    #[track_caller]
    pub fn assert_not_sent(&self, predicate: impl Fn(&RecordedRequest) -> bool) {
        assert!(
            !self.recorded().iter().any(predicate),
            "an unexpected HTTP request matched"
        );
    }

    #[track_caller]
    pub fn assert_sent_count(&self, expected: usize) {
        let count = self
            .state
            .lock()
            .expect("HTTP fake state unavailable")
            .sent
            .len();
        assert_eq!(count, expected, "unexpected number of HTTP requests");
    }

    #[track_caller]
    pub fn assert_nothing_sent(&self) {
        self.assert_sent_count(0);
    }

    /// Check an exact sequence of request predicates in recorded dispatch order.
    #[track_caller]
    pub fn assert_sent_in_order(&self, predicates: &[&dyn Fn(&RecordedRequest) -> bool]) {
        let sent = self.recorded();
        assert_eq!(
            sent.len(),
            predicates.len(),
            "unexpected number of HTTP requests"
        );
        for (index, (request, predicate)) in sent.iter().zip(predicates).enumerate() {
            assert!(
                predicate(request),
                "HTTP request {} did not match in order",
                index + 1
            );
        }
    }

    #[track_caller]
    pub fn assert_sequences_exhausted(&self) {
        let unused = self
            .state
            .lock()
            .expect("HTTP fake state unavailable")
            .rules
            .iter()
            .filter_map(|rule| match &rule.reply {
                Reply::Sequence(sequence) => Some(sequence.replies.len()),
                Reply::Repeat(_) => None,
            })
            .sum::<usize>();
        assert_eq!(
            unused, 0,
            "HTTP response sequences still have unused replies"
        );
    }

    pub(crate) fn dispatch(&self, request: &Request) -> Result<Response, ClientError> {
        let reply = {
            let mut state = self.state.lock().map_err(|_| ClientError::FakeState)?;
            let rule = state
                .rules
                .iter_mut()
                .find(|rule| rule.matches(request))
                .ok_or(ClientError::StrayRequest)?;
            let reply = match &mut rule.reply {
                Reply::Repeat(response) => response.clone(),
                Reply::Sequence(sequence) => sequence
                    .replies
                    .pop_front()
                    .or_else(|| sequence.fallback.clone())
                    .ok_or(ClientError::FakeSequenceExhausted)?,
            };

            let mut headers = request.headers().clone();
            for value in headers.values_mut() {
                value.set_sensitive(true);
            }
            state.sent.push(RecordedRequest {
                method: request.method().clone(),
                url: request.url().clone(),
                headers,
                body: request
                    .body()
                    .and_then(reqwest::Body::as_bytes)
                    .map(<[u8]>::to_vec),
            });
            reply
        };
        reply.into_response(request.url().clone())
    }
}

// Fake clients still need a reqwest builder for the normal middleware API.
// Discard the original connector so a raw send cannot cause DNS or a TCP connection.
#[derive(Clone)]
pub(crate) struct NoNetwork;

impl<S> Layer<S> for NoNetwork {
    type Service = ClosedConnector<S>;

    fn layer(&self, _: S) -> Self::Service {
        ClosedConnector(PhantomData)
    }
}

pub(crate) struct ClosedConnector<S>(PhantomData<fn() -> S>);

impl<S> Clone for ClosedConnector<S> {
    fn clone(&self) -> Self {
        Self(PhantomData)
    }
}

impl<S, Req> Service<Req> for ClosedConnector<S>
where
    S: Service<Req>,
{
    type Response = S::Response;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Future = Ready<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: Req) -> Self::Future {
        ready(Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "HTTP fake transport is offline",
        )
        .into()))
    }
}
