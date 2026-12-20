//! `definition` and `references` rules: where editors go to a node's
//! definition and what they list as its references. Like hovers they run
//! on request, never as linting.
//!
//! A `definition` rule answers places (`{ file, offset, end }`), or
//! `{ places, alias?, exported_as?, member?, spells? }`, or null. A
//! `references` rule answers the places themselves, or a search
//! `{ targets, names, files?, local?, member? }`: every node in the
//! candidate files spelling one of `names` whose definition is one of
//! `targets`. A search is sound or nothing: a spelling node whose
//! definition is unknown (no places), or one declaring another member while
//! `member` searches, makes the whole answer unknown, so the asker falls
//! back to another source.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use super::{LintRun, Linter};
use crate::config::ast::RuleKind;
use crate::config::source::normalize_path;

/// Above this many files to verify, a search answers unknown instead.
pub const MAX_CANDIDATE_FILES: usize = 350;

/// A byte range in a file.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Place {
    pub file: PathBuf,
    pub start: usize,
    pub end: usize,
}

/// The texts of a project's files, as whoever asks sees them.
pub trait Texts {
    fn text(&self, path: &Path) -> Option<Arc<str>>;
    /// Every file `linter` lints whose text may hold one of `names` (more
    /// is fine), or None when they can't be listed.
    fn holding(&self, linter: &Linter, names: &[String]) -> Option<Vec<PathBuf>>;
}

/// What a `definition` rule answered for one node.
#[derive(Clone, Debug, PartialEq)]
pub struct Definition {
    pub start: usize,
    pub end: usize,
    /// Empty: the rule matched the node but can't place what it names.
    pub places: Vec<Place>,
    /// The same thing's name in this file (`import { a as b }`).
    pub alias: Option<String>,
    /// Its name in files importing this one (`export { a as b }`).
    pub exported_as: Option<String>,
    /// The node declares a member of its name.
    pub member: bool,
    /// The name the node spells, when not its text (a quoted key).
    pub spells: Option<String>,
}

impl Definition {
    fn read(start: usize, end: usize, payload: &Value, root: &Path) -> Self {
        let text = |key: &str| payload.get(key).and_then(Value::as_str).map(str::to_owned);
        match payload {
            Value::Object(map) if map.contains_key("places") || map.contains_key("spells") => Definition {
                start, end,
                places: places(map.get("places"), root),
                alias: text("alias"),
                exported_as: text("exported_as"),
                member: payload["member"].as_bool().unwrap_or(false),
                spells: text("spells"),
            },
            Value::Null => Definition { start, end, places: Vec::new(), alias: None, exported_as: None, member: false, spells: None },
            other => Definition { start, end, places: places(Some(other), root), alias: None, exported_as: None, member: false, spells: None },
        }
    }

    /// The name this node spells in `text`.
    fn spelling<'t>(&'t self, text: &'t str) -> &'t str {
        self.spells.as_deref().unwrap_or_else(|| text.get(self.start..self.end).unwrap_or_default())
    }
}

/// A `{ file, offset, end }` object; `file` relative to `root` unless absolute.
fn place(value: &Value, root: &Path) -> Option<Place> {
    let path = Path::new(value["file"].as_str()?);
    let file = normalize_path(&if path.is_absolute() { path.to_path_buf() } else { root.join(path) });
    let start = value["offset"].as_u64()? as usize;
    let end = value["end"].as_u64().map_or(start, |end| end as usize);
    Some(Place { file, start, end })
}

fn places(value: Option<&Value>, root: &Path) -> Vec<Place> {
    match value {
        Some(Value::Array(items)) => items.iter().filter_map(|item| place(item, root)).collect(),
        Some(one) => place(one, root).into_iter().collect(),
        None => Vec::new(),
    }
}

/// Every byte offset where one of `names` starts in `text`.
fn spelled_at(text: &str, names: &[String]) -> Vec<usize> {
    let mut offsets: Vec<usize> = names.iter().filter(|name| !name.is_empty())
        .flat_map(|name| memchr::memmem::find_iter(text.as_bytes(), name.as_bytes()).collect::<Vec<_>>())
        .collect();
    offsets.sort_unstable();
    offsets.dedup();
    offsets
}

impl Linter {
    /// Whether this config declares any `definition` rule.
    pub fn has_definition(&self) -> bool {
        self.rules.iter().any(|rule| matches!(rule.kind, RuleKind::Definition))
    }

    /// Whether this config declares any `references` rule.
    pub fn has_references(&self) -> bool {
        self.rules.iter().any(|rule| matches!(rule.kind, RuleKind::References))
    }

    /// `kind`'s rule answers in `text`: per node, the one defined last, as
    /// `(start, end, payload)` in text order. With `offsets` (sorted), only
    /// nodes covering one of them.
    fn navigation_answers(&self, run: &LintRun<'_>, path: &Path, text: &str, kind: fn(&RuleKind) -> bool, offsets: Option<&[usize]>) -> Vec<(usize, usize, Value)> {
        let only: Vec<bool> = self.rules.iter().map(|rule| kind(&rule.kind)).collect();
        if !only.contains(&true) || offsets.is_some_and(<[usize]>::is_empty) { return Vec::new() }
        let order: HashMap<&str, usize> = self.rules.iter().enumerate().map(|(i, rule)| (rule.name.as_str(), i)).collect();
        let found = match offsets {
            Some(offsets) => run.lint_only_at(path, text, &only, offsets),
            None => run.lint_only(path, text, &only),
        };
        let mut by_node: HashMap<(usize, usize), (usize, Value)> = HashMap::new();
        for found in found {
            let Ok(payload) = serde_json::from_str::<Value>(&found.message) else { continue };
            let rank = order.get(found.rule.as_str()).copied().unwrap_or(0);
            let slot = by_node.entry((found.start, found.end)).or_insert((rank, payload.clone()));
            if rank >= slot.0 { *slot = (rank, payload) }
        }
        let mut answers: Vec<(usize, usize, Value)> = by_node.into_iter().map(|((start, end), (_, payload))| (start, end, payload)).collect();
        answers.sort_by_key(|&(start, end, _)| (start, std::cmp::Reverse(end)));
        answers
    }

    /// Every node's `definition` answer in `text` (all nodes, or with
    /// `offsets` the innermost one covering each offset).
    pub fn definitions(&self, run: &LintRun<'_>, path: &Path, text: &str, offsets: Option<&[usize]>) -> Vec<Definition> {
        let answers = self.navigation_answers(run, path, text, |kind| matches!(kind, RuleKind::Definition), offsets);
        let all = answers.iter().map(|(start, end, payload)| Definition::read(*start, *end, payload, &self.root));
        let Some(offsets) = offsets else { return all.collect() };
        let all: Vec<Definition> = all.collect();
        let mut innermost: Vec<Definition> = Vec::new();
        for &offset in offsets {
            let covering = all.iter().filter(|d| d.start <= offset && offset <= d.end).min_by_key(|d| d.end - d.start);
            if let Some(found) = covering.filter(|found| !innermost.iter().any(|d| d.start == found.start && d.end == found.end)) {
                innermost.push(found.clone());
            }
        }
        innermost
    }

    /// Where the node at `offset` is defined; None when unknown.
    pub fn definition(&self, run: &LintRun<'_>, path: &Path, text: &str, offset: usize) -> Option<Vec<Place>> {
        let places = self.definitions(run, path, text, Some(&[offset])).into_iter().next()?.places;
        (!places.is_empty()).then_some(places)
    }

    /// Every node's `references` answer in `text`, raw, in text order.
    pub fn reference_answers(&self, run: &LintRun<'_>, path: &Path, text: &str) -> Vec<(usize, usize, Value)> {
        self.navigation_answers(run, path, text, |kind| matches!(kind, RuleKind::References), None)
    }

    /// The references of the node at `offset`, sorted; None when unknown or
    /// `cancelled`.
    #[allow(clippy::too_many_arguments)]
    pub fn references(&self, run: &LintRun<'_>, path: &Path, text: &str, offset: usize, include_declaration: bool, texts: &dyn Texts, cancelled: &dyn Fn() -> bool) -> Option<Vec<Place>> {
        let answers = self.navigation_answers(run, path, text, |kind| matches!(kind, RuleKind::References), Some(&[offset]));
        let (_, _, answer) = answers.into_iter().filter(|(start, end, _)| *start <= offset && offset <= *end).min_by_key(|(start, end, _)| end - start)?;
        self.resolve_references(run, path, &answer, include_declaration, texts, cancelled)
    }

    /// What a `references` answer lists (see the module docs).
    pub fn resolve_references(&self, run: &LintRun<'_>, path: &Path, answer: &Value, include_declaration: bool, texts: &dyn Texts, cancelled: &dyn Fn() -> bool) -> Option<Vec<Place>> {
        let root = &self.root;
        let mut found = match answer {
            Value::Array(_) => places(Some(answer), root),
            Value::Object(search) => {
                let targets = places(search.get("targets"), root);
                let names: Vec<String> = search.get("names").and_then(Value::as_array).into_iter().flatten()
                    .filter_map(Value::as_str).filter(|name| !name.is_empty()).map(str::to_owned).collect();
                if targets.is_empty() || names.is_empty() { return None }
                let files: Option<Vec<PathBuf>> = search.get("files").and_then(Value::as_array).map(|files| files.iter().filter_map(Value::as_str)
                    .map(|file| { let file = Path::new(file); normalize_path(&if file.is_absolute() { file.to_path_buf() } else { root.join(file) }) })
                    .collect());
                let local = search.get("local").filter(|local| local.is_array());
                let skip: HashSet<PathBuf> = local.map(|_| normalize_path(path)).into_iter().collect();
                let search = Search { targets: &targets, member: search.get("member").and_then(Value::as_bool).unwrap_or(false), skip: &skip, texts, cancelled };
                let mut found = places(local, root);
                found.extend(search.run(self, run, names, files)?);
                if include_declaration {
                    found.extend(targets.iter().cloned());
                } else {
                    found.retain(|place| !targets.contains(place));
                }
                found
            }
            _ => return None,
        };
        found.sort();
        found.dedup();
        Some(found)
    }
}

/// One search for the nodes defined as `targets`.
struct Search<'a> {
    targets: &'a [Place],
    member: bool,
    /// Files the answer already covers.
    skip: &'a HashSet<PathBuf>,
    texts: &'a dyn Texts,
    cancelled: &'a dyn Fn() -> bool,
}

impl Search<'_> {
    fn defines_target(&self, places: &[Place]) -> bool {
        places.iter().any(|place| self.targets.iter().any(|target| place.file == target.file && place.start <= target.end && target.start <= place.end))
    }

    /// Searches `files` (None: every file holding them) for `names`, then
    /// every file for the targets' own names and the names forwarded exports
    /// take on the way.
    fn run(&self, linter: &Linter, run: &LintRun<'_>, names: Vec<String>, files: Option<Vec<PathBuf>>) -> Option<Vec<Place>> {
        let mut found = Vec::new();
        let mut asked: HashSet<String> = names.iter().cloned().collect();
        let mut own: Vec<String> = self.targets.iter()
            .filter_map(|target| Some(self.texts.text(&target.file)?.get(target.start..target.end)?.to_owned()))
            .filter(|name| !name.is_empty() && !asked.contains(name))
            .collect();
        own.dedup();
        // Per file, the names searched there: a file met in a later round
        // is searched for every name asked so far.
        let mut searched: HashMap<PathBuf, HashSet<String>> = HashMap::new();
        let mut files = files;
        let mut new = names;
        loop {
            let files_now = match files.take() {
                Some(files) => files,
                None => self.texts.holding(linter, &new)?,
            };
            if files_now.len() > MAX_CANDIDATE_FILES { return None }
            let mut forwarded = Vec::new();
            for file in files_now.iter().filter(|file| !self.skip.contains(*file)) {
                if (self.cancelled)() { return None }
                let done = searched.entry(file.clone()).or_default();
                let names: Vec<String> = asked.iter().filter(|name| !done.contains(*name)).cloned().collect();
                if names.is_empty() { continue }
                done.extend(names.iter().cloned());
                let Some(text) = self.texts.text(file) else { continue };
                forwarded.extend(self.file(linter, run, file, &text, &names, &mut found)?);
            }
            forwarded.append(&mut own);
            forwarded.retain(|name| asked.insert(name.clone()));
            if forwarded.is_empty() { return Some(found) }
            new = forwarded;
        }
    }

    /// The nodes of one file spelling `names` that name a target, then the
    /// file's own aliases of them; the names exports forward them as.
    fn file(&self, linter: &Linter, run: &LintRun<'_>, file: &Path, text: &str, names: &[String], found: &mut Vec<Place>) -> Option<Vec<String>> {
        let mut forwarded = Vec::new();
        let mut names: Vec<String> = names.to_vec();
        let mut done: HashSet<String> = HashSet::new();
        while !names.is_empty() {
            let mut aliases = Vec::new();
            for definition in linter.definitions(run, file, text, Some(&spelled_at(text, &names))) {
                if !names.iter().any(|name| name == definition.spelling(text)) { continue }
                if definition.places.is_empty() { return None }
                if self.defines_target(&definition.places) {
                    found.push(Place { file: file.to_path_buf(), start: definition.start, end: definition.end });
                    aliases.extend(definition.alias.clone());
                    forwarded.extend(definition.exported_as.clone());
                } else if self.member && definition.member {
                    return None;
                }
            }
            done.extend(names);
            aliases.retain(|alias| !done.contains(alias));
            names = aliases;
        }
        Some(forwarded)
    }
}
