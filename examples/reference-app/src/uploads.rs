//! Uploads are published only after both the object write and the SQL
//! visibility update succeed. An interrupted write leaves a private record.

use super::{ApiError, AppState};
use axum::{
    extract::{Extension, Multipart, Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use rf::prelude::{Storage, DB};
#[cfg(feature = "s3")]
use rf::services::storage::S3Config;
use rf::services::storage::StorageDisk;
use rf_auth::Claims;
use rf_health::{CheckResult, HealthCheck};
use serde_json::json;
use std::{env, sync::Arc, time::Duration};
use tokio::sync::{Mutex, Semaphore};
use uuid::Uuid;

pub const MAX_BYTES: usize = 2 * 1024 * 1024;
const DISK: &str = "uploads";

pub struct Uploads {
    disk: StorageDisk,
    driver: &'static str,
    transfers: Semaphore,
    needs_write_check: Arc<Mutex<bool>>,
}

#[cfg(feature = "s3")]
fn required(name: &str) -> anyhow::Result<String> {
    env::var(name)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("set {name} for the S3 disk"))
}

pub enum Driver {
    Local,
    #[cfg(feature = "s3")]
    S3,
}

/// Reject uncompiled drivers before touching the database or file system.
pub fn driver() -> anyhow::Result<Driver> {
    match env::var("RF_STORAGE_DISK").as_deref() {
        Ok("local") | Err(env::VarError::NotPresent) => Ok(Driver::Local),
        #[cfg(feature = "s3")]
        Ok("s3") => Ok(Driver::S3),
        #[cfg(not(feature = "s3"))]
        Ok("s3") => anyhow::bail!("RF_STORAGE_DISK=s3 requires the s3 feature"),
        _ => anyhow::bail!("RF_STORAGE_DISK must be local or s3"),
    }
}

pub async fn configure(driver: Driver) -> anyhow::Result<Uploads> {
    let driver = match driver {
        Driver::Local => {
            Storage::configure_local_disk(DISK, Storage::root())
                .map_err(|_| anyhow::anyhow!("cannot initialize RF_STORAGE_ROOT"))?;
            "local"
        }
        #[cfg(feature = "s3")]
        Driver::S3 => {
            let endpoint = match env::var("S3_ENDPOINT") {
                Err(env::VarError::NotPresent) => None,
                Ok(s) if !s.is_empty() => Some(s),
                _ => anyhow::bail!("S3_ENDPOINT must contain a valid URL if supplied"),
            };
            let path_style = match env::var("S3_PATH_STYLE") {
                Err(env::VarError::NotPresent) => endpoint.is_some(),
                Ok(v) if v == "true" => true,
                Ok(v) if v == "false" => false,
                _ => anyhow::bail!("S3_PATH_STYLE must be true or false"),
            };
            let config = S3Config {
                bucket: required("S3_BUCKET")?,
                region: required("S3_REGION")?,
                access_key: required("S3_ACCESS_KEY_ID")?,
                secret_key: required("S3_SECRET_ACCESS_KEY")?,
                path_style,
                endpoint,
            };
            Storage::configure_s3_disk(DISK, config)
                .await
                .map_err(|_| anyhow::anyhow!("invalid S3 storage configuration"))?;
            "s3"
        }
    };
    let uploads = Uploads::new(Storage::disk(DISK), driver);
    let probe = uploads.probe();
    let startup = async {
        while probe.verify().await.is_err() {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    if tokio::time::timeout(Duration::from_secs(10), startup)
        .await
        .is_err()
    {
        anyhow::bail!("cannot access {driver} upload storage");
    }
    Ok(uploads)
}

pub struct StorageCheck {
    disk: StorageDisk,
    needs_write_check: Arc<Mutex<bool>>,
    key: String,
}

impl StorageCheck {
    async fn verify(&self) -> Result<(), String> {
        // A bucket can answer HEAD before its volumes accept writes. Only a
        // successful round trip clears an outage. Leave this flag set even
        // when a timeout cancels the check partway through.
        let mut pending = self.needs_write_check.lock().await;
        let test_write = std::mem::replace(&mut *pending, true);
        self.disk.check_async().await?;
        if test_write {
            let marker = Uuid::new_v4().into_bytes();
            self.disk.put_async(&self.key, marker.to_vec()).await?;
            let read = self.disk.get_bounded_async(&self.key, marker.len()).await;
            self.disk.delete_async(&self.key).await?;
            if read? != marker {
                return Err("Storage probe content mismatch".to_owned());
            }
        }
        *pending = false;
        Ok(())
    }
}

#[async_trait::async_trait]
impl HealthCheck for StorageCheck {
    fn name(&self) -> &str {
        "storage"
    }

    async fn check(&self) -> CheckResult {
        match tokio::time::timeout(Duration::from_secs(2), self.verify()).await {
            Ok(Ok(())) => CheckResult::healthy(self.name()),
            _ => CheckResult::unhealthy(self.name(), "Upload storage probe failed"),
        }
    }
}

impl Uploads {
    pub(super) fn new(disk: StorageDisk, driver: &'static str) -> Self {
        Self {
            driver,
            disk,
            transfers: Semaphore::new(16),
            needs_write_check: Arc::new(Mutex::new(true)),
        }
    }

    pub fn probe(&self) -> StorageCheck {
        StorageCheck {
            disk: self.disk.clone(),
            needs_write_check: self.needs_write_check.clone(),
            key: format!("uploads/.rf-health/{}", Uuid::new_v4()),
        }
    }
}

// Only the previous authenticated reference app had a revocation table and
// stored server-generated keys as uploads/<logged-in user>/<uuid>. Other
// legacy layouts may contain client-selected paths and stay unpublished.
pub fn previous_local_schema(postgres: bool) -> Result<bool, String> {
    let tables = if postgres {
        "SELECT count(*) AS n FROM information_schema.tables WHERE table_schema=current_schema() AND table_name IN ('files','revoked_tokens')"
    } else {
        "SELECT count(*) AS n FROM sqlite_master WHERE type='table' AND name IN ('files','revoked_tokens')"
    };
    Ok(DB::select(tables, &[])?
        .first()
        .is_some_and(|row| row["n"] == 2))
}

pub fn migrate(postgres: bool, upgrade_local: bool) -> Result<(), String> {
    let columns = if postgres {
        DB::select(
            "SELECT column_name AS name FROM information_schema.columns
             WHERE table_schema = current_schema() AND table_name = 'files'",
            &[],
        )?
    } else {
        DB::select("PRAGMA table_info(files)", &[])?
    };
    // An authenticated older release only inserts path and filename. Tag
    // those inserts at the database boundary, including writes made while
    // rolling back. Current writers always supply the actual disk. A legacy
    // unauthenticated catalog must never acquire this default on a later boot.
    let trusted_legacy = upgrade_local
        && !columns
            .iter()
            .any(|c| matches!(c["name"].as_str(), Some("user_id" | "disk" | "ready")));
    let disk = if trusted_legacy {
        "ALTER TABLE files ADD COLUMN disk TEXT DEFAULT 'previous_local'"
    } else {
        "ALTER TABLE files ADD COLUMN disk TEXT"
    };
    for (name, sql) in [
        ("user_id", "ALTER TABLE files ADD COLUMN user_id BIGINT"),
        ("disk", disk),
        (
            "ready",
            "ALTER TABLE files ADD COLUMN ready INTEGER NOT NULL DEFAULT 0",
        ),
    ] {
        if !columns.iter().any(|row| row["name"] == name) {
            DB::statement(sql)?;
        }
    }
    DB::statement("CREATE INDEX IF NOT EXISTS files_previous_local ON files(id) WHERE disk = 'previous_local' AND user_id IS NULL AND ready = 0")?;
    if upgrade_local {
        // Bound memory while upgrading large storage catalogs. Partially
        // published writes in a newer schema are never promoted on restart.
        let mut cursor = 0i64;
        loop {
            let rows = DB::select(
                "SELECT id, path FROM files WHERE disk = 'previous_local'
                 AND user_id IS NULL AND ready = 0 AND id > ? ORDER BY id LIMIT 500",
                &[cursor.into()],
            )?;
            if rows.is_empty() {
                break;
            }
            for row in rows {
                cursor = row["id"].as_i64().ok_or("Invalid file id")?;
                let Some(path) = row["path"].as_str() else {
                    continue;
                };
                let Some((owner, key)) = path
                    .strip_prefix("uploads/")
                    .and_then(|s| s.split_once('/'))
                else {
                    continue;
                };
                let (Ok(owner), Ok(key)) = (owner.parse::<i64>(), Uuid::parse_str(key)) else {
                    continue;
                };
                if owner <= 0 || path != format!("uploads/{owner}/{key}") {
                    continue;
                }
                DB::update(
                    "UPDATE files SET user_id = ?, disk = 'local', ready = 1
                     WHERE id = ? AND disk = 'previous_local' AND user_id IS NULL AND ready = 0
                     AND EXISTS (SELECT 1 FROM users WHERE id = ?)",
                    &[owner.into(), cursor.into(), owner.into()],
                )?;
            }
        }
        // Never assign an orphan to an account created in the future.
        DB::statement("UPDATE files SET disk = NULL WHERE disk = 'previous_local' AND user_id IS NULL AND ready = 0")?;
    }
    DB::statement("CREATE INDEX IF NOT EXISTS files_owner_path ON files(user_id, path)")?;
    Ok(())
}

fn fail(status: StatusCode, message: &'static str) -> Response {
    (status, axum::Json(json!({"error": message}))).into_response()
}

fn unavailable() -> Response {
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "Upload storage unavailable",
    )
}

fn missing() -> Response {
    fail(StatusCode::NOT_FOUND, "File not found")
}

fn valid_filename(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 255
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

pub async fn upload(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    mut multipart: Multipart,
) -> Response {
    let store = &state.uploads;
    let Ok(_permit) = store.transfers.try_acquire() else {
        return unavailable();
    };
    let owner = i64::from(claims.user_id);
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => return fail(StatusCode::BAD_REQUEST, "Missing file field"),
            Err(error) => return fail(error.status(), "Invalid upload"),
        };
        if field.name() != Some("file") {
            continue;
        }
        let filename = field.file_name().unwrap_or("upload.bin").to_owned();
        if !valid_filename(&filename) {
            return fail(StatusCode::UNPROCESSABLE_ENTITY, "Invalid filename");
        }
        let data = match field.bytes().await {
            Ok(bytes) if bytes.len() <= MAX_BYTES => bytes.to_vec(),
            Ok(_) => return fail(StatusCode::PAYLOAD_TOO_LARGE, "Upload exceeds 2 MiB"),
            Err(error) => return fail(error.status(), "Could not read file"),
        };
        // Never use the submitted name as a storage key. Uploading the same
        // filename again must not overwrite an earlier successful upload.
        let path = format!("uploads/{owner}/{}", Uuid::new_v4());
        let metadata = [
            path.clone().into(),
            filename.clone().into(),
            owner.into(),
            store.driver.into(),
        ];
        let id = match tokio::task::spawn_blocking(move || {
            DB::insert(
                "INSERT INTO files (path, filename, user_id, disk) VALUES (?, ?, ?, ?)",
                &metadata,
            )
        })
        .await
        {
            Ok(Ok(id)) => id,
            Ok(Err(e)) => return ApiError::internal(e).into_response(),
            Err(e) => return ApiError::internal(e).into_response(),
        };
        if store.disk.put_async(&path, data).await.is_err() {
            *store.needs_write_check.lock().await = true;
            tracing::warn!(id, "File write failed, metadata remains pending");
            return unavailable();
        }
        let object = path.clone();
        match tokio::task::spawn_blocking(move || {
            DB::update(
                "UPDATE files SET ready = 1 WHERE id = ? AND path = ? AND ready = 0",
                &[id.into(), object.into()],
            )
        })
        .await
        {
            Ok(Ok(1)) => (),
            _ => return ApiError::internal("Could not publish file metadata").into_response(),
        }
        return (StatusCode::CREATED, axum::Json(json!({
            "id": id, "path": path, "filename": filename, "storage_url": format!("/storage/{id}")
        }))).into_response();
    }
}

pub async fn download(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<i64>,
) -> Response {
    retrieve(&state.uploads, i64::from(claims.user_id), FileKey::Id(id)).await
}

pub async fn private_file(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Path(file): Path<String>,
) -> Response {
    let Ok(id) = Uuid::parse_str(&file) else {
        return missing();
    };
    retrieve(&state.uploads, i64::from(claims.user_id), FileKey::Uuid(id)).await
}

enum FileKey {
    Id(i64),
    Uuid(Uuid),
}

async fn retrieve(store: &Uploads, owner: i64, key: FileKey) -> Response {
    let driver = store.driver;
    let row = tokio::task::spawn_blocking(move || {
        let (column, value) = match key {
            FileKey::Id(id) => ("id", serde_json::Value::from(id)),
            FileKey::Uuid(id) => ("path", serde_json::Value::from(format!("uploads/{owner}/{id}"))),
        };
        DB::select(
            &format!("SELECT path FROM files WHERE {column} = ? AND user_id = ? AND disk = ? AND ready = 1 LIMIT 1"),
            &[value, owner.into(), driver.into()],
        )
    })
    .await;
    let rows = match row {
        Ok(Ok(rows)) => rows,
        Ok(Err(e)) => return ApiError::internal(e).into_response(),
        Err(e) => return ApiError::internal(e).into_response(),
    };
    let Some(path) = rows.first().and_then(|row| row["path"].as_str()) else {
        return missing();
    };
    let Some(key) = path.strip_prefix(&format!("uploads/{owner}/")) else {
        return missing();
    };
    if Uuid::parse_str(key).is_err() {
        return missing();
    }
    let Ok(_permit) = store.transfers.try_acquire() else {
        return unavailable();
    };
    match store.disk.get_bounded_async(path, MAX_BYTES).await {
        Ok(data) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CONTENT_DISPOSITION, "attachment"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::CACHE_CONTROL, "private, no-store"),
            ],
            data,
        )
            .into_response(),
        Err(_) if matches!(store.disk.exists_async(path).await, Ok(false)) => missing(),
        Err(_) => {
            *store.needs_write_check.lock().await = true;
            unavailable()
        }
    }
}
