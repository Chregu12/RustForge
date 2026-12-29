use serde::Deserialize;

use crate::{driver::Result, SocialiteError};

/// A completed Slack installation. Store its credentials on the server.
pub struct SlackBotInstallation {
    pub team_id: Option<String>,
    pub enterprise_id: Option<String>,
    pub bot_user_id: String,
    pub scopes: Vec<String>,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: Option<u64>,
}

impl SlackBotInstallation {
    pub(crate) fn parse(value: serde_json::Value) -> Result<Self> {
        #[derive(Deserialize)]
        struct Workspace {
            id: String,
        }

        #[derive(Deserialize)]
        struct Installation {
            ok: bool,
            team: Option<Workspace>,
            enterprise: Option<Workspace>,
            bot_user_id: String,
            scope: String,
            token_type: String,
            access_token: String,
            refresh_token: Option<String>,
            expires_in: Option<u64>,
        }

        let invalid = || SocialiteError::OAuthError("Invalid Slack installation response".into());
        let installation: Installation = serde_json::from_value(value).map_err(|_| invalid())?;
        let team_id = installation.team.map(|workspace| workspace.id);
        let enterprise_id = installation.enterprise.map(|enterprise| enterprise.id);
        if !installation.ok
            || installation.token_type != "bot"
            || installation.bot_user_id.is_empty()
            || installation.access_token.is_empty()
            || (team_id.as_deref().is_none_or(str::is_empty)
                && enterprise_id.as_deref().is_none_or(str::is_empty))
        {
            return Err(invalid());
        }
        Ok(Self {
            team_id,
            enterprise_id,
            bot_user_id: installation.bot_user_id,
            scopes: installation
                .scope
                .split(',')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            access_token: installation.access_token,
            refresh_token: installation.refresh_token,
            expires_in: installation.expires_in,
        })
    }
}
