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

/// Writes `value` directly as JSON bytes, matching [`to_json`] without building
/// an intermediate [`serde_json::Value`] tree.
pub fn write_json(value: &Value<'_>, out: &mut Vec<u8>) {
    use std::io::Write;
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Num(n) if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 => {
            let _ = write!(out, "{}", *n as i64);
        }
        Value::Num(n) => {
            if n.is_finite() {
                let _ = serde_json::to_writer(&mut *out, n);
            } else {
                out.extend_from_slice(b"null");
            }
        }
        Value::List(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 { out.push(b','); }
                write_json(item, out);
            }
            out.push(b']');
        }
        Value::Record(entries) => {
            out.push(b'{');
            if entries.len() <= 1 {
                if let Some((key, value)) = entries.first() {
                    write_json_str(key, out);
                    out.push(b':');
                    write_json(value, out);
                }
            } else {
                let mut order: Vec<usize> = (0..entries.len()).collect();
                order.sort_by(|&a, &b| entries[a].0.cmp(&entries[b].0));
                // A key given twice keeps its last value, as in [`to_json`].
                let last = |at: usize| match order.get(at + 1) {
                    Some(&next) => entries[next].0 != entries[order[at]].0,
                    None => true,
                };
                let mut first = true;
                for at in (0..order.len()).filter(|&at| last(at)) {
                    if !first { out.push(b','); }
                    first = false;
                    write_json_str(&entries[order[at]].0, out);
                    out.push(b':');
                    write_json(&entries[order[at]].1, out);
                }
            }
            out.push(b'}');
        }
        other => write_json_str(&other.text(), out),
    }
}

/// Writes a JSON-escaped string directly into `out`.
pub fn write_json_str(s: &str, out: &mut Vec<u8>) {
    let bytes = s.as_bytes();
    out.push(b'"');
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'"' => b"\\\"".as_slice(),
            b'\\' => b"\\\\".as_slice(),
            0x08 => b"\\b".as_slice(),
            0x0c => b"\\f".as_slice(),
            b'\n' => b"\\n".as_slice(),
            b'\r' => b"\\r".as_slice(),
            b'\t' => b"\\t".as_slice(),
            0x00..=0x1f => {
                out.extend_from_slice(&bytes[start..i]);
                let hex = b"0123456789abcdef";
                out.extend_from_slice(&[b'\\', b'u', b'0', b'0', hex[(b >> 4) as usize], hex[(b & 0xf) as usize]]);
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        out.extend_from_slice(&bytes[start..i]);
        out.extend_from_slice(esc);
        start = i + 1;
    }
    out.extend_from_slice(&bytes[start..]);
    out.push(b'"');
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

    #[test]
    fn written_json_is_what_to_json_prints() {
        let text = |s: &str| Value::from(s.to_owned());
        let value = Value::record(vec![
            ("z".into(), Value::Num(-0.0)),
            ("a".into(), Value::list(vec![Value::Num(1.5), Value::Num(f64::NAN), Value::Num(9_007_199_254_740_993.0), Value::Num(-3.0), Value::Bool(false), Value::Null])),
            ("text".into(), text("quote \" slash \\ tab\t nl\n cr\r bell\u{7} del\u{7f} é ☃ 🦀 \u{1f}")),
            ("dup".into(), Value::Num(1.0)),
            ("dup".into(), text("last")),
            ("one".into(), Value::record(vec![("k".into(), Value::record(Vec::new()))])),
            ("".into(), Value::list(Vec::new())),
        ]);
        let mut written = Vec::new();
        write_json(&value, &mut written);
        assert_eq!(String::from_utf8(written).expect("utf-8"), to_json(&value).to_string());
    }
}
