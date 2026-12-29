//! Traversal for dynamic API payloads and configuration trees. Typed models
//! should prefer ordinary Rust field selectors on `Collection<T>`.
use crate::{Collection, KeyedCollection};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, fmt};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataError {
    InvalidPath,
    WrongType,
    Limit,
    Missing,
    Conflict,
}
impl fmt::Display for DataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidPath => "invalid data path",
            Self::WrongType => "incompatible value for data path",
            Self::Limit => "data path exceeds the traversal or allocation limit",
            Self::Missing => "required key is absent",
            Self::Conflict => "conflicting paths in flattened data",
        })
    }
}
impl std::error::Error for DataError {}

#[derive(Clone, Debug)]
enum Part {
    Name(String),
    Index(usize),
    Any,
    First,
    Last,
}
const MAX_DEPTH: usize = 64;
const MAX_GROWTH: usize = 16_384;

fn index(key: &str) -> bool {
    !key.is_empty()
        && (key == "0" || !key.starts_with('0'))
        && key.bytes().all(|c| c.is_ascii_digit())
}
fn parse(path: &str) -> Result<Vec<Part>, DataError> {
    if path.len() > 8192 {
        return Err(DataError::Limit);
    }
    let mut parts = Vec::new();
    let mut key = String::new();
    let mut literal = false;
    let mut chars = path.chars();
    loop {
        let current = chars.next();
        match current {
            Some('\\') => {
                literal = true;
                key.push(chars.next().ok_or(DataError::InvalidPath)?);
            }
            Some('.') | None => {
                if parts.len() >= MAX_DEPTH {
                    return Err(DataError::Limit);
                }
                let name = std::mem::take(&mut key);
                parts.push(match name.as_str() {
                    "*" if !literal => Part::Any,
                    "{first}" if !literal => Part::First,
                    "{last}" if !literal => Part::Last,
                    k if !literal && index(k) => {
                        Part::Index(k.parse().map_err(|_| DataError::Limit)?)
                    }
                    _ => Part::Name(name),
                });
                literal = false;
                if current.is_none() {
                    break;
                }
            }
            Some(c) => key.push(c),
        }
    }
    if parts.len() > MAX_DEPTH {
        return Err(DataError::Limit);
    }
    Ok(parts)
}

fn edge(part: &Part, value: &Value) -> Option<Part> {
    let first = matches!(part, Part::First);
    match value {
        Value::Array(a) if !a.is_empty() => Some(Part::Index(if first { 0 } else { a.len() - 1 })),
        Value::Object(o) => {
            let k = if first {
                o.keys().next()
            } else {
                o.keys().next_back()
            }?;
            Some(Part::Name(k.clone()))
        }
        _ => None,
    }
}

fn child<'a>(value: &'a Value, part: &Part) -> Option<&'a Value> {
    match part {
        Part::Index(i) if value.is_object() => value.get(i.to_string()),
        Part::Index(i) => value.get(*i),
        Part::Name(k) => value.get(k),
        Part::First | Part::Last => child(value, &edge(part, value)?),
        Part::Any => None,
    }
}

/// An exact top-level key takes precedence over a dot path.
pub fn get<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    value
        .get(path)
        .or_else(|| parse(path).ok()?.iter().try_fold(value, child))
}

fn retrieve(value: &Value, path: &[Part]) -> Option<Value> {
    let Some((first, rest)) = path.split_first() else {
        return Some(value.clone());
    };
    if !matches!(first, Part::Any) {
        return retrieve(child(value, first)?, rest);
    }
    let flatten = rest.iter().any(|p| matches!(p, Part::Any));
    let mut found = Vec::new();
    let mut read = |part: &Value| match retrieve(part, rest) {
        Some(Value::Array(items)) if flatten => found.extend(items),
        item if !flatten => found.push(item.unwrap_or(Value::Null)),
        _ => {}
    };
    match value {
        Value::Array(a) => a.iter().for_each(&mut read),
        Value::Object(o) => o.values().for_each(&mut read),
        _ => return None,
    }
    Some(Value::Array(found))
}

/// Read a dot path, with `*`, `{first}`, `{last}` and backslash escapes.
pub fn data_get(value: &Value, path: &str) -> Option<Value> {
    retrieve(value, &parse(path).ok()?)
}

#[derive(Clone, Copy)]
enum Edit<'a> {
    Set(&'a Value),
    Fill(&'a Value),
    Forget,
}
fn spend(remaining: &mut usize, amount: usize) -> Result<(), DataError> {
    *remaining = remaining.checked_sub(amount).ok_or(DataError::Limit)?;
    Ok(())
}

fn update(
    root: &mut Value,
    path: &[Part],
    action: Edit<'_>,
    budget: &mut usize,
) -> Result<(), DataError> {
    let (p, tail) = path.split_first().ok_or(DataError::InvalidPath)?;
    let missing_ok = matches!(action, Edit::Forget);
    let part = match p {
        Part::First | Part::Last => match edge(p, root) {
            Some(v) => v,
            None if missing_ok => return Ok(()),
            _ => return Err(DataError::Missing),
        },
        Part::Any => {
            if tail.is_empty() && missing_ok {
                match root {
                    Value::Array(a) => a.clear(),
                    Value::Object(o) => o.clear(),
                    _ => {}
                }
                return Ok(());
            }
            let mut apply = |v: &mut Value| -> Result<(), DataError> {
                if tail.is_empty() {
                    if let Edit::Set(x) = action {
                        spend(budget, 1)?;
                        *v = x.clone();
                    }
                    Ok(())
                } else {
                    update(v, tail, action, budget)
                }
            };
            return match root {
                Value::Array(a) => a.iter_mut().try_for_each(&mut apply),
                Value::Object(o) => o.values_mut().try_for_each(&mut apply),
                _ if missing_ok => Ok(()),
                _ => Err(DataError::WrongType),
            };
        }
        _ => p.clone(),
    };
    if root.is_null() && !missing_ok {
        *root = if matches!(part, Part::Index(_)) {
            Value::Array(Vec::new())
        } else {
            Value::Object(Map::new())
        };
    }
    let (value, existed) = match (root, part) {
        (Value::Array(a), Part::Index(i)) => {
            let existed = i < a.len();
            if missing_ok {
                if !existed {
                    return Ok(());
                }
                if tail.is_empty() {
                    a.remove(i);
                    return Ok(());
                }
            }
            if !existed {
                let size = i.checked_add(1).ok_or(DataError::Limit)?;
                spend(budget, size - a.len())?;
                a.resize(size, Value::Null);
            }
            (&mut a[i], existed)
        }
        (Value::Object(o), p) => {
            let name = match p {
                Part::Index(i) => i.to_string(),
                Part::Name(k) => k,
                _ => return Err(DataError::InvalidPath),
            };
            let existed = o.contains_key(&name);
            if missing_ok {
                if !existed {
                    return Ok(());
                }
                if tail.is_empty() {
                    o.remove(&name);
                    return Ok(());
                }
            }
            if !existed {
                spend(budget, 1)?;
            }
            (o.entry(name).or_insert(Value::Null), existed)
        }
        _ if missing_ok => return Ok(()),
        _ => return Err(DataError::WrongType),
    };
    if tail.is_empty() {
        match action {
            Edit::Fill(_) if existed => {}
            Edit::Set(x) | Edit::Fill(x) => {
                spend(budget, 1)?;
                *value = x.clone();
            }
            Edit::Forget => {}
        }
        Ok(())
    } else {
        update(value, tail, action, budget)
    }
}

fn edit(root: &mut Value, path: &str, action: Edit<'_>) -> Result<(), DataError> {
    let path = parse(path)?;
    let mut draft = root.clone();
    let mut remaining = MAX_GROWTH;
    update(&mut draft, &path, action, &mut remaining)?;
    *root = draft;
    Ok(())
}

/// Apply an update atomically, including all wildcard matches.
pub fn data_set(root: &mut Value, path: &str, value: impl Into<Value>) -> Result<(), DataError> {
    edit(root, path, Edit::Set(&value.into()))
}
pub fn data_fill(root: &mut Value, path: &str, value: impl Into<Value>) -> Result<(), DataError> {
    edit(root, path, Edit::Fill(&value.into()))
}
pub fn data_forget(root: &mut Value, path: &str) -> Result<(), DataError> {
    edit(root, path, Edit::Forget)
}

fn escape(key: &str) -> String {
    if index(key) || matches!(key, "*" | "{first}" | "{last}" | "$") {
        return format!(r"\{key}");
    }
    key.replace('\\', r"\\").replace('.', r"\.")
}
/// Produce unambiguous leaf names, including empty containers.
pub fn dot(root: &Value) -> BTreeMap<String, Value> {
    fn visit(node: &Value, path: Option<String>, out: &mut BTreeMap<String, Value>) {
        let join = |key: String| match &path {
            Some(prefix) => format!("{prefix}.{key}"),
            None => key,
        };
        match node {
            Value::Object(o) if !o.is_empty() => {
                for (key, val) in o {
                    visit(val, Some(join(escape(key))), out);
                }
            }
            Value::Array(a) if !a.is_empty() => {
                for (i, val) in a.iter().enumerate() {
                    visit(val, Some(join(i.to_string())), out);
                }
            }
            _ => {
                out.insert(path.unwrap_or_else(|| "$".to_string()), node.clone());
            }
        }
    }
    let mut out = BTreeMap::new();
    visit(root, None, &mut out);
    out
}

pub fn undot(flat: &BTreeMap<String, Value>) -> Result<Value, DataError> {
    if let Some(root) = flat.get("$") {
        return if flat.len() == 1 {
            Ok(root.clone())
        } else {
            Err(DataError::Conflict)
        };
    }
    if flat.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let mut root = Value::Null;
    let mut budget = MAX_GROWTH;
    for (path, value) in flat {
        let parts = parse(path)?;
        let mut escaped = false;
        for (at, ch) in path.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
            } else if ch == '.' && flat.contains_key(&path[..at]) {
                return Err(DataError::Conflict);
            }
        }
        if parts
            .iter()
            .any(|p| matches!(p, Part::Any | Part::First | Part::Last))
        {
            return Err(DataError::InvalidPath);
        }
        update(&mut root, &parts, Edit::Set(value), &mut budget)?;
    }
    Ok(root)
}

pub fn select(root: &Value, fields: &[&str]) -> Value {
    match root {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| fields.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| select(item, fields)).collect())
        }
        _ => Value::Null,
    }
}

fn combine(a: &mut Value, b: Value, replace: bool) {
    match (a, b) {
        (Value::Object(left), Value::Object(right)) => {
            for (key, v) in right {
                match left.get_mut(&key) {
                    Some(existing) => combine(existing, v, replace),
                    None => {
                        left.insert(key, v);
                    }
                }
            }
        }
        (Value::Array(left), Value::Array(right)) if !replace => left.extend(right),
        (Value::Array(left), Value::Array(right)) => {
            for (i, v) in right.into_iter().enumerate() {
                if let Some(existing) = left.get_mut(i) {
                    combine(existing, v, true);
                } else {
                    left.push(v);
                }
            }
        }
        (slot, v) if replace => *slot = v,
        (slot, v) => {
            let old = slot.take();
            let mut combined = match old {
                Value::Array(a) => a,
                other => vec![other],
            };
            match v {
                Value::Array(a) => combined.extend(a),
                other => combined.push(other),
            }
            *slot = Value::Array(combined);
        }
    }
}

impl Collection<Value> {
    /// Flatten an indexed collection into reversible leaf paths.
    pub fn dot(self) -> KeyedCollection<String, Value> {
        KeyedCollection::new(dot(&Value::Array(self.to_vec())))
    }

    pub fn pluck_path(self, path: &str) -> Self {
        self.map(|item| data_get(&item, path).unwrap_or(Value::Null))
    }
    pub fn select(self, fields: &[&str]) -> Self {
        self.map(|item| select(&item, fields))
    }
    pub fn value(&self, path: &str) -> Option<Value> {
        data_get(self.first()?, path)
    }
    pub fn collapse_with_keys(self) -> Result<Value, DataError> {
        self.into_iter()
            .try_fold(Map::new(), |mut map, row| {
                if let Value::Object(o) = row {
                    map.extend(o);
                    Ok(map)
                } else {
                    Err(DataError::WrongType)
                }
            })
            .map(Value::Object)
    }
    pub fn merge_recursive(self) -> Value {
        self.into_iter()
            .reduce(|mut a, b| {
                combine(&mut a, b, false);
                a
            })
            .unwrap_or(Value::Null)
    }
    pub fn replace_recursive(self) -> Value {
        self.into_iter()
            .reduce(|mut a, b| {
                combine(&mut a, b, true);
                a
            })
            .unwrap_or(Value::Null)
    }
}

impl KeyedCollection<String, Value> {
    /// Flatten a keyed collection, escaping literal dots and numeric keys.
    pub fn dot(self) -> Self {
        Self::new(dot(&Value::Object(self.into_iter().collect())))
    }

    /// Restore the original object or indexed array. Colliding paths fail.
    pub fn undot(&self) -> Result<Value, DataError> {
        undot(self.all())
    }
}

impl Collection<(String, Value)> {
    /// Expand key/value pairs without discarding duplicate keys.
    pub fn undot(self) -> Result<Value, DataError> {
        let mut flat = BTreeMap::new();
        for (path, value) in self {
            if flat.insert(path, value).is_some() {
                return Err(DataError::Conflict);
            }
        }
        undot(&flat)
    }
}
