#![cfg(all(unix, feature = "redis-backend"))]

use std::{
    fs,
    process::{Child, Command, Stdio},
    time::Duration,
};

use rf_cache::{Cache as _, CacheError, CacheFacade, RedisCache};
use tempfile::TempDir;

const CHILD_URL: &str = "RF_CACHE_SHARED_PROCESS_CHILD_URL";
const TEST_NAME: &str = "redis_cache_is_shared_between_processes";
const PREFIX: &str = "shared-process-test";
const TTL: Duration = Duration::from_secs(60);

struct PrivateRedis {
    server: Child,
    directory: TempDir,
}

impl PrivateRedis {
    fn start() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("rf-cache-")
            .tempdir_in("/tmp")
            .unwrap();
        let server = Command::new("redis-server")
            .args([
                "--port",
                "0",
                "--unixsocket",
                "redis.sock",
                "--unixsocketperm",
                "700",
            ])
            .args(["--save", "", "--appendonly", "no", "--logfile", "redis.log"])
            .current_dir(directory.path())
            .stdout(Stdio::null())
            .spawn()
            .expect("start redis-server for the isolated test");
        Self { server, directory }
    }

    fn url(&self) -> String {
        format!(
            "redis+unix://{}",
            self.directory.path().join("redis.sock").display()
        )
    }

    async fn connect(&mut self, url: &str) -> RedisCache {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(cache) = CacheFacade::redis(url, PREFIX).await {
                    return cache;
                }
                if let Some(status) = self.server.try_wait().unwrap() {
                    let log = fs::read_to_string(self.directory.path().join("redis.log"))
                        .unwrap_or_default();
                    panic!("isolated Redis exited during startup ({status}): {log}");
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("isolated Redis did not become ready")
    }
}

impl Drop for PrivateRedis {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

#[tokio::test]
#[ignore = "starts its own Redis instance; requires the redis-server executable"]
async fn redis_cache_is_shared_between_processes() {
    if let Ok(url) = std::env::var(CHILD_URL) {
        let cache = CacheFacade::redis(&url, PREFIX).await.unwrap();
        assert_eq!(cache.get::<u32>("key").await.unwrap(), Some(42));
        assert_eq!(CacheFacade::get::<u32>("key").unwrap(), None);
        cache.set("key", &43_u32, TTL).await.unwrap();
        return;
    }

    let mut redis = PrivateRedis::start();
    let url = redis.url();
    let cache = redis.connect(&url).await;
    assert_eq!(cache.get::<u32>("key").await.unwrap(), None);
    cache.set("key", &42_u32, TTL).await.unwrap();
    CacheFacade::put("key", 1_u32, 60).unwrap();

    let child_url = url.clone();
    let output = tokio::task::spawn_blocking(move || {
        Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", TEST_NAME, "--nocapture"])
            .env(CHILD_URL, child_url)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(cache.get::<u32>("key").await.unwrap(), Some(43));
    assert_eq!(CacheFacade::get::<u32>("key").unwrap(), Some(1));

    let other = CacheFacade::redis(&url, "separate-namespace")
        .await
        .unwrap();
    assert_eq!(other.get::<u32>("key").await.unwrap(), None);
    assert!(matches!(
        cache.get::<String>("key").await,
        Err(CacheError::Deserialization(_))
    ));

    let mut connection = redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let _: u64 = redis::cmd("LPUSH")
        .arg(format!("{PREFIX}:cache:wrong-type"))
        .arg("a-list-item")
        .query_async(&mut connection)
        .await
        .unwrap();
    assert!(matches!(
        cache.get::<String>("wrong-type").await,
        Err(CacheError::Backend(_))
    ));
}
