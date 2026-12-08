//! What `index` rules file, and searching it. A lint runs a file's `index`
//! rules with its other rules; their findings are filings, not problems
//! ([`Linted`]), kept by the cache beside the problems. `search prefix
//! "title" from a, b` items name what can be searched. How a query reads is
//! `.dx`'s (std/dx/search.dx, protocol `dxlint_search`): its `search/plan`
//! turns the text into a [`Plan`], which this runs over every filing, and its
//! `search/row` says how each match shows. Editors (`dxlint/search`) and
//! `dxlint search` both go through [`Linter::search`].

use std::path::Path;

use serde_json::{json, Value};

use super::{Diagnostic, Linter};
use crate::config::ast::{Protocol, Severity};
use crate::expr::functions::fuzzy_score;

/// One node an `index` rule filed under `keys`, with its label.
#[derive(Debug, Clone, PartialEq)]
pub struct Filed {
    pub index: String,
    pub keys: Vec<String>,
    pub label: Value,
    pub start: usize,
    pub end: usize,
}

impl Filed {
    /// As the finding its rule made, which is how the cache keeps it.
    pub fn diagnostic(&self) -> Diagnostic {
        let message = json!([self.keys, self.label]).to_string();
        Diagnostic::new(self.index.clone(), Severity::Hint, message, None, self.start, self.end)
    }

    /// The filing a finding of its `index` rule stands for.
    pub(super) fn of(found: Diagnostic) -> Filed {
        let message: Value = serde_json::from_str(&found.message).unwrap_or_default();
        let keys = match &message[0] {
            Value::Array(keys) => keys.iter().filter_map(key_text).collect(),
            one => key_text(one).into_iter().collect(),
        };
        Filed { index: found.rule, keys, label: message[1].clone(), start: found.start, end: found.end }
    }
}

fn key_text(key: &Value) -> Option<String> {
    match key {
        Value::String(text) => Some(text.clone()),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

/// A lint's result: the file's problems and what its `index` rules filed.
#[derive(Debug, Clone, Default)]
pub struct Linted {
    pub diags: Vec<Diagnostic>,
    pub filed: Vec<Filed>,
}

impl Linted {
    /// Every finding, filings as their rules made them: what a cache keeps.
    pub fn found(&self) -> Vec<Diagnostic> {
        self.diags.iter().cloned().chain(self.filed.iter().map(Filed::diagnostic)).collect()
    }
}

/// A file's filings.
#[derive(Clone, Copy)]
pub struct Filings<'a> {
    pub path: &'a Path,
    pub filed: &'a [Filed],
}

/// What a search found: no query yet gives the searches to start from.
pub struct Found {
    pub searches: Vec<Value>,
    /// What `.dx` says about the query (a field nothing indexes...).
    pub notes: Vec<String>,
    /// Best first.
    pub rows: Vec<Row>,
}

pub struct Row {
    pub path: std::path::PathBuf,
    pub start: usize,
    pub end: usize,
    /// What `search/row` gave (`label`, `description`, `detail`, `icon`).
    pub shown: Value,
    /// The match itself: `{ name, index, fields, path, line, column }`.
    pub hit: Value,
}

impl Linter {
    /// A lint's findings as problems and filings.
    pub fn split(&self, found: Vec<Diagnostic>) -> Linted {
        let filing: Vec<&str> = self.rules.iter().filter(|rule| rule.files()).map(|rule| rule.name.as_str()).collect();
        if filing.is_empty() { return Linted { diags: found, filed: Vec::new() } }
        let (filed, diags): (Vec<Diagnostic>, Vec<Diagnostic>) = found.into_iter().partition(|d| filing.contains(&d.rule.as_str()));
        Linted { diags, filed: filed.into_iter().map(Filed::of).collect() }
    }

    /// Whether any `index` rule is on: else nothing is filed.
    pub fn indexes(&self) -> bool {
        self.rules.iter().any(|rule| rule.files())
    }

    /// The searches as `.dx` and editors see them.
    pub fn searches_json(&self) -> Vec<Value> {
        self.searches.iter().map(|search| json!({
            "prefix": search.prefix.text,
            "title": search.title,
            "indexes": search.indexes.iter().map(|index| index.text.as_str()).collect::<Vec<_>>(),
            "default": search.default,
        })).collect()
    }

    /// What `query` finds in `files`, best first, at most `limit` (0: all).
    /// Its words go to `.dx`'s `search/plan`; the rows to its `search/row`,
    /// placed in the texts `text_of` gives (read only for the rows shown).
    pub fn search<'a, T: AsRef<str>>(&self, query: &str, files: &[Filings<'a>], root: &Path, limit: usize, text_of: impl Fn(&Path) -> Option<T>) -> Result<Found, String> {
        let searches = self.searches_json();
        if query.trim().is_empty() { return Ok(Found { searches, notes: Vec::new(), rows: Vec::new() }) }
        let searched: Vec<&str> = self.searches.iter().flat_map(|search| search.indexes.iter().map(|index| index.text.as_str())).collect();
        let mut fields: Vec<&str> = files.iter()
            .flat_map(|file| file.filed.iter())
            .filter(|filed| searched.contains(&filed.index.as_str()))
            .filter_map(|filed| filed.label.as_object())
            .flat_map(|label| label.keys().map(String::as_str))
            .collect();
        fields.sort_unstable();
        fields.dedup();
        let asked = json!({ "query": query, "searches": searches, "fields": fields });
        let answer = self.protocol("search/plan", asked)?;
        let (plan, notes) = (Plan::read(&answer)?, Plan::notes(&answer));
        let mut hits: Vec<(f64, &Filings<'_>, &Filed, &str)> = Vec::new();
        for file in files {
            for filed in file.filed.iter().filter(|filed| searched.contains(&filed.index.as_str())) {
                for key in &filed.keys {
                    if let Some(score) = plan.score(&filed.index, key, &filed.label) { hits.push((score, file, filed, key)) }
                }
            }
        }
        hits.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.3.len().cmp(&b.3.len())).then(a.3.cmp(b.3)).then(a.1.path.cmp(b.1.path)).then(a.2.start.cmp(&b.2.start)));
        if limit > 0 { hits.truncate(limit) }
        let mut texts: std::collections::HashMap<&Path, Option<(T, crate::line_index::LineIndex)>> = std::collections::HashMap::new();
        let rows = hits.into_iter().map(|(_, file, filed, key)| {
            let (line, column) = match texts.entry(file.path).or_insert_with(|| text_of(file.path).map(|text| { let lines = crate::line_index::LineIndex::new(text.as_ref()); (text, lines) })) {
                Some((text, lines)) => lines.line_col(text.as_ref(), filed.start.min(text.as_ref().len())),
                None => (0, 0),
            };
            let path = file.path.strip_prefix(root).unwrap_or(file.path).to_string_lossy().replace('\\', "/");
            let hit = json!({ "name": key, "index": filed.index, "fields": filed.label, "path": path, "line": line + 1, "column": column + 1 });
            Ok(Row { path: file.path.to_path_buf(), start: filed.start, end: filed.end, shown: self.protocol("search/row", hit.clone())?, hit })
        }).collect::<Result<Vec<_>, String>>()?;
        Ok(Found { searches, notes, rows })
    }

    fn protocol(&self, method: &str, asked: Value) -> Result<Value, String> {
        let name = Protocol::function_name("dxlint_search", method);
        crate::expr::Ctx::call_static(&self.grammar, &name, vec![crate::expr::json::from_json(&asked)])
            .map(|answer| crate::expr::json::to_json(&answer))
            .map_err(|error| format!("`dxlint_search` `{method}`: {error}"))
    }
}

/// What `search/plan` gave: every term must match; an entry scores the sum
/// of each term's best alternative.
#[derive(Debug, PartialEq)]
pub struct Plan(Vec<Vec<Alternative>>);

#[derive(Debug, PartialEq)]
enum Alternative {
    In { indexes: Vec<String>, weight: f64 },
    Name { text: String, weight: f64 },
    Value { text: String, field: Option<String>, weight: f64 },
    Compare { field: Option<String>, op: Op, number: f64, weight: f64 },
    /// The entry fails these terms.
    Not { terms: Plan, weight: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    Equal,
}

impl Plan {
    /// `search/plan`'s answer: its terms alone, or `{ terms, notes }`.
    pub fn read(plan: &Value) -> Result<Plan, String> {
        let terms = if plan.is_object() { &plan["terms"] } else { plan };
        let terms = terms.as_array().ok_or("`search/plan` gives a list of terms, or `{ terms, notes }`")?;
        terms.iter().map(|term| {
            term.as_array().ok_or("a term is a list of alternatives")?.iter().map(Alternative::read).collect()
        }).collect::<Result<Vec<_>, String>>().map(Plan)
    }

    /// The notes `search/plan` gave to show with the results.
    fn notes(plan: &Value) -> Vec<String> {
        plan["notes"].as_array().into_iter().flatten().filter_map(|note| note.as_str().map(str::to_owned)).collect()
    }

    fn score(&self, index: &str, key: &str, label: &Value) -> Option<f64> {
        self.0.iter().try_fold(0.0, |total, term| {
            let best = term.iter().filter_map(|alternative| alternative.score(index, key, label)).max_by(f64::total_cmp)?;
            Some(total + best)
        })
    }
}

impl Alternative {
    fn read(alternative: &Value) -> Result<Alternative, String> {
        let weight = alternative["weight"].as_f64().unwrap_or(1.0);
        let text = |key: &str| alternative[key].as_str().map(str::to_owned);
        if let Some(indexes) = alternative["in"].as_array() {
            return Ok(Alternative::In { indexes: indexes.iter().filter_map(|index| index.as_str().map(str::to_owned)).collect(), weight });
        }
        if alternative["not"].is_array() { return Ok(Alternative::Not { terms: Plan::read(&alternative["not"])?, weight }) }
        if let Some(name) = text("name") { return Ok(Alternative::Name { text: name, weight }) }
        if let Some(value) = text("value") { return Ok(Alternative::Value { text: value, field: text("field"), weight }) }
        if alternative.get("compare").is_some() {
            let op = match alternative["op"].as_str() {
                Some("<") => Op::Less,
                Some("<=") => Op::LessOrEqual,
                Some(">") => Op::Greater,
                Some(">=") => Op::GreaterOrEqual,
                Some("=") => Op::Equal,
                other => return Err(format!("a compare's op is `<`, `<=`, `>`, `>=` or `=`, not {other:?}")),
            };
            let number = alternative["number"].as_f64().ok_or("a compare needs a `number`")?;
            return Ok(Alternative::Compare { field: text("compare"), op, number, weight });
        }
        Err(format!("an alternative is `{{ in }}`, `{{ name }}`, `{{ value, field }}`, `{{ compare, op, number }}` or `{{ not }}`, not {alternative}"))
    }

    fn score(&self, index: &str, key: &str, label: &Value) -> Option<f64> {
        match self {
            Alternative::In { indexes, weight } => indexes.iter().any(|i| i == index).then_some(*weight),
            Alternative::Name { text, weight } => fuzzy_score(text, key).map(|score| f64::from(score) * weight),
            Alternative::Value { text, field, weight } => fields(label, field.as_deref())
                .flat_map(items)
                .filter_map(|value| fuzzy_score(text, &value_text(value)))
                .max()
                .map(|score| f64::from(score) * weight),
            Alternative::Compare { field, op, number, weight } => fields(label, field.as_deref())
                .flat_map(items)
                .any(|value| value.as_f64().is_some_and(|have| match op {
                    Op::Less => have < *number,
                    Op::LessOrEqual => have <= *number,
                    Op::Greater => have > *number,
                    Op::GreaterOrEqual => have >= *number,
                    Op::Equal => have == *number,
                }))
                .then_some(*weight),
            Alternative::Not { terms, weight } => terms.score(index, key, label).is_none().then_some(*weight),
        }
    }
}

/// The label's field `name`, or every field (a text label is one).
fn fields<'v>(label: &'v Value, name: Option<&str>) -> Box<dyn Iterator<Item = &'v Value> + 'v> {
    match (label, name) {
        (Value::Object(fields), Some(name)) => Box::new(fields.get(name).into_iter()),
        (Value::Object(fields), None) => Box::new(fields.values()),
        (Value::Null, _) | (_, Some(_)) => Box::new(std::iter::empty()),
        (one, None) => Box::new(std::iter::once(one)),
    }
}

/// A list field's items, or the value itself.
fn items(value: &Value) -> Box<dyn Iterator<Item = &Value> + '_> {
    match value {
        Value::Array(items) => Box::new(items.iter()),
        one => Box::new(std::iter::once(one)),
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<(&'static str, &'static str, Value)> {
        vec![
            ("items", "Branch", json!({ "type": "item", "weight": 2 })),
            ("items", "BrassRing", json!({ "type": "item", "weight": 9 })),
            ("doodads", "Branchwork", json!({ "type": "doodad", "weight": 40 })),
            ("statuses", "Bleeding", json!({ "type": "status" })),
        ]
    }

    fn found(plan: Value) -> Vec<&'static str> {
        let plan = Plan::read(&plan).expect("a plan");
        let mut scored: Vec<(f64, &str)> = entries().into_iter().filter_map(|(index, key, label)| Some((plan.score(index, key, &label)?, key))).collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(b.1)));
        scored.into_iter().map(|(_, key)| key).collect()
    }

    #[test]
    fn every_term_must_match_and_the_best_alternative_counts() {
        let loose = |word: &str| json!([{ "name": word, "weight": 2 }, { "value": word, "weight": 1 }]);
        // `bran` alone: names starting with it first, a scattered match last.
        assert_eq!(found(json!([loose("bran")])), ["Branch", "Branchwork", "BrassRing"]);
        // `it bran`: `it` must match too (the items' type), so the doodad goes.
        assert_eq!(found(json!([loose("it"), loose("bran")])), ["Branch", "BrassRing"]);
        assert_eq!(found(json!([[{ "in": ["statuses"], "weight": 10 }]])), ["Bleeding"]);
        assert!(found(json!([loose("zzz")])).is_empty());
    }

    #[test]
    fn compares_need_a_number_that_holds() {
        let heavier = |field: Value| json!([[{ "compare": field, "op": ">", "number": 7, "weight": 1 }]]);
        assert_eq!(found(heavier(json!("weight"))), ["Branchwork", "BrassRing"]);
        // Any field: the status has none that is a number.
        assert_eq!(found(heavier(Value::Null)), ["Branchwork", "BrassRing"]);
        assert_eq!(found(json!([[{ "compare": "weight", "op": "=", "number": 2 }]])), ["Branch"]);
        // `not` leaves out what its terms match.
        assert_eq!(found(json!({ "terms": [[{ "not": heavier(json!("weight")), "weight": 0 }]], "notes": [] })), ["Bleeding", "Branch"]);
        assert!(Plan::read(&json!([[{ "compare": "weight", "op": "~", "number": 2 }]])).is_err());
        assert!(Plan::read(&json!([[{ "nonsense": 1 }]])).is_err());
    }
}
