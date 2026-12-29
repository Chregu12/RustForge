# RustForge HTTP Client

Asynchronous reqwest client with a fluent request builder, middleware, bounded
retries, and parallel batches.

```rust,no_run
use rf_http_client::HttpClient;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = HttpClient::builder()
        .timeout(15)
        .default_header("Accept", "application/json")
        .build()?;

    let data: serde_json::Value = client
        .get("https://api.example.com/users")
        .query("page", "1")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(())
}
```

## Use the facade

Enable `rf/http-client` or `rf/full` in an application that depends on the
`rf` crate. The shared `rf::Http` client uses a connection pool and a
30-second request timeout. `Http::with_client(client, future).await` installs
a scoped override. `Http::with_fake` installs a strict fixture for the
current task and restores any outer client on return or cancellation.

```rust
use rf::{Http, http_client::{Method, StatusCode, testing::FakeResponse}};

async fn check_status() {
    let url = "https://shipping.example.test/check";
    Http::with_fake(|fake| async move {
        fake.respond(Method::GET, url, FakeResponse::new(StatusCode::OK, "ready"));
        let body = Http::get(url).send().await.unwrap().text().await.unwrap();
        assert_eq!(body, "ready");
        fake.assert_sent_count(1);
    }).await;
}
```

The override applies when a request builder is created. Tokio tasks started
with `spawn` have independent scopes. Pass a prepared client or builder into
a new task if it must share the same fixture. Unmatched requests inside a
fake scope return an error. See [facade tests](../../crates/rf/tests/http_facade.rs).

## Requests and responses

The client supports GET, HEAD, POST, PUT, PATCH, and DELETE. Use `json`, `form`,
`text`, or `bytes` to set the body. Set headers with `header`, use
`bearer_auth` or `basic_auth` for built-in authentication, or use
`auth(Auth::custom(name, value))` for a custom credential header. Explicit
request headers override client defaults. Header names are case-insensitive and
a later `header` call replaces an earlier value. An authentication method
replaces the header it writes.

`send` returns the final HTTP response even when its status is 4xx or 5xx.
Inspect `status` or read the response body with `text`, `bytes`, or `json`. Call `error_for_status`
before reading the body when 4xx and 5xx should become errors. Redirect status
and `Location` are returned to the caller. Handle redirects explicitly to control
whether the request body and credentials can be sent to the new location.

The client connects directly by default. Select `ProxyMode::System`
to use the environment and operating-system proxy configuration. Certificate
validation is required.

The `bytes`, `text` and `json` readers buffer at most 8 MiB of decoded
response data by default. Set `max_response_bytes(n)` on a client builder
or on a single request to change that limit. The per-request setting wins.
Oversized responses return `ClientError::ResponseTooLarge`, including
chunked responses without a declared length, compressed bodies and fake
responses. Parsing JSON can require additional memory. Code reading the
underlying reqwest transport directly must apply its own limit.

## Retries

By default GET, HEAD, PUT, and DELETE can retry up to three times. Retries apply
to connection errors, timeouts before receiving a response, and HTTP 408, 429,
500, 502, 503, and 504. On exhaustion `send` returns the last HTTP response or
a transport error with the number of attempts. Body read and decoding failures
occur after `send` and are returned to the caller.

Delay starts at one second with a backoff multiplier of two. The client caps
delays at 60 seconds. A valid `Retry-After` delta in seconds is a minimum delay.
If the server requests more than 60 seconds or sends an unsupported HTTP date,
the client returns the response for the caller to handle. Timeouts apply per
attempt, including body reads. Retry waits and middleware execution are outside
this timeout.

```rust,no_run
use rf_http_client::{HttpClient, RetryConfig};
use std::time::Duration;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = HttpClient::builder()
        .timeout(10)
        .retry_config(RetryConfig::new(2).with_delay(Duration::from_millis(250)))
        .build()?;

    // Use retry(true) for POST or PATCH only when the server guarantees deduplication.
    let response = client
        .post("https://api.example.com/webhooks")
        .header("Idempotency-Key", "example-operation-id")
        .retry(true)
        .json(&serde_json::json!({"name": "created"}))?
        .send()
        .await?;
    Ok(())
}
```

POST and PATCH send once by default. `retry(false)` disables retries for an
individual request. `RetryConfig::no_retry()` disables retries for the client.
Only replayable bodies can be retried.

## Middleware and errors

Install middleware with `HttpClient::builder().middleware(Box::new(...))`.
Request hooks run once before sending, in registration order. Response hooks
run once for the final HTTP response, in the same order. `HeaderMiddleware`
fills missing request headers before client defaults take effect, and
`AfterResponseHook` runs a closure on the final response. An ordinary HTTP
error status is still a response. Every error observer sees failures returned
from `send`, including build and middleware errors. Observer failures leave the
original error intact.

Errors use `anyhow::Result` and can be downcast to `ClientError`. Built-in
logging and client errors omit URLs, credentials, bodies, and underlying error
strings. Client-supplied header values are marked sensitive. Custom middleware
and `HttpClient::inner` expose raw reqwest types to the caller, so apply your
application's logging rules to those values.

## Parallel batches

`send_batch` takes request builders and a nonzero concurrency limit. The output
contains one result per input in input order. Each builder retains its client's
configuration. Failed requests leave the rest of the batch running. The limit
covers active `send` calls, including time spent waiting to retry. Response
bodies are read separately and dropping the batch cancels unfinished tasks
locally. A server can already have received a canceled request.

```rust,no_run
use rf_http_client::{send_batch, HttpClient};
use std::num::NonZeroUsize;

async fn sample() {
    let client = HttpClient::new();
    let results = send_batch(
        [
            client.get("https://api.example.com/users"),
            client.get("https://api.example.com/projects"),
        ],
        NonZeroUsize::new(2).unwrap(),
    )
    .await;
}
```

The integration tests use disposable loopback HTTP servers and include a gated
batch fixture that verifies concurrency and result order.

## Outgoing HTTP fakes

Build the client under test with a new `HttpFake`. Register a reusable reply
with `respond` or ordered replies with `sequence`. A rule selects a method
and a full URL including its query. A trailing `*` matches a URL prefix.
The first matching rule supplies the reply. `ResponseSequence::when_empty`
can supply a fallback after its queued replies.

```rust,no_run
use reqwest::StatusCode;
use rf_http_client::{
    testing::{FakeResponse, HttpFake, ResponseSequence},
    HttpClient, RequestMethod, RetryConfig,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let url = "https://inventory.example.test/items";
    let fake = HttpFake::new();
    fake.sequence(
        RequestMethod::Get,
        url,
        ResponseSequence::new()
            .push(FakeResponse::new(StatusCode::OK, "first"))
            .push(FakeResponse::new(StatusCode::OK, "second")),
    );

    let client = HttpClient::builder()
        .fake(fake.clone())
        .retry_config(RetryConfig::no_retry())
        .build()?;
    assert_eq!(client.get(url).send().await?.text().await?, "first");
    assert_eq!(client.get(url).send().await?.text().await?, "second");

    fake.assert_sent(|request| request.url().path() == "/items");
    fake.assert_not_sent(|request| request.method() == reqwest::Method::DELETE);
    fake.assert_sent_count(2);
    fake.assert_sequences_exhausted();
    Ok(())
}
```

Faked clients are offline. An unmatched request returns
`ClientError::StrayRequest`. An exhausted sequence without a fallback returns
`ClientError::FakeSequenceExhausted`. Even the fake client's raw reqwest
transport cannot connect. Build a separate real client for loopback
integration tests. Pass the fake client explicitly to the code under test.
Each new `HttpFake` has its own routes, sequences and history. Clones of
that handle, including requests in a parallel batch, intentionally share
the fixture.

`recorded()` snapshots the dispatched fake attempts. Use the request
accessors to check its method, encoded URL, headers and buffered body.
Request middleware and configured default headers are reflected in these
records. Transport-generated headers and streaming body contents are outside
this snapshot. Retries consume and record separate replies. Rejected
requests have no reply and are excluded from the history.
`assert_sent_in_order` checks the complete recorded dispatch order. With
concurrent requests, dispatch order can differ from input or completion order.

Request debug output and assertion failures omit header values, URLs and
bodies. The accessors expose request data for explicit inspection. Keep
assertion predicates from logging credentials.

[Laravel 13 HTTP client testing](https://laravel.com/docs/13.x/http-client#testing)

## Transport options

Configure a reusable pool with `Http::builder().with_options(options)` and
use it directly or install it within `Http::with_client`. For instance, set
`TransportOptions::connect_timeout` or `read_timeout` independently of the
overall request deadline. Use `ProxyMode::Direct` to ignore system proxies
and `ProxyMode::All` to supply a proxy explicitly. The options also control
HTTP version selection, HTTPS-only mode, pooling, gzip decoding, trusted PEM
roots, and per-client cookies.

HTTPS uses TLS 1.3 with pure ML-KEM-768 for key agreement. Set
`TransportOptions::key_exchange` to `TlsKeyExchange::PureMlKem1024` if the
peer requires it. Hybrid and classical-only peers fail the handshake.
The client verifies the peer certificate chain against platform trust by
default and requires the requested hostname. Previously configured
`verify_ssl(false)` now fails at client construction. Use a trusted private
root for private endpoints. Framework requests permit explicit plaintext URLs
for loopback fixtures. A remote plaintext URL requires
`TransportOptions::allow_remote_cleartext = true`. Leave it disabled for
transports that send credentials. `https_only` disables even loopback HTTP.
The raw `inner()` client requires HTTPS unless remote cleartext is explicitly
enabled.

The default profile disables redirects. Set `max_redirects` to a positive
value to follow same-origin redirects through the selected transport, including
its cookie jar if enabled. Cross-origin redirects require
`allow_cross_origin_redirects = true`. Use a separate client for public
requests whose custom headers and body are safe to forward. HTTPS redirects to
cleartext still stop. The client does not generate a Referer header.
Use `Http::request` for custom methods. Pass an
`rf_http_client::multipart::Form` to the request builder to upload named
parts with filenames and media types. Multipart bodies are streamed by
reqwest and cannot be cloned for retry.

For mutual TLS, set the certificate for a dedicated HTTPS origin with
`set_client_identity_pem` or `set_client_identity_pkcs12`. A PEM identity
takes a certificate chain and PKCS#8 private key. For a private CA, add its PEM
certificates and call `use_custom_roots_only` if the transport should trust
only those roots. Framework requests check the origin after middleware, and
redirects stop at origin changes. The raw reqwest client returned by `inner`
has no client identity. A transport with a client identity ignores system
proxies. An explicit HTTP CONNECT proxy is supported. HTTPS proxies are
rejected for identity-bearing transports because reqwest shares the TLS
configuration with the proxy.

The loopback fixture generates temporary certificates and verifies both PEM
and PKCS#12 identities, missing certificates, hostname checking, and redirect
scope with an OpenSSL 3.5+ server configured for pure ML-KEM-768 and TLS 1.3.

```sh
bash extensions/rf-http-client/tests/fixtures/mtls.sh
RF_HTTP_MTLS_FIXTURE_GROUP=MLKEM1024 bash extensions/rf-http-client/tests/fixtures/mtls.sh
```
