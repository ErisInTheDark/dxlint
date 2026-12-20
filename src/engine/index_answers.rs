//! The project's whole index as lints read it: what every file's `index`
//! rules filed, by index and key. Lints read it only once it is complete (a
//! CLI run indexes its changed files first, the language server its project
//! at startup), so no answer depends on which file is linted first. Each
//! read notes its answer's hash ([`Dep::Indexed`]): a reader lints again
//! when what it read changes, as module answers do.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, RwLock};

use serde_json::Value;

use super::reads::{self, Dep, IndexRead};
use super::search::Filed;
use super::{Diagnostic, Linter};
use crate::expr::protocol;
use crate::fx_hash::FxHashMap;

/// Every filing, by index then key: entries in path and offset order.
#[derive(Default)]
pub struct IndexAnswers {
    /// Interned file paths (`file` field of each entry), shared by index.
    files: Box<[Arc<str>]>,
    by: FxHashMap<Box<str>, FxHashMap<Box<str>, Answer>>,
}

#[derive(Clone)]
struct Entry {
    file: u32,
    offset: usize,
    end: usize,
    /// `None` when the filing's label is `Value::Null`.
    label: Option<Value>,
}

struct Answer {
    entries: Box<[Entry]>,
    hash: u64,
}

/// Incrementally builds [`IndexAnswers`] one file at a time so large projects
/// never hold a second copy of every file's [`Filed`] list alongside it.
pub struct Builder<'a> {
    root: &'a Path,
    files: Vec<Arc<str>>,
    rels: Vec<String>,
    grouped: FxHashMap<String, FxHashMap<String, Vec<Entry>>>,
}

impl<'a> Builder<'a> {
    pub fn new(root: &'a Path) -> Self {
        Self { root, files: Vec::new(), rels: Vec::new(), grouped: FxHashMap::default() }
    }

    fn add_file(&mut self, path: &Path) -> u32 {
        let file = self.files.len() as u32;
        self.files.push(Arc::from(path.to_string_lossy().as_ref()));
        self.rels.push(path.strip_prefix(self.root).unwrap_or(path).to_string_lossy().replace('\\', "/"));
        file
    }

    fn push_entry(&mut self, index: &str, key: &str, entry: Entry) {
        let keys = match self.grouped.get_mut(index) {
            Some(keys) => keys,
            None => self.grouped.entry(index.to_owned()).or_default(),
        };
        match keys.get_mut(key) {
            Some(list) => list.push(entry),
            None => { keys.insert(key.to_owned(), vec![entry]); }
        }
    }

    pub fn add(&mut self, path: &Path, filed: &[Filed]) {
        if filed.is_empty() { return }
        let file = self.add_file(path);
        for f in filed {
            let label = (!f.label.is_null()).then(|| f.label.clone());
            for key in &f.keys {
                self.push_entry(&f.index, key, Entry {
                    file,
                    offset: f.start,
                    end: f.end,
                    label: label.clone(),
                });
            }
        }
    }

    /// Adds the filings of the `filing` rules among a saved lint's findings.
    pub fn add_diagnostics(&mut self, path: &Path, diags: &[Diagnostic], filing: &[&str]) {
        let filed: Vec<Filed> = diags.iter().filter(|diag| filing.contains(&diag.rule.as_str())).map(Filed::of).collect();
        self.add(path, &filed);
    }

    /// Merges another builder's files and entries into this one.
    pub fn merge(&mut self, other: Builder<'a>) {
        if other.files.is_empty() { return }
        let base = self.files.len() as u32;
        self.files.extend(other.files);
        self.rels.extend(other.rels);
        for (index, other_keys) in other.grouped {
            let keys = self.grouped.entry(index).or_default();
            for (key, mut entries) in other_keys {
                for entry in &mut entries {
                    entry.file += base;
                }
                match keys.get_mut(&key) {
                    Some(list) => list.extend(entries),
                    None => { keys.insert(key, entries); }
                }
            }
        }
    }

    /// Builds an [`IndexAnswers`] containing only the named indexes so earlier
    /// dependency waves can read their completed indexes without cloning large
    /// indexes still being accumulated for later waves.
    pub fn snapshot_indexes(&self, only: &[&str]) -> IndexAnswers {
        let mut hashed = String::new();
        let by = only.iter().filter_map(|&name| {
            let keys = self.grouped.get(name)?;
            let inner = keys.iter().map(|(key, found)| {
                let mut found = found.clone();
                if found.len() > 1 {
                    let label = |e: &Entry| e.label.as_ref().map(Value::to_string);
                    found.sort_by(|a, b| (&self.rels[a.file as usize], a.offset, a.end).cmp(&(&self.rels[b.file as usize], b.offset, b.end)).then_with(|| label(a).cmp(&label(b))));
                }
                hashed.clear();
                for e in &found {
                    let rel = &self.rels[e.file as usize];
                    match &e.label {
                        Some(label) => { let _ = writeln!(hashed, "{rel}\0{}\0{}\0{label}", e.offset, e.end); }
                        None => { let _ = writeln!(hashed, "{rel}\0{}\0{}\0null", e.offset, e.end); }
                    }
                }
                (key.clone().into_boxed_str(), Answer { entries: found.into_boxed_slice(), hash: reads::hash_bytes(hashed.as_bytes()) })
            }).collect();
            Some((name.to_owned().into_boxed_str(), inner))
        }).collect();
        IndexAnswers { files: self.files.clone().into_boxed_slice(), by }
    }

    pub fn finish(self) -> IndexAnswers {
        let rels = self.rels;
        let mut hashed = String::new();
        let by = self.grouped.into_iter().map(|(index, keys)| {
            let inner = keys.into_iter().map(|(key, mut found)| {
                // Labels break ties: a saved lint and a fresh one may file one
                // node's entries in another order.
                if found.len() > 1 {
                    let label = |e: &Entry| e.label.as_ref().map(Value::to_string);
                    found.sort_by(|a, b| (&rels[a.file as usize], a.offset, a.end).cmp(&(&rels[b.file as usize], b.offset, b.end)).then_with(|| label(a).cmp(&label(b))));
                }
                hashed.clear();
                for e in &found {
                    let rel = &rels[e.file as usize];
                    match &e.label {
                        Some(label) => { let _ = writeln!(hashed, "{rel}\0{}\0{}\0{label}", e.offset, e.end); }
                        None => { let _ = writeln!(hashed, "{rel}\0{}\0{}\0null", e.offset, e.end); }
                    }
                }
                (key.into_boxed_str(), Answer { entries: found.into_boxed_slice(), hash: reads::hash_bytes(hashed.as_bytes()) })
            }).collect();
            (index.into_boxed_str(), inner)
        }).collect();
        IndexAnswers { files: self.files.into_boxed_slice(), by }
    }
}

impl IndexAnswers {
    /// From each file's filings. Hashes use paths relative to `root`, so a
    /// cache keeps them across checkouts.
    pub fn of<'a>(root: &Path, files: impl IntoIterator<Item = (&'a Path, &'a [Filed])>) -> IndexAnswers {
        let mut builder = Builder::new(root);
        for (path, filed) in files {
            builder.add(path, filed);
        }
        builder.finish()
    }

    /// What `index` filed under `key`, and its hash.
    fn answer(&self, index: &str, key: &str) -> (&[Entry], u64) {
        match self.by.get(index).and_then(|keys| keys.get(key)) {
            Some(answer) => (&answer.entries, answer.hash),
            None => (&[], reads::hash_bytes(b"")),
        }
    }
}

/// A linter's current index: none until a run or server sets one.
#[derive(Default)]
pub(crate) struct Current(RwLock<Option<Arc<IndexAnswers>>>);

impl Current {
    fn get(&self) -> Option<Arc<IndexAnswers>> {
        self.0.read().expect("index answers").clone()
    }

    /// Whether `read` still answers the same.
    pub(super) fn holds(&self, read: &IndexRead) -> bool {
        self.get().is_some_and(|answers| answers.answer(&read.index, &read.key).1 == read.hash)
    }
}

impl Linter {
    /// The project's whole index for the lints that follow.
    pub fn set_index(&self, answers: IndexAnswers) {
        *self.index.0.write().expect("index answers") = Some(Arc::new(answers));
    }

    /// Whether the index answers what `reads` read of it as it did then.
    pub fn index_holds(&self, reads: &reads::Reads) -> bool {
        !reads.names().modules
            || reads.deps.iter().all(|dep| match dep {
                Dep::Indexed(read) => self.index.holds(read),
                _ => true,
            }) && reads.groups.iter().all(|group| self.index_holds(group))
    }

    /// Whether a run or server set the index yet.
    pub fn has_index(&self) -> bool {
        self.index.get().is_some()
    }

    /// `indexed` answering from the current index on this thread, when this
    /// config's lints read it and nothing else answers here (an editor's
    /// request brings its own).
    pub(super) fn reading_index(&self) -> Option<protocol::Installed> {
        if !self.reads_index || protocol::installed() { return None }
        let answers = self.index.get()?;
        Some(protocol::install(Box::new(Reading { answers, root: reads::dep_path(&self.root) })))
    }
}

struct Reading {
    answers: Arc<IndexAnswers>,
    root: reads::DepPath,
}

impl protocol::Host for Reading {
    fn map_file(&mut self, _path: &str, _text: &str) -> Result<crate::expr::Value<'static>, String> {
        Err("no mappings while linting".to_owned())
    }
    fn config_identity(&mut self, _path: &str) -> Result<crate::expr::Value<'static>, String> {
        Err("no config identity while linting".to_owned())
    }
    fn config_files(&mut self, _path: &str) -> Result<crate::expr::Value<'static>, String> {
        Err("no config files while linting".to_owned())
    }
    fn indexed(&mut self, name: &str, key: &str) -> Result<crate::expr::Value<'static>, String> {
        let (entries, hash) = self.answers.answer(name, key);
        reads::note(Dep::Indexed(Arc::new(IndexRead { root: self.root.clone(), index: name.into(), key: key.into(), hash })));
        let list = entries.iter().map(|e| crate::expr::Value::record(vec![
            ("end".into(), crate::expr::Value::Num(e.end as f64)),
            ("file".into(), crate::expr::Value::Str(dx_ir::value::Text::Shared(self.answers.files[e.file as usize].clone()))),
            ("label".into(), match &e.label {
                Some(label) => crate::expr::json::from_json(label),
                None => crate::expr::Value::Null,
            }),
            ("offset".into(), crate::expr::Value::Num(e.offset as f64)),
        ])).collect();
        Ok(crate::expr::Value::list(list))
    }
}
