//! OAuth2 provider configurations

mod facebook;
mod generic;
mod github;
mod google;
mod twitter;

pub use facebook::FacebookProvider;
pub use generic::GenericProvider;
pub use github::GitHubProvider;
pub use google::GoogleProvider;
pub use twitter::TwitterProvider;

/// OAuth2 provider
#[derive(Debug, Clone)]
pub enum Provider {
    GitHub,
    Google,
    Facebook,
    Twitter,
    GitLab,
    Bitbucket,
    LinkedInOpenId,
    SlackOpenId,
    SlackBot,
    Generic(GenericProvider),
}

impl Provider {
    /// Get provider name
    pub fn name(&self) -> &str {
        match self {
            Provider::GitHub => "github",
            Provider::Google => "google",
            Provider::Facebook => "facebook",
            Provider::Twitter => "twitter",
            Provider::GitLab => "gitlab",
            Provider::Bitbucket => "bitbucket",
            Provider::LinkedInOpenId => "linkedin-openid",
            Provider::SlackOpenId => "slack-openid",
            Provider::SlackBot => "slack-bot",
            Provider::Generic(p) => &p.name,
        }
    }

    /// Get authorization URL
    pub fn authorize_url(&self) -> String {
        match self {
            Provider::GitHub => GitHubProvider::authorize_url(),
            Provider::Google => GoogleProvider::authorize_url(),
            Provider::Facebook => FacebookProvider::authorize_url(),
            Provider::Twitter => TwitterProvider::authorize_url(),
            Provider::GitLab => "https://gitlab.com/oauth/authorize".to_owned(),
            Provider::Bitbucket => "https://bitbucket.org/site/oauth2/authorize".to_owned(),
            Provider::LinkedInOpenId => {
                "https://www.linkedin.com/oauth/v2/authorization".to_owned()
            }
            Provider::SlackOpenId => "https://slack.com/openid/connect/authorize".to_owned(),
            Provider::SlackBot => "https://slack.com/oauth/v2/authorize".to_owned(),
            Provider::Generic(p) => p.authorize_url.clone(),
        }
    }

    /// Get token URL
    pub fn token_url(&self) -> String {
        match self {
            Provider::GitHub => GitHubProvider::token_url(),
            Provider::Google => GoogleProvider::token_url(),
            Provider::Facebook => FacebookProvider::token_url(),
            Provider::Twitter => TwitterProvider::token_url(),
            Provider::GitLab => "https://gitlab.com/oauth/token".to_owned(),
            Provider::Bitbucket => "https://bitbucket.org/site/oauth2/access_token".to_owned(),
            Provider::LinkedInOpenId => "https://www.linkedin.com/oauth/v2/accessToken".to_owned(),
            Provider::SlackOpenId => "https://slack.com/api/openid.connect.token".to_owned(),
            Provider::SlackBot => "https://slack.com/api/oauth.v2.access".to_owned(),
            Provider::Generic(p) => p.token_url.clone(),
        }
    }

    /// Get user info URL
    pub fn user_url(&self) -> String {
        match self {
            Provider::GitHub => GitHubProvider::user_url(),
            Provider::Google => GoogleProvider::user_url(),
            Provider::Facebook => FacebookProvider::user_url(),
            Provider::Twitter => TwitterProvider::user_url(),
            Provider::GitLab => "https://gitlab.com/api/v4/user".to_owned(),
            Provider::Bitbucket => "https://api.bitbucket.org/2.0/user".to_owned(),
            Provider::LinkedInOpenId => "https://api.linkedin.com/v2/userinfo".to_owned(),
            Provider::SlackOpenId => "https://slack.com/api/openid.connect.userInfo".to_owned(),
            Provider::SlackBot => "https://slack.com/api/auth.test".to_owned(),
            Provider::Generic(p) => p.user_url.clone(),
        }
    }

    /// Get default scopes
    pub fn default_scopes(&self) -> Vec<String> {
        match self {
            Provider::GitHub => GitHubProvider::default_scopes(),
            Provider::Google => GoogleProvider::default_scopes(),
            Provider::Facebook => FacebookProvider::default_scopes(),
            Provider::Twitter => TwitterProvider::default_scopes(),
            Provider::GitLab => vec!["read_user".into()],
            // Bitbucket takes the authorized scopes from its consumer registration.
            Provider::Bitbucket => Vec::new(),
            Provider::SlackBot => Vec::new(),
            Provider::LinkedInOpenId | Provider::SlackOpenId => {
                vec!["openid".into(), "profile".into(), "email".into()]
            }
            Provider::Generic(p) => p.scopes.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_provider_name() {
        assert_eq!(Provider::GitHub.name(), "github");
        assert_eq!(Provider::Google.name(), "google");
        assert_eq!(Provider::Facebook.name(), "facebook");
        assert_eq!(Provider::Twitter.name(), "twitter");
    }

    #[test]
    fn test_provider_urls() {
        assert!(Provider::GitHub.authorize_url().contains("github.com"));
        assert!(Provider::Google.authorize_url().contains("google.com"));
    }
}
