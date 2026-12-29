use serde_json::Value;
use std::{collections::HashMap, ops::ControlFlow};

// The HTTP selector and the declared field pattern can each have wildcards.
// A wildcard stands for one whole segment.
pub(crate) fn patterns_intersect(left: &str, right: &str) -> bool {
    let mut left = left.split('.');
    let mut right = right.split('.');
    loop {
        match (left.next(), right.next()) {
            (None, None) => return true,
            (Some(left), Some(right)) if left == right || left == "*" || right == "*" => {}
            _ => return false,
        }
    }
}

pub(crate) fn visit_nested_fields<'a>(
    data: &'a HashMap<String, Value>,
    pattern: &str,
    selectors: &[Vec<&str>],
    mut visit: impl FnMut(&[String], Option<&'a Value>),
) {
    let _ = visit_nested_fields_until(data, pattern, selectors, |path, value| {
        visit(path, value);
        ControlFlow::Continue(())
    });
}

pub(crate) fn visit_nested_fields_until<'a>(
    data: &'a HashMap<String, Value>,
    pattern: &str,
    selectors: &[Vec<&str>],
    mut visit: impl FnMut(&[String], Option<&'a Value>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut segments = pattern.split('.');
    let Some(root) = segments.next().filter(|part| *part != "*") else {
        return ControlFlow::Continue(());
    };
    let remainder: Vec<_> = segments.collect();
    visit_field(
        data.get(root),
        &remainder,
        &mut vec![root.to_owned()],
        selectors,
        &mut visit,
    )
}

fn visit_field<'a>(
    value: Option<&'a Value>,
    remaining: &[&str],
    path: &mut Vec<String>,
    selectors: &[Vec<&str>],
    visit: &mut impl FnMut(&[String], Option<&'a Value>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    if !selectors.is_empty()
        && !selectors
            .iter()
            .any(|selector| path_prefix_matches(selector, path))
    {
        return ControlFlow::Continue(());
    }
    match remaining.split_first() {
        None => visit(path, value),
        Some((&"*", next)) => {
            if let Some(items) = value.and_then(Value::as_array) {
                for (index, item) in items.iter().enumerate() {
                    path.push(index.to_string());
                    let result = visit_field(Some(item), next, path, selectors, visit);
                    path.pop();
                    result?;
                }
            }
            ControlFlow::Continue(())
        }
        Some((&part, next)) => {
            let child = value.and_then(|value| child_value(value, part));
            path.push(part.to_owned());
            let result = visit_field(child, next, path, selectors, visit);
            path.pop();
            result
        }
    }
}

pub(crate) fn path_prefix_matches(selector: &[&str], path: &[String]) -> bool {
    selector.len() >= path.len()
        && selector
            .iter()
            .zip(path)
            .all(|(&pattern, segment)| pattern == "*" || pattern == segment)
}

fn child_value<'a>(value: &'a Value, part: &str) -> Option<&'a Value> {
    match value {
        Value::Object(fields) => fields.get(part),
        Value::Array(items)
            if part.bytes().all(|byte| byte.is_ascii_digit())
                && !(part.starts_with('0') && part.len() > 1) =>
        {
            part.parse::<usize>()
                .ok()
                .and_then(|index| items.get(index))
        }
        _ => None,
    }
}

/// Resolve a declared comparison field, substituting aligned wildcard segments
/// from the concrete subject path.
pub(crate) fn associated_value<'a>(
    data: &'a HashMap<String, Value>,
    subject: &str,
    other: &str,
) -> Option<&'a Value> {
    let mut segments = other
        .split('.')
        .zip(subject.split('.').chain(std::iter::repeat("")));
    let next = |(part, aligned)| if part == "*" { aligned } else { part };
    let root = next(segments.next()?);
    let value = data.get(root)?;
    segments.try_fold(value, |value, pair| child_value(value, next(pair)))
}

pub(crate) fn remove_field(data: &mut HashMap<String, Value>, field: &str, nested: bool) {
    if !nested {
        data.remove(field);
        return;
    }
    let mut segments = field.split('.').peekable();
    let Some(root) = segments.next() else {
        return;
    };
    if segments.peek().is_none() {
        data.remove(root);
        return;
    }
    let Some(mut value) = data.get_mut(root) else {
        return;
    };
    while let Some(segment) = segments.next() {
        let leaf = segments.peek().is_none();
        let next = match value {
            Value::Object(fields) if leaf => {
                fields.remove(segment);
                return;
            }
            Value::Object(fields) => fields.get_mut(segment),
            Value::Array(items) => segment
                .parse::<usize>()
                .ok()
                .and_then(|index| items.get_mut(index)),
            _ => return,
        };
        let Some(next) = next else {
            return;
        };
        if leaf {
            // JSON arrays cannot retain a sparse index. Preserve the position
            // with null so remaining cross-field references stay aligned.
            *next = Value::Null;
            return;
        }
        value = next;
    }
}
