//! Watchers for different types of events.
//!
//! Built-in watchers omit request headers, query values, sessions, mail bodies,
//! BCC, job payloads, exception context, and cache values. SQL bindings are
//! redacted. Only supply route templates and parameterized SQL. Treat all
//! remaining metadata (including user IDs, IPs, mail recipients, subjects,
//! exception text, stack traces, cache keys, and tags) as sensitive. Entries
//! written directly to Storage bypass watcher filtering.

pub mod cache;
pub mod exception;
pub mod job;
pub mod mail;
pub mod operations;
pub mod query;
pub mod request;
#[cfg(feature = "runtime-watchers")]
pub mod runtime;

#[cfg(test)]
mod privacy_tests {
    use super::{
        cache::CacheInfo, exception::ExceptionInfo, job::JobInfo, mail::MailInfo, query::QueryInfo,
        request::RequestInfo,
    };
    use crate::{
        CacheWatcher, ExceptionWatcher, JobWatcher, MailWatcher, QueryWatcher, RequestWatcher,
        Storage,
    };

    #[tokio::test]
    async fn sensitive_fields_do_not_reach_the_dashboard_or_history() {
        let storage = Storage::new();
        let private = "fixture-private-value";
        let path = format!("/callback?code={private}");
        let request = RequestInfo::new("GET", &path, "127.0.0.1")
            .with_header("Authorization", private)
            .with_query_param("code", private)
            .with_session(private);
        let watcher = RequestWatcher::new(storage.clone());
        watcher.start_request("first".into(), request.clone()).await;
        watcher
            .complete_request("first".into(), 200, u64::MAX)
            .await;
        watcher.record(request).await;
        QueryWatcher::new(storage.clone())
            .record(QueryInfo::new("SELECT ?", "test").with_binding(private))
            .await;
        JobWatcher::new(storage.clone())
            .record(
                JobInfo::new("sync", "queue").with_payload(serde_json::json!({"data": private})),
            )
            .await;
        MailWatcher::new(storage.clone())
            .record(
                MailInfo::new("service@example.com", "Notice")
                    .with_header("X-Token", private)
                    .with_html(private)
                    .with_text(private)
                    .bcc(private),
            )
            .await;
        CacheWatcher::new(storage.clone())
            .record(CacheInfo::hit("item", "local").with_value(private))
            .await;
        ExceptionWatcher::new(storage.clone())
            .record(
                ExceptionInfo::new("Status", "Failed")
                    .with_context("detail", private)
                    .with_request(path),
            )
            .await;

        let entries = storage.all().await;
        assert_eq!(entries.len(), 7);
        assert!(!serde_json::to_string(&entries).unwrap().contains(private));
        for entry in watcher.all().await {
            assert_eq!(entry.content["path"], "/callback");
        }
    }
}
