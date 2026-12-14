use rf::data::cache::Cache as _;
use rf::prelude::{Cache, RedisCache, DB};
use serde_json::Value;
use std::{env, sync::OnceLock, time::Duration};
use tokio::{sync::OnceCell, time::timeout};

const TTL: Duration = Duration::from_secs(60);
const REDIS_TIMEOUT: Duration = Duration::from_millis(150);
const LOCAL_KEY: &str = "posts:list:v1";
const WRITE_GENERATION: &str = "ON CONFLICT (id) DO UPDATE SET generation = excluded.generation";

struct RedisSettings {
    url: String,
    prefix: String,
}

static REDIS_SETTINGS: OnceLock<RedisSettings> = OnceLock::new();
static REDIS_CACHE: OnceCell<RedisCache> = OnceCell::const_new();

/// Install triggers and rotate the key namespace before accepting traffic.
/// Restored databases must run this startup migration before serving requests.
pub(crate) fn migrate() -> Result<(), String> {
    let postgres = DB::connection_name().starts_with("postgres");
    DB::statement(
        "CREATE TABLE IF NOT EXISTS rf_posts_cache_state (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            generation TEXT NOT NULL
        )",
    )?;

    let generation = if postgres {
        DB::statement(
            "CREATE OR REPLACE FUNCTION rf_posts_cache_bump() RETURNS trigger
             LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
             BEGIN
                 EXECUTE format(
                     'INSERT INTO %I.rf_posts_cache_state (id, generation)
                      VALUES (1, pg_catalog.gen_random_uuid()::text)
                      ON CONFLICT (id) DO UPDATE SET generation = excluded.generation',
                     TG_TABLE_SCHEMA
                 );
                 RETURN NULL;
             END;
             $$",
        )?;
        DB::statement("DROP TRIGGER IF EXISTS rf_posts_cache_write ON posts")?;
        DB::statement(
            "CREATE TRIGGER rf_posts_cache_write
             AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON posts
             FOR EACH STATEMENT EXECUTE FUNCTION rf_posts_cache_bump()",
        )?;
        "pg_catalog.gen_random_uuid()::text"
    } else {
        for (name, event) in [
            ("insert", "INSERT"),
            ("update", "UPDATE"),
            ("delete", "DELETE"),
        ] {
            DB::statement(&format!(
                "CREATE TRIGGER IF NOT EXISTS rf_posts_cache_{name} AFTER {event} ON posts
                 BEGIN
                     INSERT INTO rf_posts_cache_state (id, generation)
                     VALUES (1, hex(randomblob(16))) {WRITE_GENERATION};
                 END",
            ))?;
        }
        "hex(randomblob(16))"
    };
    DB::statement(&format!(
        "INSERT INTO rf_posts_cache_state (id, generation)
         VALUES (1, {generation}) {WRITE_GENERATION}",
    ))?;
    Ok(())
}

pub(crate) async fn configure() -> anyhow::Result<()> {
    let url = match env::var("RF_POSTS_REDIS_URL") {
        Ok(url) if url.trim().is_empty() => return Ok(()),
        Ok(url) => url,
        Err(env::VarError::NotPresent) => return Ok(()),
        Err(env::VarError::NotUnicode(_)) => {
            anyhow::bail!("RF_POSTS_REDIS_URL must be valid UTF-8")
        }
    };
    let prefix = match env::var("RF_POSTS_REDIS_PREFIX") {
        Ok(prefix) => prefix,
        Err(env::VarError::NotPresent) => "rustforge:reference-app".to_owned(),
        Err(env::VarError::NotUnicode(_)) => {
            anyhow::bail!("RF_POSTS_REDIS_PREFIX must be valid UTF-8")
        }
    };
    REDIS_SETTINGS
        .set(RedisSettings { url, prefix })
        .map_err(|_| anyhow::anyhow!("Post list cache is already configured"))?;
    if !matches!(timeout(REDIS_TIMEOUT, redis_cache()).await, Ok(Some(_))) {
        tracing::warn!("Post list Redis cache unavailable at startup; reads will use the database");
    }
    Ok(())
}

async fn redis_cache() -> Option<&'static RedisCache> {
    let settings = REDIS_SETTINGS.get()?;
    REDIS_CACHE
        .get_or_try_init(|| RedisCache::new(&settings.url, &settings.prefix))
        .await
        .ok()
}

async fn generation() -> Result<String, String> {
    tokio::task::spawn_blocking(|| {
        let state = DB::select(
            "SELECT generation FROM rf_posts_cache_state WHERE id = 1",
            &[],
        )?;
        state
            .first()
            .and_then(|row| row["generation"].as_str())
            .map(str::to_owned)
            .ok_or_else(|| "Post list cache generation is missing".to_owned())
    })
    .await
    .map_err(|error| format!("Post list cache generation query failed: {error}"))?
}

fn key(generation: &str) -> String {
    format!("posts:list:v1:{generation}")
}

pub(crate) async fn lookup() -> Result<(String, Option<Vec<Value>>), String> {
    let generation = generation().await?;
    let posts = if REDIS_SETTINGS.get().is_some() {
        let key = key(&generation);
        timeout(REDIS_TIMEOUT, async {
            redis_cache().await?.get(&key).await.ok().flatten()
        })
        .await
        .ok()
        .flatten()
    } else {
        Cache::get::<(String, Vec<Value>)>(LOCAL_KEY)
            .ok()
            .flatten()
            .filter(|(version, _)| version == &generation)
            .map(|(_, posts)| posts)
    };
    Ok((generation, posts))
}

pub(crate) async fn store(observed_generation: &str, posts: &[Value]) {
    // The query can run after a write, so verify its snapshot still belongs to
    // the version obtained by lookup. A later write can only change the key.
    if generation().await.as_deref() != Ok(observed_generation) {
        return;
    }
    if REDIS_SETTINGS.get().is_some() {
        if let Some(redis) = REDIS_CACHE.get() {
            let key = key(observed_generation);
            let _ = timeout(REDIS_TIMEOUT, redis.set(&key, &posts, TTL)).await;
        }
    } else {
        // The local cache can keep just one generation-tagged value.
        let _ = Cache::put(LOCAL_KEY, (observed_generation, posts), TTL);
    }
}
