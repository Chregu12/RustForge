use rf_core::Context;
use rf_logging::{Log, LogChannels, Severity};
use serde_json::{json, Value};
use std::{fs, path::Path};

fn lines(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn daily_and_single_files_keep_complete_redacted_records_under_contention() {
    let dir = tempfile::tempdir().unwrap();
    let flat = dir.path().join("single.jsonl");
    let daily = dir.path().join("daily");
    let keep = 3.try_into().unwrap();
    let logs = LogChannels::new()
        .file("single", Severity::Debug, &flat)
        .unwrap()
        .daily("rotation", Severity::Warning, &daily, "api", keep)
        .unwrap()
        .default_stack(&["single", "rotation"])
        .unwrap();
    assert!(logs
        .clone()
        .daily("other", Severity::Info, &daily, "../logs", keep)
        .is_err());
    let mut writers = vec![];
    for i in 0..50 {
        let scoped = logs.clone();
        writers.push(tokio::spawn(async move {
            scoped
                .scope(Context::scope(async move {
                    Context::add("id", i).unwrap();
                    Log::debug("before");
                    Log::field("request", json!({"token":"never-log-me", "i":i}))
                        .warning("first\nsecond")
                        .unwrap();
                }))
                .await;
        }));
    }
    for task in writers {
        task.await.unwrap();
    }
    drop(logs);
    let mut warnings = fs::read_dir(&daily)
        .unwrap()
        .flat_map(|entry| {
            let path = entry.unwrap().path();
            assert!(path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("api."));
            lines(&path)
        })
        .collect::<Vec<_>>();
    warnings.sort_by_key(|line| line["context"]["id"].as_i64());
    assert_eq!(warnings.len(), 50);
    for (i, warning) in warnings.iter().enumerate() {
        assert_eq!(warning["severity"], "warning");
        assert_eq!(warning["message"], "first\nsecond");
        assert_eq!(
            warning["context"]["request"],
            json!({"token":"[redacted]", "i":i})
        );
    }
    let all = lines(&flat);
    assert_eq!(all.len(), 100);
    assert!(warnings.iter().all(|record| all.contains(record)));
    assert!(!fs::read_to_string(&flat).unwrap().contains("never-log-me"));
    let again = LogChannels::new()
        .file("single", Severity::Info, &flat)
        .unwrap();
    again.scope(async { Log::notice("after restart") }).await;
    assert_eq!(lines(&flat).len(), 101);
}
