//! What `index` rules file, and searching it. A lint runs a file's `index`
//! rules with its other rules; their findings are filings, not problems
//! ([`Linted`]), kept by the cache beside the problems. `search prefix
//! "title" from a, b` items name what can be searched. How a query reads is
//! `.dx`'s (std/dx/search.dx, protocol `dxlint_search`): its `search/plan`
//! turns the text into a [`Plan`], which this runs over every filing, and its
//! `search/row` says how each match shows. Editors (`dxlint/search`) and
//! `dxlint search` both go through [`Linter::search`].

use std::borrow::Cow;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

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
    pub(super) fn of(found: &Diagnostic) -> Filed {
        let filed = |keys, label| Filed { index: found.rule.clone(), keys, label, start: found.start, end: found.end };
        // What [`Self::diagnostic`] makes of one plain key and no label, the
        // common filing, read without a JSON parse.
        let plain = found.message.strip_prefix("[[\"").and_then(|rest| rest.strip_suffix("\"],null]"));
        if let Some(key) = plain.filter(|key| !key.contains(['"', '\\'])) {
            return filed(vec![key.to_owned()], Value::Null);
        }
        let message: Value = serde_json::from_str(&found.message).unwrap_or_default();
        let keys = match &message[0] {
            Value::Array(keys) => keys.iter().filter_map(key_text).collect(),
            one => key_text(one).into_iter().collect(),
        };
        filed(keys, message[1].clone())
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
        Linted { diags, filed: filed.iter().map(Filed::of).collect() }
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
        let joins = self.search_data.current();
        // Each searched filing, with what the search data adds to its label.
        let entries: Vec<(&Filings<'_>, &Filed, Cow<'_, Value>)> = files.iter()
            .flat_map(|file| file.filed.iter().filter(|filed| searched.contains(&filed.index.as_str())).map(move |filed| (file, filed)))
            .map(|(file, filed)| (file, filed, joins.label(filed)))
            .collect();
        let mut fields: Vec<&str> = entries.iter()
            .filter_map(|(_, _, label)| label.as_object())
            .flat_map(|label| label.keys().map(String::as_str))
            .collect();
        fields.sort_unstable();
        fields.dedup();
        let asked = json!({ "query": query, "searches": searches, "fields": fields });
        let answer = self.protocol("search/plan", asked)?;
        let (plan, yields) = (Plan::read(&answer)?, Yields::read(&answer)?);
        let notes = joins.errors.iter().map(|error| format!("search data: {error}")).chain(Plan::notes(&answer)).collect();
        let full: std::collections::HashSet<(&str, &str)> = if yields.0.is_empty() { Default::default() } else {
            entries.iter().filter(|(_, filed, _)| !yields.holds(&filed.label)).flat_map(|(_, filed, _)| filed.keys.iter().map(|key| (filed.index.as_str(), key.as_str()))).collect()
        };
        let mut hits: Vec<(f64, &Filings<'_>, &Filed, &Value, &str)> = Vec::new();
        for (file, filed, label) in &entries {
            let stands_in = !full.is_empty() && yields.holds(&filed.label);
            for key in &filed.keys {
                if stands_in && full.contains(&(filed.index.as_str(), key.as_str())) { continue }
                if let Some(score) = plan.score(&filed.index, key, label) { hits.push((score, file, filed, label.as_ref(), key)) }
            }
        }
        hits.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.4.len().cmp(&b.4.len())).then(a.4.cmp(b.4)).then(a.1.path.cmp(b.1.path)).then(a.2.start.cmp(&b.2.start)));
        if limit > 0 { hits.truncate(limit) }
        let mut texts: std::collections::HashMap<&Path, Option<(T, crate::line_index::LineIndex)>> = std::collections::HashMap::new();
        let rows = hits.into_iter().map(|(_, file, filed, label, key)| {
            let (line, column) = match texts.entry(file.path).or_insert_with(|| text_of(file.path).map(|text| { let lines = crate::line_index::LineIndex::new(text.as_ref()); (text, lines) })) {
                Some((text, lines)) => lines.line_col(text.as_ref(), filed.start.min(text.as_ref().len())),
                None => (0, 0),
            };
            let path = file.path.strip_prefix(root).unwrap_or(file.path).to_string_lossy().replace('\\', "/");
            let hit = json!({ "name": key, "index": filed.index, "fields": label, "path": path, "line": line + 1, "column": column + 1 });
            Ok(Row { path: file.path.to_path_buf(), start: filed.start, end: filed.end, shown: self.protocol("search/row", hit.clone())?, hit })
        }).collect::<Result<Vec<_>, String>>()?;
        Ok(Found { searches, notes, rows })
    }

    /// Works out every search's `with` expression again (running the commands
    /// it asks for to the end), for searches from now on.
    pub fn work_out_search_data(&self) {
        let functions: Vec<&str> = self.searches.iter().filter_map(|search| search.data.as_deref()).collect();
        if functions.is_empty() { return }
        let ran: Rc<RefCell<Vec<(String, Vec<String>)>>> = Rc::default();
        let failed: Rc<RefCell<Vec<String>>> = Rc::default();
        let mut joins = Joins::default();
        {
            let _host = crate::expr::protocol::install(Box::new(DataHost { commands: self.commands.clone(), ran: ran.clone(), failed: failed.clone() }));
            for function in functions {
                let given = crate::expr::Ctx::call_static(&self.grammar, function, Vec::new()).map(|value| crate::expr::json::to_json(&value));
                if let Err(error) = given.and_then(|given| joins.add(&given)) { joins.errors.push(error) }
            }
        }
        joins.errors.extend(failed.take());
        joins.reads = ran.take().iter().flat_map(|(name, args)| self.commands.inputs(name, args)).collect();
        *self.search_data.joins.lock().expect("search data") = Arc::new(joins);
    }

    /// Whether `path` is a file the search data's commands read: a change to
    /// it calls for [`Linter::work_out_search_data`].
    pub fn search_data_reads(&self, path: &Path) -> bool {
        self.search_data.current().reads.iter().any(|read| read == path)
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

/// What the searches' `with` expressions last gave ([`Linter::work_out_search_data`]).
#[derive(Default)]
pub struct SearchData {
    joins: Mutex<Arc<Joins>>,
}

impl SearchData {
    fn current(&self) -> Arc<Joins> {
        self.joins.lock().expect("search data").clone()
    }
}

/// Join records by key, and what working them out read and said.
#[derive(Default)]
struct Joins {
    by_key: std::collections::HashMap<String, Vec<Join>>,
    reads: Vec<PathBuf>,
    errors: Vec<String>,
}

/// `{ key, index?, where?, fields }`: `fields` join the label of a filing
/// under `key` (in `index`, its label holding every `where` field).
struct Join {
    index: Option<String>,
    when: Map<String, Value>,
    fields: Map<String, Value>,
}

impl Joins {
    fn add(&mut self, given: &Value) -> Result<(), String> {
        let shape = "search data is a list of `{ key, index, where, fields }`";
        for record in given.as_array().ok_or_else(|| format!("{shape}, not {given}"))? {
            let key = record["key"].as_str().map(str::to_owned).or_else(|| record["key"].as_f64().map(|n| n.to_string()));
            let (Some(key), Some(fields)) = (key, record["fields"].as_object()) else { return Err(format!("{shape}, not {record}")) };
            let when = match &record["where"] {
                Value::Null => Map::new(),
                Value::Object(when) => when.clone(),
                other => return Err(format!("a search data record's `where` is a record, not {other}")),
            };
            self.by_key.entry(key).or_default().push(Join { index: record["index"].as_str().map(str::to_owned), when, fields: fields.clone() });
        }
        Ok(())
    }

    /// `filed`'s label with what joins it added (its own fields win).
    fn label<'f>(&self, filed: &'f Filed) -> Cow<'f, Value> {
        if self.by_key.is_empty() { return Cow::Borrowed(&filed.label) }
        let own = filed.label.as_object();
        let joined = filed.keys.iter().filter_map(|key| self.by_key.get(key)).flatten().filter(|join| {
            join.index.as_deref().is_none_or(|index| index == filed.index)
                && join.when.iter().all(|(field, value)| own.and_then(|own| own.get(field)) == Some(value))
        });
        let mut merged: Option<Map<String, Value>> = None;
        for join in joined {
            let merged = merged.get_or_insert_with(|| own.cloned().unwrap_or_default());
            for (field, value) in &join.fields {
                merged.entry(field.clone()).or_insert_with(|| value.clone());
            }
        }
        merged.map_or(Cow::Borrowed(&filed.label), |merged| Cow::Owned(Value::Object(merged)))
    }
}

/// What a `with` expression reaches: the root config's commands, waited for.
struct DataHost {
    commands: Arc<super::commands::Commands>,
    ran: Rc<RefCell<Vec<(String, Vec<String>)>>>,
    failed: Rc<RefCell<Vec<String>>>,
}

impl crate::expr::protocol::Host for DataHost {
    fn map_file(&mut self, _: &str, _: &str) -> Result<crate::expr::Value<'static>, String> {
        Err(DATA_ONLY.to_owned())
    }

    fn config_identity(&mut self, _: &str) -> Result<crate::expr::Value<'static>, String> {
        Err(DATA_ONLY.to_owned())
    }

    fn config_files(&mut self, _: &str) -> Result<crate::expr::Value<'static>, String> {
        Err(DATA_ONLY.to_owned())
    }

    fn command_text(&mut self, name: &str, args: Vec<String>, reads: Vec<String>) -> Result<crate::expr::Value<'static>, String> {
        let answer = self.commands.answer_waiting(name, &args, &reads);
        self.ran.borrow_mut().push((name.to_owned(), args));
        let why = match answer {
            super::commands::Answer::Ready(text) => return Ok(crate::expr::Value::from(text.to_string())),
            super::commands::Answer::Failed(why) => why.to_string(),
            super::commands::Answer::Disabled => "commands don't run in an untrusted workspace".to_owned(),
            super::commands::Answer::Pending | super::commands::Answer::Unknown => "no answer".to_owned(),
        };
        self.failed.borrow_mut().push(format!("command `{name}`: {why}"));
        Ok(crate::expr::Value::Null)
    }
}

const DATA_ONLY: &str = "a search's `with` expression reaches only `command_text`";

/// `search/plan`'s `yields`: records marking stand-in entries, left out when
/// their index and key also file an entry that isn't one.
struct Yields(Vec<serde_json::Map<String, Value>>);

impl Yields {
    fn read(plan: &Value) -> Result<Yields, String> {
        match &plan["yields"] {
            Value::Null => Ok(Yields(Vec::new())),
            Value::Array(records) => records.iter()
                .map(|record| record.as_object().cloned().ok_or_else(|| format!("`yields` holds records, not {record}")))
                .collect::<Result<_, _>>()
                .map(Yields),
            other => Err(format!("`yields` is a list of records, not {other}")),
        }
    }

    /// Whether `label` holds every field of one record.
    fn holds(&self, label: &Value) -> bool {
        let Some(label) = label.as_object() else { return false };
        self.0.iter().any(|record| record.iter().all(|(field, value)| label.get(field) == Some(value)))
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
