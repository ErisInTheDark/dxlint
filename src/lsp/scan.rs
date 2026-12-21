//! Background workspace scan: lints every file on disk and streams each
//! file's diagnostics to the client as soon as it is done, with progress.
//! Tabs the user has open go first, then the rest in path order. A newer scan
//! (config change) cancels older ones via the generation. Scans reuse and
//! update each config's `.dxcache`.
//!
//! Every lint's reads are kept, so an edit re-lints just the files it
//! affects ([`relint`]). Files the editor owns lint on their own worker
//! ([`edit`]), so the request loop never waits for a lint.
//!
//! Each batch (a scan, a relint queue, a burst of editor lints) shares one
//! [`LintRun`] per linter, like a CLI run: program-wide answers are checked
//! once per batch, not once per file. Editor batches go further and start
//! from the previous editor batch's answers the edits since left standing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use ignore::{DirEntry, WalkBuilder, WalkState};
use serde_json::json;

use super::projects::Linters;
use super::transport::Outbox;
use super::{convert, uri};
use super::live_cache::LiveCaches;
use crate::engine::cache::Cache;
use crate::engine::{Carried, Filed, LintRun, Linted, Linter};
use crate::engine::reads::Reads;

/// `indexed` answers: every filed entry by (index, key).
pub type IndexMap = HashMap<(String, String), Vec<serde_json::Value>>;

/// State shared between the request loop and scans.
#[derive(Default)]
pub struct Shared {
    /// Files the request loop lints itself (open buffers, gitignored tabs);
    /// scans leave them and their diagnostics alone.
    pub editor: Mutex<HashSet<PathBuf>>,
    /// URIs that currently show at least one diagnostic, with dxlint's own
    /// part of them (and their version): a hosted server's joins it.
    pub published: Mutex<HashMap<String, (Option<i64>, Vec<serde_json::Value>)>>,
    /// What hosted servers pushed, by URI and server.
    hosted: Mutex<HashMap<String, Vec<(u32, Vec<serde_json::Value>)>>>,
    /// Config errors and notices by URI: a `.dx` file is linted too, and
    /// shows both.
    pub config: Mutex<HashMap<String, Vec<serde_json::Value>>>,
    /// By root config URI: the error saying a newer dxlint owns its cache.
    outdated: Mutex<HashMap<String, serde_json::Value>>,
    pub generation: AtomicU64,
    /// Files the current scan lints next, ahead of the walk order.
    priority: Mutex<Priority>,
    /// What each file's latest lint read, to find the files an edit affects.
    pub reads: Mutex<HashMap<PathBuf, Arc<Reads>>>,
    relint: Mutex<Relint>,
    editing: Mutex<Editing>,
    /// The server is exiting: the editor worker stops.
    pub closing: AtomicBool,
    /// [`relint_check`]: each file on disk's latest problems, as compared.
    checked: Mutex<HashMap<PathBuf, Vec<String>>>,
    /// Each editor file's highlights from its latest lint, with the text
    /// they colour ([`convert::text_stamp`]): the editor asks for them next.
    pub highlights: Mutex<HashMap<PathBuf, (String, Vec<crate::engine::highlight::Highlight>)>>,
    /// Each editor file's fixable problems as last shown, with the text they
    /// fit: fixing on save applies these and never lints.
    pub shown: Mutex<HashMap<PathBuf, (String, Vec<crate::engine::Diagnostic>)>>,
    /// What each file's `index` rules filed in its latest lint (editor text
    /// for editor files): what `indexed` and searches read.
    pub filed: Mutex<HashMap<PathBuf, Arc<[Filed]>>>,
    /// Files' texts as the editor has them, for requests answered off the
    /// request loop.
    pub texts: super::texts::Texts,
    /// Cached `index_of` map per `(linter ptr, filed_version)`, so `codeLens`
    /// and `inlayHint` never clone all ~5k files' filings on every request.
    index_cache: Mutex<Vec<(std::sync::Weak<Linter>, u64, Arc<IndexMap>)>>,
    /// Linters whose `.dxcache` was saved during background scans, so clean
    /// server shutdown stamps them with `Stamp::at_close` even if no nav run opened.
    saved_linters: Mutex<Vec<Arc<Linter>>>,
    /// Shared navigation runs kept across `definition`/`references` requests
    /// (preloaded from `.dxcache` and incrementally carried across edits).
    nav_runs: Mutex<Vec<NavRun>>,
    /// Per-linter initialization lock so concurrent callers (navigation and the
    /// editor lint worker) share one `open_vouched` + `preload_graphs` pass
    /// instead of racing `build_graph` from scratch.
    nav_init: Mutex<HashMap<usize, Arc<Mutex<()>>>>,
    /// Configs built on [`MaintenanceWorker`] waiting for the main loop to install.
    pub ready_configs: Mutex<Vec<super::projects::PreparedProject>>,
    /// The editor asks again for every file's lenses and inlay hints when
    /// told to (`workspace/*/refresh`).
    pub refresh_shown: AtomicBool,
    filed_changed: AtomicBool,
    /// Filings changed since the server last handed linters their index.
    index_changed: AtomicBool,
    /// Monotonic counter bumped whenever `filed` changes.
    filed_version: AtomicU64,
}

/// `DXLINT_RELINT_CHECK=1`: files on disk an edit's dependency check let
/// keep their problems are linted afresh and compared ([`check_held`]);
/// differences go to stderr.
pub fn relint_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DXLINT_RELINT_CHECK").is_some())
}

fn problem_keys(diags: &[crate::engine::Diagnostic]) -> Vec<String> {
    let mut keys: Vec<String> = diags.iter().map(|d| format!("{}:{}-{} {} {}", d.rule, d.start, d.end, d.message, d.fix.is_some())).collect();
    keys.sort();
    keys
}

/// Lints `held` (files whose recorded reads an edit left standing) afresh
/// and reports any whose problems differ from their kept ones.
pub fn check_held(linters: Linters, held: Vec<PathBuf>, shared: Arc<Shared>) {
    if held.is_empty() { return }
    lint_thread(true, move || {
        let mut differ = 0;
        for path in &held {
            let Some(linter) = linters.for_path(path).filter(|l| l.wants(path)) else { continue };
            let Ok(text) = std::fs::read_to_string(path) else { continue };
            let Some(kept) = shared.checked.lock().expect("lock").get(path).cloned() else { continue };
            let fresh = problem_keys(&linter.lint(path, &text));
            if fresh != kept {
                differ += 1;
                eprintln!("dxlint relint check: DIFFERS {}", path.display());
                for line in kept.iter().filter(|line| !fresh.contains(line)) { eprintln!("  kept only: {line}") }
                for line in fresh.iter().filter(|line| !kept.contains(line)) { eprintln!("  fresh only: {line}") }
            }
        }
        eprintln!("dxlint relint check: {} held, {differ} differ", held.len());
    });
}

/// A file the editor owns, to lint: an open buffer's text, or a gitignored
/// tab read from disk (`text` and `version` are `None`).
pub struct EditorLint {
    pub path: PathBuf,
    pub uri: String,
    pub version: Option<i64>,
    pub text: Option<String>,
    pub linter: Arc<Linter>,
    /// The buffer reads as it opened: any run may have linted that text.
    pub unedited: bool,
}

struct NavRun {
    linter: Arc<Linter>,
    revision: u64,
    carried: Carried,
    cache: Arc<crate::engine::cache::Cache>,
}

/// Editor files waiting for [`edit`], latest text each, and whether its
/// worker runs.
#[derive(Default)]
struct Editing {
    queue: Vec<EditorLint>,
    running: bool,
    /// Each linter's last editor run, which the next one starts from.
    carried: Vec<(Arc<Linter>, Carried)>,
}

/// Files waiting for [`relint`], the linters to use, and whether its
/// worker runs.
#[derive(Default)]
struct Relint {
    queue: VecDeque<PathBuf>,
    linters: Linters,
    running: bool,
}

#[derive(Default)]
struct Priority {
    /// The scan this queue belongs to; older scans' workers never take from it.
    generation: u64,
    queue: VecDeque<PathBuf>,
}

impl Shared {
    /// Publishes, with the uri's config diagnostics, skipping the message
    /// when a clean file was already clean.
    pub fn publish(&self, out: &Outbox, uri: &str, version: Option<i64>, diagnostics: serde_json::Value) {
        let own = match diagnostics {
            serde_json::Value::Array(own) => own,
            _ => Vec::new(),
        };
        self.send_diagnostics(out, uri, version, own);
    }

    /// What hosted server `server` pushed for `uri`, shown with dxlint's own.
    pub fn publish_hosted(&self, out: &Outbox, server: u32, uri: &str, diagnostics: Vec<serde_json::Value>) {
        {
            let mut hosted = self.hosted.lock().expect("lock");
            let entry = hosted.entry(uri.to_owned()).or_default();
            entry.retain(|(from, _)| *from != server);
            if !diagnostics.is_empty() { entry.push((server, diagnostics)) }
            if entry.is_empty() { hosted.remove(uri); }
        }
        let (version, own) = self.published.lock().expect("lock").get(uri).cloned().unwrap_or_default();
        self.send_diagnostics(out, uri, version, own);
    }

    /// A hosted server stopped: what it pushed goes.
    pub fn forget_hosted(&self, out: &Outbox, server: u32) {
        let uris: Vec<String> = self.hosted.lock().expect("lock").iter().filter(|(_, from)| from.iter().any(|(s, _)| *s == server)).map(|(uri, _)| uri.clone()).collect();
        for uri in uris { self.publish_hosted(out, server, &uri, Vec::new()) }
    }

    fn send_diagnostics(&self, out: &Outbox, uri: &str, version: Option<i64>, own: Vec<serde_json::Value>) {
        let mut list = own.clone();
        list.extend(self.config.lock().expect("lock").get(uri).into_iter().flatten().cloned());
        list.extend(self.outdated.lock().expect("lock").get(uri).cloned());
        list.extend(self.hosted.lock().expect("lock").get(uri).into_iter().flatten().flat_map(|(_, pushed)| pushed.iter().cloned()));
        let empty = list.is_empty();
        {
            let mut published = self.published.lock().expect("lock");
            if empty && published.remove(uri).is_none() {
                return;
            }
            if !empty {
                published.insert(uri.to_string(), (version, own));
            }
        }
        let diagnostics = serde_json::Value::Array(list);
        let mut params = json!({ "uri": uri, "diagnostics": diagnostics });
        if let Some(v) = version {
            params["version"] = json!(v);
        }
        out.notify("textDocument/publishDiagnostics", params);
    }

    /// A newer dxlint owns the `.dxcache` beside `root`, so this server saves
    /// nothing there: an error on that config, and `dxlint/outdated` once,
    /// for an editor that can start the newer dxlint instead.
    pub fn outdated(&self, out: &Outbox, root: &Path, newer: crate::engine::cache::Newer) {
        let uri = uri::from_path(&root.join(crate::config::CONFIG_NAME));
        let error = json!({
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
            "severity": convert::ERROR,
            "source": "dxlint",
            "message": newer.to_string(),
        });
        if self.outdated.lock().expect("lock").insert(uri.clone(), error).is_none() {
            out.notify("dxlint/outdated", json!({}));
        }
        self.publish(out, &uri, None, json!([]));
    }

    /// The editor has been idle: its last editor lint runs' answers (per-file
    /// node memories) go, freeing their memory. Warm navigation runs stay in
    /// memory across pauses so unseen-symbol lookups never fall back to cold
    /// (they are saved and released on config reload or server shutdown).
    /// False (nothing done) while an editor lint runs.
    pub fn forget_editor_runs(&self) -> bool {
        let carried = {
            let mut editing = self.editing.lock().expect("lock");
            if editing.running { return false }
            std::mem::take(&mut editing.carried)
        };
        drop(carried);
        crate::alloc::release();
        true
    }

    /// Pre-warms `linter`'s navigation state in the background: opens its
    /// `.dxcache` (restoring saved programs, module graphs, and nav entries)
    /// and ensures its primary module graph (with export links) is built and
    /// ready before the first Find All References request arrives.
    pub fn warm_nav(&self, linter: &Arc<Linter>) {
        if self.closing.load(Ordering::Relaxed) { return }
        if !linter.has_references() && !linter.has_definition() { return }
        self.open_nav(linter);
        if self.closing.load(Ordering::Relaxed) { return }
        if linter.has_references() {
            linter.warm_module_graphs();
        }
    }

    /// Opens `linter`'s navigation run unless one is open, so its saved
    /// module graphs are in place before the editor lint builds any.
    pub fn open_nav(&self, linter: &Arc<Linter>) {
        let open = self.nav_runs.lock().expect("lock").iter().any(|entry| Arc::ptr_eq(&entry.linter, linter));
        if !open { self.nav_carried(linter); }
    }

    /// A shared navigation [`Carried`] snapshot for `linter` at its current
    /// revision: reuses the warm snapshot when unchanged, carries it across
    /// edits, and starts from `.dxcache` on first use. Its cache answers
    /// saved questions only until the first edit ([`Cache`] judges one
    /// moment); after that it is kept for saving what the runs found.
    pub fn nav_carried(&self, linter: &Arc<Linter>) -> Carried {
        let revision = linter.revision();
        {
            let runs = self.nav_runs.lock().expect("lock");
            if let Some(found) = runs.iter().find(|entry| Arc::ptr_eq(&entry.linter, linter) && entry.revision == revision) {
                return found.carried.clone();
            }
        }
        // One open or carry per linter at a time: concurrent asks share it.
        let gate = {
            let mut init = self.nav_init.lock().expect("lock");
            init.entry(Arc::as_ptr(linter) as usize).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
        };
        let _guard = gate.lock().expect("lock");
        {
            let runs = self.nav_runs.lock().expect("lock");
            if let Some(found) = runs.iter().find(|entry| Arc::ptr_eq(&entry.linter, linter) && entry.revision == revision) {
                return found.carried.clone();
            }
        }
        let previous = {
            let mut runs = self.nav_runs.lock().expect("lock");
            runs.iter().position(|entry| Arc::ptr_eq(&entry.linter, linter)).map(|i| runs.swap_remove(i))
        };
        let (carried, cache) = match previous {
            Some(entry) => (linter.run_carrying(Some(entry.carried)).serial().carried(), entry.cache),
            None => {
                crate::engine::cache::Stamp::note(&linter.root);
                let has_buffers = crate::engine::reads::overlays_changed() > 0;
                let cache = Arc::new(crate::engine::cache::Cache::open_vouched(linter, has_buffers));
                let run = linter.run().serial().answering_from(Some(&cache));
                (run.carried(), cache)
            }
        };
        let mut runs = self.nav_runs.lock().expect("lock");
        if let Some(existing) = runs.iter().find(|entry| Arc::ptr_eq(&entry.linter, linter) && entry.revision == revision) {
            return existing.carried.clone();
        }
        runs.retain(|entry| !Arc::ptr_eq(&entry.linter, linter));
        runs.push(NavRun { linter: linter.clone(), revision, carried: carried.clone(), cache });
        carried
    }

    /// Drops and saves navigation caches for linters no longer in `active`.
    pub fn prune_nav_caches(&self, active: &Linters) {
        let stale: Vec<NavRun> = {
            let mut runs = self.nav_runs.lock().expect("lock");
            let mut stale = Vec::new();
            let mut i = 0;
            while i < runs.len() {
                if active.all().any(|l| Arc::ptr_eq(l, &runs[i].linter)) {
                    i += 1;
                } else {
                    stale.push(runs.swap_remove(i));
                }
            }
            stale
        };
        {
            let mut init = self.nav_init.lock().expect("lock");
            init.retain(|&ptr, _| active.all().any(|l| Arc::as_ptr(l) as usize == ptr));
        }
        // A save writes the whole `.dxcache`: never on the request loop.
        if !stale.is_empty() {
            let _ = std::thread::Builder::new().stack_size(crate::engine::WORKER_STACK).spawn(move || Self::save_nav_entries(stale, false));
        }
    }

    /// Saves navigation runs' accumulated program/module answers into `.dxcache`
    /// as the server closes: the last save of each cache, stamped when this
    /// process can vouch for what it holds ([`crate::engine::cache::Stamp::at_close`]).
    pub fn save_nav_caches_closing(&self) {
        let entries = std::mem::take(&mut *self.nav_runs.lock().expect("lock"));
        let stamped_roots: HashSet<PathBuf> = entries.iter().map(|e| e.linter.root.clone()).collect();
        Self::save_nav_entries(entries, true);
        let extra = std::mem::take(&mut *self.saved_linters.lock().expect("lock"));
        for linter in extra {
            if stamped_roots.contains(&linter.root) { continue }
            if let Some(stamp) = crate::engine::cache::Stamp::at_close(&linter.root) {
                let cache = crate::engine::cache::Cache::open(&linter);
                let _ = cache.stamped(Some(stamp)).save_known(false);
            }
        }
    }

    fn save_nav_entries(entries: Vec<NavRun>, closing: bool) {
        for NavRun { linter, carried, cache, .. } in entries {
            let run = linter.run_shared(&carried).serial();
            run.keep_answers_in(&cache);
            drop(run);
            drop(carried);
            if let Ok(cache) = Arc::try_unwrap(cache) {
                let stamp = closing.then(|| crate::engine::cache::Stamp::at_close(&linter.root)).flatten();
                let _ = cache.keeping_build(linter.take_kept_build()).stamped(stamp).save_known(false);
            }
        }
    }

    /// Moves files to the front of the running scan.
    pub fn prioritize(&self, files: impl IntoIterator<Item = PathBuf>) {
        self.priority.lock().expect("lock").queue.extend(files);
    }

    fn next_priority(&self, generation: u64) -> Option<PathBuf> {
        let mut p = self.priority.lock().expect("lock");
        if p.generation != generation {
            return None;
        }
        p.queue.pop_front()
    }

    /// Lints an editor file's `text` in `run`, keeping what the lint read and
    /// the file's highlights.
    fn lint_editor(&self, run: &LintRun<'_>, path: &Path, text: &str) -> Linted {
        let ((linted, highlights), reads) = crate::engine::reads::track(|| run.lint_highlighting(path, text));
        self.reads.lock().expect("lock").insert(path.to_path_buf(), crate::engine::reads::kept(reads));
        if let Some(highlights) = highlights {
            self.highlights.lock().expect("lock").insert(path.to_path_buf(), (convert::text_stamp(text), highlights));
        }
        linted
    }

    /// Keeps what `path`'s latest lint filed; its problems are the caller's.
    fn keep_filed(&self, path: &Path, linted: Linted) -> Vec<crate::engine::Diagnostic> {
        let mut filed = self.filed.lock().expect("lock");
        let before = if linted.filed.is_empty() { filed.remove(path) } else { filed.insert(path.to_path_buf(), linted.filed.into()) };
        if before.as_deref().unwrap_or_default() != filed.get(path).map_or(&[][..], |now| &now[..]) {
            self.filings_changed();
        }
        linted.diags
    }

    fn filings_changed(&self) {
        self.filed_version.fetch_add(1, Ordering::Relaxed);
        self.filed_changed.store(true, Ordering::Relaxed);
        self.index_changed.store(true, Ordering::Relaxed);
    }

    /// Every entry `linter`'s `index` rules filed in the files of its project,
    /// cached per `filed_version` so interactive requests share one `Arc`.
    pub fn index_of(&self, linter: &Arc<Linter>, linters: &Linters) -> Arc<IndexMap> {
        let version = self.filed_version.load(Ordering::Relaxed);
        let cached = self.index_cache.lock().expect("lock").iter()
            .find(|(of, at, _)| *at == version && of.upgrade().is_some_and(|of| Arc::ptr_eq(&of, linter)))
            .map(|(_, _, map)| map.clone());
        if let Some(map) = cached {
            return map;
        }
        let mut out: IndexMap = HashMap::new();
        {
            let filed = self.filed.lock().expect("lock");
            for (path, entries) in filed.iter() {
                if !linters.for_path(path).is_some_and(|l| Arc::ptr_eq(l, linter)) { continue }
                for f in entries.iter() {
                    for k in &f.keys {
                        out.entry((f.index.clone(), k.clone())).or_default()
                            .push(json!({ "file": path.to_string_lossy(), "offset": f.start, "end": f.end, "label": f.label }));
                    }
                }
            }
        }
        let built = Arc::new(out);
        let mut cache = self.index_cache.lock().expect("lock");
        cache.retain(|(of, at, _)| *at == version && of.strong_count() > 0);
        cache.push((Arc::downgrade(linter), version, built.clone()));
        built
    }

    /// Whether filings changed since last asked.
    pub fn take_index_changed(&self) -> bool {
        self.index_changed.swap(false, Ordering::Relaxed)
    }

    /// What the files `linter` serves filed, as its lints read it.
    pub fn index_answers(&self, linter: &Linter, linters: &Linters) -> crate::engine::index_answers::IndexAnswers {
        let filed = self.filed.lock().expect("lock");
        let own = filed.iter().filter(|(path, _)| linters.for_path(path).is_some_and(|l| std::ptr::eq(&**l, linter)));
        crate::engine::index_answers::IndexAnswers::of(&linter.root, own.map(|(path, filed)| (path.as_path(), &filed[..])))
    }

    /// At the end of a batch whose lints changed some filings: other files'
    /// lenses and inlay hints may list them, so the editor asks again.
    fn refresh_shown(&self, out: &Outbox) {
        if self.filed_changed.swap(false, Ordering::Relaxed) && self.refresh_shown.load(Ordering::Relaxed) {
            for method in ["workspace/codeLens/refresh", "workspace/inlayHint/refresh"] {
                out.request(&format!("dxlint-{method}"), method, serde_json::Value::Null);
            }
        }
    }

    /// A file gone from disk files nothing any more.
    pub fn forget_filed(&self, path: &Path) {
        if self.filed.lock().expect("lock").remove(path).is_some() { self.filings_changed() }
    }
}

/// One batch's [`LintRun`] per linter.
struct Runs<'a>(Vec<(&'a Linter, LintRun<'a>)>);

impl<'a> Runs<'a> {
    /// Editor lints start from the last editor run's answers that the edits
    /// since left standing, and may split a big file over threads: a
    /// keystroke redoes only what the edited text could change.
    fn editor(linters: impl IntoIterator<Item = &'a Linter>, carried: &mut Vec<(Arc<Linter>, Carried)>) -> Self {
        Self::new(linters, |linter| {
            let previous = carried.iter().position(|(l, _)| std::ptr::eq(&**l, linter)).map(|index| carried.swap_remove(index).1);
            linter.run_after(previous)
        })
    }

    /// Background lints run each file on one thread: nobody waits on one
    /// file, and split rule groups would each hold its facts. Like a CLI
    /// run, a program's answers go once its files are done, not at the end
    /// of the batch (kept for `.dxcache` when saved).
    fn background(linters: impl IntoIterator<Item = &'a Linter>) -> Self {
        Self::new(linters, |linter| linter.run().serial().retiring().keeping_answers())
    }

    fn new(linters: impl IntoIterator<Item = &'a Linter>, mut run: impl FnMut(&'a Linter) -> LintRun<'a>) -> Self {
        let mut runs: Vec<(&Linter, LintRun<'_>)> = Vec::new();
        for linter in linters {
            if !runs.iter().any(|(l, _)| std::ptr::eq(*l, linter)) {
                runs.push((linter, run(linter)));
            }
        }
        Runs(runs)
    }

    fn of(&self, linter: &Linter) -> Option<&LintRun<'a>> {
        self.0.iter().find(|(l, _)| std::ptr::eq(*l, linter)).map(|(_, run)| run)
    }

    /// Ends the batch: drops the batch's `LintRun`s and trims allocator pools.
    /// Linters providing navigation keep their parsed units warm in memory so
    /// unseen-symbol queries never re-parse the workspace from scratch.
    fn finish(self) {
        for (linter, run) in self.0 {
            drop(run);
            if !linter.has_references() && !linter.has_definition() {
                linter.forget_units();
            }
        }
        crate::alloc::trim();
        crate::alloc::release();
    }
}

/// Re-lints files on disk (whose reads an edit broke) on one background
/// worker, until a new scan takes over.
pub fn relint(linters: Linters, files: Vec<PathBuf>, shared: Arc<Shared>, out: Outbox) {
    let generation = shared.generation.load(Ordering::SeqCst);
    {
        let mut relint = shared.relint.lock().expect("lock");
        relint.linters = linters;
        for f in files {
            if !relint.queue.contains(&f) {
                relint.queue.push_back(f);
            }
        }
        if std::mem::replace(&mut relint.running, true) {
            return;
        }
    }
    lint_thread(true, move || {
        let current = || shared.generation.load(Ordering::SeqCst) == generation;
        // A config change that matters rescans, which ends this batch.
        let linters = shared.relint.lock().expect("lock").linters.clone();
        let runs = Runs::background(linters.all().map(|l| &**l));
        let mut caches = LiveCaches::reporting(shared.clone(), out.clone());
        loop {
            let path = {
                let mut relint = shared.relint.lock().expect("lock");
                match relint.queue.pop_front() {
                    // A newer scan lints everything anyway.
                    Some(path) if current() => path,
                    _ => {
                        relint.queue.clear();
                        relint.running = false;
                        break;
                    }
                }
            };
            let Some(linter) = linters.for_path(&path).filter(|l| l.wants(&path)) else { continue };
            let Some(run) = runs.of(linter) else { continue };
            publish_disk(linter, run, caches.of(linter), &shared, &out, &path, current);
            crate::alloc::trim();
        }
        shared.refresh_shown(&out);
        caches.save();
        runs.finish();
    });
}

/// Lints a file the editor owns on the editor worker, replacing a queued
/// lint of the same file. Only the latest text's result is published.
pub fn edit(shared: &Arc<Shared>, out: &Outbox, lint: EditorLint) {
    {
        let mut editing = shared.editing.lock().expect("lock");
        match editing.queue.iter_mut().find(|queued| queued.path == lint.path) {
            Some(queued) => *queued = lint,
            None => editing.queue.push(lint),
        }
        if std::mem::replace(&mut editing.running, true) {
            return;
        }
    }
    let (shared, out) = (shared.clone(), out.clone());
    lint_thread(false, move || loop {
        let (batch, mut carried) = {
            let mut editing = shared.editing.lock().expect("lock");
            if editing.queue.is_empty() || shared.closing.load(Ordering::SeqCst) {
                editing.queue.clear();
                editing.running = false;
                return;
            }
            (std::mem::take(&mut editing.queue), std::mem::take(&mut editing.carried))
        };
        let runs = Runs::editor(batch.iter().map(|lint| &*lint.linter), &mut carried);
        for lint in &batch {
            if shared.closing.load(Ordering::SeqCst) {
                break;
            }
            let Some(run) = runs.of(&lint.linter) else { continue };
            let disk;
            let text = match &lint.text {
                Some(text) => Some(text.as_str()),
                None if lint.linter.wants(&lint.path) => {
                    disk = std::fs::read_to_string(&lint.path).ok();
                    disk.as_deref()
                }
                None => None,
            };
            let (diags, shown) = match text {
                Some(text) => {
                    let saved = lint.unedited.then(|| Cache::open(&lint.linter))
                        .and_then(|cache| saved_result(&cache, &lint.linter, &lint.path, text, &shared));
                    let found = shared.keep_filed(&lint.path, saved.unwrap_or_else(|| {
                        shared.open_nav(&lint.linter);
                        shared.lint_editor(run, &lint.path, text)
                    }));
                    if std::env::var_os("DXLINT_EDITOR_CHECK").is_some() {
                        check_against_fresh(&lint.linter, &lint.path, text, &found);
                    }
                    let fixable = found.iter().filter(|d| d.fix.is_some()).cloned().collect();
                    (convert::diagnostics(text, &found, &lint.linter), Some((convert::text_stamp(text), fixable)))
                }
                None => (json!([]), None),
            };
            // A newer text is queued, or the editor let go of the file.
            let newer = shared.editing.lock().expect("lock").queue.iter().any(|queued| queued.path == lint.path);
            if !newer && shared.editor.lock().expect("lock").contains(&lint.path) {
                match shown {
                    Some(shown) => shared.shown.lock().expect("lock").insert(lint.path.clone(), shown),
                    None => shared.shown.lock().expect("lock").remove(&lint.path),
                };
                shared.publish(&out, &lint.uri, lint.version, diags);
            }
            crate::alloc::trim();
        }
        shared.refresh_shown(&out);
        // Runs of linters a reload replaced have nobody left to serve.
        carried.retain(|(linter, _)| Arc::strong_count(linter) > 1);
        for (linter, run) in runs.0 {
            if let Some(lint) = batch.iter().find(|lint| std::ptr::eq(&*lint.linter, linter)) {
                carried.push((lint.linter.clone(), run.carried()));
            }
        }
        shared.editing.lock().expect("lock").carried = carried;
    });
}

/// `DXLINT_EDITOR_CHECK=1`: every editor lint, which starts from the file's
/// last one, is checked against a fresh lint; differences go to stderr.
fn check_against_fresh(linter: &Linter, path: &Path, text: &str, found: &[crate::engine::Diagnostic]) {
    let key = |d: &crate::engine::Diagnostic| format!("{}:{}-{} {} {}", d.rule, d.start, d.end, d.message, d.fix.is_some());
    let mut fresh: Vec<String> = linter.lint(path, text).iter().map(key).collect();
    let mut carried: Vec<String> = found.iter().map(key).collect();
    fresh.sort();
    carried.sort();
    if fresh == carried {
        eprintln!("dxlint editor check: same ({} problems)", fresh.len());
        return;
    }
    for line in carried.iter().filter(|line| !fresh.contains(line)) { eprintln!("dxlint editor check: EXTRA {line}") }
    for line in fresh.iter().filter(|line| !carried.contains(line)) { eprintln!("dxlint editor check: MISSING {line}") }
}

/// `path`'s result for `text` from `cache`, if it holds, keeping what it read.
fn saved_result(cache: &Cache, linter: &Linter, path: &Path, text: &str, shared: &Shared) -> Option<Linted> {
    let rel = linter.relative(path).to_string_lossy().replace('\\', "/");
    let (linted, reads) = cache.lookup(linter, &rel, text).zip(cache.saved_reads(&rel))?;
    shared.reads.lock().expect("lock").insert(path.to_path_buf(), crate::engine::reads::kept(reads));
    Some(linted)
}

/// Lints a file on disk (from `cache` when it can) and publishes the
/// result, unless the editor owns the file. Returns the problem count.
fn publish_disk(linter: &Linter, run: &LintRun<'_>, cache: &Cache, shared: &Shared, out: &Outbox, path: &Path, current: impl Fn() -> bool) -> Option<usize> {
    let open = || shared.editor.lock().expect("lock").contains(path);
    if open() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    shared.texts.scanned(path, &text);
    let rel = linter.relative(path).to_string_lossy().replace('\\', "/");
    let linted = match cache.result(run, linter, &rel, path, &text) {
        Some(linted) => {
            if let Some(reads) = cache.reads_of(&rel) {
                shared.reads.lock().expect("lock").insert(path.to_path_buf(), crate::engine::reads::kept(reads));
            }
            linted
        }
        None => {
            let (linted, reads) = run.lint_tracked(path, &text);
            let reads = crate::engine::reads::kept(reads);
            cache.store(run.linter(), &rel, &text, &linted, reads.clone());
            shared.reads.lock().expect("lock").insert(path.to_path_buf(), reads);
            linted
        }
    };
    // The editor may own the file by now: its buffer's lint files for it.
    let diags = if open() { linted.diags } else { shared.keep_filed(path, linted) };
    if relint_check() {
        shared.checked.lock().expect("lock").insert(path.to_path_buf(), problem_keys(&diags));
    }
    // The editor may have opened the file while it was being linted; then
    // the buffer's diagnostics win.
    if current() && !open() {
        shared.publish(out, &uri::from_path(path), None, convert::diagnostics(&text, &diags, linter));
    }
    Some(diags.len())
}

/// Walks `roots` like the CLI does: `.gitignore` respected, hidden files
/// included, `.git` skipped, and directories `keep_dir` rejects skipped.
/// Roots inside other roots are dropped.
pub fn walker(roots: &[PathBuf], keep_dir: impl Fn(&Path) -> bool + Send + Sync + 'static) -> Option<WalkBuilder> {
    let mut sorted: Vec<&PathBuf> = roots.iter().collect();
    sorted.sort();
    let mut outer: Vec<&PathBuf> = Vec::new();
    for root in sorted {
        if !outer.iter().any(|o| root.starts_with(o)) {
            outer.push(root);
        }
    }
    let (first, rest) = outer.split_first()?;
    let mut walker = WalkBuilder::new(first);
    for root in rest {
        walker.add(root);
    }
    walker.hidden(false).filter_entry(move |e: &DirEntry| {
        e.file_name() != ".git" && (!e.file_type().is_some_and(|t| t.is_dir()) || keep_dir(e.path()))
    });
    Some(walker)
}

/// Whether a walk of the workspace would reach `path`, ie it is not
/// gitignored (or otherwise ignored). Only `path`'s ancestors are listed, and
/// an ignored ancestor stops the walk early. Paths outside every root count
/// as reached, and a path not on disk yet (an unsaved buffer) is judged by
/// its directory.
pub fn walk_reaches(roots: &[PathBuf], path: &Path) -> bool {
    let Some(root) = roots.iter().filter(|r| path.starts_with(r)).max_by_key(|r| r.components().count()) else {
        return true;
    };
    if !path.exists() {
        return path.parent().is_none_or(|dir| dir == root.as_path() || walk_reaches(roots, dir));
    }
    let target = path.to_path_buf();
    let Some(walk) = walker(std::slice::from_ref(root), move |dir| target.starts_with(dir)) else { return true };
    walk.build().flatten().any(|e| e.path() == path)
}

/// Where a scan walks: each workspace root that a config covers, else the
/// config directories inside it. Nothing outside a config gets linted.
fn scan_roots(roots: &[PathBuf], linters: &Linters) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in roots {
        if linters.covers(root) {
            out.push(root.clone());
        } else {
            out.extend(linters.config_dirs().filter(|d| d.starts_with(root)).cloned());
        }
    }
    out
}

/// Every file some config wants under `roots`, in path order (a program's
/// files lie together); stops early once `going` says no.
pub(super) fn project_files(roots: &[PathBuf], linters: &Linters, going: &(dyn Fn() -> bool + Sync)) -> Vec<PathBuf> {
    let kept = linters.clone();
    let Some(walk) = walker(&scan_roots(roots, linters), move |dir| worth_walking(&kept, dir)) else {
        return Vec::new();
    };
    let found = Mutex::new(Vec::new());
    walk.build_parallel().run(|| {
        Box::new(|entry| {
            if !going() {
                return WalkState::Quit;
            }
            let Ok(entry) = entry else { return WalkState::Continue };
            let path = entry.path();
            if entry.file_type().is_some_and(|t| t.is_file()) && linters.for_path(path).is_some_and(|l| l.wants(path)) {
                found.lock().expect("lock").push(path.to_path_buf());
            }
            WalkState::Continue
        })
    });
    let mut found = found.into_inner().expect("lock");
    found.sort_unstable();
    found
}

/// Directories the nearest config ignores hold nothing to lint, unless a
/// nested config lives below them.
fn worth_walking(linters: &Linters, dir: &Path) -> bool {
    match linters.for_dir(dir) {
        Some(l) if l.is_ignored(dir) => linters.config_dirs().any(|c| c.starts_with(dir)),
        _ => true,
    }
}

/// Scans `roots`: brings what `index` rules filed up to date first (running
/// only them, on files the kept index can't answer), then, when `full`,
/// lints `tabs`, then every other file in path order, each with its nearest
/// config.
pub fn start(linters: Linters, roots: Vec<PathBuf>, tabs: Vec<PathBuf>, shared: Arc<Shared>, out: Outbox, progress: bool, full: bool) {
    let generation = shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
    *shared.priority.lock().expect("lock") = Priority { generation, queue: tabs.into() };
    lint_thread(true, move || Scan::new(linters, shared, out, progress, generation, full).run(&roots));
}

/// A thread that lints: worker-sized stack, as deep questions need, and an
/// owned pool, which the next lint thread takes over: one batch's free
/// blocks serve the next instead of each thread spreading over a new shard.
/// Runs `work` on a lint worker. Background workers (scans, relints) run at
/// a low priority: nobody waits on them, and they must not slow the user's
/// machine.
/// Editor workers keep their own pools ([`crate::alloc::Family`]).
fn lint_thread(background: bool, work: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new().stack_size(crate::engine::WORKER_STACK).spawn(move || {
        if background { lower_priority() }
        let _pool = crate::alloc::own_pool_in(if background { crate::alloc::Family::Work } else { crate::alloc::Family::Editor });
        work()
    }).expect("lint thread");
}

/// Lowers the calling thread's CPU priority. Only CPU: Windows' background
/// mode also lowers memory priority, and trimming a lint's working set
/// stalls it for seconds. Best effort: a refusal leaves it as it was.
fn lower_priority() {
    #[cfg(windows)]
    {
        // Below normal yields to foreground/editor threads without suffering
        // the severe starvation and priority-inversion stalls of LOWEST (-2)
        // when holding shared locks (module graph / program caches).
        const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
        extern "system" {
            fn GetCurrentThread() -> *mut std::ffi::c_void;
            fn SetThreadPriority(thread: *mut std::ffi::c_void, priority: i32) -> i32;
        }
        // SAFETY: changes only the calling thread's own scheduling.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
    // Linux nice values are per thread: `who` 0 is the calling thread.
    #[cfg(target_os = "linux")]
    {
        extern "C" {
            fn setpriority(which: i32, who: u32, priority: i32) -> i32;
        }
        // SAFETY: changes only the calling thread's own scheduling.
        unsafe { setpriority(0, 0, 10) };
    }
    #[cfg(target_vendor = "apple")]
    {
        const QOS_CLASS_UTILITY: u32 = 0x11;
        extern "C" {
            fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
        }
        // SAFETY: changes only the calling thread's own scheduling.
        unsafe { pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0) };
    }
}

struct Scan {
    linters: Linters,
    shared: Arc<Shared>,
    out: Outbox,
    progress: bool,
    generation: u64,
    token: String,
    /// Files already linted (or skipped) by this scan.
    done: Mutex<HashSet<PathBuf>>,
    /// URIs this scan published, for the stale sweep.
    touched: Mutex<HashSet<String>>,
    files: AtomicUsize,
    problems: AtomicUsize,
    /// Known once the walk is done.
    total: AtomicUsize,
    caches: Mutex<LiveCaches>,
    /// Whether it lints every file, else only brings filings up to date.
    full: bool,
    /// Whether its progress began (an index-only scan shows none while the
    /// kept index is current).
    begun: std::sync::atomic::AtomicBool,
}

impl Scan {
    fn new(linters: Linters, shared: Arc<Shared>, out: Outbox, progress: bool, generation: u64, full: bool) -> Scan {
        Scan {
            linters,
            progress,
            generation,
            full,
            begun: std::sync::atomic::AtomicBool::new(false),
            token: format!("dxlint-scan-{generation}"),
            done: Mutex::default(),
            touched: Mutex::default(),
            files: AtomicUsize::new(0),
            problems: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            caches: Mutex::new(LiveCaches::reporting(shared.clone(), out.clone())),
            shared,
            out,
        }
    }

    fn current(&self) -> bool {
        self.shared.generation.load(Ordering::SeqCst) == self.generation
    }

    fn run(self, roots: &[PathBuf]) {
        if self.full {
            self.begin("scanning workspace");
        }
        // With no configs there is nothing to lint; the stale sweep below
        // still clears what earlier configs reported.
        let runs = Runs::background(self.linters.all().map(|l| &**l));
        let mut reindexed = 0;
        // The searches' data (their commands) is worked out beside the index.
        let data: Vec<std::thread::JoinHandle<()>> = self.linters.all().filter(|l| l.searches.iter().any(|s| s.data.is_some())).map(|linter| {
            let linter = linter.clone();
            std::thread::spawn(move || {
                crate::engine::cache::restore_runs(&linter);
                linter.work_out_search_data();
            })
        }).collect();
        if !self.linters.is_empty() {
            if self.full {
                self.drain(&[], &runs);
            }
            let files = self.collect(roots);
            let stale = self.seed(&files);
            reindexed = stale.len();
            self.reindex(&stale, &runs);
            // Warm navigation state (restoring `.dxcache` and building the
            // primary module graph with export links) in the background so
            // Find All References on any unseen symbol is warm from the start.
            if self.current() && !self.shared.closing.load(Ordering::Relaxed) {
                for linter in self.linters.all() {
                    if !self.current() || self.shared.closing.load(Ordering::Relaxed) { break }
                    self.shared.warm_nav(linter);
                }
            }
            if !self.full && data.iter().any(|run| !run.is_finished()) {
                self.begin("gathering search data");
                self.report("gathering search data".to_owned(), 0, 0);
            }
            if self.full {
                self.total.store(files.len(), Ordering::Relaxed);
                self.drain(&files, &runs);
            }
        }
        for run in data { let _ = run.join(); }
        // Files the editor owns were skipped, so nothing is pruned.
        // On server shutdown, `save_nav_caches` owns the final save with `Quick` vouching.
        if !self.shared.closing.load(Ordering::SeqCst) {
            self.caches.lock().expect("lock").save();
        }
        runs.finish();
        if self.full && self.current() {
            self.sweep();
        }
        self.shared.refresh_shown(&self.out);
        let message = if self.full {
            format!("{} files, {} problems", self.files.load(Ordering::Relaxed), self.problems.load(Ordering::Relaxed))
        } else {
            format!("search index: {reindexed} files brought up to date")
        };
        self.report_end(&message);
    }

    fn begin(&self, message: &str) {
        if !self.progress || self.begun.swap(true, Ordering::Relaxed) { return }
        let (token, generation) = (&self.token, self.generation);
        self.out.request(&format!("progress-{generation}"), "window/workDoneProgress/create", json!({ "token": token }));
        let value = json!({ "kind": "begin", "title": "dxlint", "message": message, "cancellable": false, "percentage": 0 });
        self.out.notify("$/progress", json!({ "token": token, "value": value }));
    }

    fn report(&self, message: String, done: usize, total: usize) {
        if !self.begun.load(Ordering::Relaxed) { return }
        let value = if total == 0 {
            json!({ "kind": "report", "message": message })
        } else {
            json!({ "kind": "report", "message": message, "percentage": (done * 100 / total).min(100) })
        };
        self.out.notify("$/progress", json!({ "token": self.token, "value": value }));
    }

    fn report_end(&self, message: &str) {
        if !self.begun.load(Ordering::Relaxed) { return }
        self.out.notify("$/progress", json!({ "token": self.token, "value": { "kind": "end", "message": message } }));
    }

    /// Runs only the `index` rules of `stale` files in parallel (no full lint:
    /// most never parse, their rules' `requires` turn them away), keeping what
    /// they file in the table and the cache's index.
    fn reindex(&self, stale: &[PathBuf], runs: &Runs<'_>) {
        if stale.is_empty() { return }
        self.begin("rebuilding search index");
        let editor = self.shared.editor.lock().expect("lock").clone();
        // Pre-compute each linter's `index` rule mask once and filter out
        // editor-owned or non-applicable files before touching disk.
        let mut ptrs: Vec<*const Linter> = Vec::new();
        let mut masks: Vec<Vec<bool>> = Vec::new();
        for linter in self.linters.all() {
            let ptr = &**linter as *const Linter;
            if !ptrs.contains(&ptr) {
                ptrs.push(ptr);
                masks.push(linter.rules.iter().map(|rule| rule.files()).collect());
            }
        }
        let work: Vec<(&PathBuf, &Linter, &LintRun<'_>, usize)> = stale.iter().filter_map(|path| {
            if editor.contains(path) { return None }
            let linter = self.linters.for_path(path).filter(|l| l.wants(path))?;
            let run = runs.of(linter)?;
            let ptr = &**linter as *const Linter;
            let mask_idx = ptrs.iter().position(|&p| p == ptr)?;
            let rel = linter.relative(path);
            if !linter.any_rule_applies(&rel, &masks[mask_idx]) { return None }
            Some((path, &**linter, run, mask_idx))
        }).collect();
        if work.is_empty() { return }
        let total = work.len();
        let done = AtomicUsize::new(0);
        let threads = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .saturating_sub(1)
            .clamp(1, 16)
            .min(total);
        let queue = crate::engine::WorkSteal::new(total, threads);
        let batch_results: Vec<Vec<(&PathBuf, &Linter, String, u64, Vec<Filed>)>> = if threads <= 1 {
            let mut out = Vec::with_capacity(total);
            for &(path, linter, run, mask_idx) in &work {
                if !self.current() || self.shared.closing.load(Ordering::Relaxed) { break }
                let n = done.fetch_add(1, Ordering::Relaxed);
                if n.is_multiple_of(50) {
                    self.report(format!("rebuilding search index {n}/{total}"), n, total);
                }
                let Ok(text) = std::fs::read_to_string(path) else { continue };
                let filed = linter.split(run.lint_only(path, &text, &masks[mask_idx])).filed;
                let rel = linter.relative(path).to_string_lossy().replace('\\', "/");
                out.push((path, linter, rel, crate::engine::reads::hash_bytes(text.as_bytes()), filed));
            }
            crate::alloc::trim();
            vec![out]
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..threads).map(|worker_id| {
                    let (work, masks, queue, done) = (&work, &masks, &queue, &done);
                    std::thread::Builder::new().stack_size(crate::engine::WORKER_STACK).spawn_scoped(scope, move || {
                        let _worker = crate::engine::worker_active();
                        let _pool = crate::alloc::own_pool_in(crate::alloc::Family::Work);
                        let mut out = Vec::new();
                        let mut local = 0usize;
                        loop {
                            if !self.current() || self.shared.closing.load(Ordering::Relaxed) { break }
                            let Some(idx) = queue.next(worker_id) else { break };
                            let Some(&(path, linter, run, mask_idx)) = work.get(idx) else { break };
                            let n = done.fetch_add(1, Ordering::Relaxed);
                            if n.is_multiple_of(100) {
                                self.report(format!("rebuilding search index {n}/{total}"), n, total);
                            }
                            let Ok(text) = std::fs::read_to_string(path) else { continue };
                            let filed = linter.split(run.lint_only(path, &text, &masks[mask_idx])).filed;
                            let rel = linter.relative(path).to_string_lossy().replace('\\', "/");
                            out.push((path, linter, rel, crate::engine::reads::hash_bytes(text.as_bytes()), filed));
                            local += 1;
                            if local.is_multiple_of(128) { crate::alloc::trim() }
                        }
                        crate::alloc::trim();
                        out
                    }).expect("reindex worker")
                }).collect();
                handles.into_iter().map(|h| h.join().expect("reindex worker")).collect()
            })
        };
        if !self.current() { return }
        // Commit filings in one batch per table so we don't lock or save 5,000 times.
        let editor_now = self.shared.editor.lock().expect("lock").clone();
        let mut changed = false;
        {
            let mut filed_map = self.shared.filed.lock().expect("lock");
            let mut caches = self.caches.lock().expect("lock");
            for chunk in batch_results {
                for (path, linter, rel, hash, filed) in chunk {
                    caches.of(linter).keep_filed(&rel, hash, &filed);
                    if editor_now.contains(path) { continue }
                    let before = if filed.is_empty() {
                        filed_map.remove(path)
                    } else {
                        filed_map.insert(path.clone(), filed.into())
                    };
                    if before.as_deref().unwrap_or_default() != filed_map.get(path).map_or(&[][..], |now| &now[..]) {
                        changed = true;
                    }
                }
            }
        }
        if changed { self.shared.filings_changed() }
        self.shared.refresh_shown(&self.out);
        // A restart before the scan ends still finds it, along with the warm
        // programs and module answers this reindex already resolved.
        if !self.shared.closing.load(Ordering::SeqCst) {
            let mut caches = self.caches.lock().expect("lock");
            for &(linter, ref run) in &runs.0 {
                run.keep_answers_in(caches.of(linter));
            }
            caches.save();
            let mut saved = self.shared.saved_linters.lock().expect("lock");
            for linter in self.linters.all() {
                if !saved.iter().any(|existing| Arc::ptr_eq(existing, linter)) {
                    saved.push(linter.clone());
                }
            }
        }
    }

    /// Every file some config wants, in path order: a program's files lie
    /// together, so its answers can go once they are done.
    fn collect(&self, roots: &[PathBuf]) -> Vec<PathBuf> {
        let files = project_files(roots, &self.linters, &|| self.current());
        if self.current() { self.shared.texts.listed(&files) }
        files
    }

    /// Fills the table of filings from each config's kept index for the
    /// files whose listing stayed put: searches and lenses answer before the
    /// scan reaches them (it refreshes each as it goes).
    /// Returns the files the index can't answer, for configs with `index` rules.
    fn seed(&self, files: &[PathBuf]) -> Vec<PathBuf> {
        let mut stale = Vec::new();
        for linter in self.linters.all().filter(|linter| linter.indexes()) {
            let only: Vec<bool> = linter.rules.iter().map(|rule| rule.files()).collect();
            let own: Vec<PathBuf> = files.iter().filter(|path| {
                self.linters.for_path(path).is_some_and(|l| std::ptr::eq(&**l, &**linter))
                    && linter.any_rule_applies(&linter.relative(path), &only)
            }).cloned().collect();
            let Some(index) = crate::engine::kept_index::KeptIndex::read(linter) else {
                stale.extend(own);
                continue;
            };
            let current = index.current(&linter.root, &own, crate::engine::kept_index::listed_stamps(&own));
            let mut filed = self.shared.filed.lock().expect("lock");
            for (path, found) in current.filed {
                filed.entry(path).or_insert_with(|| found.into());
            }
            stale.extend(current.stale);
            self.shared.filings_changed();
        }
        self.shared.refresh_shown(&self.out);
        stale
    }

    /// Lints priority files, then `files` in order, one at a time: the
    /// editor and the rest of the machine stay responsive, and the server
    /// never holds more than one file's lint (`.dxcache` makes most scans
    /// quick anyway).
    fn drain(&self, files: &[PathBuf], runs: &Runs<'_>) {
        let mut next = files.iter();
        while self.current() {
            let Some(path) = self.shared.next_priority(self.generation).or_else(|| next.next().cloned()) else { break };
            self.lint(&path, runs);
            crate::alloc::trim();
        }
    }

    fn lint(&self, path: &Path, runs: &Runs<'_>) {
        if !self.done.lock().expect("lock").insert(path.to_path_buf()) {
            return;
        }
        let Some(linter) = self.linters.for_path(path).filter(|l| l.wants(path)) else { return };
        let Some(run) = runs.of(linter) else { return };
        let mut caches = self.caches.lock().expect("lock");
        let Some(problems) = publish_disk(linter, run, caches.of(linter), &self.shared, &self.out, path, || self.current()) else { return };
        drop(caches);
        self.problems.fetch_add(problems, Ordering::Relaxed);
        self.touched.lock().expect("lock").insert(uri::from_path(path));
        let n = self.files.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_multiple_of(100) {
            self.shared.refresh_shown(&self.out);
        }
        if self.progress && n.is_multiple_of(100) {
            let total = self.total.load(Ordering::Relaxed);
            let value = if total == 0 {
                json!({ "kind": "report", "message": format!("{n} files") })
            } else {
                json!({ "kind": "report", "message": format!("{n}/{total} files"), "percentage": (n * 100 / total).min(100) })
            };
            self.out.notify("$/progress", json!({ "token": self.token, "value": value }));
        }
    }

    /// Files that showed problems before but were not seen now (deleted, or
    /// no longer owned by any language) get cleared.
    fn sweep(&self) {
        let touched = self.touched.lock().expect("lock");
        // By path: the editor's URIs for open files are spelled its own way.
        let editor = self.shared.editor.lock().expect("lock").clone();
        let owned = |u: &str| uri::to_path(u).is_some_and(|p| editor.contains(&p));
        let stale: Vec<String> =
            self.shared.published.lock().expect("lock").keys().filter(|u| !touched.contains(*u) && !owned(u)).cloned().collect();
        for u in stale {
            self.shared.publish(&self.out, &u, None, json!([]));
        }
        let mut filed = self.shared.filed.lock().expect("lock");
        let before = filed.len();
        filed.retain(|path, _| editor.contains(path) || touched.contains(&uri::from_path(path)));
        if filed.len() != before { self.shared.filings_changed() }
    }
}

/// Standard LSP `RequestCancelled` error code for superseded or cancelled
/// interactive requests.
pub(crate) const REQUEST_CANCELLED: i64 = -32800;

/// Coalescing key for interactive requests: a newer request for the same
/// document/feature supersedes any older queued one.
#[derive(PartialEq, Eq)]
pub enum JobKey {
    SemanticTokens(PathBuf),
    CodeLens(PathBuf),
    InlayHint(PathBuf),
    Search,
    Definition,
    References,
}

struct InteractiveJob {
    id: serde_json::Value,
    key: Option<JobKey>,
    cancel: Arc<AtomicBool>,
    run: Box<dyn FnOnce(&AtomicBool) -> serde_json::Value + Send>,
    /// Where its answer goes: the editor, or (for a request joined with
    /// hosted servers' answers) the request loop.
    to: Answer,
}

/// Where an interactive job's answer goes.
#[derive(Clone)]
pub enum Answer {
    Editor,
    /// Posted to the request loop as [`super::OWN_ANSWER`].
    Joined(super::Inbox),
}

impl Answer {
    fn give(&self, out: &Outbox, id: serde_json::Value, answer: Result<serde_json::Value, &str>) {
        match (self, answer) {
            (Answer::Editor, Ok(result)) => out.respond(id, result),
            (Answer::Editor, Err(why)) => out.respond_error(id, REQUEST_CANCELLED, why),
            (Answer::Joined(inbox), answer) => {
                let params = match answer {
                    Ok(result) => json!({ "id": id, "result": result }),
                    Err(why) => json!({ "id": id, "error": { "code": REQUEST_CANCELLED, "message": why } }),
                };
                let _ = inbox.send(Ok(Some(json!({ "jsonrpc": "2.0", "method": super::OWN_ANSWER, "params": params }))));
            }
        }
    }
}

#[derive(Default)]
struct InteractiveQueue {
    queue: VecDeque<InteractiveJob>,
    /// Cancellation flags of currently running jobs, keyed by JSON-RPC id.
    running: Vec<(serde_json::Value, Arc<AtomicBool>)>,
    closed: bool,
}

/// Bounded normal-priority worker pool for interactive LSP requests
/// (`semanticTokens` cache misses, `codeLens`, `inlayHint`, `hover`, `search`),
/// keeping the main request loop free for instant on-save `codeAction` /
/// `formatting` and buffer updates.
pub struct InteractivePool {
    out: Outbox,
    state: Arc<(Mutex<InteractiveQueue>, Condvar)>,
    threads: Vec<JoinHandle<()>>,
}

impl InteractivePool {
    pub fn new(out: Outbox) -> Self {
        InteractivePool { out, state: Arc::default(), threads: Vec::new() }
    }

    fn ensure_started(&mut self) {
        if !self.threads.is_empty() { return }
        for _ in 0..2 {
            let state = self.state.clone();
            let out = self.out.clone();
            let handle = std::thread::Builder::new().stack_size(crate::engine::WORKER_STACK).spawn(move || {
                let _pool = crate::alloc::own_pool_in(crate::alloc::Family::Editor);
                loop {
                    let job = {
                        let (lock, cv) = &*state;
                        let mut q = lock.lock().expect("lock");
                        loop {
                            if let Some(job) = q.queue.pop_front() {
                                q.running.push((job.id.clone(), job.cancel.clone()));
                                break Some(job);
                            }
                            if q.closed { break None }
                            q = cv.wait(q).expect("wait");
                        }
                    };
                    let Some(job) = job else { return };
                    let result = (job.run)(&job.cancel);
                    let cancelled = job.cancel.load(Ordering::Relaxed);
                    {
                        let (lock, _) = &*state;
                        let mut q = lock.lock().expect("lock");
                        q.running.retain(|(id, _)| *id != job.id);
                    }
                    job.to.give(&out, job.id, if cancelled { Err("request cancelled") } else { Ok(result) });
                    crate::alloc::trim();
                }
            }).expect("interactive worker");
            self.threads.push(handle);
        }
    }

    pub fn submit(&mut self, id: serde_json::Value, key: Option<JobKey>, to: Answer, run: impl FnOnce() -> serde_json::Value + Send + 'static) {
        self.submit_cancellable(id, key, to, move |_| run());
    }

    pub fn submit_cancellable(&mut self, id: serde_json::Value, key: Option<JobKey>, to: Answer, run: impl FnOnce(&AtomicBool) -> serde_json::Value + Send + 'static) {
        self.ensure_started();
        let (lock, cv) = &*self.state;
        let mut q = lock.lock().expect("lock");
        if let Some(ref k) = key {
            let mut i = 0;
            while i < q.queue.len() {
                if q.queue[i].key.as_ref() == Some(k) {
                    if let Some(old) = q.queue.remove(i) {
                        old.to.give(&self.out, old.id, Err("request superseded"));
                    }
                } else {
                    i += 1;
                }
            }
        }
        q.queue.push_back(InteractiveJob { id, key, cancel: Arc::new(AtomicBool::new(false)), run: Box::new(run), to });
        cv.notify_one();
    }

    pub fn cancel(&self, id: &serde_json::Value) {
        let (lock, _) = &*self.state;
        let mut q = lock.lock().expect("lock");
        if let Some(pos) = q.queue.iter().position(|job| &job.id == id) {
            if let Some(old) = q.queue.remove(pos) {
                old.to.give(&self.out, old.id, Err("request cancelled"));
            }
            return;
        }
        for (running_id, flag) in &q.running {
            if running_id == id {
                flag.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn finish(self) {
        {
            let (lock, cv) = &*self.state;
            let mut q = lock.lock().expect("lock");
            q.closed = true;
            cv.notify_all();
        }
        for handle in self.threads {
            let _ = handle.join();
        }
    }
}

/// Settled disk-change batch processed off the main request loop.
pub struct DepsBatch {
    pub linters: Linters,
    pub roots: Vec<PathBuf>,
    pub scan_workspace: bool,
    pub changed: HashSet<PathBuf>,
    pub appeared: HashSet<PathBuf>,
    pub settling: Vec<PathBuf>,
    pub docs: HashSet<PathBuf>,
    pub ignored_tabs: HashSet<PathBuf>,
}

/// Index-reader refresh batch processed off the main request loop.
pub struct IndexReadersBatch {
    pub linters: Linters,
    pub docs: HashSet<PathBuf>,
    pub ignored_tabs: HashSet<PathBuf>,
}

/// Immutable snapshot of open editor buffers for background config compilation.
pub struct SnapshotSources(pub HashMap<PathBuf, String>);

impl crate::config::source::SourceProvider for SnapshotSources {
    fn read(&self, path: &Path) -> std::io::Result<String> {
        let key = crate::config::source::normalize_path(path);
        match self.0.get(&key) {
            Some(text) => Ok(text.clone()),
            None => crate::config::source::SourceProvider::read(&crate::config::source::Disk, path),
        }
    }
}

/// One config to load/check on [`MaintenanceWorker`].
pub struct ConfigLoadItem {
    pub config: PathBuf,
    pub nested: Vec<PathBuf>,
    pub existing: Option<(u64, Vec<PathBuf>)>,
}

/// Batch of discovered configs compiled off the main loop.
pub struct LoadConfigsBatch {
    pub items: Vec<ConfigLoadItem>,
    pub sources: SnapshotSources,
}

#[derive(Default)]
struct MaintenanceQueue {
    discover: Option<Vec<PathBuf>>,
    load_configs: Option<LoadConfigsBatch>,
    deps: Option<DepsBatch>,
    index_readers: Option<IndexReadersBatch>,
    closed: bool,
}

/// Single serialized worker for heavy dependency checks (`relint_dependents` on
/// settled disk changes and `relint_index_readers`), coalescing bursts so the
/// main LSP thread never stalls on `is_stale`, `module_answer`, or `IndexAnswers`.
pub struct MaintenanceWorker {
    shared: Arc<Shared>,
    out: Outbox,
    inject: super::Inbox,
    state: Arc<(Mutex<MaintenanceQueue>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl MaintenanceWorker {
    pub fn new(shared: Arc<Shared>, out: Outbox, inject: super::Inbox) -> Self {
        MaintenanceWorker { shared, out, inject, state: Arc::default(), thread: None }
    }

    fn ensure_started(&mut self) {
        if self.thread.is_some() { return }
        let state = self.state.clone();
        let shared = self.shared.clone();
        let out = self.out.clone();
        let inject = self.inject.clone();
        let handle = std::thread::Builder::new().stack_size(crate::engine::WORKER_STACK).spawn(move || {
            let _pool = crate::alloc::own_pool_in(crate::alloc::Family::Work);
            loop {
                let (discover, load_configs, deps, index_readers) = {
                    let (lock, cv) = &*state;
                    let mut q = lock.lock().expect("lock");
                    loop {
                        if q.discover.is_some() || q.load_configs.is_some() || q.deps.is_some() || q.index_readers.is_some() {
                            break (q.discover.take(), q.load_configs.take(), q.deps.take(), q.index_readers.take());
                        }
                        if q.closed { return }
                        q = cv.wait(q).expect("wait");
                    }
                };
                if shared.closing.load(Ordering::SeqCst) { return }
                if let Some(roots) = discover {
                    run_discover_batch(roots, &inject);
                }
                if shared.closing.load(Ordering::SeqCst) { return }
                if let Some(batch) = load_configs {
                    run_load_configs_batch(batch, &shared, &inject);
                }
                if shared.closing.load(Ordering::SeqCst) { return }
                if let Some(batch) = deps {
                    run_deps_batch(batch, &shared, &out, &inject);
                }
                if shared.closing.load(Ordering::SeqCst) { return }
                if let Some(batch) = index_readers {
                    run_index_readers_batch(batch, &shared, &out, &inject);
                }
                crate::alloc::trim();
            }
        }).expect("maintenance worker");
        self.thread = Some(handle);
    }

    pub fn enqueue_discover(&mut self, roots: Vec<PathBuf>) {
        self.ensure_started();
        let (lock, cv) = &*self.state;
        let mut q = lock.lock().expect("lock");
        q.discover = Some(roots);
        cv.notify_one();
    }

    pub fn enqueue_load_configs(&mut self, batch: LoadConfigsBatch) {
        self.ensure_started();
        let (lock, cv) = &*self.state;
        let mut q = lock.lock().expect("lock");
        q.load_configs = Some(batch);
        cv.notify_one();
    }

    pub fn enqueue_deps(&mut self, batch: DepsBatch) {
        self.ensure_started();
        let (lock, cv) = &*self.state;
        let mut q = lock.lock().expect("lock");
        match &mut q.deps {
            Some(existing) => {
                existing.linters = batch.linters;
                existing.roots = batch.roots;
                existing.scan_workspace = batch.scan_workspace;
                existing.changed.extend(batch.changed);
                existing.appeared.extend(batch.appeared);
                for file in batch.settling {
                    if !existing.settling.contains(&file) { existing.settling.push(file) }
                }
                existing.docs = batch.docs;
                existing.ignored_tabs = batch.ignored_tabs;
            }
            None => q.deps = Some(batch),
        }
        cv.notify_one();
    }

    pub fn enqueue_index_readers(&mut self, batch: IndexReadersBatch) {
        self.ensure_started();
        let (lock, cv) = &*self.state;
        let mut q = lock.lock().expect("lock");
        q.index_readers = Some(batch);
        cv.notify_one();
    }

    pub fn finish(self) {
        {
            let (lock, cv) = &*self.state;
            let mut q = lock.lock().expect("lock");
            q.closed = true;
            cv.notify_all();
        }
        if let Some(handle) = self.thread {
            let _ = handle.join();
        }
    }
}

fn notify_dirty(inject: &super::Inbox, docs: Vec<PathBuf>, tabs: Vec<PathBuf>) {
    if docs.is_empty() && tabs.is_empty() { return }
    let msg = json!({
        "jsonrpc": "2.0",
        "method": super::DEPS_DIRTY,
        "params": { "docs": docs, "tabs": tabs },
    });
    let _ = inject.send(Ok(Some(msg)));
}

fn run_discover_batch(roots: Vec<PathBuf>, inject: &super::Inbox) {
    let (found, gitignores) = super::projects::discover(&roots);
    let configs: Vec<String> = found.into_iter().map(|p| p.to_string_lossy().into_owned()).collect();
    let ignores: Vec<(String, u64)> = gitignores.into_iter().map(|(p, h)| (p.to_string_lossy().into_owned(), h)).collect();
    let msg = json!({
        "jsonrpc": "2.0",
        "method": super::CONFIGS_DISCOVERED,
        "params": { "configs": configs, "gitignores": ignores },
    });
    let _ = inject.send(Ok(Some(msg)));
}

fn run_load_configs_batch(batch: LoadConfigsBatch, shared: &Arc<Shared>, inject: &super::Inbox) {
    let mut folded: HashSet<PathBuf> = HashSet::new();
    for item in batch.items {
        if shared.closing.load(Ordering::SeqCst) { return }
        if folded.contains(&item.config) { continue }
        let (existing_texts, existing_folded) = match &item.existing {
            Some((texts, f)) => (Some(*texts), f.as_slice()),
            None => (None, &[][..]),
        };
        if let Some(prep) = super::projects::prepare_load(&item.config, item.nested, true, existing_texts, existing_folded, &batch.sources) {
            folded.extend(prep.folded.iter().cloned());
            shared.ready_configs.lock().expect("lock").push(prep);
            let msg = json!({
                "jsonrpc": "2.0",
                "method": super::CONFIG_LOADED,
                "params": { "done": false },
            });
            let _ = inject.send(Ok(Some(msg)));
        }
    }
    if !shared.closing.load(Ordering::SeqCst) {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": super::CONFIG_LOADED,
            "params": { "done": true },
        });
        let _ = inject.send(Ok(Some(msg)));
    }
}

fn run_deps_batch(batch: DepsBatch, shared: &Arc<Shared>, out: &Outbox, inject: &super::Inbox) {
    let DepsBatch { linters, roots, scan_workspace, changed, appeared, settling, docs, ignored_tabs } = batch;
    let mut reached_dirs: HashMap<PathBuf, bool> = HashMap::new();
    let mut folder_reached = |path: &Path| -> bool {
        let Some(dir) = path.parent() else { return true };
        if let Some(&r) = reached_dirs.get(dir) { return r }
        let r = walk_reaches(&roots, dir);
        reached_dirs.insert(dir.to_path_buf(), r);
        r
    };
    let mut background: Vec<PathBuf> = Vec::new();
    for path in settling {
        if scan_workspace && linters.for_path(&path).is_some_and(|l| l.wants(&path)) && folder_reached(&path) && walk_reaches(&roots, &path) {
            if !background.contains(&path) { background.push(path) }
        } else if !docs.contains(&path) && !ignored_tabs.contains(&path) {
            shared.forget_filed(&path);
            shared.publish(out, &uri::from_path(&path), None, json!([]));
        }
    }
    if !changed.is_empty() {
        for linter in linters.all().filter(|l| changed.iter().any(|path| l.search_data_reads(path))) {
            let linter = linter.clone();
            std::thread::spawn(move || linter.work_out_search_data());
        }
        let (mut relevant, mut edited, mut came_or_went) = (Vec::new(), Vec::new(), Vec::new());
        for path in changed {
            let linted = docs.contains(&path) || ignored_tabs.contains(&path)
                || linters.for_path(&path).is_some_and(|l| l.wants(&path)) && folder_reached(&path);
            if linted { relevant.push(path) } else if appeared.contains(&path) { came_or_went.push(path) } else { edited.push(path) }
        }
        let linted_count = relevant.len();
        {
            let kept = shared.reads.lock().expect("lock");
            for (paths, stayed) in [(edited, true), (came_or_went, false)] {
                if paths.is_empty() { continue }
                let seen = linters.all().find_map(|linter| {
                    let own = kept.iter().filter(|(file, _)| linters.for_path(file).is_some_and(|l| Arc::ptr_eq(l, linter))).map(|(_, reads)| &**reads);
                    linter.could_see(&paths, &vec![stayed; paths.len()], own)
                });
                if let Some(seen) = seen {
                    super::why(|| format!("{} {} files nothing lints matter ({} ...): a read could see them ({seen})", paths.len(), if stayed { "edited" } else { "new or deleted" }, paths[0].display()));
                    relevant.extend(paths);
                }
            }
        }
        super::why(|| format!("{linted_count} changed files are linted, {} matter in all", relevant.len()));
        let relevant_set: HashSet<PathBuf> = relevant.into_iter().collect();
        if !relevant_set.is_empty() {
            for linter in linters.all() {
                linter.commands.forget_failures();
            }
            let all: Vec<PathBuf> = relevant_set.iter().cloned().collect();
            let stale: Vec<(&Arc<Linter>, crate::engine::Stale)> = linters.all().map(|l| (l, l.invalidate(&all))).collect();
            let reads: Vec<(PathBuf, Arc<Reads>)> = shared.reads.lock().expect("lock").iter().map(|(p, r)| (p.clone(), r.clone())).collect();
            let mut dirty_docs = Vec::new();
            let mut dirty_tabs = Vec::new();
            let mut held = Vec::new();
            for (path, reads) in reads {
                if shared.closing.load(Ordering::SeqCst) { return }
                let Some(linter) = linters.for_path(&path) else { continue };
                let Some((_, saved)) = stale.iter().find(|(l, ..)| Arc::ptr_eq(l, linter)) else { continue };
                if relevant_set.contains(&path) { continue }
                let editor = docs.contains(&path) || ignored_tabs.contains(&path);
                if !linter.is_stale(saved, &reads) {
                    if relint_check() && !editor && saved.may_touch(&reads) { held.push(path) }
                    continue;
                }
                if docs.contains(&path) {
                    dirty_docs.push(path);
                } else if ignored_tabs.contains(&path) {
                    dirty_tabs.push(path);
                } else if !background.contains(&path) {
                    background.push(path);
                }
            }
            check_held(linters.clone(), held, shared.clone());
            notify_dirty(inject, dirty_docs, dirty_tabs);
        }
    }
    if !background.is_empty() {
        relint(linters, background, shared.clone(), out.clone());
    }
}

fn run_index_readers_batch(batch: IndexReadersBatch, shared: &Arc<Shared>, out: &Outbox, inject: &super::Inbox) {
    let IndexReadersBatch { linters, docs, ignored_tabs } = batch;
    let readers: Vec<&Arc<Linter>> = linters.all().filter(|linter| linter.reads_index).collect();
    if readers.is_empty() { return }
    for linter in &readers {
        if shared.closing.load(Ordering::SeqCst) { return }
        linter.set_index(shared.index_answers(linter, &linters));
    }
    let reads: Vec<(PathBuf, Arc<Reads>)> = shared.reads.lock().expect("lock").iter().map(|(p, r)| (p.clone(), r.clone())).collect();
    let mut background = Vec::new();
    let mut dirty_docs = Vec::new();
    let mut dirty_tabs = Vec::new();
    for (path, reads) in reads {
        if shared.closing.load(Ordering::SeqCst) { return }
        let Some(linter) = linters.for_path(&path).filter(|linter| linter.reads_index) else { continue };
        if linter.index_holds(&reads) { continue }
        if docs.contains(&path) {
            dirty_docs.push(path);
        } else if ignored_tabs.contains(&path) {
            dirty_tabs.push(path);
        } else {
            background.push(path);
        }
    }
    notify_dirty(inject, dirty_docs, dirty_tabs);
    if !background.is_empty() {
        relint(linters, background, shared.clone(), out.clone());
    }
}
