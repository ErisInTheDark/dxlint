//! Loaded configs. Each file is linted by its nearest `.dx` config; a
//! nested config fully replaces its parents for the files below it, unless
//! it folds into them (`config::load_tree`): then the parent's linter lints
//! its folder with the nested config's settings.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use super::transport::Outbox;
use super::{convert, scan};
use crate::config::source::{normalize_path, FileId, SourceProvider};
use crate::config::{self, CONFIG_NAME};
use crate::engine::symbols::Symbols;
use crate::engine::{build, Linter};

#[derive(Default)]
struct Project {
    /// The last good linter; a broken config keeps it.
    linter: Option<Arc<Linter>>,
    /// Every name of the config as last parsed (lazily built if loaded from `kept_build`).
    symbols: Option<Arc<Symbols>>,
    /// Every `.dx` file the config reads, imports included.
    files: HashSet<PathBuf>,
    /// Config errors by the URI of the file they point at.
    errors: HashMap<String, Vec<Value>>,
    /// The text of every file it read when last built, hashed: a file saved
    /// again unchanged (a checkout, a formatter) builds nothing.
    texts: u64,
    /// Nested configs checked when this project was built.
    nested_checked: Vec<PathBuf>,
}

/// Output of loading/compiling one config (possibly on a background thread),
/// ready to install into [`Projects`] on the main loop.
pub struct PreparedProject {
    pub config: PathBuf,
    pub dir: PathBuf,
    pub texts: u64,
    pub nested_checked: Vec<PathBuf>,
    pub folded: Vec<PathBuf>,
    pub built: crate::engine::Built,
    pub pending: Option<crate::engine::kept_build::Pending>,
}

fn hash_sources(sources: &crate::config::source::SourceMap) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    for (_, file) in sources.files() {
        std::hash::Hash::hash(&(&file.name, &file.text), &mut hasher);
    }
    std::hash::Hasher::finish(&hasher)
}

/// Loads or compiles `config` (checking `.dxcache`'s kept build first).
/// Safe to run off the main loop with an immutable source snapshot.
pub fn prepare_load(
    config: &Path,
    nested: Vec<PathBuf>,
    discovered: bool,
    existing_texts: Option<u64>,
    existing_folded: &[PathBuf],
    sources: &dyn SourceProvider,
) -> Option<PreparedProject> {
    let dir = config.parent()?.to_path_buf();
    // A config not loaded yet may assume the nested configs its kept build
    // found until the workspace search ends.
    let kept = |nested: &[PathBuf], assume: bool| {
        let candidate = crate::engine::kept_build::candidate(config, sources)?;
        let (built, folded, nested_checked) = if assume {
            candidate.built_assuming_nested(&dir, sources)?
        } else {
            let (built, folded) = candidate.built(&dir, nested, sources)?;
            (built, folded, nested.to_vec())
        };
        Some(PreparedProject { config: config.to_path_buf(), dir: dir.clone(), texts: hash_sources(&built.sources), nested_checked, folded, built, pending: None })
    };
    if existing_texts.is_none() {
        if let Some(prepared) = kept(&nested, !discovered) { return Some(prepared) }
    }
    let ignored = std::cell::RefCell::new(crate::path_globs::PathGlobs::default());
    let (loaded, folded) = config::load_tree(config, |ignores| { *ignored.borrow_mut() = ignores.clone(); nested.clone() }, None, sources);
    let texts = hash_sources(&loaded.sources);
    if existing_texts == Some(texts) && folded.len() == existing_folded.len() && folded.iter().all(|f| existing_folded.contains(f)) {
        return None;
    }
    if existing_texts.is_some() {
        if let Some(prepared) = kept(&nested, false) { return Some(prepared) }
    }
    let built = build(loaded, dir.clone());
    let pending = crate::engine::kept_build::pending_with_provider(&built, config.to_path_buf(), ignored.into_inner(), nested.clone(), folded.clone(), sources);
    Some(PreparedProject { config: config.to_path_buf(), dir, texts, nested_checked: nested, folded, built, pending })
}

#[derive(Default)]
pub struct Projects {
    /// Keyed by config directory.
    by_dir: HashMap<PathBuf, Project>,
    /// URIs currently showing config errors.
    error_uris: HashSet<String>,
    /// Every config known (loaded, or folded into another).
    known: HashSet<PathBuf>,
    /// Folded config directory → the directory of the config it folded into.
    folded: HashMap<PathBuf, PathBuf>,
    /// How loaded linters run commands: in the background, telling this
    /// callback each finished run's marker path; `None`: not at all (an
    /// untrusted workspace).
    pub commands: Option<Arc<dyn Fn(PathBuf) + Send + Sync>>,
}

/// Linters by config directory, snapshotted for background scans.
#[derive(Clone, Default)]
pub struct Linters(Arc<HashMap<PathBuf, Option<Arc<Linter>>>>);

impl Linters {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn for_path(&self, path: &Path) -> Option<&Arc<Linter>> {
        nearest(&self.0, path.parent()?)?.as_ref()
    }

    /// The linter of the nearest config at or above `dir`.
    pub fn for_dir(&self, dir: &Path) -> Option<&Arc<Linter>> {
        nearest(&self.0, dir)?.as_ref()
    }

    /// Whether a config (even a broken one) covers `dir`.
    pub fn covers(&self, dir: &Path) -> bool {
        nearest(&self.0, dir).is_some()
    }

    pub fn config_dirs(&self) -> impl Iterator<Item = &PathBuf> {
        self.0.keys()
    }

    /// Every working linter.
    pub fn all(&self) -> impl Iterator<Item = &Arc<Linter>> {
        self.0.values().flatten()
    }
}

/// The value for the nearest config directory at or above `dir`. A broken
/// nearest config still wins; its files never fall back to a parent config.
fn nearest<'a, T>(by_dir: &'a HashMap<PathBuf, T>, dir: &Path) -> Option<&'a T> {
    dir.ancestors().find_map(|d| by_dir.get(d))
}

/// Configs under `roots` (walked like the scan walks them), plus the nearest
/// one above each root; and the walk's `.gitignore`s with their text hashes.
pub fn discover(roots: &[PathBuf]) -> (HashSet<PathBuf>, HashMap<PathBuf, u64>) {
    let mut found: HashSet<PathBuf> = roots.iter().filter_map(|r| config::find(r)).collect();
    let mut gitignores = HashMap::new();
    if let Some(walker) = scan::walker(roots, |_| true) {
        for entry in walker.build().flatten() {
            if !entry.file_type().is_some_and(|t| t.is_file()) { continue }
            if entry.file_name() == CONFIG_NAME {
                found.insert(normalize_path(entry.path()));
            } else if entry.file_name() == ".gitignore" {
                let path = normalize_path(entry.path());
                gitignores.insert(path.clone(), crate::engine::reads::disk_hash(&path));
            }
        }
    }
    (found, gitignores)
}

impl Projects {
    pub fn linter_for(&self, path: &Path) -> Option<&Arc<Linter>> {
        nearest(&self.by_dir, path.parent()?)?.linter.as_ref()
    }

    pub fn linters(&self) -> Linters {
        Linters(Arc::new(self.by_dir.iter().map(|(dir, p)| (dir.clone(), p.linter.clone())).collect()))
    }

    pub fn dirs(&self) -> Vec<PathBuf> {
        self.by_dir.keys().cloned().collect()
    }

    pub fn is_config(&self, path: &Path) -> bool {
        path.file_name().is_some_and(|n| n == CONFIG_NAME) || self.by_dir.values().any(|p| p.files.contains(path))
    }

    /// Configs that read `file`: itself if it is a `.dx` config, plus every
    /// loaded config importing it.
    pub fn owners_of(&self, file: &Path) -> Vec<PathBuf> {
        let mut owners: Vec<PathBuf> =
            self.by_dir.iter().filter(|(_, p)| p.files.contains(file)).map(|(dir, _)| dir.join(CONFIG_NAME)).collect();
        if file.file_name().is_some_and(|n| n == CONFIG_NAME) && !owners.iter().any(|o| o == file) {
            owners.push(file.to_path_buf());
        }
        owners
    }

    /// The symbols of a config that reads `file` (a `.dx` file, or one of
    /// the read-only std copies), and the file's id in it. Lazily computes
    /// symbols when the config was loaded from `.dxcache`'s kept build.
    pub fn config_file(&mut self, file: &Path, sources: &dyn SourceProvider) -> Option<(Arc<Symbols>, FileId)> {
        let std = super::config_docs::std_module(file);
        let find_in = |symbols: &Arc<Symbols>| -> Option<(Arc<Symbols>, FileId)> {
            let id = symbols.sources.files().find(|(_, f)| match &std {
                Some(name) => f.name == *name,
                None => f.path.as_deref() == Some(file),
            })?.0;
            Some((symbols.clone(), id))
        };
        if let Some(found) = self.by_dir.values().filter_map(|p| p.symbols.as_ref()).find_map(find_in) {
            return Some(found);
        }
        let target_dir = self.by_dir.iter().find_map(|(dir, p)| {
            (p.symbols.is_none() && (p.files.contains(file) || std.is_some())).then(|| dir.clone())
        })?;
        let config = target_dir.join(CONFIG_NAME);
        let nested: Vec<PathBuf> = self.known.iter().filter(|c| c.parent().is_some_and(|d| d != target_dir && d.starts_with(&target_dir))).cloned().collect();
        let (loaded, _) = config::load_tree(&config, |_| nested, None, sources);
        let built = build(loaded, target_dir.clone());
        let symbols = built.symbols?;
        if let Some(project) = self.by_dir.get_mut(&target_dir) {
            project.symbols = Some(symbols.clone());
        }
        find_in(&symbols)
    }

    /// Snapshot of `(texts, folded, nested_checked)` for a loaded config.
    pub fn loaded_snapshot(&self, config: &Path) -> Option<(u64, Vec<PathBuf>, Vec<PathBuf>)> {
        let dir = config.parent()?;
        let p = self.by_dir.get(dir)?;
        p.linter.as_ref()?;
        let folded: Vec<PathBuf> = self.folded.iter().filter(|(_, root)| *root == dir).map(|(nested, _)| nested.join(CONFIG_NAME)).collect();
        Some((p.texts, folded, p.nested_checked.clone()))
    }

    /// Whether a loaded config reads `file` (itself, or an import).
    pub fn reads(&self, file: &Path) -> bool {
        self.by_dir.values().any(|p| p.files.contains(file))
    }

    /// Whether `configs` are exactly the configs known (loaded or folded).
    pub fn knows_exactly(&self, configs: &HashSet<PathBuf>) -> bool {
        self.known == *configs
    }

    pub fn is_loaded(&self, config: &Path) -> bool {
        config.parent().is_some_and(|dir| self.by_dir.contains_key(dir) || self.folded.contains_key(dir))
    }

    /// The config that loads `config`: the one it folded into, else itself.
    pub fn loader_of(&self, config: &Path) -> PathBuf {
        match config.parent().and_then(|dir| self.folded.get(dir)) {
            Some(root) => root.join(CONFIG_NAME),
            None => config.to_path_buf(),
        }
    }

    /// Whether `uri` shows config errors (notices aside).
    pub fn has_errors(&self, uri: &str) -> bool {
        self.error_uris.contains(uri) && self.by_dir.values()
            .any(|project| project.errors.get(uri).is_some_and(|list| list.iter().any(|d| d["severity"] == convert::ERROR)))
    }

    /// Drops configs not in `keep`. Returns whether any were dropped.
    pub fn retain(&mut self, keep: &HashSet<PathBuf>) -> bool {
        let before = self.by_dir.len() + self.folded.len();
        self.by_dir.retain(|dir, _| keep.contains(&dir.join(CONFIG_NAME)));
        self.folded.retain(|dir, _| keep.contains(&dir.join(CONFIG_NAME)));
        self.known.retain(|config| keep.contains(config));
        self.known.extend(keep.iter().cloned());
        self.by_dir.len() + self.folded.len() != before
    }

    /// (Re)loads one config, with the known configs below it that fold into
    /// it. Returns whether the linters changed: a new good build, or a config
    /// that no longer exists.
    pub fn load(&mut self, config: &Path, sources: &dyn SourceProvider, uri_of: &dyn Fn(&Path) -> String) -> bool {
        self.load_with(config, true, sources, uri_of)
    }

    /// Like [`Self::load`], allowing `.dxcache`'s kept build to assume its
    /// recorded nested configs when workspace discovery has not completed yet.
    pub fn load_with(&mut self, config: &Path, discovered: bool, sources: &dyn SourceProvider, uri_of: &dyn Fn(&Path) -> String) -> bool {
        let Some(dir) = config.parent() else { return false };
        if let Some(root) = self.folded.get(dir).cloned() {
            return self.load_with(&root.join(CONFIG_NAME), discovered, sources, uri_of);
        }
        self.known.insert(config.to_path_buf());
        if !config.is_file() {
            self.known.remove(config);
            self.folded.retain(|nested, root| nested != dir && root != dir);
            return self.by_dir.remove(dir).is_some();
        }
        let nested: Vec<PathBuf> = self.known.iter().filter(|c| c.parent().is_some_and(|d| d != dir && d.starts_with(dir))).cloned().collect();
        let existing_texts = self.by_dir.get(dir).filter(|p| p.linter.is_some()).map(|p| p.texts);
        let existing_folded: Vec<PathBuf> = self.folded.iter().filter(|(_, root)| *root == dir).map(|(nested, _)| nested.join(CONFIG_NAME)).collect();
        let Some(prep) = prepare_load(config, nested, discovered, existing_texts, &existing_folded, sources) else {
            return false;
        };
        self.install_prepared(prep, sources, uri_of)
    }

    /// Installs a [`PreparedProject`] built on this thread or a worker thread.
    pub fn install_prepared(&mut self, prep: PreparedProject, sources: &dyn SourceProvider, uri_of: &dyn Fn(&Path) -> String) -> bool {
        let PreparedProject { config, dir, texts, nested_checked, folded, built, pending } = prep;
        self.known.insert(config.clone());
        let unchanged = self.by_dir.get(&dir).is_some_and(|p| p.linter.is_some() && p.texts == texts)
            && folded.iter().all(|nested| nested.parent().is_some_and(|d| self.folded.get(d).is_some_and(|root| root == &dir)));
        if unchanged {
            if let Some(project) = self.by_dir.get_mut(&dir) {
                project.nested_checked = nested_checked;
            }
            return false;
        }
        let dir = dir.as_path();
        // Folded folders are linted by this config's linter: their own
        // entries go, so the nearest entry above them is this one.
        let before: Vec<PathBuf> = self.folded.iter().filter(|(_, root)| *root == dir).map(|(nested, _)| nested.clone()).collect();
        self.folded.retain(|_, root| root != dir);
        for nested in &folded {
            if let Some(nested_dir) = nested.parent() {
                self.by_dir.remove(nested_dir);
                self.folded.insert(nested_dir.to_path_buf(), dir.to_path_buf());
            }
        }
        // Configs that stopped folding load on their own again.
        let unfolded: Vec<PathBuf> = before.into_iter().filter(|d| !self.folded.contains_key(d)).collect();
        for nested in unfolded {
            self.load(&nested.join(CONFIG_NAME), sources, uri_of);
        }
        let project = self.by_dir.entry(dir.to_path_buf()).or_default();
        project.texts = texts;
        project.nested_checked = nested_checked;
        project.files = built.sources.files().filter_map(|(_, f)| f.path.clone()).collect();
        project.symbols = built.symbols.clone();
        project.errors.clear();
        let file_uri = |id| built.sources.get(id).path.as_deref().map(|p: &Path| uri_of(p));
        let notices = built.notices.iter().map(|e| (e, convert::INFORMATION));
        for (e, severity) in built.errors.iter().map(|e| (e, convert::ERROR)).chain(notices) {
            let file = e.span.and_then(|s| built.sources.get(s.file).path.clone()).unwrap_or_else(|| config.clone());
            project.errors.entry(uri_of(&file)).or_default().push(convert::config_error(&built.sources, e, severity, &file_uri));
        }
        let Some(linter) = built.linter else { return false };
        if let Some(pending) = pending {
            linter.set_pending_build(pending);
        }
        match &self.commands {
            Some(finished) => linter.commands.run_in_background(finished.clone()),
            None => linter.commands.disable(),
        }
        project.linter = Some(Arc::new(linter));
        true
    }

    /// Publishes every config's errors in the files they point at, clearing
    /// files that no longer have any. `shared` keeps them for those files'
    /// own lints, which publish both.
    pub fn publish_errors(&mut self, out: &Outbox, shared: &super::scan::Shared) {
        let mut by_uri: HashMap<&str, Vec<Value>> = HashMap::new();
        for project in self.by_dir.values() {
            for (u, errors) in &project.errors {
                let list = by_uri.entry(u).or_default();
                // Files imported by several configs report each error once.
                for e in errors {
                    if !list.contains(e) {
                        list.push(e.clone());
                    }
                }
            }
        }
        *shared.config.lock().expect("lock") = by_uri.iter().map(|(u, diags)| (u.to_string(), diags.clone())).collect();
        for stale in self.error_uris.iter().filter(|u| !by_uri.contains_key(u.as_str())) {
            shared.publish(out, stale, None, json!([]));
        }
        self.error_uris = by_uri.keys().map(|u| u.to_string()).collect();
        for u in by_uri.keys() {
            shared.publish(out, u, None, json!([]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_configs_that_fold_share_the_parent_linter_and_others_keep_their_own() {
        let dir = normalize_path(&std::env::temp_dir().join("dxlint-lsp-tests").join("projects-fold"));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["folds", "apart"] { std::fs::create_dir_all(dir.join(sub)).expect("dirs") }
        let rules = "lang t \"*.t\"\nin .t match bad /BAD/ { rule no-bad warn \"bad\" }\n";
        std::fs::write(dir.join(CONFIG_NAME), rules).expect("root");
        std::fs::write(dir.join("folds").join(CONFIG_NAME), "import ../.dx\nrule no-bad error\n").expect("folds");
        std::fs::write(dir.join("apart").join(CONFIG_NAME), rules).expect("apart");
        let configs: HashSet<PathBuf> = ["", "folds", "apart"].iter().map(|sub| dir.join(sub).join(CONFIG_NAME)).collect();
        let mut projects = Projects::default();
        projects.retain(&configs);
        let mut sorted: Vec<&PathBuf> = configs.iter().collect();
        sorted.sort_by_key(|c| c.components().count());
        for config in sorted {
            projects.load(&projects.loader_of(config), &crate::config::source::Disk, &|p: &Path| p.display().to_string());
        }
        let linter = |sub: &str| projects.linter_for(&dir.join(sub).join("x.t")).expect("linter").clone();
        assert!(Arc::ptr_eq(&linter(""), &linter("folds")));
        assert!(!Arc::ptr_eq(&linter(""), &linter("apart")));
    }
}
