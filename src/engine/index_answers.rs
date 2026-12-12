//! The project's whole index as lints read it: what every file's `index`
//! rules filed, by index and key. Lints read it only once it is complete (a
//! CLI run indexes its changed files first, the language server its project
//! at startup), so no answer depends on which file is linted first. Each
//! read notes its answer's hash ([`Dep::Indexed`]): a reader lints again
//! when what it read changes, as module answers do.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, RwLock};

use serde_json::Value;

use super::reads::{self, Dep, IndexRead};
use super::search::Filed;
use super::Linter;
use crate::expr::protocol;

/// Every filing, by (index, key): entries in path and offset order.
#[derive(Default)]
pub struct IndexAnswers {
    /// Interned file paths (`file` field of each entry), shared by index.
    files: Box<[Arc<str>]>,
    by: HashMap<(String, String), Answer>,
}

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
    grouped: HashMap<(String, String), Vec<Entry>>,
}

impl<'a> Builder<'a> {
    pub fn new(root: &'a Path) -> Self {
        Self { root, files: Vec::new(), rels: Vec::new(), grouped: HashMap::new() }
    }

    pub fn add(&mut self, path: &Path, filed: &[Filed]) {
        if filed.is_empty() { return }
        let file = self.files.len() as u32;
        self.files.push(Arc::from(path.to_string_lossy().as_ref()));
        self.rels.push(path.strip_prefix(self.root).unwrap_or(path).to_string_lossy().replace('\\', "/"));
        for f in filed {
            let label = (!f.label.is_null()).then(|| f.label.clone());
            for key in &f.keys {
                self.grouped.entry((f.index.clone(), key.clone())).or_default().push(Entry {
                    file,
                    offset: f.start,
                    end: f.end,
                    label: label.clone(),
                });
            }
        }
    }

    pub fn finish(self) -> IndexAnswers {
        let rels = self.rels;
        let mut hashed = String::new();
        let by = self.grouped.into_iter().map(|(at, mut found)| {
            found.sort_by(|a, b| (&rels[a.file as usize], a.offset, a.end).cmp(&(&rels[b.file as usize], b.offset, b.end)));
            hashed.clear();
            for e in &found {
                let rel = &rels[e.file as usize];
                match &e.label {
                    Some(label) => { let _ = writeln!(hashed, "{rel}\0{}\0{}\0{label}", e.offset, e.end); }
                    None => { let _ = writeln!(hashed, "{rel}\0{}\0{}\0null", e.offset, e.end); }
                }
            }
            (at, Answer { entries: found.into_boxed_slice(), hash: reads::hash_bytes(hashed.as_bytes()) })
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
        match self.by.get(&(index.to_owned(), key.to_owned())) {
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
