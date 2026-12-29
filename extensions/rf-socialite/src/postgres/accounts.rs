use super::{storage_error, PostgresSocialiteStore};
use crate::{SocialAccount, SocialAccountStore, SocialiteError};
use async_trait::async_trait;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct TokenOwner {
    namespace: String,
    user_id: i64,
    provider: String,
    subject: String,
}

#[derive(Serialize, Deserialize)]
struct AccountTokens {
    owner: TokenOwner,
    access_token: String,
    refresh_token: Option<String>,
}

type AccountRow = (
    i64,
    i64,
    String,
    Option<OffsetDateTime>,
    OffsetDateTime,
    OffsetDateTime,
);

fn from_database_timestamp(value: OffsetDateTime) -> Result<Timestamp, SocialiteError> {
    Timestamp::from_nanosecond(value.unix_timestamp_nanos()).map_err(storage_error)
}

#[async_trait]
impl SocialAccountStore for PostgresSocialiteStore {
    async fn find(
        &self,
        provider: &str,
        provider_user_id: &str,
    ) -> Result<Option<SocialAccount>, SocialiteError> {
        let provider = provider.to_ascii_lowercase();
        let row = sqlx::query_as::<_, AccountRow>(
            "SELECT id, user_id, encrypted_tokens, expires_at, created_at, updated_at
             FROM rf_socialite_accounts
             WHERE namespace = $1 AND provider = $2 AND provider_user_id = $3",
        )
        .bind(&self.namespace)
        .bind(&provider)
        .bind(provider_user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_error)?;
        let Some((id, user_id, sealed, expires_at, created_at, updated_at)) = row else {
            return Ok(None);
        };

        let payload: AccountTokens = self.open(&sealed)?;
        let owner = TokenOwner {
            namespace: self.namespace.clone(),
            user_id,
            provider,
            subject: provider_user_id.to_owned(),
        };
        if payload.owner != owner {
            return Err(SocialiteError::OAuthError(
                "Invalid stored Socialite account".into(),
            ));
        }
        Ok(Some(SocialAccount {
            id,
            user_id,
            provider: owner.provider,
            provider_user_id: owner.subject,
            access_token: payload.access_token,
            refresh_token: payload.refresh_token,
            expires_at: expires_at.map(from_database_timestamp).transpose()?,
            created_at: from_database_timestamp(created_at)?,
            updated_at: from_database_timestamp(updated_at)?,
        }))
    }

    async fn insert_if_absent(
        &self,
        account: SocialAccount,
    ) -> Result<SocialAccount, SocialiteError> {
        if account.user_id <= 0
            || account.provider.trim().is_empty()
            || account.provider_user_id.trim().is_empty()
            || account.access_token.is_empty()
        {
            return Err(SocialiteError::OAuthError(
                "Invalid Socialite account".into(),
            ));
        }
        let payload = AccountTokens {
            owner: TokenOwner {
                namespace: self.namespace.clone(),
                user_id: account.user_id,
                provider: account.provider.to_ascii_lowercase(),
                subject: account.provider_user_id,
            },
            access_token: account.access_token,
            refresh_token: account.refresh_token,
        };
        let sealed = self.seal(&payload)?;
        sqlx::query(
            "INSERT INTO rf_socialite_accounts
                (namespace, user_id, provider, provider_user_id, encrypted_tokens, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (namespace, provider, provider_user_id) DO NOTHING",
        )
        .bind(&payload.owner.namespace)
        .bind(payload.owner.user_id)
        .bind(&payload.owner.provider)
        .bind(&payload.owner.subject)
        .bind(sealed)
        .bind(
            account
                .expires_at
                .map(|timestamp| {
                    OffsetDateTime::from_unix_timestamp_nanos(timestamp.as_nanosecond())
                })
                .transpose()
                .map_err(storage_error)?,
        )
        .execute(&self.pool)
        .await
        .map_err(storage_error)?;
        // A separate statement sees the committed winner after an INSERT conflict,
        // including when the winner was not visible at the start of that INSERT.
        self.find(&payload.owner.provider, &payload.owner.subject)
            .await?
            .ok_or_else(|| SocialiteError::OAuthError("Socialite account was removed".into()))
    }
}
