//! Files' texts as the editor has them, readable off the request loop: open
//! buffers, and the disk texts of the project's files, kept from scans and
//! read again once the watcher says a file changed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use super::projects::Linters;
use crate::engine::Linter;

#[derive(Default)]
pub struct Texts {
    buffers: RwLock<HashMap<PathBuf, Arc<str>>>,
    /// Every project file known, with its text unless it changed since read.
    disk: RwLock<HashMap<PathBuf, Option<Arc<str>>>>,
    /// Whether `disk` lists every project file.
    listed: AtomicBool,
}

impl Texts {
    /// The editor's text of `path`, open or closed.
    pub fn open(&self, path: &Path, text: &str) {
        self.buffers.write().expect("lock").insert(path.to_path_buf(), Arc::from(text));
    }

    pub fn close(&self, path: &Path) {
        self.buffers.write().expect("lock").remove(path);
    }

    /// A scan read `path`'s text from disk.
    pub fn scanned(&self, path: &Path, text: &str) {
        self.disk.write().expect("lock").insert(path.to_path_buf(), Some(Arc::from(text)));
    }

    /// `path` changed on disk (or appeared); `exists` false: it went.
    pub fn changed(&self, path: &Path, exists: bool) {
        let mut disk = self.disk.write().expect("lock");
        if exists { disk.insert(path.to_path_buf(), None); } else { disk.remove(path); }
    }

    /// `files` are every project file.
    pub fn listed(&self, files: &[PathBuf]) {
        let mut disk = self.disk.write().expect("lock");
        disk.retain(|path, _| files.binary_search(path).is_ok());
        for file in files {
            disk.entry(file.clone()).or_insert(None);
        }
        self.listed.store(true, Ordering::Relaxed);
    }

    /// `path`'s text: its open buffer, else the disk.
    pub fn text_of(&self, path: &Path) -> Option<Arc<str>> {
        if let Some(text) = self.buffers.read().expect("lock").get(path) {
            return Some(text.clone());
        }
        if let Some(Some(text)) = self.disk.read().expect("lock").get(path) {
            return Some(text.clone());
        }
        let text: Arc<str> = Arc::from(std::fs::read_to_string(path).ok()?);
        if let Some(slot) = self.disk.write().expect("lock").get_mut(path) {
            *slot = Some(text.clone());
        }
        Some(text)
    }

    /// The files `linter` lints under `roots` whose text holds one of `names`.
    pub fn holding(&self, linters: &Linters, linter: &Linter, roots: &[PathBuf], names: &[String]) -> Vec<PathBuf> {
        if !self.listed.load(Ordering::Relaxed) {
            self.listed(&super::scan::project_files(roots, linters, &|| true));
        }
        let mut files: Vec<PathBuf> = self.disk.read().expect("lock").keys()
            .chain(self.buffers.read().expect("lock").keys())
            .filter(|path| linters.for_path(path).is_some_and(|l| std::ptr::eq(&**l, linter)) && linter.wants(path))
            .cloned().collect();
        files.sort_unstable();
        files.dedup();
        files.retain(|path| self.text_of(path).is_some_and(|text| names.iter().any(|name| crate::engine::navigation::contains_spelled(text.as_bytes(), name.as_bytes()))));
        files
    }
}
