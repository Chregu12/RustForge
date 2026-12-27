//! Persistent work for unauthenticated password reset and verification requests.
//! The request path never calls the mail transport. A job only contains a bucket
//! digest, an optional account reference and delivery metadata, never a raw link.
use super::{deadline, digest, storage_error, AuthError, AuthResult, AuthService, Notice};
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

const LEASE_SECONDS: i64 = 60;
const MAX_ATTEMPTS: i64 = 5;

impl AuthService {
    /// Leave delivery of public reset and verification requests to a separate
    /// worker calling [Self::dispatch_pending_notifications]. The default
    /// additionally starts a bounded best-effort attempt after each enqueue.
    #[must_use]
    pub fn with_external_notice_worker(mut self) -> Self {
        self.notice_slots = None;
        self
    }

    pub(crate) async fn queue_notice(&self, email: &str, purpose: Notice) -> AuthResult<()> {
        if self.notifications.is_none() {
            return Err(AuthError::StoreUnavailable);
        }
        let pool = &self.browser()?.pool;
        let expires = deadline(match purpose {
            Notice::ResetPassword => self.config.password_reset_lifetime,
            Notice::VerifyEmail => self.config.email_verification_lifetime,
        })?;
        let request = Uuid::new_v4().to_string();
        // Do the same write for absent and already verified accounts. Capture
        // eligibility now so later registration cannot activate an old request.
        sqlx::query(
            "INSERT INTO rf_browser_notice_jobs
                (request_id,bucket,purpose,user_id,generation,expires_at,available_at)
             SELECT $1,$2,$3,u.id,u.generation,$4,$5 FROM (SELECT 1) AS anchor
             LEFT JOIN rf_browser_users u ON u.email=$6 AND ($3='reset' OR u.verified=0)
             WHERE TRUE
             ON CONFLICT(bucket) DO UPDATE SET
                request_id=excluded.request_id,user_id=excluded.user_id,
                generation=excluded.generation,expires_at=excluded.expires_at,
                available_at=excluded.available_at,attempts=0,lease=''",
        )
        .bind(&request)
        .bind(digest(&format!("{}\0{email}", purpose.category())))
        .bind(purpose.category())
        .bind(expires)
        .bind(OffsetDateTime::now_utc().unix_timestamp())
        .bind(email)
        .execute(pool)
        .await
        .map_err(storage_error)?;

        if let Some(permit) = self
            .notice_slots
            .as_ref()
            .and_then(|slots| slots.clone().try_acquire_owned().ok())
        {
            let service = self.clone();
            tokio::spawn(async move {
                let _permit = permit;
                // The durable job is recoverable after saturation, task loss
                // or transport errors. No delivery status reaches the caller.
                let _ = service.try_deliver_notice(&request).await;
            });
        }
        Ok(())
    }

    /// Process at most 100 due jobs in one call. Returns the number finalized,
    /// including no-op jobs for unknown accounts. Run periodically on a worker
    /// using the same database, settings and sink as the HTTP servers.
    pub async fn dispatch_pending_notifications(&self, limit: usize) -> AuthResult<usize> {
        if self.notifications.is_none() {
            return Err(AuthError::StoreUnavailable);
        }
        let due: Vec<String> = sqlx::query_scalar(
            "SELECT request_id FROM rf_browser_notice_jobs
             WHERE available_at<=$1 AND expires_at>$1 AND attempts<$2
             ORDER BY available_at,request_id LIMIT $3",
        )
        .bind(OffsetDateTime::now_utc().unix_timestamp())
        .bind(MAX_ATTEMPTS)
        .bind(limit.min(100) as i64)
        .fetch_all(&self.browser()?.pool)
        .await
        .map_err(storage_error)?;
        let mut finalized = 0;
        let mut error = None;
        for request in due {
            match self.try_deliver_notice(&request).await {
                Ok(true) => finalized += 1,
                Ok(false) => {}
                Err(cause) => error = Some(cause),
            }
        }
        error.map_or(Ok(finalized), Err)
    }

    /// Unexpired requests that exhausted delivery attempts. For worker health
    /// monitoring only. Expired rows are removed by [Self::prune_expired].
    pub async fn failed_notification_count(&self) -> AuthResult<i64> {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM rf_browser_notice_jobs WHERE attempts>=$1
             AND available_at<=$2 AND expires_at>$2",
        )
        .bind(MAX_ATTEMPTS)
        .bind(OffsetDateTime::now_utc().unix_timestamp())
        .fetch_one(&self.browser()?.pool)
        .await
        .map_err(storage_error)
    }

    async fn try_deliver_notice(&self, request: &str) -> AuthResult<bool> {
        let sink = self
            .notifications
            .as_ref()
            .ok_or(AuthError::StoreUnavailable)?;
        let pool = &self.browser()?.pool;
        let lease = Uuid::new_v4().to_string();
        let claimed = sqlx::query(
            "UPDATE rf_browser_notice_jobs SET lease=$1,available_at=$2,attempts=attempts+1
             WHERE request_id=$3 AND available_at<=$4 AND expires_at>$4 AND attempts<$5
             RETURNING purpose,expires_at",
        )
        .bind(&lease)
        .bind(deadline(LEASE_SECONDS)?)
        .bind(request)
        .bind(OffsetDateTime::now_utc().unix_timestamp())
        .bind(MAX_ATTEMPTS)
        .fetch_optional(pool)
        .await
        .map_err(storage_error)?;
        let Some(job) = claimed else {
            return Ok(false);
        };
        let purpose = match job
            .try_get::<String, _>("purpose")
            .map_err(storage_error)?
            .as_str()
        {
            "reset" => Notice::ResetPassword,
            "verify" => Notice::VerifyEmail,
            _ => return Err(AuthError::InvalidConfiguration),
        };
        let expiry: i64 = job.try_get("expires_at").map_err(storage_error)?;
        let mut tx = pool.begin().await.map_err(storage_error)?;
        // Serialize with password and email changes. A missing account,
        // stale generation, superseded lease or completed verification is a no-op.
        let owner = sqlx::query(
            "UPDATE rf_browser_users SET generation=generation
             WHERE id=(SELECT user_id FROM rf_browser_notice_jobs
                 WHERE request_id=$1 AND lease=$2 AND expires_at>$3)
             AND generation=(SELECT generation FROM rf_browser_notice_jobs WHERE request_id=$1)
             AND ($4='reset' OR verified=0) RETURNING id,email",
        )
        .bind(request)
        .bind(&lease)
        .bind(OffsetDateTime::now_utc().unix_timestamp())
        .bind(purpose.category())
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage_error)?;
        if let Some(row) = owner {
            let user: String = row.try_get("id").map_err(storage_error)?;
            let email: String = row.try_get("email").map_err(storage_error)?;
            let token = self.generate_token();
            let hash = digest(&token);
            // A revocation may have removed the job while the account lock
            // waited. Check its lease again in a fresh statement before issuing.
            let issued = sqlx::query(
                "INSERT INTO rf_browser_tokens (user_id,purpose,digest,expires_at)
                 SELECT $1,$2,$3,$4 WHERE EXISTS (
                     SELECT 1 FROM rf_browser_notice_jobs
                     WHERE request_id=$5 AND lease=$6 AND expires_at>$7
                 )
                 ON CONFLICT(user_id,purpose) DO UPDATE SET
                 digest=excluded.digest, expires_at=excluded.expires_at",
            )
            .bind(user)
            .bind(purpose.category())
            .bind(&hash)
            .bind(expiry)
            .bind(request)
            .bind(&lease)
            .bind(OffsetDateTime::now_utc().unix_timestamp())
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?;
            tx.commit().await.map_err(storage_error)?;
            // Never hold a transaction while contacting a mail transport.
            if issued.rows_affected() == 1 && sink.send(purpose, &email, &token).await.is_err() {
                sqlx::query("DELETE FROM rf_browser_tokens WHERE digest=$1")
                    .bind(&hash)
                    .execute(pool)
                    .await
                    .map_err(storage_error)?;
                return Err(AuthError::StoreUnavailable);
            }
        } else {
            tx.commit().await.map_err(storage_error)?;
        }
        sqlx::query("DELETE FROM rf_browser_notice_jobs WHERE request_id=$1 AND lease=$2")
            .bind(request)
            .bind(lease)
            .execute(pool)
            .await
            .map_err(storage_error)?;
        Ok(true)
    }
}
