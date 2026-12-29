//! Strict validation of encoded bytes and representability of JSON text.

use crate::validator::{Rule, RuleResult};
use async_trait::async_trait;
use encoding_rs::{Encoding, UTF_16BE, UTF_16LE};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
pub enum TextEncodingRule {
    Ascii,
    Latin1,
    Standard(&'static Encoding),
}

impl TextEncodingRule {
    pub fn new(label: &str) -> Option<Self> {
        match label.to_ascii_lowercase().as_str() {
            "ascii" | "us-ascii" => Some(Self::Ascii),
            "iso-8859-1" | "latin1" | "latin-1" => Some(Self::Latin1),
            _ => Encoding::for_label(label.as_bytes()).map(Self::Standard),
        }
    }

    /// Whether these bytes decode without replacement characters.
    pub fn check_bytes(&self, bytes: &[u8]) -> RuleResult {
        let valid = match self {
            Self::Ascii => bytes.is_ascii(),
            Self::Latin1 => true,
            Self::Standard(encoding) => encoding
                .decode_without_bom_handling_and_without_replacement(bytes)
                .is_some(),
        };
        valid.then_some(()).ok_or_else(|| self.message())
    }

    fn can_encode(&self, text: &str) -> bool {
        match self {
            Self::Ascii => text.is_ascii(),
            Self::Latin1 => text.chars().all(|value| u32::from(value) <= 0xff),
            Self::Standard(encoding) if *encoding == UTF_16BE || *encoding == UTF_16LE => true,
            Self::Standard(encoding) => !encoding.encode(text).2,
        }
    }
}

#[async_trait]
impl Rule for TextEncodingRule {
    fn name(&self) -> &str {
        "encoding"
    }

    async fn validate(&self, value: &Value, _: &HashMap<String, Value>) -> RuleResult {
        value
            .as_str()
            .is_some_and(|text| self.can_encode(text))
            .then_some(())
            .ok_or_else(|| self.message())
    }

    async fn validate_field(
        &self,
        _: &str,
        value: Option<&Value>,
        data: &HashMap<String, Value>,
    ) -> RuleResult {
        match value {
            Some(value) => self.validate(value, data).await,
            None => Ok(()),
        }
    }

    fn message(&self) -> String {
        "This value does not use the required encoding".to_owned()
    }
}
