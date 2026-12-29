//! OpenID Connect ID token validation with a configured issuer and JWKS URI.

use crate::driver::{endpoint, provider_json, Result, SocialiteError};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{
    decode, decode_header,
    jwk::{AlgorithmParameters, JwkSet, KeyAlgorithm, KeyOperations, PublicKeyUse},
    Algorithm, DecodingKey, Validation,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Clone)]
pub struct OpenIdValidation {
    issuer: String,
    jwks: url::Url,
}

impl OpenIdValidation {
    /// Configure the issuer identifier and its trusted JWKS endpoint.
    pub fn new(issuer: &str, jwks_uri: &str) -> Result<Self> {
        let url = endpoint(issuer)?;
        if url.query().is_some() {
            return Err(invalid());
        }
        let jwks = endpoint(jwks_uri)?;
        if url.scheme() == "https" && jwks.scheme() != "https" {
            return Err(invalid());
        }
        Ok(Self {
            issuer: issuer.to_owned(),
            jwks,
        })
    }

    /// Load the issuer's OpenID discovery metadata and pin its JWKS endpoint.
    /// Supply an issuer from trusted application configuration.
    pub async fn discover(issuer: &str) -> Result<Self> {
        let mut discovery = endpoint(issuer)?;
        if discovery.query().is_some() {
            return Err(invalid());
        }
        discovery
            .path_segments_mut()
            .map_err(|_| invalid())?
            .pop_if_empty()
            .extend([".well-known", "openid-configuration"]);
        let client = rf_tls::http_client_builder_for(&discovery)
            .map_err(|_| invalid())?
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|_| invalid())?;
        #[derive(Deserialize)]
        struct Metadata {
            issuer: String,
            jwks_uri: String,
            id_token_signing_alg_values_supported: Vec<String>,
        }
        let metadata: Metadata = provider_json(client.get(discovery)).await?;
        if metadata.issuer != issuer
            || !metadata
                .id_token_signing_alg_values_supported
                .iter()
                .any(|alg| alg == "RS256")
        {
            return Err(invalid());
        }
        let config = Self::new(issuer, &metadata.jwks_uri)?;
        if issuer.starts_with("https:") && config.jwks.scheme() != "https" {
            return Err(invalid());
        }
        Ok(config)
    }

    pub(crate) fn registration(&self) -> (&str, &str) {
        (&self.issuer, self.jwks.as_str())
    }

    pub(crate) async fn verify(
        &self,
        client: &reqwest::Client,
        audience: &str,
        nonce: &str,
        access_token: &str,
        id_token: &str,
    ) -> Result<String> {
        let header = decode_header(id_token).map_err(|_| invalid())?;
        let kid = header
            .kid
            .as_deref()
            .filter(|kid| !kid.is_empty())
            .ok_or_else(invalid)?;
        if header.alg != Algorithm::RS256 {
            return Err(invalid());
        }
        let keys: JwkSet = provider_json(client.get(self.jwks.clone())).await?;
        let mut matching = keys
            .keys
            .iter()
            .filter(|key| key.common.key_id.as_deref() == Some(kid));
        let key = matching.next().ok_or_else(invalid)?;
        if matching.next().is_some()
            || !matches!(key.algorithm, AlgorithmParameters::RSA(_))
            || key
                .common
                .key_algorithm
                .as_ref()
                .is_some_and(|alg| *alg != KeyAlgorithm::RS256)
            || key
                .common
                .public_key_use
                .as_ref()
                .is_some_and(|usage| *usage != PublicKeyUse::Signature)
            || key
                .common
                .key_operations
                .as_ref()
                .is_some_and(|ops| !ops.contains(&KeyOperations::Verify))
        {
            return Err(invalid());
        }
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[audience]);
        validation.set_required_spec_claims(&["iss", "aud", "sub", "exp"]);
        validation.validate_nbf = true;
        validation.leeway = 30;
        let key = DecodingKey::from_jwk(key).map_err(|_| invalid())?;
        let claims = decode::<Claims>(id_token, &key, &validation)
            .map_err(|_| invalid())?
            .claims;
        let single_audience = match &claims.aud {
            Audience::One(value) => value == audience,
            Audience::Many(values) => values.len() == 1 && values[0] == audience,
        };
        if claims.nonce != nonce
            || claims.sub.is_empty()
            || claims.iat > claims.exp
            || claims.iat > jsonwebtoken::get_current_timestamp().saturating_add(30)
            || (!single_audience && claims.azp.as_deref() != Some(audience))
            || claims.azp.as_deref().is_some_and(|azp| azp != audience)
            || claims.at_hash.as_deref().is_some_and(|expected| {
                expected != URL_SAFE_NO_PAD.encode(&Sha256::digest(access_token.as_bytes())[..16])
            })
        {
            return Err(invalid());
        }
        Ok(claims.sub)
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    aud: Audience,
    azp: Option<String>,
    nonce: String,
    iat: u64,
    exp: u64,
    at_hash: Option<String>,
}

pub(crate) fn nonce(state: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"rustforge:oidc-nonce:");
    hasher.update(state.as_bytes());
    URL_SAFE_NO_PAD.encode(hasher.finalize())
}

fn invalid() -> SocialiteError {
    SocialiteError::OAuthError("Invalid OpenID Connect ID token or registration".into())
}
