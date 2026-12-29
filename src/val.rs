//! Loose JSON accessors.
//!
//! XBoard forks disagree on key names, nesting and on whether nested objects
//! arrive as objects or JSON strings. These helpers reproduce the lookup rules
//! of the original Python implementation exactly.
use serde_json::{Map, Value};
use std::borrow::Cow;

pub static NULL: Value = Value::Null;

/// `v not in [None, ""]`
pub fn filled(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// `v not in [None, "", [], {}]`
pub fn present(v: &Value) -> bool {
    match v {
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => filled(v),
    }
}

/// Python truthiness.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        _ => present(v),
    }
}

/// `str(v)` for scalars; containers fall back to JSON.
pub fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        _ => v.to_string(),
    }
}

/// Decode strings that contain a JSON object or array.
pub fn unfold(v: &Value) -> Cow<'_, Value> {
    if let Value::String(s) = v {
        let t = s.trim();
        if t.starts_with('{') || t.starts_with('[') {
            if let Ok(parsed) = serde_json::from_str(t) {
                return Cow::Owned(parsed);
            }
        }
    }
    Cow::Borrowed(v)
}

pub fn object(v: &Value) -> Map<String, Value> {
    match unfold(v).into_owned() {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// First key holding something other than null / "".
pub fn pick<'a>(d: &'a Map<String, Value>, keys: &[&str]) -> &'a Value {
    keys.iter()
        .filter_map(|k| d.get(*k))
        .find(|v| filled(v))
        .unwrap_or(&NULL)
}

fn path(d: &Map<String, Value>, p: &str) -> Option<Value> {
    if let Some(v) = d.get(p) {
        return Some(v.clone());
    }
    let mut parts = p.split('.');
    let mut cur = d.get(parts.next()?)?.clone();
    for part in parts {
        cur = object(&cur).get(part)?.clone();
    }
    Some(cur)
}

/// First dotted path holding a non-empty value.
pub fn pick_path(d: &Map<String, Value>, paths: &[&str]) -> Value {
    paths
        .iter()
        .filter_map(|p| path(d, p))
        .find(present)
        .unwrap_or(Value::Null)
}

fn fold_key(k: &str) -> String {
    k.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect()
}

fn deep(v: &Value, wanted: &[String], depth: i32) -> Option<Value> {
    if depth < 0 {
        return None;
    }
    match unfold(v).as_ref() {
        Value::Object(m) => m
            .iter()
            .find(|(k, v)| filled(v) && wanted.contains(&fold_key(k)))
            .map(|(_, v)| v.clone())
            .or_else(|| m.values().find_map(|c| deep(c, wanted, depth - 1))),
        Value::Array(a) => a.iter().find_map(|c| deep(c, wanted, depth - 1)),
        _ => None,
    }
}

/// Depth-first search for any of `keys`, ignoring case and separators.
pub fn pick_deep(sources: &[&Value], keys: &[&str]) -> Value {
    let wanted: Vec<String> = keys.iter().map(|k| fold_key(k)).collect();
    sources
        .iter()
        .find_map(|s| deep(s, &wanted, 5))
        .unwrap_or(Value::Null)
}

pub fn boolean(v: &Value) -> Option<bool> {
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(*b),
        Value::Number(_) => Some(truthy(v)),
        _ => match text(v).trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "y" | "on" | "enable" | "enabled" => Some(true),
            "0" | "false" | "no" | "n" | "off" | "disable" | "disabled" => Some(false),
            _ => None,
        },
    }
}

pub fn integer(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(*b as i64),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Comma separated string or array -> trimmed strings.
pub fn string_list(v: &Value) -> Vec<String> {
    match unfold(v).as_ref() {
        Value::Array(a) => a
            .iter()
            .filter(|x| present(x))
            .map(|x| text(x).trim().to_string())
            .collect(),
        Value::String(s) if s.contains(',') => s
            .split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(String::from)
            .collect(),
        Value::String(s) if s.trim().is_empty() => vec![],
        Value::String(s) => vec![s.trim().to_string()],
        x if present(x) => vec![text(x)],
        _ => vec![],
    }
}

/// Array, or newline separated string -> trimmed non-empty lines.
pub fn lines(v: &Value) -> Vec<String> {
    let items: Vec<String> = match unfold(v).as_ref() {
        x if !filled(x) => vec![],
        Value::Array(a) => a.iter().map(text).collect(),
        x => text(x).split(['\r', '\n']).map(String::from).collect(),
    };
    items
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// Array as is, a single object wrapped, anything else empty.
pub fn items(v: &Value) -> Vec<Value> {
    match unfold(v).into_owned() {
        Value::Array(a) => a,
        o @ Value::Object(_) => vec![o],
        _ => vec![],
    }
}
