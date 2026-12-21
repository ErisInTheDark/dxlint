//! Language server. Open documents are linted on every change, on their own
//! worker; the rest of the workspace is scanned in the background and
//! streamed file by file. Unsaved edits reach open files at once and the
//! rest when saved. Each file uses its nearest `.dx` config. `.dx` edits
//! reload configs live, with errors shown in place.

mod config_docs;
mod config_highlights;
mod convert;
mod hosted;
mod live_cache;
mod nav;
mod projects;
mod scan;
mod shown;
pub(crate) mod transport;
mod texts;
pub(crate) mod uri;

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use projects::Projects;
use scan::Shared;
use transport::Outbox;
use crate::config::source::{normalize_path, SourceProvider};
use crate::config::{self};
use crate::engine::{Linter, Moves};
use crate::line_index::LineIndex;
use crate::engine::Stale;
use crate::engine::reads::{self, Reads};

#[cfg(test)]
mod tests;

/// A client command (the VS Code extension's): `[uri, position]`, renaming
/// from that position once a fix leaving a placeholder is applied.
const RENAME_COMMAND: &str = "dxlint.renamePlaceholder";

/// Code-action kinds that ask for every fix in a file. One per spelling in
/// use: the extension is `dxlint`, the language is `dx`, and a settings key
/// the server drops silently is indistinguishable from working.
const FIX_ALL_KINDS: [&str; 2] = ["source.fixAll.dx", "source.fixAll.dxlint"];

struct Doc {
    uri: String,
    /// The editor's `languageId`: hosted servers are sent it.
    language: String,
    text: String,
    version: i64,
    opened_version: i64,
    /// Whether [`Server::editor_config`] lets this file be linted at all.
    lint: bool,
}

/// Config reads see unsaved editor buffers.
struct Overlay<'a>(&'a HashMap<PathBuf, Doc>);

impl SourceProvider for Overlay<'_> {
    fn read(&self, path: &Path) -> io::Result<String> {
        match self.0.get(&normalize_path(path)) {
            Some(doc) => Ok(doc.text.clone()),
            None => std::fs::read_to_string(path),
        }
    }
}

/// What the request loop receives: client messages, and the server's own
/// (finished command runs).
pub(crate) type Inbox = mpsc::Sender<io::Result<Option<Value>>>;

/// A finished background command run, posted to the request loop.
const COMMAND_DONE: &str = "dxlint/commandDone";
/// The language server's half of a request joined with hosted servers'
/// answers, posted by [`scan::InteractivePool`]: `{ id, result | error }`.
pub(crate) const OWN_ANSWER: &str = "dxlint/ownAnswer";
/// Open documents whose dependencies changed on disk, posted back by
/// [`scan::MaintenanceWorker`].
const DEPS_DIRTY: &str = "dxlint/depsDirty";
/// Workspace `.dx` configs discovered off the main request loop by
/// [`scan::MaintenanceWorker`], so startup walks never block navigation or saves.
pub(super) const CONFIGS_DISCOVERED: &str = "dxlint/configsDiscovered";
/// One or more discovered configs compiled off the main request loop by
/// [`scan::MaintenanceWorker`], ready for fast installation on the main loop.
pub(super) const CONFIG_LOADED: &str = "dxlint/configLoaded";

/// How long the request loop defers its background work.
#[derive(Clone, Copy)]
pub struct Pace {
    /// Background relints wait until changes on disk stop for this long...
    pub settle: Duration,
    /// ...or a burst has gone on this long: an agent saving a file over and
    /// over relints its readers once per half minute, not once per save.
    pub settle_at_most: Duration,
    /// How long without messages before the editor's kept answers go
    /// ([`scan::Shared::forget_editor_runs`]): typing keeps them, a pause
    /// frees their memory.
    pub editor_idle: Duration,
}

impl Pace {
    pub const EDITOR: Pace = Pace {
        settle: Duration::from_secs(3),
        settle_at_most: Duration::from_secs(30),
        editor_idle: Duration::from_secs(30),
    };
}

struct Server {
    out: Outbox,
    inject: Inbox,
    hosted: hosted::Hosted,
    shared: Arc<Shared>,
    interactive: scan::InteractivePool,
    maintenance: scan::MaintenanceWorker,
    /// Workspace folders.
    roots: Vec<PathBuf>,
    projects: Projects,
    docs: HashMap<PathBuf, Doc>,
    scan_workspace: bool,
    progress: bool,
    /// The client applies file renames in workspace edits: fixes that move
    /// a file are offered.
    renames: bool,
    /// Hover in source files shows the layers and facts at the cursor
    /// (`dxlint.inspectHover`).
    inspect_hover: bool,
    /// The editor's name for itself (`clientInfo.name`): where it draws a
    /// lens is `.dx`'s to say.
    client: String,
    warned_no_config: bool,
    /// Open documents whose diagnostics are out of date.
    dirty: HashSet<PathBuf>,
    /// Find every config again (a `.dx` config created or deleted, a
    /// `.gitignore` changed); configs reload only when the set found differs.
    rediscover: bool,
    /// Whether workspace config discovery has completed at least once.
    discovered: bool,
    /// Reload every config even if the set found is the same (startup,
    /// settings changed).
    reload_all: bool,
    /// Scan the workspace again even if no config changed: what a walk
    /// reaches may have (a `.gitignore` changed).
    rescan: bool,
    /// Folders a scan's walk enters or not ([`Server::folder_reached`]).
    reached: HashMap<PathBuf, bool>,
    /// The `.gitignore`s a scan's walk saw, by text hash.
    gitignores: HashMap<PathBuf, u64>,
    /// Configs to reload.
    stale: HashSet<PathBuf>,
    /// Files in visible editors, most important first (`dxlint/focus`).
    visible: Vec<PathBuf>,
    /// Files open in editor tabs (`dxlint/focus`) that scans reach; they lint
    /// them first.
    tabs: Vec<PathBuf>,
    /// Gitignored tabs under a gitignored config. Scans never reach them, so
    /// the request loop lints them from disk.
    ignored_tabs: HashSet<PathBuf>,
    /// Ignored tabs whose diagnostics are out of date.
    dirty_tabs: HashSet<PathBuf>,
    /// Source files saved, created, deleted or closed since the last flush:
    /// what any file learned from them is out of date.
    changed: HashSet<PathBuf>,
    /// Those of [`Server::changed`] that came or went, rather than changed
    /// text: only they change what listings find.
    appeared: HashSet<PathBuf>,
    /// Buffers opened or edited since the last flush: what open files
    /// learned from them is out of date; the rest wait for a save.
    typed: HashSet<PathBuf>,
    /// Files on disk to relint in the background once changes settle.
    settling: Vec<PathBuf>,
    pace: Pace,
    timers: Timers,
}

/// When the request loop next has deferred work, besides messages.
#[derive(Default)]
struct Timers {
    /// Start [`Server::settling`]'s relints: changes on disk come in bursts
    /// (several saves, a formatter after a save, a checkout), and each file
    /// is relinted once per burst. With when the burst began.
    settled: Option<(Instant, Instant)>,
    /// Forget the editor's kept answers ([`Pace::editor_idle`]).
    editor_idle: Option<Instant>,
}

impl Timers {
    fn next(&self) -> Option<Instant> {
        self.settled.map(|(_, at)| at).into_iter().chain(self.editor_idle).min()
    }
}

/// `DXLINT_RESCAN_WHY=1`: why configs reload and the workspace is scanned
/// again, to stderr.
fn why(reason: impl FnOnce() -> String) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("DXLINT_RESCAN_WHY").is_some()) { eprintln!("dxlint lsp: {}", reason()) }
}

pub fn run<R: Read + Send + 'static, W: Write + Send + 'static>(input: R, output: W, stderr: &mut dyn Write) -> u8 {
    serve(Pace::EDITOR, hosted::processes(), input, output, stderr)
}

/// [`run`] at another pace (tests: background work at once), starting
/// hosted servers with `spawn`.
fn serve<R: Read + Send + 'static, W: Write + Send + 'static>(pace: Pace, spawn: hosted::Spawn, input: R, output: W, stderr: &mut dyn Write) -> u8 {
    reads::mark_started();
    reads::host_keeps_reads();
    let (out, writer) = Outbox::spawn(output);
    let (tx, rx) = mpsc::channel();
    let shared = Arc::new(Shared::default());
    let mut server = Server {
        inject: tx.clone(),
        hosted: hosted::Hosted::new(spawn, out.clone(), tx.clone()),
        out: out.clone(),
        interactive: scan::InteractivePool::new(out.clone()),
        maintenance: scan::MaintenanceWorker::new(shared.clone(), out.clone(), tx.clone()),
        shared,
        roots: Vec::new(),
        projects: Projects::default(),
        docs: HashMap::new(),
        scan_workspace: true,
        progress: false,
        renames: false,
        inspect_hover: false,
        client: String::new(),
        warned_no_config: false,
        dirty: HashSet::new(),
        rediscover: false,
        discovered: false,
        reload_all: false,
        rescan: false,
        reached: HashMap::new(),
        gitignores: HashMap::new(),
        stale: HashSet::new(),
        visible: Vec::new(),
        tabs: Vec::new(),
        ignored_tabs: HashSet::new(),
        dirty_tabs: HashSet::new(),
        changed: HashSet::new(),
        appeared: HashSet::new(),
        typed: HashSet::new(),
        settling: Vec::new(),
        pace,
        timers: Timers::default(),
    };
    // Reading happens on its own thread so the loop below can see how much
    // input is already waiting, and lint once per burst of edits instead of
    // once per keystroke.
    std::thread::spawn(move || {
        let mut input = io::BufReader::new(input);
        loop {
            let msg = transport::read(&mut input);
            let done = !matches!(msg, Ok(Some(_)));
            if tx.send(msg).is_err() || done {
                break;
            }
        }
    });
    let mut shutdown = false;
    let code = 'serve: loop {
        let mut next = match server.timers.next() {
            Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(msg) => Some(msg),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    server.tick();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => None,
            },
            None => rx.recv().ok(),
        };
        server.timers.editor_idle = Some(Instant::now() + server.pace.editor_idle);
        while let Some(msg) = next.take() {
            let msg = match msg {
                Ok(Some(m)) => m,
                Ok(None) => break 'serve if shutdown { 0 } else { 1 },
                Err(e) => {
                    writeln!(stderr, "dxlint lsp: {e}").expect("write stderr");
                    break 'serve 1;
                }
            };
            if server.handle(&msg, &mut shutdown) {
                break 'serve if shutdown { 0 } else { 1 };
            }
            next = rx.try_recv().ok();
        }
        server.flush();
        server.tick();
    };
    // Stop background work, drop the rest of `server` (including `server.out`)
    // before joining `writer`, and drain request/maintenance workers.
    server.shared.generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    server.shared.closing.store(true, std::sync::atomic::Ordering::SeqCst);
    let shared = server.shared.clone();
    let (interactive, maintenance) = {
        let Server { interactive, maintenance, .. } = { server };
        (interactive, maintenance)
    };
    interactive.finish();
    maintenance.finish();
    shared.save_nav_caches_closing();
    drop(out);
    let _ = writer.join();
    code
}

impl Server {
    /// Handles one message. Returns true on `exit`.
    fn handle(&mut self, msg: &Value, shutdown: &mut bool) -> bool {
        let method = msg.get("method").and_then(Value::as_str).unwrap_or_default();
        let params = msg.get("params").unwrap_or(&Value::Null);
        match msg.get("id").cloned() {
            // The editor answering a request of ours, or of a hosted
            // server's; ours for progress tokens need nothing.
            Some(_) if method.is_empty() => {
                self.hosted.answered(msg);
            }
            Some(id) => {
                // Hosted servers' files: what they answer joins ours, or
                // answers alone.
                let plan = self.hosted.plan(method, params, &self.docs, |path| self.coloured(path));
                let joined = match plan {
                    Some(hosted::Plan::Empty(answer)) => {
                        self.out.respond(id, answer);
                        return false;
                    }
                    Some(hosted::Plan::Join { feature, servers }) => {
                        if !self.hosted.join(id.clone(), feature, params, servers) { return false }
                        true
                    }
                    None => false,
                };
                match method {
                    // On-save and quick-fix requests must never block behind
                    // config scans or dependency sweeps: they read only the
                    // open buffer and already-shown problems.
                    "textDocument/codeAction" => {
                        self.ensure_config_for(params);
                        let actions = self.code_actions(params);
                        self.reply(id, actions, joined);
                    }
                    "codeAction/resolve" => {
                        self.out.respond(id, self.resolve_action(params));
                    }
                    "textDocument/formatting" => {
                        self.ensure_config_for(params);
                        let edits = self.format(params, joined);
                        self.reply(id, edits, joined);
                    }
                    // Heavy interactive requests see fresh configs (if dirty)
                    // and run on the interactive worker pool so they never
                    // block typing or saves.
                    "dxlint/semanticTokens" => {
                        self.reload_if_dirty();
                        self.handle_semantic_tokens(id, params);
                    }
                    "dxlint/hostedTokens" => self.hosted.tokens(id, params, &self.docs),
                    "textDocument/codeLens" => {
                        self.reload_if_dirty();
                        self.handle_shown(id, params, true, joined);
                    }
                    "textDocument/inlayHint" => {
                        self.reload_if_dirty();
                        self.handle_shown(id, params, false, joined);
                    }
                    "textDocument/hover" => {
                        self.reload_if_dirty();
                        self.handle_hover(id, params, joined);
                    }
                    "dxlint/search" => {
                        self.reload_if_dirty();
                        self.handle_search(id, params);
                    }
                    "textDocument/definition" => {
                        self.reload_config_for(params);
                        self.handle_definition(id, params, joined);
                    }
                    "textDocument/references" => {
                        self.reload_config_for(params);
                        self.handle_references(id, params, joined);
                    }
                    _ => {
                        // Requests see the latest config; lints are only queued.
                        self.flush();
                        match method {
                            "initialize" => {
                                let result = self.initialize(params);
                                self.out.respond(id, result);
                            }
                            "shutdown" => {
                                *shutdown = true;
                                self.hosted.stop_all();
                                self.shared.generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                self.shared.closing.store(true, std::sync::atomic::Ordering::SeqCst);
                                self.shared.save_nav_caches_closing();
                                if let Some(summary) = crate::alloc::heap::summary() { eprintln!("dxlint lsp: {summary}\n{}", crate::engine::reads::kept_census()) }
                                self.out.respond(id, Value::Null);
                            }
                            "dxlint/commands" => {
                                let commands = self.hosted.commands(params, &self.docs);
                                self.out.respond(id, commands);
                            }
                            "dxlint/autoInsertTriggers" => self.out.respond(id, self.hosted.auto_insert_triggers()),
                            "dxlint/restartServers" => {
                                self.hosted.restart(&self.projects.linters(), self.projects.commands.is_some());
                                self.out.respond(id, Value::Null);
                            }
                            "textDocument/documentSymbol" => {
                                let res = self.in_config(params, |c| c.outline());
                                self.reply(id, res, joined);
                            }
                            "textDocument/completion" => {
                                let res = self.in_config(params, |c| c.complete(params));
                                self.reply(id, res, joined);
                            }
                            // A hosted server's own request (`custom/...`)
                            // passes to the server serving its file.
                            _ if self.hosted.pass(msg, &self.docs) => {}
                            _ => self.out.respond_error(id, -32601, &format!("method not supported: {method}")),
                        }
                    }
                }
            }
            None => match method {
                "exit" => return true,
                "initialized" => (self.rediscover, self.reload_all) = (true, true),
                "workspace/didChangeConfiguration" => {
                    (self.rediscover, self.reload_all) = (true, true);
                    self.hosted.settings_changed();
                }
                "textDocument/didOpen" | "textDocument/didChange" | "textDocument/didSave" | "textDocument/didClose" => {
                    match method {
                        "textDocument/didOpen" => self.did_open(params),
                        "textDocument/didChange" => self.did_change(params),
                        "textDocument/didSave" => self.did_save(params),
                        _ => self.did_close(params),
                    }
                    self.hosted.document(method, msg, &self.docs);
                }
                "workspace/didChangeWatchedFiles" => {
                    self.watched_files(params);
                    self.hosted.broadcast(msg);
                }
                "$/cancelRequest" => {
                    self.interactive.cancel(&params["id"]);
                    self.hosted.cancel(params);
                }
                "window/workDoneProgress/cancel" => self.hosted.cancel_progress(params),
                OWN_ANSWER => {
                    let answer = match params.get("error") {
                        Some(error) => Err((error["code"].as_i64().unwrap_or(-32603), error["message"].as_str().unwrap_or_default().to_owned())),
                        None => Ok(params["result"].clone()),
                    };
                    self.hosted.own(&params["id"], answer);
                }
                hosted::SAID => self.hosted.said(params, &self.docs, &self.shared),
                hosted::GONE => self.hosted.gone(params, &self.shared),
                // Its marker's buffer changed: the lints that waited relint.
                COMMAND_DONE => self.changed.extend(params["path"].as_str().map(PathBuf::from)),
                DEPS_DIRTY => {
                    for path in params["docs"].as_array().into_iter().flatten().filter_map(Value::as_str).map(PathBuf::from) {
                        if self.docs.contains_key(&path) { self.dirty.insert(path); }
                    }
                    for path in params["tabs"].as_array().into_iter().flatten().filter_map(Value::as_str).map(PathBuf::from) {
                        if self.ignored_tabs.contains(&path) { self.dirty_tabs.insert(path); }
                    }
                }
                CONFIGS_DISCOVERED => self.apply_discovered(params),
                CONFIG_LOADED => self.apply_loaded_configs(params),
                "dxlint/focus" => self.focus(params),
                _ => {}
            },
        }
        false
    }

    /// Reloads pending configs if any are stale, keeping `self.rescan` set so
    /// the next [`Server::flush`] still starts a scan when needed.
    fn reload_if_dirty(&mut self) {
        if self.rediscover || !self.stale.is_empty() {
            if self.reload_configs() {
                self.rescan = true;
            }
        }
    }

    /// Loads pending configs only when `params`'s file does not have a linter yet
    /// (e.g. an action requested right after startup).
    fn ensure_config_for(&mut self, params: &Value) {
        if (self.rediscover || !self.stale.is_empty())
            && Self::doc_path(params).is_some_and(|(path, _)| self.projects.linter_for(&path).is_none())
        {
            self.reload_if_dirty();
        }
    }

    /// Loads only the config covering `params`'s file when it is missing or
    /// stale, so navigation requests do not block waiting to compile unrelated
    /// nested configs in large workspaces.
    fn reload_config_for(&mut self, params: &Value) {
        let Some((path, _)) = Self::doc_path(params) else { return };
        if self.projects.is_config(&path) {
            self.reload_if_dirty();
            return;
        }
        let Some(config) = path.parent().and_then(config::find) else {
            self.reload_if_dirty();
            return;
        };
        let loader = self.projects.loader_of(&config);
        let stale = self.stale.remove(&config) || self.stale.remove(&loader);
        if !stale && self.projects.is_loaded(&loader) {
            return;
        }
        let docs = &self.docs;
        let uri_of = |p: &Path| docs.get(p).map(|d| d.uri.clone()).unwrap_or_else(|| uri::from_path(p));
        if self.projects.load_with(&loader, self.discovered, &Overlay(docs), &uri_of) {
            self.linters_changed();
            if scan::walk_reaches(&self.roots, &loader) {
                self.rescan = true;
            }
        }
        self.projects.publish_errors(&self.out, &self.shared);
    }

    /// Does the deferred work of a burst of messages: at most one reload per
    /// config, one queued lint per changed document (visible ones first),
    /// and only then a rescan, so the scan never competes with what the user
    /// sees.
    fn flush(&mut self) {
        let rescan = self.reload_configs();
        self.relint_typed_dependents();
        self.relint_index_readers();
        if !self.changed.is_empty() {
            self.arm_settle();
        }
        self.publish_dirty();
        // Without workspace scans, what `index` rules file is still kept up
        // to date (cheaply: only those rules, only on changed files).
        let indexes = || self.projects.linters().all().any(|linter| linter.indexes());
        if rescan && (self.scan_workspace || indexes()) {
            let roots = if self.roots.is_empty() { self.projects.dirs() } else { self.roots.clone() };
            scan::start(self.projects.linters(), roots, self.tabs.clone(), self.shared.clone(), self.out.clone(), self.progress, self.scan_workspace);
        }
    }

    /// Queues lints of open buffers and ignored tabs that are out of date,
    /// visible ones first.
    fn publish_dirty(&mut self) {
        let mut dirty: Vec<PathBuf> = std::mem::take(&mut self.dirty).into_iter().collect();
        dirty.sort_by_key(|p| self.visible.iter().position(|v| v == p).unwrap_or(usize::MAX));
        for path in dirty {
            self.publish_doc(&path);
        }
        for path in std::mem::take(&mut self.dirty_tabs) {
            self.publish_ignored_tab(&path);
        }
    }

    /// Makes every linter forget what unsaved buffer edits said, and marks
    /// open editor files whose last lint read them dirty. Disk changes run
    /// asynchronously on [`scan::MaintenanceWorker`] from [`Server::tick`].
    fn relint_typed_dependents(&mut self) {
        let typed = std::mem::take(&mut self.typed);
        if typed.is_empty() {
            return;
        }
        let linters = self.projects.linters();
        let buffers: Vec<PathBuf> = typed.iter().cloned().collect();
        let stale: Vec<(&Arc<Linter>, Stale)> = linters.all().map(|l| (l, l.invalidate(&buffers))).collect();
        let reads: Vec<(PathBuf, Arc<Reads>)> = {
            let reads = self.shared.reads.lock().expect("lock");
            self.docs.keys().chain(&self.ignored_tabs).filter_map(|p| Some((p.clone(), reads.get(p)?.clone()))).collect()
        };
        for (path, reads) in reads {
            let Some(linter) = linters.for_path(&path) else { continue };
            let Some((_, unsaved)) = stale.iter().find(|(l, ..)| Arc::ptr_eq(l, linter)) else { continue };
            if typed.contains(&path) || !linter.is_stale(unsaved, &reads) {
                continue;
            }
            if self.docs.contains_key(&path) {
                self.dirty.insert(path);
            } else if self.ignored_tabs.contains(&path) {
                self.dirty_tabs.insert(path);
            }
        }
    }

    /// Schedules [`scan::MaintenanceWorker`] to hand linters whose rules read
    /// `indexed` the project's latest filings and relint any affected files.
    fn relint_index_readers(&mut self) {
        let linters = self.projects.linters();
        let unset = linters.all().any(|linter| linter.reads_index && !linter.has_index());
        if !self.shared.take_index_changed() && !unset { return }
        if !linters.all().any(|linter| linter.reads_index) { return }
        self.maintenance.enqueue_index_readers(scan::IndexReadersBatch {
            linters,
            docs: self.docs.keys().cloned().collect(),
            ignored_tabs: self.ignored_tabs.clone(),
        });
    }

    /// Whether a scan's walk enters `path`'s folder (gitignored folders it
    /// never does), remembered per folder until a `.gitignore` changes:
    /// build output and test runs change thousands of files a minute.
    fn folder_reached(&mut self, path: &Path) -> bool {
        let Some(dir) = path.parent() else { return true };
        if let Some(&reached) = self.reached.get(dir) { return reached }
        let reached = scan::walk_reaches(&self.roots, dir);
        self.reached.insert(dir.to_path_buf(), reached);
        reached
    }

    /// Queues background relints of files on disk until changes settle
    /// ([`Timers::settled`]).
    fn settle(&mut self, files: Vec<PathBuf>) {
        if files.is_empty() { return }
        for file in files {
            if !self.settling.contains(&file) { self.settling.push(file) }
        }
        self.arm_settle();
    }

    /// Changes on disk take effect once they stop for [`Pace::settle`], or
    /// a burst has gone on for [`Pace::settle_at_most`].
    fn arm_settle(&mut self) {
        let now = Instant::now();
        let began = self.timers.settled.map_or(now, |(began, _)| began);
        self.timers.settled = Some((began, (now + self.pace.settle).min(began + self.pace.settle_at_most)));
    }

    /// Does the deferred work that is due: hands settled changes on disk to
    /// [`scan::MaintenanceWorker`] without blocking the request loop, and
    /// forgets an idle editor's kept answers (retried while an editor lint runs).
    fn tick(&mut self) {
        let now = Instant::now();
        if self.timers.settled.is_some_and(|(_, at)| at <= now) {
            self.timers.settled = None;
            let changed = std::mem::take(&mut self.changed);
            let appeared = std::mem::take(&mut self.appeared);
            let settling = std::mem::take(&mut self.settling);
            if !changed.is_empty() || !settling.is_empty() {
                self.maintenance.enqueue_deps(scan::DepsBatch {
                    linters: self.projects.linters(),
                    roots: self.roots.clone(),
                    scan_workspace: self.scan_workspace,
                    changed,
                    appeared,
                    settling,
                    docs: self.docs.keys().cloned().collect(),
                    ignored_tabs: self.ignored_tabs.clone(),
                });
            }
            self.relint_index_readers();
            self.publish_dirty();
        }
        if self.timers.editor_idle.is_some_and(|at| at <= now) {
            self.timers.editor_idle = (!self.shared.forget_editor_runs()).then(|| now + Duration::from_secs(1));
        }
    }

    /// A source file's text changed on disk, it came or went, or its buffer
    /// was closed or saved: every file reading it is out of date.
    fn source_changed(&mut self, path: &Path) {
        match self.docs.get(path) {
            Some(doc) => reads::set_buffer(path, &doc.text),
            None => reads::drop_buffer(path),
        }
        self.changed.insert(path.to_path_buf());
    }

    /// An open buffer's text changed: open files reading it are out of date.
    fn buffer_changed(&mut self, path: &Path) {
        if let Some(doc) = self.docs.get(path) {
            reads::set_buffer(path, &doc.text);
        }
        self.typed.insert(path.to_path_buf());
    }

    /// The config for a file the user has in the editor (buffer or tab): its
    /// nearest one, unless the file is gitignored and that config is not.
    /// Tracked configs are for the project; a gitignored config is for the
    /// gitignored files below it.
    fn editor_config(&self, path: &Path) -> Option<PathBuf> {
        let config = path.parent().and_then(config::find)?;
        if !scan::walk_reaches(&self.roots, path) && scan::walk_reaches(&self.roots, &config) {
            return None;
        }
        Some(config)
    }

    /// Whether the editor has a file open in `file`'s folder or below.
    fn editor_below(&self, file: &Path) -> bool {
        let Some(dir) = file.parent() else { return false };
        self.docs.keys().chain(&self.ignored_tabs).any(|open| open.starts_with(dir))
    }

    /// Makes sure `config` gets loaded by the next flush.
    fn want_config(&mut self, config: PathBuf) {
        if !self.projects.is_loaded(&config) {
            self.stale.insert(config);
        }
    }

    /// The editor's visible files and tabs changed. Tabs not seen before jump
    /// the running scan's queue, or (if gitignored) get linted right away.
    fn focus(&mut self, params: &Value) {
        let paths = |key: &str| -> Vec<PathBuf> {
            params[key].as_array().into_iter().flatten().filter_map(|u| u.as_str().and_then(uri::to_path)).collect()
        };
        self.visible = paths("visible");
        let (old_tabs, old_ignored) = (std::mem::take(&mut self.tabs), std::mem::take(&mut self.ignored_tabs));
        let mut new_tabs = Vec::new();
        for tab in paths("tabs") {
            let known = old_tabs.contains(&tab) || old_ignored.contains(&tab);
            if known {
                if old_ignored.contains(&tab) {
                    self.ignored_tabs.insert(tab);
                } else {
                    self.tabs.push(tab);
                }
            } else {
                new_tabs.push(tab);
            }
        }
        for gone in old_ignored.iter().filter(|t| !self.ignored_tabs.contains(*t)) {
            self.drop_ignored_tab(gone);
        }
        let mut scan_next = Vec::new();
        for tab in new_tabs {
            self.add_tab(tab, &mut scan_next);
        }
        self.shared.prioritize(scan_next);
    }

    /// Sorts a tab: scans reach it, or it is gitignored under a gitignored
    /// config and linted here, or it is gitignored and never linted.
    fn add_tab(&mut self, tab: PathBuf, scan_next: &mut Vec<PathBuf>) {
        if scan::walk_reaches(&self.roots, &tab) {
            scan_next.push(tab.clone());
            self.tabs.push(tab);
        } else if let Some(config) = self.editor_config(&tab) {
            self.want_config(config);
            self.shared.editor.lock().expect("lock").insert(tab.clone());
            self.dirty_tabs.insert(tab.clone());
            self.ignored_tabs.insert(tab);
        }
    }

    /// A gitignored tab was closed: nothing lints it anymore.
    fn drop_ignored_tab(&self, tab: &Path) {
        if self.docs.contains_key(tab) {
            return;
        }
        self.shared.editor.lock().expect("lock").remove(tab);
        self.shared.publish(&self.out, &uri::from_path(tab), None, json!([]));
    }

    /// Re-sorts open buffers and tabs, after `.gitignore` or configs moved.
    fn reclassify_editor(&mut self) {
        let lint: Vec<(PathBuf, bool)> = self.docs.keys().map(|p| (p.clone(), self.editor_config(p).is_some())).collect();
        for (path, lint) in lint {
            if let Some(doc) = self.docs.get_mut(&path) {
                doc.lint = lint;
            }
            self.dirty.insert(path);
        }
        let tabs: Vec<PathBuf> = std::mem::take(&mut self.tabs).into_iter().chain(self.ignored_tabs.iter().cloned()).collect();
        for gone in std::mem::take(&mut self.ignored_tabs) {
            self.drop_ignored_tab(&gone);
        }
        let mut scan_next = Vec::new();
        for tab in tabs {
            self.add_tab(tab, &mut scan_next);
        }
        // A rediscovery rescans with the new tabs anyway.
    }

    fn initialize(&mut self, params: &Value) -> Value {
        let folders = params["workspaceFolders"].as_array().into_iter().flatten();
        self.roots = folders.filter_map(|f| f["uri"].as_str().and_then(uri::to_path)).collect();
        if self.roots.is_empty() {
            let root = params["rootUri"].as_str().and_then(uri::to_path);
            self.roots.extend(root.or_else(|| params["rootPath"].as_str().map(|p| normalize_path(Path::new(p)))));
        }
        self.progress = params["capabilities"]["window"]["workDoneProgress"].as_bool().unwrap_or(false);
        let edits = &params["capabilities"]["workspace"]["workspaceEdit"];
        self.renames = edits["documentChanges"].as_bool().unwrap_or(false)
            && edits["resourceOperations"].as_array().is_some_and(|operations| operations.iter().any(|operation| operation == "rename"));
        if let Some(scan) = params["initializationOptions"]["scanWorkspace"].as_bool() {
            self.scan_workspace = scan;
        }
        self.inspect_hover = params["initializationOptions"]["inspectHover"].as_bool().unwrap_or(false);
        self.client = params["clientInfo"]["name"].as_str().unwrap_or_default().to_owned();
        let workspace = &params["capabilities"]["workspace"];
        let refreshes = workspace["codeLens"]["refreshSupport"].as_bool().unwrap_or(false) || workspace["inlayHint"]["refreshSupport"].as_bool().unwrap_or(false);
        self.shared.refresh_shown.store(refreshes, std::sync::atomic::Ordering::Relaxed);
        // Clients turn commands off in workspaces they do not trust.
        if params["initializationOptions"]["runCommands"].as_bool().unwrap_or(true) {
            let inbox = std::sync::Mutex::new(self.inject.clone());
            self.projects.commands = Some(Arc::new(move |marker: PathBuf| {
                let done = json!({ "jsonrpc": "2.0", "method": COMMAND_DONE, "params": { "path": marker } });
                let _ = inbox.lock().expect("inbox").send(Ok(Some(done)));
            }));
        }
        self.hosted.initialize(params);
        json!({
            "capabilities": hosted::capabilities(json!({
                "textDocumentSync": { "openClose": true, "change": 2, "save": { "includeText": false } },
                "codeActionProvider": { "codeActionKinds": ["quickfix", FIX_ALL_KINDS[0], FIX_ALL_KINDS[1]], "resolveProvider": true },
                "documentFormattingProvider": true,
                "hoverProvider": true,
                "codeLensProvider": { "resolveProvider": false },
                "inlayHintProvider": true,
                "definitionProvider": true,
                "referencesProvider": true,
                "documentSymbolProvider": true,
                "completionProvider": { "triggerCharacters": [".", " ", "\"", "["] },
                // `dxlint/semanticTokens`: what a file's `highlight`s colour,
                // as semantic token data over this legend.
                "experimental": { "highlights": { "tokenTypes": crate::engine::highlight::legend() } },
            })),
            "serverInfo": { "name": "dxlint", "version": env!("CARGO_PKG_VERSION") },
        })
    }

    fn apply_discovered(&mut self, params: &Value) {
        self.discovered = true;
        let found: HashSet<PathBuf> = params["configs"].as_array().into_iter().flatten()
            .filter_map(Value::as_str).map(PathBuf::from).collect();
        self.gitignores = params["gitignores"].as_array().into_iter().flatten()
            .filter_map(|pair| Some((PathBuf::from(pair[0].as_str()?), pair[1].as_u64()?)))
            .collect();
        let editor: Vec<PathBuf> = self.docs.keys().chain(&self.ignored_tabs).filter_map(|p| self.editor_config(p)).collect();
        let wanted: HashSet<PathBuf> = found.into_iter().chain(editor).collect();
        let reload_all = std::mem::take(&mut self.reload_all);
        if reload_all || !self.projects.knows_exactly(&wanted) {
            why(|| format!("reload every config: {} found", wanted.len()));
            self.rescan |= self.projects.retain(&wanted);
            let mut sorted: Vec<PathBuf> = wanted.iter().cloned().collect();
            sorted.sort_by_key(|c| (c.components().count(), c.clone()));
            let mut items = Vec::new();
            for config in &sorted {
                let Some(dir) = config.parent() else { continue };
                let nested: Vec<PathBuf> = sorted.iter().filter(|c| c.parent().is_some_and(|d| d != dir && d.starts_with(dir))).cloned().collect();
                if let Some((texts, folded, checked)) = self.projects.loaded_snapshot(config) {
                    if checked == nested && !self.stale.contains(config) {
                        continue;
                    }
                    items.push(scan::ConfigLoadItem { config: config.clone(), nested, existing: Some((texts, folded)) });
                } else if !self.projects.is_loaded(config) {
                    items.push(scan::ConfigLoadItem { config: config.clone(), nested, existing: None });
                }
            }
            if items.is_empty() {
                if !self.projects.dirs().is_empty() {
                    self.rescan = true;
                }
            } else {
                let snapshot: HashMap<PathBuf, String> = self.docs.iter().map(|(p, d)| (p.clone(), d.text.clone())).collect();
                self.maintenance.enqueue_load_configs(scan::LoadConfigsBatch {
                    items,
                    sources: scan::SnapshotSources(snapshot),
                });
            }
        }
        if self.stale.is_empty() && wanted.is_empty() && self.projects.dirs().is_empty() && !self.warned_no_config {
            self.warned_no_config = true;
            self.show(3, &format!("dxlint: no {} found in the workspace; linting is off", config::CONFIG_NAME));
        }
    }

    fn apply_loaded_configs(&mut self, params: &Value) {
        let ready: Vec<projects::PreparedProject> = std::mem::take(&mut *self.shared.ready_configs.lock().expect("lock"));
        let mut changed = false;
        let docs = &self.docs;
        let uri_of = |p: &Path| docs.get(p).map(|d| d.uri.clone()).unwrap_or_else(|| uri::from_path(p));
        for prep in ready {
            let config = prep.config.clone();
            if self.projects.install_prepared(prep, &Overlay(docs), &uri_of) {
                changed = true;
                let reached = scan::walk_reaches(&self.roots, &config);
                why(|| format!("{}: {} built in background", if reached { "rescan" } else { "relint editor files" }, config.display()));
            }
        }
        if changed {
            self.projects.publish_errors(&self.out, &self.shared);
            self.linters_changed();
        }
        if params["done"].as_bool() == Some(true) && !self.projects.dirs().is_empty() {
            self.rescan = true;
        }
    }

    fn show(&self, kind: u8, message: &str) {
        self.out.notify("window/showMessage", json!({ "type": kind, "message": message }));
    }

    /// Loads stale configs, or every config after a rediscovery that found a
    /// different set. When the linters changed, marks open buffers and
    /// ignored tabs for relinting. Returns whether the workspace needs a
    /// rescan: a config scans can reach changed (gitignored configs only
    /// matter to the editor), or what scans reach did.
    fn reload_configs(&mut self) -> bool {
        let reach_changed = std::mem::take(&mut self.rescan);
        let mut rescan = false;
        if std::mem::take(&mut self.rediscover) {
            self.reclassify_editor();
            if self.scan_workspace {
                self.maintenance.enqueue_discover(self.roots.clone());
            } else {
                self.discovered = true;
                let found: HashSet<PathBuf> = self.roots.iter().filter_map(|r| config::find(r)).collect();
                let editor: Vec<PathBuf> = self.docs.keys().chain(&self.ignored_tabs).filter_map(|p| self.editor_config(p)).collect();
                let wanted: HashSet<PathBuf> = found.into_iter().chain(editor).collect();
                if std::mem::take(&mut self.reload_all) || !self.projects.knows_exactly(&wanted) {
                    why(|| format!("reload every config: {} found", wanted.len()));
                    self.stale.extend(wanted);
                    rescan |= self.projects.retain(&self.stale);
                }
                if self.stale.is_empty() && self.projects.dirs().is_empty() && !self.warned_no_config {
                    self.warned_no_config = true;
                    self.show(3, &format!("dxlint: no {} found in the workspace; linting is off", config::CONFIG_NAME));
                }
            }
        }
        // Each config once, through the one that loads it (a folded config's
        // parent), parents first so they fold their nested configs before
        // those would load on their own.
        let mut configs: Vec<PathBuf> = std::mem::take(&mut self.stale).into_iter().map(|c| self.projects.loader_of(&c)).collect();
        configs.sort_by_key(|c| (c.components().count(), c.clone()));
        configs.dedup();
        if configs.is_empty() && !rescan {
            return reach_changed;
        }
        let mut changed = rescan;
        let docs = &self.docs;
        let uri_of = |p: &Path| docs.get(p).map(|d| d.uri.clone()).unwrap_or_else(|| uri::from_path(p));
        let mut loaded: Vec<PathBuf> = Vec::new();
        for config in &configs {
            // Folded by a parent loaded just before: loaded with it.
            let loader = self.projects.loader_of(config);
            if loader != *config && loaded.contains(&loader) {
                continue;
            }
            loaded.push(config.clone());
            if self.projects.load_with(config, self.discovered, &Overlay(docs), &uri_of) {
                changed = true;
                let reached = scan::walk_reaches(&self.roots, config);
                why(|| format!("{}: {} built again", if reached { "rescan" } else { "relint editor files" }, config.display()));
                rescan |= reached;
            }
        }
        self.projects.publish_errors(&self.out, &self.shared);

        // A broken config keeps its last good linter, so nothing to relint.
        if changed {
            self.linters_changed();
        }
        rescan || reach_changed
    }

    /// Linters changed: open files relint, the editor asks again what files
    /// colour, and hosted servers follow what their configs declare now.
    fn linters_changed(&mut self) {
        self.shared.prune_nav_caches(&self.projects.linters());
        self.dirty.extend(self.docs.keys().cloned());
        self.dirty_tabs.extend(self.ignored_tabs.iter().cloned());
        self.out.notify("dxlint/configChanged", Value::Null);
        self.hosted.sync(&self.projects.linters(), self.projects.commands.is_some());
    }

    /// Whether dxlint colours `path` itself (a hosted server's tokens then
    /// join dxlint's instead of answering alone).
    fn coloured(&self, path: &Path) -> bool {
        self.projects.linter_for(path).is_some_and(|linter| linter.highlights_anything())
    }

    /// A request's answer: to the editor, or to its join with hosted servers'.
    fn reply(&mut self, id: Value, answer: Value, joined: bool) {
        if joined { self.hosted.own(&id, Ok(answer)) } else { self.out.respond(id, answer) }
    }

    /// Where an interactive job's answer goes.
    fn answer_to(&self, joined: bool) -> scan::Answer {
        if joined { scan::Answer::Joined(self.inject.clone()) } else { scan::Answer::Editor }
    }

    /// A `.dx` file changed in the editor or on disk: reload what reads it.
    fn config_touched(&mut self, path: &Path) {
        why(|| format!("reload: {} changed", path.display()));
        self.stale.extend(self.projects.owners_of(path));
    }

    /// Queues an open buffer's lint on the editor worker.
    fn publish_doc(&self, path: &Path) {
        let Some(doc) = self.docs.get(path) else { return };
        if self.projects.has_errors(&doc.uri) {
            return;
        }
        match self.projects.linter_for(path).filter(|_| doc.lint) {
            Some(linter) => {
                let lint = scan::EditorLint { path: path.to_path_buf(), uri: doc.uri.clone(), version: Some(doc.version), text: Some(doc.text.clone()), linter: linter.clone(), unedited: doc.version == doc.opened_version };
                scan::edit(&self.shared, &self.out, lint);
            }
            None => self.shared.publish(&self.out, &doc.uri, Some(doc.version), json!([])),
        }
    }

    /// Queues a gitignored tab's lint from disk, unless it is open as a
    /// buffer.
    fn publish_ignored_tab(&self, path: &Path) {
        if self.docs.contains_key(path) || !self.ignored_tabs.contains(path) {
            return;
        }
        let u = uri::from_path(path);
        match self.projects.linter_for(path) {
            Some(linter) => scan::edit(&self.shared, &self.out, scan::EditorLint { path: path.to_path_buf(), uri: u, version: None, text: None, linter: linter.clone(), unedited: false }),
            None => self.shared.publish(&self.out, &u, None, json!([])),
        }
    }

    /// A file the user does not have open changed on disk, or was just
    /// closed: relint it like a scan would, in the background. File-level
    /// `.gitignore` filtering runs on [`scan::MaintenanceWorker`] so bursts
    /// of watcher events never spawn per-file disk walks on the request loop.
    fn publish_disk(&mut self, path: &Path, u: &str) {
        if self.ignored_tabs.contains(path) {
            self.publish_ignored_tab(path);
        } else if self.scan_workspace
            && self.projects.linter_for(path).is_some_and(|l| l.wants(path))
            && self.folder_reached(path)
        {
            self.settle(vec![path.to_path_buf()]);
        } else {
            self.shared.forget_filed(path);
            self.shared.publish(&self.out, u, None, json!([]));
        }
    }

    fn doc_path(params: &Value) -> Option<(PathBuf, String)> {
        let u = params["textDocument"]["uri"].as_str()?;
        Some((uri::to_path(u)?, u.to_string()))
    }

    fn did_open(&mut self, params: &Value) {
        let Some((path, u)) = Self::doc_path(params) else { return };
        let td = &params["textDocument"];
        let config = if self.projects.is_config(&path) { None } else { self.editor_config(&path) };
        let text = td["text"].as_str().unwrap_or_default().to_string();
        let version = td["version"].as_i64().unwrap_or(0);
        let text_hash = reads::hash_bytes(text.as_bytes());
        let language = td["languageId"].as_str().unwrap_or_default().to_owned();
        let doc = Doc { uri: u, language, text, version, opened_version: version, lint: config.is_some() };
        self.shared.texts.open(&path, &doc.text);
        self.docs.insert(path.clone(), doc);
        self.shared.editor.lock().expect("lock").insert(path.clone());
        if self.projects.is_config(&path) {
            self.config_touched(&path);
            return;
        }
        // Files outside the workspace, or under configs not loaded yet.
        if let Some(config) = config {
            self.want_config(config);
        }
        // Opening a clean file whose text already matches disk needs no buffer
        // overlay or cross-file invalidation (avoids churning cached runs).
        if reads::overlaid(&path).is_some() || reads::disk_hash(&path) != text_hash {
            self.buffer_changed(&path);
        }
        self.dirty.insert(path);
    }

    fn did_change(&mut self, params: &Value) {
        let Some((path, _)) = Self::doc_path(params) else { return };
        let Some(doc) = self.docs.get_mut(&path) else { return };
        doc.version = params["textDocument"]["version"].as_i64().unwrap_or(doc.version);
        for change in params["contentChanges"].as_array().into_iter().flatten() {
            let text = change["text"].as_str().unwrap_or_default();
            match change.get("range") {
                Some(range) => {
                    let lines = LineIndex::new(&doc.text);
                    let pos = |p: &Value| {
                        lines.from_utf16(&doc.text, p["line"].as_u64().unwrap_or(0) as u32, p["character"].as_u64().unwrap_or(0) as u32)
                    };
                    let (start, end) = (pos(&range["start"]), pos(&range["end"]));
                    doc.text.replace_range(start.min(end)..end, text);
                }
                None => doc.text = text.to_string(),
            }
        }
        self.shared.texts.open(&path, &doc.text);
        if self.projects.is_config(&path) {
            self.config_touched(&path);
        } else {
            self.buffer_changed(&path);
            self.dirty.insert(path);
        }
    }

    /// What was typed is on disk now: every file reading it catches up.
    fn did_save(&mut self, params: &Value) {
        let Some((path, _)) = Self::doc_path(params) else { return };
        self.retry_failed_commands();
        if self.docs.contains_key(&path) && !self.projects.is_config(&path) {
            self.source_changed(&path);
        }
    }

    fn did_close(&mut self, params: &Value) {
        let Some((path, u)) = Self::doc_path(params) else { return };
        self.docs.remove(&path);
        self.shared.texts.close(&path);
        self.shared.highlights.lock().expect("lock").remove(&path);
        self.shared.shown.lock().expect("lock").remove(&path);
        // A gitignored tab stays the request loop's to lint.
        if !self.ignored_tabs.contains(&path) {
            self.shared.editor.lock().expect("lock").remove(&path);
        }
        if self.projects.is_config(&path) {
            self.config_touched(&path);
        } else {
            // Back to the disk's text, when an overlay was actually active.
            if reads::overlaid(&path).is_some() {
                self.source_changed(&path);
            }
            self.publish_disk(&path, &u);
        }
    }

    /// Files changed on disk: a failed command run (which reported no
    /// inputs to wait on) may succeed now.
    fn retry_failed_commands(&self) {
        for linter in self.projects.linters().all() {
            linter.commands.forget_failures();
        }
    }

    fn watched_files(&mut self, params: &Value) {
        for change in params["changes"].as_array().into_iter().flatten() {
            let Some(u) = change["uri"].as_str() else { continue };
            let Some(path) = uri::to_path(u) else { continue };
            // 1 = created, 3 = deleted
            let kind = change["type"].as_u64();
            let name = path.file_name();
            if name.is_some_and(|n| n == config::CONFIG_NAME) && matches!(kind, Some(1 | 3)) {
                // Which config is nearest may have changed for any file a
                // scan reaches or the editor has open. Configs in folders
                // nothing reaches (build output, scratch) change nothing.
                if self.projects.is_loaded(&path) || self.editor_below(&path) || self.folder_reached(&path) {
                    why(|| format!("rediscover: {} came or went", path.display()));
                    self.rediscover = true;
                }
                // Saved by replacing the file: the same set is found again,
                // but the config itself changed.
                if kind == Some(1) && self.projects.reads(&path) {
                    self.config_touched(&path);
                }
            } else if name.is_some_and(|n| n == ".gitignore") {
                // What scans reach, and which editor files lint, may have
                // changed: where a scan reached and linted something.
                // Saved again unchanged (a checkout, a tool rewriting it) changes nothing.
                let hash = reads::disk_hash(&path);
                let same = self.gitignores.insert(path.clone(), hash) == Some(hash);
                let dir = path.parent().unwrap_or(&path).to_path_buf();
                let linted_below = self.shared.reads.lock().expect("lock").keys().any(|file| file.starts_with(&dir));
                if !same && (self.editor_below(&path) || linted_below && self.folder_reached(&path)) {
                    why(|| format!("rescan: {} changed", path.display()));
                    (self.rediscover, self.rescan) = (true, true);
                    self.reached.clear();
                }
            } else if self.projects.reads(&path) {
                self.config_touched(&path);
            } else if name.is_some_and(|n| n == config::CONFIG_NAME) {
                // A config nothing loads (scratch, build output): no project.
            } else {
                self.shared.texts.changed(&path, kind != Some(3));
                // An open file's buffer is what the editor sees.
                if self.docs.contains_key(&path) { continue }
                self.source_changed(&path);
                if matches!(kind, Some(1 | 3)) {
                    self.appeared.insert(path.clone());
                }
                if kind == Some(3) {
                    self.shared.reads.lock().expect("lock").remove(&path);
                    self.shared.forget_filed(&path);
                    self.shared.publish(&self.out, u, None, json!([]));
                } else {
                    self.publish_disk(&path, u);
                }
            }
        }
    }

    /// The open file with the fixes of its shown problems applied, in one
    /// pass: one edit of its whole text, and where the file moves to. Never
    /// lints (saving waits on this), so problems shown for an older text, or
    /// none shown yet, fix nothing.
    fn fix_all(&self, path: &Path, moves: Moves) -> Option<(Value, Option<PathBuf>)> {
        let doc = self.docs.get(path).filter(|d| d.lint)?;
        let linter = self.projects.linter_for(path)?;
        let stamp = convert::text_stamp(&doc.text);
        let shown: Vec<crate::engine::Diagnostic> = self.shared.shown.lock().expect("lock").get(path)
            .filter(|(of, _)| *of == stamp)?.1.iter()
            .filter(|d| moves == Moves::Follow || d.fix.as_ref().is_none_or(|fix| fix.moved.is_none()))
            .cloned().collect();
        let fixed = linter.fix_pass(path, &doc.text, &shown);
        (fixed.applied > 0 && (fixed.text != doc.text || fixed.moved.is_some())).then(|| (convert::whole_document_edit(&doc.text, &fixed.text), fixed.moved))
    }

    fn moves(&self) -> Moves {
        if self.renames { Moves::Follow } else { Moves::Never }
    }

    fn code_actions(&self, params: &Value) -> Value {
        let Some((path, u)) = Self::doc_path(params) else { return json!([]) };
        let only: Vec<&str> = params["context"]["only"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let wants = |kind: &str| only.is_empty() || only.iter().any(|o| kind == *o || kind.starts_with(&format!("{o}.")));
        // `source.fixAll` alone asks for every such kind; a client naming one
        // spelling gets that spelling back.
        let requested = only.iter().find_map(|o| FIX_ALL_KINDS.iter().copied().find(|k| *k == *o));
        let asks_fix_all = !only.is_empty()
            && only.iter().any(|o| FIX_ALL_KINDS.iter().any(|k| *k == *o || k.starts_with(&format!("{o}."))));
        // A diagnostic linted from an older text still carries that text's
        // edits: applied now they would land on the wrong characters.
        let current = self.shared.texts.text_of(&path).map(|text| convert::text_stamp(&text));
        let mut actions = Vec::new();
        let mut fixable = 0;
        for d in params["context"]["diagnostics"].as_array().into_iter().flatten() {
            if d["source"] != "dxlint" {
                continue;
            }
            if d["data"].get("fix").is_some() {
                fixable += 1;
            }
            if current.is_none() || d["data"]["text"].as_str() != current.as_deref() {
                continue;
            }
            // The editor starts renaming the placeholder the fix leaves.
            let action = |title: String, edits: &Value, rename: &Value, moves_to: &Value, preferred: bool| {
                let mut action = json!({
                    "title": title,
                    "kind": "quickfix",
                    "diagnostics": [d],
                    "isPreferred": preferred,
                    "edit": convert::workspace_edit(&u, edits, moves_to.as_str()),
                });
                if !rename.is_null() {
                    action["command"] = json!({ "title": "Rename", "command": RENAME_COMMAND, "arguments": [u, rename] });
                }
                action
            };
            // A fix that moves the file needs a client that renames files.
            let offered = |moves_to: &Value| self.renames || moves_to.is_null();
            if let Some(fix) = d["data"].get("fix") {
                if wants("quickfix") && offered(&d["data"]["moveTo"]) {
                    actions.push(action(format!("Fix: {}", d["message"].as_str().unwrap_or_default()), fix, &d["data"]["rename"], &d["data"]["moveTo"], true));
                }
            }
            if wants("quickfix") {
                for suggestion in d["data"]["suggestions"].as_array().into_iter().flatten().filter(|suggestion| offered(&suggestion["moveTo"])) {
                    actions.push(action(suggestion["title"].as_str().unwrap_or_default().to_owned(), &suggestion["edits"], &suggestion["rename"], &suggestion["moveTo"], false));
                }
            }
        }
        // On-save `source.fixAll.*` answers immediately in one round-trip (or
        // returns `[]` when nothing fixable matches the current buffer text,
        // avoiding a redundant `codeAction/resolve` round-trip). Cursor quick
        // fixes stay lazy until chosen.
        if asks_fix_all {
            if let Some((edit, moved)) = self.fix_all(&path, self.moves()) {
                actions.push(json!({
                    "title": "Fix all dxlint problems in this file",
                    "kind": requested.unwrap_or(FIX_ALL_KINDS[0]),
                    "edit": convert::workspace_edit(&u, &json!([edit]), moved.as_deref().map(uri::from_path).as_deref()),
                }));
            }
        } else if fixable > 0 && wants("quickfix") {
            actions.push(json!({
                "title": "Fix all dxlint problems in this file",
                "kind": "quickfix",
                "data": { "fixAll": u },
            }));
        }
        Value::Array(actions)
    }

    /// Fills in a fix-all action's edit (none when nothing changes).
    fn resolve_action(&self, action: &Value) -> Value {
        let mut action = action.clone();
        let Some(u) = action["data"]["fixAll"].as_str().map(str::to_owned) else { return action };
        if let Some(path) = uri::to_path(&u) {
            if let Some((edit, moved)) = self.fix_all(&path, self.moves()) {
                action["edit"] = convert::workspace_edit(&u, &json!([edit]), moved.as_deref().map(uri::from_path).as_deref());
            }
        }
        action
    }

    /// Runs `f` on the `.dx` file of a request (null elsewhere).
    fn in_config(&mut self, params: &Value, f: impl FnOnce(&config_docs::ConfigFile) -> Value) -> Value {
        let Some((path, _)) = Self::doc_path(params) else { return Value::Null };
        match self.projects.config_file(&path, &Overlay(&self.docs)) {
            Some((symbols, file)) => f(&config_docs::ConfigFile { symbols: &symbols, file }),
            None => Value::Null,
        }
    }

    /// `dxlint/semanticTokens`: what the file's `highlight`s colour (a `.dx`
    /// file: its own words), as `{ data }` in LSP's semantic token encoding
    /// over the advertised legend. Cache hits and `.dx` files answer at once;
    /// cache misses run on [`scan::InteractivePool`] so typing and saves never
    /// wait on a cold highlight pass.
    fn handle_semantic_tokens(&mut self, id: Value, params: &Value) {
        let none = || json!({ "data": [] });
        let Some((path, _)) = Self::doc_path(params) else { self.out.respond(id, none()); return };
        if path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.ends_with(config::CONFIG_NAME)) {
            let text = self.shared.texts.text_of(&path).unwrap_or_else(|| Arc::from(""));
            let built = self.projects.config_file(&path, &Overlay(&self.docs));
            let built = built.as_ref().map(|(symbols, file)| config_highlights::Built { symbols, file: *file });
            self.out.respond(id, convert::semantic_tokens(&text, &config_highlights::colour(&text, built)));
            return;
        }
        let Some(linter) = self.projects.linter_for(&path).filter(|linter| linter.highlights_anything()).cloned() else {
            self.out.respond(id, none());
            return;
        };
        let text = self.shared.texts.text_of(&path).unwrap_or_else(|| Arc::from(""));
        let stamp = convert::text_stamp(&text);
        let kept = self.shared.highlights.lock().expect("lock").get(&path).filter(|(of, _)| *of == stamp).map(|(_, kept)| kept.clone());
        if let Some(found) = kept {
            self.out.respond(id, convert::semantic_tokens(&text, &found));
            return;
        }
        let shared = self.shared.clone();
        self.interactive.submit(id, Some(scan::JobKey::SemanticTokens(path.clone())), scan::Answer::Editor, move || {
            let kept = shared.highlights.lock().expect("lock").get(&path).filter(|(of, _)| *of == stamp).map(|(_, kept)| kept.clone());
            let found = kept.unwrap_or_else(|| {
                let found = linter.highlights(&path, &text);
                shared.highlights.lock().expect("lock").insert(path.clone(), (stamp, found.clone()));
                found
            });
            convert::semantic_tokens(&text, &found)
        });
    }

    fn handle_shown(&mut self, id: Value, params: &Value, lens: bool, joined: bool) {
        let Some((path, u)) = Self::doc_path(params) else { self.reply(id, json!([]), joined); return };
        let Some(linter) = self.projects.linter_for(&path).cloned() else { self.reply(id, json!([]), joined); return };
        if !linter.has_shown(lens) {
            self.reply(id, json!([]), joined);
            return;
        }
        let Some(text) = self.shared.texts.text_of(&path) else { self.reply(id, json!([]), joined); return };
        let linters = self.projects.linters();
        let shared = self.shared.clone();
        let key = if lens { scan::JobKey::CodeLens(path.clone()) } else { scan::JobKey::InlayHint(path.clone()) };
        let to = self.answer_to(joined);
        if lens {
            let client = self.client.clone();
            self.interactive.submit(id, Some(key), to, move || shown::compute_code_lenses(&shared, &linters, &linter, &path, &u, &text, &client));
        } else {
            self.interactive.submit(id, Some(key), to, move || shown::compute_inlay_hints(&shared, &linters, &linter, &path, &u, &text));
        }
    }

    fn handle_search(&mut self, id: Value, params: &Value) {
        let query = params["query"].as_str().unwrap_or_default().to_owned();
        let limit = params["limit"].as_u64().map_or(200, |n| n as usize);
        let linters = self.projects.linters();
        let shared = self.shared.clone();
        self.interactive.submit(id, Some(scan::JobKey::Search), scan::Answer::Editor, move || shown::compute_search(&shared, &linters, &query, limit));
    }

    /// Answered from the `.dx` navigation rules; `null` where they can't be
    /// sure (a hosted server answers then).
    fn handle_definition(&mut self, id: Value, params: &Value, joined: bool) {
        let Some((path, _)) = Self::doc_path(params) else { self.reply(id, Value::Null, joined); return };
        if let Some((symbols, file)) = self.projects.config_file(&path, &Overlay(&self.docs)) {
            let found = config_docs::ConfigFile { symbols: &symbols, file }.definition(params);
            self.reply(id, found, joined);
            return;
        }
        let Some(linter) = self.projects.linter_for(&path).filter(|l| l.has_definition()).cloned() else {
            self.reply(id, Value::Null, joined);
            return;
        };
        let Some(text) = self.shared.texts.text_of(&path) else { self.reply(id, Value::Null, joined); return };
        let line = params["position"]["line"].as_u64().unwrap_or(0) as u32;
        let character = params["position"]["character"].as_u64().unwrap_or(0) as u32;
        let linters = self.projects.linters();
        let shared = self.shared.clone();
        let to = self.answer_to(joined);
        self.interactive.submit(id, Some(scan::JobKey::Definition), to, move || {
            nav::compute_definition(&shared, &linters, &linter, &path, &text, line, character)
        });
    }

    /// Like [`Server::handle_definition`]: a list only when it is complete.
    fn handle_references(&mut self, id: Value, params: &Value, joined: bool) {
        let Some((path, _)) = Self::doc_path(params) else { self.reply(id, Value::Null, joined); return };
        if let Some((symbols, file)) = self.projects.config_file(&path, &Overlay(&self.docs)) {
            let found = config_docs::ConfigFile { symbols: &symbols, file }.references(params);
            self.reply(id, found, joined);
            return;
        }
        let Some(linter) = self.projects.linter_for(&path).filter(|l| l.has_references()).cloned() else {
            self.reply(id, Value::Null, joined);
            return;
        };
        let Some(text) = self.shared.texts.text_of(&path) else { self.reply(id, Value::Null, joined); return };
        let line = params["position"]["line"].as_u64().unwrap_or(0) as u32;
        let character = params["position"]["character"].as_u64().unwrap_or(0) as u32;
        let include_declaration = params["context"]["includeDeclaration"].as_bool().unwrap_or(true);
        let linters = self.projects.linters();
        let shared = self.shared.clone();
        let roots = if self.roots.is_empty() { self.projects.dirs() } else { self.roots.clone() };
        let to = self.answer_to(joined);
        self.interactive.submit_cancellable(id, Some(scan::JobKey::References), to, move |cancel| {
            nav::compute_references(&shared, &linters, &linter, &roots, &path, &text, line, character, include_declaration, cancel)
        });
    }

    /// In `.dx` files: what the name is. In source files, when enabled:
    /// the layers and facts at the cursor (run on [`scan::InteractivePool`]).
    fn handle_hover(&mut self, id: Value, params: &Value, joined: bool) {
        let Some((path, _)) = Self::doc_path(params) else { self.reply(id, Value::Null, joined); return };
        if let Some((symbols, file)) = self.projects.config_file(&path, &Overlay(&self.docs)) {
            let shown = config_docs::ConfigFile { symbols: &symbols, file }.hover(params);
            self.reply(id, shown, joined);
            return;
        }
        if !self.inspect_hover {
            self.reply(id, Value::Null, joined);
            return;
        }
        let Some(linter) = self.projects.linter_for(&path).cloned() else { self.reply(id, Value::Null, joined); return };
        let Some(text) = self.shared.texts.text_of(&path) else { self.reply(id, Value::Null, joined); return };
        let line = params["position"]["line"].as_u64().unwrap_or(0) as u32;
        let character = params["position"]["character"].as_u64().unwrap_or(0) as u32;
        let to = self.answer_to(joined);
        self.interactive.submit(id, None, to, move || {
            let lines = LineIndex::new(&text);
            let offset = lines.from_utf16(&text, line, character);
            match linter.inspect(&path, &text, offset) {
                Some(md) => json!({ "contents": { "kind": "markdown", "value": format!("**dxlint**\n\n{md}") } }),
                None => Value::Null,
            }
        });
    }

    /// dxlint's fixes. Joined with a hosted server's formatting: `null` on a
    /// file no config lints, so the server formats it.
    fn format(&self, params: &Value, joined: bool) -> Value {
        let Some((path, _)) = Self::doc_path(params) else { return Value::Null };
        let linted = self.docs.get(&path).is_some_and(|doc| doc.lint) && self.projects.linter_for(&path).is_some();
        if joined && !linted { return Value::Null }
        // Formatting only edits text: the file stays where it is.
        match self.fix_all(&path, Moves::Never) {
            Some((edit, _)) => json!([edit]),
            None => json!([]),
        }
    }
}
