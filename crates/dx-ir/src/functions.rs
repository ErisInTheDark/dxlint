//! Metadata and value callback of a built-in expression function.

use crate::value::Value;

pub struct Function {
    pub name: &'static str,
    pub signature: &'static str,
    pub doc: &'static str,
    pub min: usize,
    pub max: usize,
    pub call: for<'s> fn(&[Value<'s>]) -> Result<Value<'s>, String>,
}

impl std::fmt::Debug for Function {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.signature)
    }
}

/// The built-in functions by name, while [`loading`] a saved compiled config.
type Lookup = fn(&str) -> Option<&'static Function>;

thread_local! {
    static LOOKUP: std::cell::Cell<Option<Lookup>> = const { std::cell::Cell::new(None) };
}

/// Runs `load` with `lookup` answering the built-in functions a saved
/// compiled config names ([`by_name`]): the registry lives above this crate.
pub fn loading<R>(lookup: Lookup, load: impl FnOnce() -> R) -> R {
    let before = LOOKUP.replace(Some(lookup));
    let loaded = load();
    LOOKUP.set(before);
    loaded
}

/// A built-in function saved as its name, for `#[serde(with = ...)]`.
pub mod by_name {
    use serde::{Deserialize, Deserializer, Serializer};

    use super::Function;

    pub fn serialize<S: Serializer>(function: &&'static Function, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(function.name)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<&'static Function, D::Error> {
        let name = String::deserialize(d)?;
        let lookup = super::LOOKUP.get().ok_or_else(|| serde::de::Error::custom("built-in functions are named only while loading"))?;
        lookup(&name).ok_or_else(|| serde::de::Error::custom(format!("no built-in function `{name}`")))
    }
}
