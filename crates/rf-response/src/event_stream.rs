//! Lazy server-sent events. Each source item produces one HTTP body frame.

use crate::{Response, ResponseBuilder};
use bytes::Bytes;
use futures::{stream, Stream, StreamExt};
use std::{convert::Infallible, io, time::Duration};

/// A single server-sent event. Plain strings become `update` events.
pub struct StreamedEvent {
    name: String,
    data: String,
    id: Option<String>,
    retry: Option<Duration>,
}

impl StreamedEvent {
    pub fn new(data: impl Into<String>) -> Self {
        Self {
            name: "update".into(),
            data: data.into(),
            id: None,
            retry: None,
        }
    }

    pub fn json(data: &impl serde::Serialize) -> serde_json::Result<Self> {
        serde_json::to_string(data).map(Self::new)
    }

    /// Set the browser event type. A name must be a single line.
    pub fn event(mut self, name: impl Into<String>) -> io::Result<Self> {
        self.name = single_line(name.into())?;
        Ok(self)
    }

    /// Set the browser's last event ID. An empty ID resets the cursor.
    pub fn id(mut self, id: impl Into<String>) -> io::Result<Self> {
        self.id = Some(single_line(id.into())?);
        Ok(self)
    }

    pub fn retry(mut self, delay: Duration) -> Self {
        self.retry = Some(delay);
        self
    }

    fn encode(self) -> Bytes {
        let mut output = String::new();
        output.push_str("event: ");
        output.push_str(&self.name);
        output.push('\n');
        if let Some(id) = self.id {
            output.push_str("id: ");
            output.push_str(&id);
            output.push('\n');
        }
        if let Some(delay) = self.retry {
            output.push_str("retry: ");
            output.push_str(&delay.as_millis().to_string());
            output.push('\n');
        }
        // Prefix every line, including empty lines and a trailing newline.
        // Otherwise a CR inside data could start an unrelated field or event.
        let data = self.data.replace("\r\n", "\n").replace('\r', "\n");
        for line in data.split('\n') {
            output.push_str("data: ");
            output.push_str(line);
            output.push('\n');
        }
        output.push('\n');
        output.into()
    }
}

fn single_line(value: String) -> io::Result<String> {
    if value.contains(['\r', '\n', '\0']) {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid SSE field",
        ))
    } else {
        Ok(value)
    }
}

impl From<String> for StreamedEvent {
    fn from(data: String) -> Self {
        Self::new(data)
    }
}

impl From<&str> for StreamedEvent {
    fn from(data: &str) -> Self {
        Self::new(data)
    }
}

impl Response {
    /// Send incremental updates and a final `</stream>` update on completion.
    ///
    /// ```
    /// use rf_response::Response;
    /// let response = Response::event_stream(futures::stream::iter(["one", "two"]));
    /// assert_eq!(response.build().headers()["content-type"], "text/event-stream");
    /// ```
    pub fn event_stream<S, T>(source: S) -> ResponseBuilder
    where
        S: Stream<Item = T> + Send + 'static,
        T: Into<StreamedEvent> + 'static,
    {
        Self::event_stream_with(source, Some(StreamedEvent::new("</stream>")))
    }

    /// Choose the final event, or pass `None` to close without a marker.
    pub fn event_stream_with<S, T>(source: S, end: Option<StreamedEvent>) -> ResponseBuilder
    where
        S: Stream<Item = T> + Send + 'static,
        T: Into<StreamedEvent> + 'static,
    {
        Self::try_event_stream(source.map(Ok::<T, Infallible>), end)
    }

    /// Forward a fallible source without buffering the entire response.
    /// The first error ends the body without sending a success marker or the
    /// source error. Dropping the body drops the producer.
    pub fn try_event_stream<S, T, E>(source: S, end: Option<StreamedEvent>) -> ResponseBuilder
    where
        S: Stream<Item = Result<T, E>> + Send + 'static,
        T: Into<StreamedEvent> + 'static,
        E: 'static,
    {
        let body = stream::unfold(Some((Box::pin(source), end)), |state| async move {
            let (mut source, end) = state?;
            match source.next().await {
                Some(Ok(event)) => Some((Ok(event.into().encode()), Some((source, end)))),
                Some(Err(_)) => Some((Err(io::Error::other("Event producer failed")), None)),
                None => end.map(|event| (Ok(event.encode()), None)),
            }
        });
        Self::stream(body)
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-cache, no-transform")
            .header("x-accel-buffering", "no")
    }
}
