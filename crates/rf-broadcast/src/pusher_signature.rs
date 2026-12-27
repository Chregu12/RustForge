use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::BTreeMap;

fn signer(secret: &str, message: &[u8]) -> Hmac<Sha256> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts a key of any size");
    mac.update(message);
    mac
}

pub(crate) fn sign(secret: &str, message: &str) -> String {
    hex::encode(signer(secret, message.as_bytes()).finalize().into_bytes())
}

pub(crate) fn verify(secret: &str, message: &str, signature: &str) -> bool {
    let mut bytes = [0; 32];
    hex::decode_to_slice(signature, &mut bytes).is_ok()
        && signer(secret, message.as_bytes())
            .verify_slice(&bytes)
            .is_ok()
}

pub(crate) fn rest_input(method: &str, path: &str, params: &BTreeMap<String, String>) -> String {
    let query = params
        .iter()
        .filter(|(key, _)| key.as_str() != "auth_signature")
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    format!("{method}\n{path}\n{query}")
}

pub(crate) fn channel_input(socket: &str, channel: &str, data: Option<&str>) -> String {
    match data {
        Some(data) => format!("{socket}:{channel}:{data}"),
        None => format!("{socket}:{channel}"),
    }
}
