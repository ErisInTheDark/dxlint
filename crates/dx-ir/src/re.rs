//! Regex compilation shared by config schemas and rule expressions.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

pub use regex_automata::meta::Regex;

fn shared() -> &'static Mutex<HashMap<String, Arc<Regex>>> {
    static SHARED: OnceLock<Mutex<HashMap<String, Arc<Regex>>>> = OnceLock::new();
    SHARED.get_or_init(Default::default)
}

/// A compiled pattern with its source: saved as the source, compiled again
/// when loaded.
#[derive(Clone, Debug)]
pub struct Pattern {
    source: String,
    regex: Arc<Regex>,
}

impl Pattern {
    pub fn new(source: &str) -> Result<Pattern, String> {
        Ok(Pattern { regex: compile(source)?, source: source.to_owned() })
    }
}

impl std::ops::Deref for Pattern {
    type Target = Regex;
    fn deref(&self) -> &Regex { &self.regex }
}

impl serde::Serialize for Pattern {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.source)
    }
}

impl<'de> serde::Deserialize<'de> for Pattern {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Pattern::new(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

/// The compiled pattern, or a readable error.
pub fn compile(pattern: &str) -> Result<Arc<Regex>, String> {
    if let Some(re) = shared().lock().ok().and_then(|c| c.get(pattern).cloned()) {
        return Ok(re);
    }
    let re = Arc::new(Regex::new(pattern).map_err(|e| format!("invalid regex `{pattern}`: {e}"))?);
    if let Ok(mut c) = shared().lock() {
        c.insert(pattern.to_string(), re.clone());
    }
    Ok(re)
}
