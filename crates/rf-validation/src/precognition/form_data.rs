use serde_json::{Map, Value};

/// Convert standard bracket names to the validator's dotted field paths.
pub(crate) fn path(name: &str) -> Option<Vec<&str>> {
    let mut segments = Vec::new();
    let mut parts = name.split('[');
    segments.push(parts.next()?);
    for part in parts {
        segments.push(part.strip_suffix(']')?);
    }
    if segments.len() == 1 {
        segments = name.split('.').collect();
    }
    (segments.len() <= 16
        && !segments[0].is_empty()
        && segments.iter().all(|s| {
            s.len() <= 128
                && s.bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        }))
    .then_some(segments)
}

/// Insert an ordinary FormData string while rejecting duplicate values and
/// object/array collisions. Index bounds avoid large sparse allocations.
pub(crate) fn insert(root: &mut Value, path: &[&str], value: String) -> Option<()> {
    let mut current = root;
    for (index, segment) in path.iter().copied().enumerate() {
        let array = index != 0 && segment.bytes().all(|byte| byte.is_ascii_digit());
        if array {
            if current.is_null() {
                *current = Value::Array(Vec::new());
            }
            let entries = current.as_array_mut()?;
            let position = if segment.is_empty() {
                entries.len()
            } else {
                let position = segment.parse::<usize>().ok()?;
                if segment != position.to_string() {
                    return None;
                }
                position
            };
            if position >= 64 {
                return None;
            }
            if entries.len() <= position {
                entries.resize(position + 1, Value::Null);
            }
            current = &mut entries[position];
        } else {
            if current.is_null() {
                *current = Value::Object(Map::new());
            }
            current = current
                .as_object_mut()?
                .entry(segment)
                .or_insert(Value::Null);
        }
    }
    if !current.is_null() {
        return None;
    }
    *current = Value::String(value);
    Some(())
}
