# rf-response

Return a `ResponseBuilder` directly from an Axum handler or call `build()`
to obtain an Axum response. The `rf` facade exports `Response` and
`StreamedEvent`. Its prelude also exports `json`, `back`, `view`, `download`
and `download_async`.

## JSON and redirects

```rust
use rf_response::{Response, ResponseBuilder};

async fn saved() -> ResponseBuilder {
    Response::redirect("/profile").with("success", "Profile updated")
}
```

`with` adds a server-side message to the response extensions. Install
`rf::Application::with_web_sessions` for persistence and read the value from
the session on the following request. Without the session middleware the
message is discarded. The value never becomes an HTTP header.
`Response::back()` uses `/` when it has no previous page. Validate any
user-supplied destination before redirecting.

JSON encoding errors and invalid headers produce an empty HTTP 500.
Override the status or set a header with `status` and `header`.

## Downloads

```rust
use rf_response::{Response, ResponseBuilder};
use std::path::PathBuf;

async fn report(authorized_file: PathBuf) -> ResponseBuilder {
    Response::download_async(authorized_file, "Zürich 2026.csv").await
}
```

Resolve a file identifier to an authorized path before calling this API.
The filename parameter controls the suggested name in the browser. Path
prefixes are removed, common reserved names are escaped and Unicode names
get a UTF-8 `filename*` parameter with an ASCII fallback. Control characters
and invalid names fail before a file is opened.

`download_async` opens a regular file and streams 64 KiB blocks on Tokio.
The original length limits the bytes served if the file grows. A short read
terminates the transfer with a body error. An unavailable file returns an
empty 404. `download` opens the file synchronously and uses the same Tokio
body. Keep an available Tokio runtime while polling these bodies.
`Response::stream_download(source, filename)` accepts generated
`Stream<Item = std::io::Result<bytes::Bytes>>` output of unknown length.

## Server-sent events

```rust
use futures::stream;
use rf_response::{Response, StreamedEvent};

let events = stream::iter([StreamedEvent::new("queued"), StreamedEvent::new("ready")]);
let response = Response::event_stream(events);
```

The default event name is `update` and the last update contains `</stream>`.
Supply a custom end event or `None` with `event_stream_with`. For fallible
sources use `try_event_stream`. An upstream error ends the stream without a
success marker. Verify proxy buffering and idle timeouts before deploying
a long-running feed.

Run `cargo test --locked -p rf-response --all-features` to exercise the
[download](tests/download.rs) and [event stream](tests/event_stream.rs)
contracts, including real TCP clients.
