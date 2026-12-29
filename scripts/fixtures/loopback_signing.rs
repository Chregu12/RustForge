//! Fresh signing material for loopback issuer tests. The key never leaves this process.
use aws_lc_rs::{
    encoding::{AsDer, Pkcs8V1Der},
    rsa::{KeyPair, KeySize},
    signature::KeyPair as _,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use jsonwebtoken::EncodingKey;
use serde_json::{json, Value};

pub fn signing_key(kid: &str) -> (EncodingKey, Value) {
    let pair = KeyPair::generate(KeySize::Rsa2048).unwrap();
    let public = pair.public_key();
    let jwk = json!({
        "kty": "RSA",
        "kid": kid,
        "alg": "RS256",
        "use": "sig",
        "n": URL_SAFE_NO_PAD.encode(public.modulus().big_endian_without_leading_zero()),
        "e": URL_SAFE_NO_PAD.encode(public.exponent().big_endian_without_leading_zero()),
    });
    let der: Pkcs8V1Der<'_> = pair.as_der().unwrap();
    let private = pem::encode(&pem::Pem::new("PRIVATE KEY", der.as_ref()));
    (EncodingKey::from_rsa_pem(private.as_bytes()).unwrap(), jwk)
}
