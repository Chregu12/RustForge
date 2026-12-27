//! Assemble bounded Gemini GenerateContent function argument fragments.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::{AiError, AiResult};

#[derive(Default)]
pub(super) struct Calls {
    pending: Option<Pending>,
    pub(super) parts: Vec<Value>,
}

struct Pending {
    name: String,
    id: Option<String>,
    signature: Option<String>,
    args: Value,
    paths: HashMap<Vec<Component>, bool>,
}

impl Calls {
    pub(super) fn feed(&mut self, part: &Value) -> AiResult<()> {
        if part["thought"] == true {
            return Ok(());
        }
        let Some(call) = part.get("functionCall") else {
            if part["text"].is_string() {
                if self.pending.is_some() {
                    return Err(invalid());
                }
                self.parts.push(part.clone());
            }
            return Ok(());
        };
        if self.pending.is_none()
            && call["willContinue"] != true
            && call.get("partialArgs").is_none()
        {
            self.parts.push(part.clone());
            return Ok(());
        }
        let mut pending = match self.pending.take() {
            Some(pending) => pending,
            None => Pending {
                name: call["name"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(invalid)?
                    .into(),
                id: call["id"].as_str().map(str::to_owned),
                signature: None,
                args: json!({}),
                paths: HashMap::new(),
            },
        };
        if call["name"]
            .as_str()
            .is_some_and(|name| name != pending.name)
            || call["id"]
                .as_str()
                .is_some_and(|id| pending.id.as_deref().is_some_and(|previous| previous != id))
        {
            return Err(invalid());
        }
        if pending.id.is_none() {
            pending.id = call["id"].as_str().map(str::to_owned);
        }
        if let Some(signature) = part["thoughtSignature"].as_str() {
            if pending
                .signature
                .as_deref()
                .is_some_and(|previous| previous != signature)
            {
                return Err(invalid());
            }
            pending.signature = Some(signature.into());
        }
        if let Some(args) = call.get("args") {
            if !args.is_object() || !pending.paths.is_empty() || pending.args != json!({}) {
                return Err(invalid());
            }
            pending.args = args.clone();
        }
        if let Some(args) = call.get("partialArgs") {
            for fragment in args.as_array().ok_or_else(invalid)? {
                pending.fragment(fragment)?;
            }
        }
        if call["willContinue"] == true {
            self.pending = Some(pending);
        } else {
            if pending.paths.values().any(|continued| *continued) {
                return Err(invalid());
            }
            let mut result = json!({"functionCall":{"name":pending.name,"args":pending.args}});
            if let Some(id) = pending.id {
                result["functionCall"]["id"] = json!(id);
            }
            if let Some(signature) = pending.signature {
                result["thoughtSignature"] = json!(signature);
            }
            self.parts.push(result);
        }
        Ok(())
    }

    pub(super) fn finish(self) -> AiResult<Vec<Value>> {
        if self.pending.is_some() {
            return Err(invalid());
        }
        Ok(self.parts)
    }
}

impl Pending {
    fn fragment(&mut self, fragment: &Value) -> AiResult<()> {
        let path = parse_path(fragment["jsonPath"].as_str().ok_or_else(invalid)?)?;
        if self.paths.len() >= 512 && !self.paths.contains_key(&path) {
            return Err(invalid());
        }
        let continuing = self
            .paths
            .insert(path.clone(), fragment["willContinue"] == true);
        if continuing == Some(false) {
            return Err(invalid());
        }
        let mut found = ["stringValue", "numberValue", "boolValue", "nullValue"]
            .into_iter()
            .filter_map(|kind| fragment.get(kind).map(|value| (kind, value)));
        let (kind, delta) = found.next().ok_or_else(invalid)?;
        let correct_type = match kind {
            "stringValue" => delta.is_string(),
            "numberValue" => delta.is_number(),
            "boolValue" => delta.is_boolean(),
            _ => delta.is_null(),
        };
        if !correct_type
            || found.next().is_some()
            || (fragment["willContinue"] == true && !delta.is_string())
        {
            return Err(invalid());
        }
        let mut destination = &mut self.args;
        for piece in path {
            destination = match piece {
                Component::Key(key) => {
                    if destination.is_null() {
                        *destination = json!({});
                    }
                    destination
                        .as_object_mut()
                        .ok_or_else(invalid)?
                        .entry(key)
                        .or_insert(Value::Null)
                }
                Component::Index(index) => {
                    if destination.is_null() {
                        *destination = json!([]);
                    }
                    let values = destination.as_array_mut().ok_or_else(invalid)?;
                    if index > values.len() {
                        return Err(invalid());
                    }
                    if index == values.len() {
                        values.push(Value::Null);
                    }
                    &mut values[index]
                }
            };
        }
        if continuing == Some(true) {
            let Value::String(text) = destination else {
                return Err(invalid());
            };
            text.push_str(delta.as_str().ok_or_else(invalid)?);
        } else if destination.is_null() {
            *destination = delta.clone();
        } else {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Component {
    Key(String),
    Index(usize),
}

fn parse_path(path: &str) -> AiResult<Vec<Component>> {
    let mut rest = path
        .strip_prefix('$')
        .filter(|_| path.len() <= 1024)
        .ok_or_else(invalid)?;
    let mut result = Vec::new();
    while !rest.is_empty() {
        if result.len() == 16 {
            return Err(invalid());
        }
        if let Some(value) = rest.strip_prefix('.') {
            let end = value.find(['.', '[']).unwrap_or(value.len());
            let key = &value[..end];
            if key.is_empty()
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return Err(invalid());
            }
            result.push(Component::Key(key.into()));
            rest = &value[end..];
        } else if let Some(value) = rest.strip_prefix('[') {
            if value.starts_with('"') {
                let mut decoder = serde_json::Deserializer::from_str(value).into_iter::<String>();
                let key = decoder.next().ok_or_else(invalid)?.map_err(|_| invalid())?;
                rest = value[decoder.byte_offset()..]
                    .strip_prefix(']')
                    .ok_or_else(invalid)?;
                result.push(Component::Key(key));
            } else {
                let (index, suffix) = value.split_once(']').ok_or_else(invalid)?;
                let index = index
                    .parse::<usize>()
                    .ok()
                    .filter(|index| *index < 256)
                    .ok_or_else(invalid)?;
                result.push(Component::Index(index));
                rest = suffix;
            }
        } else {
            return Err(invalid());
        }
    }
    if !matches!(result.first(), Some(Component::Key(_))) {
        return Err(invalid());
    }
    Ok(result)
}

fn invalid() -> AiError {
    AiError::Serialization("invalid Gemini streamed tool arguments".into())
}
