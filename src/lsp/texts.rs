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
        let mut entries: Vec<(PathBuf, Option<Arc<str>>)> = {
            let buffers = self.buffers.read().expect("lock");
            let disk = self.disk.read().expect("lock");
            let mut seen: Vec<(PathBuf, Option<Arc<str>>)> = disk.iter()
                .filter(|(path, _)| linters.for_path(path).is_some_and(|l| std::ptr::eq(&**l, linter)) && linter.wants(path))
                .map(|(path, text)| (path.clone(), buffers.get(path).cloned().or_else(|| text.clone())))
                .collect();
            for (path, text) in buffers.iter() {
                if !disk.contains_key(path)
                    && linters.for_path(path).is_some_and(|l| std::ptr::eq(&**l, linter))
                    && linter.wants(path)
                {
                    seen.push((path.clone(), Some(text.clone())));
                }
            }
            seen
        };
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let threads = std::thread::available_parallelism().map_or(1, usize::from).clamp(1, 8).min(entries.len().div_ceil(128).max(1));
        let check = |text: &str| names.iter().any(|name| crate::engine::navigation::contains_spelled(text.as_bytes(), name.as_bytes()));
        if threads <= 1 {
            let mut loaded = Vec::new();
            let mut found = Vec::new();
            for (path, cached) in entries {
                let text = match cached {
                    Some(text) => text,
                    None => match std::fs::read_to_string(&path).ok() {
                        Some(s) => {
                            let text: Arc<str> = Arc::from(s);
                            loaded.push((path.clone(), text.clone()));
                            text
                        }
                        None => continue,
                    },
                };
                if check(&text) { found.push(path); }
            }
            if !loaded.is_empty() {
                let mut disk = self.disk.write().expect("lock");
                for (path, text) in loaded {
                    if let Some(slot) = disk.get_mut(&path) { *slot = Some(text); }
                }
            }
            return found;
        }
        let chunk_size = entries.len().div_ceil(threads);
        let parts: Vec<(Vec<PathBuf>, Vec<(PathBuf, Arc<str>)>)> = std::thread::scope(|s| {
            let handles: Vec<_> = entries.chunks(chunk_size).map(|chunk| {
                s.spawn(move || {
                    let mut found = Vec::new();
                    let mut loaded = Vec::new();
                    for (path, cached) in chunk {
                        let text = match cached {
                            Some(text) => text.clone(),
                            None => match std::fs::read_to_string(path).ok() {
                                Some(s) => {
                                    let text: Arc<str> = Arc::from(s);
                                    loaded.push((path.clone(), text.clone()));
                                    text
                                }
                                None => continue,
                            },
                        };
                        if check(&text) { found.push(path.clone()); }
                    }
                    (found, loaded)
                })
            }).collect();
            handles.into_iter().map(|h| h.join().expect("texts holding worker")).collect()
        });
        let mut found = Vec::new();
        let mut any_loaded = false;
        for (f, l) in &parts {
            found.extend(f.iter().cloned());
            any_loaded |= !l.is_empty();
        }
        if any_loaded {
            let mut disk = self.disk.write().expect("lock");
            for (_, loaded) in parts {
                for (path, text) in loaded {
                    if let Some(slot) = disk.get_mut(&path) { *slot = Some(text); }
                }
            }
        }
        found
    }
}
