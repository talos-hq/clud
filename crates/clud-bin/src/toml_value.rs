//! Read-side helpers over kernal-api `config` TOML values.
//!
//! One-shot TOML reads (an embedded manifest, a Codex `config.toml`, a
//! `-c key=value` override) go through `kernal_api::config`; these helpers
//! give its plain `Value` enum the lookups those call sites need. Round-trip
//! edits of settings files stay on `toml_edit`.

use kernal_api::config::{Document, Value};

/// Parse a TOML document, returning its root table.
pub fn parse(source: &str) -> Result<Value, kernal_api::config::ParseError> {
    Document::parse_toml(source).map(|document| document.root().clone())
}

/// Parse the right-hand side of `key = <raw>` as one TOML value.
pub fn parse_value(raw: &str) -> Option<Value> {
    let root = parse(&format!("value = {raw}")).ok()?;
    get(&root, "value").cloned()
}

/// `value[key]` when `value` is a table holding `key`.
pub fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Table(table) => table.get(key),
        _ => None,
    }
}

/// `value[index]` when `value` is an array long enough.
pub fn index(value: &Value, index: usize) -> Option<&Value> {
    match value {
        Value::Array(items) => items.get(index),
        _ => None,
    }
}

/// The string when `value` is a TOML string.
pub fn as_str(value: &Value) -> Option<&str> {
    match value {
        Value::String(text) => Some(text),
        _ => None,
    }
}

/// The integer when `value` is a TOML integer.
pub fn as_integer(value: &Value) -> Option<i64> {
    match value {
        Value::Integer(number) => Some(*number),
        _ => None,
    }
}

/// The items when `value` is a TOML array.
pub fn as_array(value: &Value) -> Option<&[Value]> {
    match value {
        Value::Array(items) => Some(items),
        _ => None,
    }
}
