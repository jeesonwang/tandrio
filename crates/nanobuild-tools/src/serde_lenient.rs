use serde::de::{Deserializer, Error};
use serde::Deserialize;
use serde_json::Value;

pub fn deserialize_lenient_option_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse_u64(&value).map(Some).map_err(D::Error::custom),
    }
}

pub fn deserialize_lenient_option_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse_i64(&value).map(Some).map_err(D::Error::custom),
    }
}

pub fn deserialize_lenient_option_usize<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<Value>::deserialize(deserializer)? {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse_u64(&value)
            .and_then(|n| {
                usize::try_from(n).map_err(|_| format!("number out of range for usize: {n}"))
            })
            .map(Some)
            .map_err(D::Error::custom),
    }
}

pub fn deserialize_lenient_task_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    first_nonempty_id(&value).ok_or_else(|| {
        D::Error::custom("Provide a non-empty task_id (or a one-element task_ids list).")
    })
}

fn first_nonempty_id(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let s = s.trim();
            (!s.is_empty()).then(|| s.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Array(items) => match items.as_slice() {
            [item] => first_nonempty_id(item),
            _ => None,
        },
        _ => None,
    }
}

pub fn deserialize_lenient_string_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    lenient_string_list_from_json(&value).ok_or_else(|| {
        D::Error::custom(format!(
            "expected a list of string ids (or a single string), got {value}"
        ))
    })
}

fn lenient_string_list_from_json(value: &Value) -> Option<Vec<String>> {
    fn item_to_string(value: &Value) -> Option<String> {
        match value {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }
    match value {
        Value::Array(items) => items.iter().map(item_to_string).collect(),
        Value::Null => Some(Vec::new()),
        other => item_to_string(other).map(|s| vec![s]),
    }
}

pub fn resolve_task_ids(ids: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::<String>::new();
    for id in ids {
        let id = id.trim();
        if !id.is_empty() && seen.insert(id.to_string()) {
            out.push(id.to_string());
        }
    }
    out
}

pub fn deserialize_lenient_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    parse_bool(&Value::deserialize(deserializer)?).map_err(D::Error::custom)
}

fn parse_i64(value: &Value) -> Result<i64, String> {
    match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return Ok(i);
            }
            if let Some(u) = n.as_u64() {
                return i64::try_from(u).map_err(|_| "number out of range for i64".into());
            }
            if let Some(f) = n.as_f64() {
                return whole_f64(f);
            }
            Err("expected number".into())
        }
        Value::String(s) => {
            let s = s.trim();
            if let Ok(i) = s.parse::<i64>() {
                return Ok(i);
            }
            s.parse::<f64>()
                .map_err(|_| format!("expected number, got string \"{s}\""))
                .and_then(whole_f64)
        }
        other => Err(format!("expected number, got {other}")),
    }
}

fn parse_u64(value: &Value) -> Result<u64, String> {
    let i = parse_i64(value)?;
    u64::try_from(i).map_err(|_| "expected non-negative number".into())
}

fn whole_f64(f: f64) -> Result<i64, String> {
    if !f.is_finite() {
        return Err("expected finite number".into());
    }
    if f.fract() != 0.0 {
        return Err(format!("expected whole number, got {f}"));
    }
    if f > i64::MAX as f64 || f < i64::MIN as f64 {
        return Err("number out of range for i64".into());
    }
    Ok(f as i64)
}

fn parse_bool(value: &Value) -> Result<bool, String> {
    match value {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) if n.as_u64() == Some(1) || n.as_i64() == Some(1) => Ok(true),
        Value::Number(n) if n.as_u64() == Some(0) || n.as_i64() == Some(0) => Ok(false),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(true),
            "false" | "0" | "no" => Ok(false),
            other => Err(format!("expected boolean, got string \"{other}\"")),
        },
        other => Err(format!("expected boolean, got {other}")),
    }
}
