//! The project's whole index as lints read it: what every file's `index`
//! rules filed, by index and key. Lints read it only once it is complete (a
//! CLI run indexes its changed files first, the language server its project
//! at startup), so no answer depends on which file is linted first. Each
//! read notes its answer's hash ([`Dep::Indexed`]): a reader lints again
//! when what it read changes, as module answers do.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, RwLock};

use serde_json::{json, Value};

use super::reads::{self, Dep, IndexRead};
use super::search::Filed;
use super::Linter;
use crate::expr::protocol;

/// Every filing, by (index, key): entries in path and offset order.
#[derive(Default)]
pub struct IndexAnswers {
    by: HashMap<(String, String), Answer>,
}

struct Answer {
    entries: Arc<[Value]>,
    hash: u64,
}

impl IndexAnswers {
    /// From each file's filings. Hashes use paths relative to `root`, so a
    /// cache keeps them across checkouts.
    pub fn of<'a>(root: &Path, files: impl IntoIterator<Item = (&'a Path, &'a [Filed])>) -> IndexAnswers {
        let mut grouped: HashMap<(String, String), Vec<(&Path, String, &Filed)>> = HashMap::new();
        for (path, filed) in files {
            let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/");
            for f in filed {
                for key in &f.keys {
                    grouped.entry((f.index.clone(), key.clone())).or_default().push((path, rel.clone(), f));
                }
            }
        }
        let by = grouped.into_iter().map(|(at, mut found)| {
            found.sort_by(|a, b| (&a.1, a.2.start, a.2.end).cmp(&(&b.1, b.2.start, b.2.end)));
            let mut hashed = String::new();
            for (_, rel, f) in &found {
                hashed.push_str(&format!("{rel}\0{}\0{}\0{}\n", f.start, f.end, f.label));
            }
            let entries = found.iter()
                .map(|(path, _, f)| json!({ "file": path.to_string_lossy(), "offset": f.start, "end": f.end, "label": f.label }))
                .collect();
            (at, Answer { entries, hash: reads::hash_bytes(hashed.as_bytes()) })
        }).collect();
        IndexAnswers { by }
    }

    /// What `index` filed under `key`, and its hash.
    fn answer(&self, index: &str, key: &str) -> (Arc<[Value]>, u64) {
        match self.by.get(&(index.to_owned(), key.to_owned())) {
            Some(answer) => (answer.entries.clone(), answer.hash),
            None => (Arc::from([]), reads::hash_bytes(b"")),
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
        Ok(crate::expr::json::from_json(&Value::Array(entries.to_vec())))
    }
}
