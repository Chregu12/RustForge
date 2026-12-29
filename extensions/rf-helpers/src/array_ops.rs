pub use rf_collections::data::{
    data_fill, data_forget, data_get, data_set, dot, get, select, undot, DataError,
};
use rf_collections::{collect, CardinalityError};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    hash::Hash,
};

pub fn accessible(v: &Value) -> bool {
    v.is_array() || v.is_object()
}
pub fn is_list(v: &Value) -> bool {
    v.is_array()
}
pub fn is_assoc(v: &Value) -> bool {
    v.is_object()
}
pub fn exists(v: &Value, key: &str) -> bool {
    match v {
        Value::Object(o) => o.contains_key(key),
        Value::Array(a) => key.parse::<usize>().is_ok_and(|i| i < a.len()),
        _ => false,
    }
}
pub fn has(value: &Value, path: &str) -> bool {
    get(value, path).is_some()
}
pub fn has_all(value: &Value, paths: &[&str]) -> bool {
    !paths.is_empty() && paths.iter().all(|p| has(value, p))
}
pub fn has_any(value: &Value, paths: &[&str]) -> bool {
    paths.iter().any(|p| has(value, p))
}
pub fn set(value: &mut Value, path: &str, item: impl Into<Value>) -> Result<(), DataError> {
    data_set(value, path, item)
}
pub fn add(value: &mut Value, path: &str, item: impl Into<Value>) -> Result<(), DataError> {
    if get(value, path).is_none_or(Value::is_null) {
        set(value, path, item)
    } else {
        Ok(())
    }
}
pub fn forget(value: &mut Value, path: &str) -> Result<(), DataError> {
    if let Value::Object(items) = value {
        if items.remove(path).is_some() {
            return Ok(());
        }
    }
    data_forget(value, path)
}
pub fn pull(value: &mut Value, path: &str) -> Result<Option<Value>, DataError> {
    let current = get(value, path).cloned();
    if current.is_some() {
        forget(value, path)?;
    }
    Ok(current)
}
pub fn required<'a>(value: &'a Value, path: &str) -> Result<&'a Value, DataError> {
    get(value, path).ok_or(DataError::Missing)
}
pub fn array<'a>(value: &'a Value, path: &str) -> Result<&'a [Value], DataError> {
    required(value, path)?
        .as_array()
        .map(Vec::as_slice)
        .ok_or(DataError::WrongType)
}
pub fn string<'a>(value: &'a Value, path: &str) -> Result<&'a str, DataError> {
    required(value, path)?.as_str().ok_or(DataError::WrongType)
}
pub fn boolean(value: &Value, path: &str) -> Result<bool, DataError> {
    required(value, path)?.as_bool().ok_or(DataError::WrongType)
}
pub fn integer(value: &Value, path: &str) -> Result<i64, DataError> {
    required(value, path)?.as_i64().ok_or(DataError::WrongType)
}
pub fn float(value: &Value, path: &str) -> Result<f64, DataError> {
    required(value, path)?.as_f64().ok_or(DataError::WrongType)
}
pub fn from(v: impl serde::Serialize) -> serde_json::Result<Value> {
    serde_json::to_value(v)
}
pub fn wrap(value: Value) -> Vec<Value> {
    match value {
        Value::Null => vec![],
        Value::Array(a) => a,
        v => vec![v],
    }
}
pub fn pluck(items: &[Value], key: &str) -> Vec<Value> {
    items
        .iter()
        .map(|item| data_get(item, key).unwrap_or(Value::Null))
        .collect()
}
pub fn where_not_null<T>(items: impl IntoIterator<Item = Option<T>>) -> Vec<T> {
    items.into_iter().flatten().collect()
}

pub fn r#where<T>(items: impl IntoIterator<Item = T>, test: impl FnMut(&T) -> bool) -> Vec<T> {
    filter(items, test)
}
pub fn only_values<T: PartialEq>(items: Vec<T>, allowed: &[T]) -> Vec<T> {
    items.into_iter().filter(|x| allowed.contains(x)).collect()
}
pub fn except_values<T: PartialEq>(items: Vec<T>, excluded: &[T]) -> Vec<T> {
    items
        .into_iter()
        .filter(|x| !excluded.contains(x))
        .collect()
}
pub fn cross_join<T: Clone, U: Clone>(items: &[T], other: &[U]) -> Vec<(T, U)> {
    items
        .iter()
        .flat_map(|a| other.iter().map(move |b| (a.clone(), b.clone())))
        .collect()
}
pub fn partition<T>(
    items: impl IntoIterator<Item = T>,
    predicate: impl FnMut(&T) -> bool,
) -> (Vec<T>, Vec<T>) {
    items.into_iter().partition(predicate)
}
pub fn key_by<T, K: Eq + Hash>(
    items: impl IntoIterator<Item = T>,
    mut f: impl FnMut(&T) -> K,
) -> HashMap<K, T> {
    items.into_iter().map(|item| (f(&item), item)).collect()
}
pub fn map_with_keys<T, K: Eq + Hash, V>(
    items: impl IntoIterator<Item = T>,
    f: impl FnMut(T) -> (K, V),
) -> HashMap<K, V> {
    items.into_iter().map(f).collect()
}
pub fn map<T, V>(items: impl IntoIterator<Item = T>, f: impl FnMut(T) -> V) -> Vec<V> {
    items.into_iter().map(f).collect()
}
pub fn map_spread<A, B, V>(
    items: impl IntoIterator<Item = (A, B)>,
    mut f: impl FnMut(A, B) -> V,
) -> Vec<V> {
    items.into_iter().map(|(a, b)| f(a, b)).collect()
}
pub fn prepend_keys_with<V>(items: BTreeMap<String, V>, prefix: &str) -> BTreeMap<String, V> {
    items
        .into_iter()
        .map(|(k, v)| (format!("{prefix}{k}"), v))
        .collect()
}
pub fn reject<T>(items: impl IntoIterator<Item = T>, test: impl FnMut(&T) -> bool) -> Vec<T> {
    collect(items).reject(test).to_vec()
}
pub fn filter<T>(items: impl IntoIterator<Item = T>, test: impl FnMut(&T) -> bool) -> Vec<T> {
    items.into_iter().filter(test).collect()
}
pub fn some<T>(items: &[T], test: impl FnMut(&T) -> bool) -> bool {
    items.iter().any(test)
}
pub fn every<T>(items: &[T], test: impl FnMut(&T) -> bool) -> bool {
    items.iter().all(test)
}
pub fn sole<T>(items: &[T], test: impl FnMut(&T) -> bool) -> Result<&T, CardinalityError> {
    collect(items)
        .sole_where({
            let mut test = test;
            move |v| test(v)
        })
        .copied()
}
pub fn take<T>(items: &[T], amount: isize) -> &[T] {
    if amount < 0 {
        &items[items.len().saturating_sub(amount.unsigned_abs())..]
    } else {
        &items[..items.len().min(amount as usize)]
    }
}
pub fn sort<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items
}
pub fn sort_desc<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort_by(|a, b| b.cmp(a));
    items
}
pub fn sort_recursive(v: &mut Value) {
    match v {
        Value::Object(o) => {
            o.sort_keys();
            o.values_mut().for_each(sort_recursive);
        }
        Value::Array(a) => {
            a.iter_mut().for_each(sort_recursive);
            a.sort_by(|a, b| match (a.as_f64(), b.as_f64()) {
                (Some(a), Some(b)) => a.total_cmp(&b),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                _ => a.to_string().cmp(&b.to_string()),
            });
        }
        _ => {}
    }
}
pub fn join<T: AsRef<str>>(values: &[T], separator: &str, last_separator: &str) -> String {
    match values.split_last() {
        None => String::new(),
        Some((last, [])) => last.as_ref().to_string(),
        Some((last, first)) => format!(
            "{}{last_separator}{}",
            first
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<&str>>()
                .join(separator),
            last.as_ref()
        ),
    }
}
pub fn to_css_classes<'a>(classes: impl IntoIterator<Item = (&'a str, bool)>) -> String {
    classes
        .into_iter()
        .filter_map(|(name, show)| show.then_some(name.trim()))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}
/// Format trusted CSS declarations. Escape attributes in the view layer.
pub fn to_css_styles<'a>(styles: impl IntoIterator<Item = (&'a str, bool)>) -> String {
    styles
        .into_iter()
        .filter_map(|(name, show)| show.then_some(name.trim().trim_end_matches(';')))
        .filter(|s| !s.is_empty())
        .map(|s| format!("{s};"))
        .collect::<Vec<_>>()
        .join(" ")
}
/// RFC 3986 encoding, including indexed array keys and nested objects.
pub fn query(value: &Value) -> String {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    fn encode(s: &str) -> String {
        const QUERY: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
            .remove(b'-')
            .remove(b'.')
            .remove(b'_')
            .remove(b'~');
        utf8_percent_encode(s, QUERY).to_string()
    }
    fn push(out: &mut Vec<String>, name: String, v: &Value) {
        match v {
            Value::Object(o) => {
                for (k, v) in o {
                    push(
                        out,
                        if name.is_empty() {
                            k.clone()
                        } else {
                            format!("{name}[{k}]")
                        },
                        v,
                    );
                }
            }
            Value::Array(a) => {
                for (i, v) in a.iter().enumerate() {
                    push(
                        out,
                        if name.is_empty() {
                            i.to_string()
                        } else {
                            format!("{name}[{i}]")
                        },
                        v,
                    )
                }
            }
            Value::Null => {}
            _ => {
                let s = match v {
                    Value::Bool(b) => u8::from(*b).to_string(),
                    Value::String(s) => s.clone(),
                    _ => v.to_string(),
                };
                out.push(format!("{}={}", encode(&name), encode(&s)));
            }
        }
    }
    let mut fields = Vec::new();
    push(&mut fields, String::new(), value);
    fields.join("&")
}
