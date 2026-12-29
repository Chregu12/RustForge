use jsonwebtoken::{
    decode, encode, errors::ErrorKind, get_current_timestamp, Algorithm, DecodingKey, EncodingKey,
    Header, Validation,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct MailToken<T, A> {
    #[serde(flatten)]
    claims: T,
    aud: A,
}

pub(crate) fn issue<T: Serialize>(
    claims: &T,
    audience: &'static str,
    secret: &[u8],
) -> jsonwebtoken::errors::Result<String> {
    encode(
        &Header::new(Algorithm::HS256),
        &MailToken {
            claims,
            aud: audience,
        },
        &EncodingKey::from_secret(secret),
    )
}

pub(crate) fn verify<T: DeserializeOwned>(
    token: &str,
    audience: &str,
    secret: &[u8],
    expiration: impl FnOnce(&T) -> usize,
) -> jsonwebtoken::errors::Result<T> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 0;
    validation.set_audience(&[audience]);
    validation.set_required_spec_claims(&["exp", "aud"]);

    let claims =
        decode::<MailToken<T, String>>(token, &DecodingKey::from_secret(secret), &validation)?
            .claims
            .claims;
    if expiration(&claims) as u64 <= get_current_timestamp() {
        return Err(ErrorKind::ExpiredSignature.into());
    }
    Ok(claims)
}
