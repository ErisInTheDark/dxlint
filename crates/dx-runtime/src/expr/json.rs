//! JSON as rule values and back: what protocols send and receive, and what
//! `json_parse` reads. Numbers are floats; whole numbers go back as integers.

use serde_json::json;

use super::Value;

pub fn from_json(value: &serde_json::Value) -> Value<'static> {
    match value {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => Value::Num(n.as_f64().unwrap_or(f64::NAN)),
        serde_json::Value::String(s) => Value::from(s.clone()),
        serde_json::Value::Array(items) => Value::list(items.iter().map(from_json).collect()),
        serde_json::Value::Object(entries) => Value::record(entries.iter().map(|(key, value)| (key.clone().into(), from_json(value))).collect::<Vec<_>>()),
    }
}

pub fn to_json(value: &Value<'_>) -> serde_json::Value {
    match value {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => json!(b),
        Value::Num(n) if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 => json!(*n as i64),
        Value::Num(n) => json!(n),
        Value::List(items) => serde_json::Value::Array(items.iter().map(to_json).collect()),
        Value::Record(entries) => serde_json::Value::Object(entries.iter().map(|(key, value)| (key.to_string(), to_json(value))).collect()),
        other => serde_json::Value::String(other.text().into_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trips_through_values() {
        let text = r#"{"name":"glam","targets":[{"kind":["lib"],"src_path":"C:/x/src/lib.rs"}],"edition":2021,"default":null,"ok":true}"#;
        let parsed: serde_json::Value = serde_json::from_str(text).expect("json");
        assert_eq!(to_json(&from_json(&parsed)), parsed);
    }
}
