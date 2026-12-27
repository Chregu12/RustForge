//! Durable per-principal platform follow-up subscriptions.

use super::{Converse, ConverseError, Principal};

impl Converse {
    /// Enable or disable follow-up processing for an authorized platform thread.
    /// The principal must be the trusted platform identity for this bot binding.
    pub async fn set_subscribed(
        &self,
        bot: &str,
        connection: &str,
        principal: &Principal,
        thread: &str,
        enabled: bool,
    ) -> Result<(), ConverseError> {
        self.validate_subscription(bot, connection, principal, thread)?;
        let sql = if enabled {
            "INSERT INTO rf_converse_subscriptions(bot,connection,tenant,owner,thread_key)
             VALUES (?,?,?,?,?) ON CONFLICT DO NOTHING"
        } else {
            "DELETE FROM rf_converse_subscriptions
             WHERE bot=? AND connection=? AND tenant=? AND owner=? AND thread_key=?"
        };
        sqlx::query(sql)
            .bind(bot)
            .bind(connection)
            .bind(&principal.tenant)
            .bind(&principal.owner)
            .bind(thread)
            .execute(&self.store.pool)
            .await?;
        Ok(())
    }

    pub async fn is_subscribed(
        &self,
        bot: &str,
        connection: &str,
        principal: &Principal,
        thread: &str,
    ) -> Result<bool, ConverseError> {
        self.validate_subscription(bot, connection, principal, thread)?;
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM rf_converse_subscriptions
             WHERE bot=? AND connection=? AND tenant=? AND owner=? AND thread_key=?)",
        )
        .bind(bot)
        .bind(connection)
        .bind(&principal.tenant)
        .bind(&principal.owner)
        .bind(thread)
        .fetch_one(&self.store.pool)
        .await?)
    }

    fn validate_subscription(
        &self,
        bot: &str,
        connection: &str,
        principal: &Principal,
        thread: &str,
    ) -> Result<(), ConverseError> {
        if !self.bindings.contains_key(&(bot.into(), connection.into()))
            || [principal.tenant.as_str(), principal.owner.as_str(), thread]
                .into_iter()
                .any(|value| value.trim().is_empty() || value.len() > 512)
        {
            return Err(ConverseError::Configuration);
        }
        Ok(())
    }
}
