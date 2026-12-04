//! Small helpers for reading loosely typed agent JSON.

use serde_json::Value;

/// The string at `path`, such as `["params", "item", "id"]`.
pub(crate) fn str_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    at(value, path)?.as_str()
}

pub(crate) fn at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(value, |v, key| v.get(key))
}

pub(crate) fn u64_at(value: &Value, path: &[&str]) -> u64 {
    at(value, path).and_then(Value::as_u64).unwrap_or(0)
}

/// A Unix time in seconds from a number that may be seconds or, as some
/// agents write it, milliseconds; negative or not-a-number is 0.
pub(crate) fn unix_seconds(time: f64) -> u64 {
    let time = if time > 1e11 { time / 1000.0 } else { time };
    if time.is_finite() && time > 0.0 {
        format!("{:.0}", time.round()).parse().unwrap_or(0)
    } else {
        0
    }
}

pub(crate) fn owned(value: &Value, path: &[&str]) -> String {
    str_at(value, path).unwrap_or_default().to_owned()
}

/// A JSON-RPC request ID as text, for approval IDs.
pub(crate) fn id_text(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
