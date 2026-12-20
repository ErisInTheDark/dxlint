//! `.dxcache`: lint results kept between runs, beside the config. A
//! file's result is reused when its text and everything its lint read
//! (other files' texts, module resolution probes, tsconfigs: see
//! `engine::reads`) still match. Results are kept for clean files and
//! for files with problems alike, so a warm run only lints what changed.
//!
//! The file names the dxlint build that wrote it ([`Build`]), and the newest
//! build owns it: a process of an older build still alive (an editor's
//! server or a mapper started before an update) never saves over it. Command
//! outputs and mappings outlive builds. Results belong to one build and one rule state,
//! the config's tokens (imports and macros expanded): a change there starts
//! afresh. Paths below the project root are saved relative to it, so a cache
//! restored into another checkout (CI) is reused there.
//!
//! Reads shared by many files (a tsconfig's globals, resolved member names)
//! are stored once as groups, and every dep and group is checked at most
//! once per run.
//!
//! `dxlint map` keeps its mappings in a section of its own ([`MappedCache`]):
//! a file's mapping depends only on its text, the config items that can
//! shape its parse, the transforms that met its nodes and the mapping engine
//! ([`MapKeys`]), so it needs no reads. Each writer carries
//! the other's section through unchanged.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::{Diagnostic, Edit, Fix, Linted, Linter, MapKeys, Suggestion};
use super::transform::{Mapped, Piece, PieceKind, Problem};
use crate::config::ast::{ScopedItem, ScopedKind, Severity};
use super::fronts::Moved;
use super::reads::{hash_bytes, Dep, Reads, Scan, ScanTest};

/// What every cache file's name starts with, and the file fixture scenarios
/// hold to replay through the cache.
pub const FILE_NAME: &str = ".dxcache";

/// The cache file for the config at `root`: beside it, or, with env
/// `DXLINT_CACHE_DIR=<dir>`, in a folder of `<dir>` named for `root` (for
/// tools that may not write into the project).
pub fn path(root: &Path) -> PathBuf {
    match std::env::var_os("DXLINT_CACHE_DIR") {
        Some(dir) => PathBuf::from(dir).join(format!("{:016x}", super::reads::hash_bytes(root.to_string_lossy().as_bytes()))).join(FILE_NAME),
        None => root.join(FILE_NAME),
    }
}

/// The dxlint build that wrote a cache file: its executable's hash, and when
/// that executable was made (its modified time, in seconds).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Build {
    hash: u64,
    made: u64,
}

impl Build {
    fn this() -> Build {
        static THIS: OnceLock<Build> = OnceLock::new();
        *THIS.get_or_init(|| {
            let exe = std::env::current_exe().ok();
            // A dxlint that cannot read itself never reuses anything, and
            // never outranks another build.
            let hash = super::reads::build_hash();
            let made = exe.and_then(|exe| std::fs::metadata(exe).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_secs());
            Build { hash, made }
        })
    }

    /// The newer dxlint a file `writer` wrote belongs to, if it does: this
    /// one must not save over it.
    fn newer(writer: Option<Build>) -> Option<Newer> {
        let this = Build::this();
        writer.filter(|writer| writer.hash != this.hash && writer.made > this.made).map(|writer| Newer { by: writer.made - this.made })
    }
}

/// How a save went.
#[derive(Debug, PartialEq, Eq)]
pub enum Save {
    /// Written, or nothing new to write.
    Done,
    /// A newer dxlint owns the file: nothing was written.
    Outranked(Newer),
}

/// A newer dxlint than this one, which owns the cache file.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Newer {
    /// How many seconds after this one it was made.
    pub by: u64,
}

impl std::fmt::Display for Newer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (amount, unit) = match self.by {
            by if by < 120 => (by, "seconds"),
            by if by < 7200 => (by / 60, "minutes"),
            by if by < 172_800 => (by / 3600, "hours"),
            by => (by / 86_400, "days"),
        };
        write!(f, "this dxlint is out of date: a dxlint made {amount} {unit} later owns `{FILE_NAME}`, so this one saves no results; restart or update it")
    }
}

/// Removes the `.dxcache-<build>` files earlier dxlints kept beside the
/// config, one per build.
fn remove_build_files(root: &Path) {
    let is_build_file = |name: &str| name.strip_prefix(FILE_NAME).and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|build| build.len() == 16 && build.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        if entry.file_name().to_str().is_some_and(is_build_file) {
            // Best effort: a leftover only costs space.
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// What kind of read `dep` is, for explainers.
pub fn dep_kind(dep: &Dep) -> &'static str {
    match dep {
        Dep::Text(..) => "text", Dep::IsFile(..) => "file probe", Dep::IsDir(..) => "dir probe", Dep::List(..) => "listing",
        Dep::Discovered(..) => "discovery", Dep::Requested(..) => "requested files", Dep::Outside(..) => "outside bodies",
        Dep::Module(..) => "module answer", Dep::Part(..) => "parts", Dep::Link(..) => "link", Dep::Mentions(..) => "text mention",
        Dep::Indexed(..) => "index answer", Dep::Env(..) => "environment variable",
    }
}

/// Bumped whenever the encoding changes.
const MAGIC: &[u8; 4] = b"ZLCT";

/// Deps, groups and scans, by index into the tables.
#[derive(Default, Clone, PartialEq, Eq, Hash)]
struct Refs {
    deps: Vec<u32>,
    groups: Vec<u32>,
    scans: Vec<u32>,
}

/// How many entries a changed listing may add before a scan stops testing
/// them one by one and counts as broken.
const SCAN_NEW_ENTRIES: usize = 256;

/// Flattened deps and path indexes for a saved scan's file group.
struct ScannedGroup {
    deps: Vec<u32>,
    text_paths: crate::fx_hash::FxHashSet<std::ffi::OsString>,
    listed_dirs: crate::fx_hash::FxHashSet<std::ffi::OsString>,
}

/// A saved [`super::reads::Scan`]: its files are a group of text reads.
#[derive(Clone, PartialEq, Eq, Hash)]
struct SavedScan {
    files: u32,
    test: ScanTest,
}

struct Entry {
    content: u64,
    /// The shape of its parse ([`Linter::tree_shape`]) when front items
    /// shaped it, else 0: after an edit to one, an equal shape still holds.
    tree: u64,
    refs: Refs,
    diags: Vec<Diagnostic>,
    /// Its rules' states, in [`Saved::rule_states`].
    state: u32,
}

/// Each rule's name and [`Linter::rule_states`] hash, sorted.
type RuleStates = Vec<(String, u64)>;

/// What a saved entry offers for a file's current text.
enum Found {
    Whole(Vec<Diagnostic>),
    /// Rules changed since: what the others reported, and which to run.
    Partly { kept: Vec<Diagnostic>, rerun: Vec<bool> },
}

/// A result this run produced or confirmed.
enum Fresh {
    /// The saved entry still holds.
    Kept,
    New { content: u64, tree: u64, reads: Arc<Reads>, diags: Vec<Diagnostic> },
    /// Its reads in [`Cache::tables`] already ([`Cache::compacting`]).
    Interned { content: u64, tree: u64, refs: Refs, diags: Vec<Diagnostic> },
}

/// What a saved cache holds.
#[derive(Default)]
struct Saved {
    deps: Vec<Dep>,
    /// A group's refs only point at earlier groups.
    groups: Vec<Refs>,
    scans: Vec<SavedScan>,
    rule_states: Vec<RuleStates>,
    entries: HashMap<String, Entry>,
    /// The tables as written, for a save that keeps them ([`Tables::over`]).
    written: Option<Written>,
    /// The run-shared module answers the saving run held, and their section
    /// as written ([`SavedAnswer::written`]).
    answers: Vec<SavedAnswer>,
    answer_bytes: Vec<u8>,
    /// Saved answers by [`answer_key`].
    answer_index: crate::fx_hash::FxHashMap<u64, u32>,
    /// Its programs' input lists and ambient catalogs, each as written too:
    /// over the saved tables ([`Tables::over`]) a held one is written back
    /// as it was.
    programs: Vec<(SavedProgram, Arc<[u8]>)>,
    /// Per-file module graph summaries (path, text hash, specifiers, links),
    /// so warm runs never re-parse unchanged files to verify `Dep::Module`.
    module_summaries: Vec<super::module_graph::SavedSummary>,
    /// Per-(rel_path, name) `definition` rule answers kept across restarts.
    nav_entries: HashMap<(String, String), SavedNav>,
    /// Built module graphs kept across restarts.
    module_graphs: Vec<SavedModuleGraph>,
}

struct SavedModuleGraph {
    root: super::reads::DepPath,
    settings: u32,
    listing: Refs,
    resolving: Refs,
    paths: Vec<super::reads::DepPath>,
    hashes: Vec<u64>,
    specifier_targets: Vec<Vec<Option<u32>>>,
}

struct SavedNav {
    content: u64,
    defs: Vec<super::navigation::Definition>,
    refs: Refs,
}

/// A program's input list or ambient catalog as saved, with what it read
/// ([`super::program::KeptPrograms`]).
enum SavedProgram {
    Inputs { place: (u32, u32), anchor: PathBuf, paths: Option<Vec<PathBuf>>, refs: Refs },
    Catalog { place: (u32, u32), program: u64, classes: u64, declarations: Vec<super::program::Declaration>, texts: Vec<(super::reads::DepPath, u64)>, refs: Refs },
}

impl SavedProgram {
    fn place(&self) -> (u32, u32) {
        match self { SavedProgram::Inputs { place, .. } | SavedProgram::Catalog { place, .. } => *place }
    }

    fn refs(&self) -> &Refs {
        match self { SavedProgram::Inputs { refs, .. } | SavedProgram::Catalog { refs, .. } => refs }
    }
}

/// A run-shared module answer as saved: its question under a program, its
/// targets, and what it read.
struct SavedAnswer {
    /// The settings' [`crate::names::Names::settings_place`].
    place: (u32, u32),
    program: u64,
    outside: Option<PathBuf>,
    question: super::program::StableQuestion,
    targets: Vec<super::program::StableTarget>,
    refs: Refs,
    /// Its bytes in [`Saved::answer_bytes`].
    written: std::ops::Range<usize>,
}

impl SavedAnswer {
    /// The numberings its question and targets count in.
    fn layouts(&self) -> impl Iterator<Item = &super::program::Layout> {
        use super::program::{StableQuestion as Q, StableTarget as T};
        let asked = match &self.question {
            Q::Publication { path, .. } | Q::Scopes { path, .. } | Q::GlobalReach { path, .. } => Some(path),
            Q::Global { .. } | Q::Resolve { .. } | Q::ResolveProgram { .. } | Q::Augmentations { .. } => None,
        };
        asked.into_iter().chain(self.targets.iter().map(|target| match target { T::Node(layout, _) | T::Scope(layout, _) => layout }))
    }
}

/// [`Cache::touched`]'s verdicts by saved group and scan.
#[derive(Default)]
struct Touched {
    groups: Vec<Option<bool>>,
    scans: Vec<Option<bool>>,
}

/// A module question's identity across runs: its settings' place for the
/// settings' address.
fn answer_key(place: (u32, u32), program: u64, outside: Option<&Path>, question: &super::program::StableQuestion) -> u64 {
    std::hash::BuildHasher::hash_one(&crate::fx_hash::FxBuild::default(), (place, program, outside, question))
}

impl Saved {
    /// The share of saved deps some saved result or answer still reaches.
    fn live_share(&self) -> f64 {
        if self.deps.is_empty() { return 1.0 }
        let (mut deps, mut groups, mut scans) = (vec![false; self.deps.len()], vec![false; self.groups.len()], vec![false; self.scans.len()]);
        let mut stack: Vec<&Refs> = self.entries.values().map(|entry| &entry.refs)
            .chain(self.answers.iter().map(|answer| &answer.refs))
            .chain(self.programs.iter().map(|(program, _)| program.refs()))
            .chain(self.nav_entries.values().map(|entry| &entry.refs))
            .chain(self.module_graphs.iter().flat_map(|graph| [&graph.listing, &graph.resolving]))
            .collect();
        while let Some(refs) = stack.pop() {
            for &dep in &refs.deps { deps[dep as usize] = true }
            for &group in &refs.groups {
                if !std::mem::replace(&mut groups[group as usize], true) { stack.push(&self.groups[group as usize]) }
            }
            for &scan in &refs.scans {
                if !std::mem::replace(&mut scans[scan as usize], true) {
                    let files = self.scans[scan as usize].files as usize;
                    if !std::mem::replace(&mut groups[files], true) { stack.push(&self.groups[files]) }
                }
            }
        }
        deps.iter().filter(|&&live| live).count() as f64 / self.deps.len() as f64
    }
}

/// A saved file's tables as written: strings in order, and the parts,
/// deps, groups and scans sections' bytes (counts aside).
struct Written {
    strings: Vec<String>,
    parts: Vec<Arc<crate::parts::FileParts>>,
    part_bytes: Vec<u8>,
    dep_bytes: Vec<u8>,
    group_bytes: Vec<u8>,
    scan_bytes: Vec<u8>,
}

pub struct Cache {
    /// This run's rules, as entries record them.
    rules_now: RuleStates,
    /// The file's hash when read, to tell whether another run wrote it since.
    opened: Option<u64>,
    path: PathBuf,
    root: PathBuf,
    key: u64,
    saved: Saved,
    /// Whether each saved dep and group still holds, checked once per run.
    dep_holds: Vec<OnceLock<bool>>,
    group_holds: Vec<OnceLock<bool>>,
    scan_holds: Vec<OnceLock<bool>>,
    /// Whether each saved group reaches an index answer ([`Cache::reads_index`]).
    group_indexed: Vec<OnceLock<bool>>,
    /// Saved groups and scans as reads, for results taken from the cache.
    group_reads: Vec<OnceLock<Arc<Reads>>>,
    scan_reads: Vec<OnceLock<Arc<Scan>>>,
    /// Directory listings answering saved file probes ([`Cache::listed_file`]).
    listings: std::sync::RwLock<crate::fx_hash::FxHashMap<std::ffi::OsString, Option<Arc<super::reads::Listing>>>>,
    /// Content hashes of the files this run looked up: other files' saved
    /// text reads of them check against these instead of reading again.
    texts: std::sync::RwLock<crate::fx_hash::FxHashMap<super::reads::DepPath, u64>>,
    kinds: std::sync::RwLock<crate::fx_hash::FxHashMap<PathBuf, super::reads::PathKind>>,
    /// Re-walked discovery requests when a scan's listing changed, once per run.
    requests: std::sync::RwLock<crate::fx_hash::FxHashMap<crate::names::modules::resolution::DiscoveryRequest, Option<Arc<[PathBuf]>>>>,
    /// Flattened scan-file groups, built once per group id so hundreds of scans
    /// sharing the same file group don't rebuild path sets repeatedly.
    scanned_groups: std::sync::RwLock<crate::fx_hash::FxHashMap<u32, Arc<ScannedGroup>>>,
    /// Texts of changed files that scans test ([`Cache::current_text`]).
    current: std::sync::RwLock<crate::fx_hash::FxHashMap<super::reads::DepPath, Option<Arc<str>>>>,
    fresh: Mutex<HashMap<String, Fresh>>,
    /// The tables the next save writes; with [`Self::compact`], this run's
    /// reads go in as they come, and need not stay alive to the end.
    tables: Mutex<Tables>,
    compact: bool,
    /// Something new to write.
    changed: AtomicBool,
    hits: AtomicUsize,
    /// Files whose saved result held for unchanged rules, and how many rules
    /// they ran again.
    partly: AtomicUsize,
    rules_rerun: AtomicUsize,
    /// Whose finished runs the file keeps, whatever else invalidates it.
    commands: Arc<super::commands::Commands>,
    /// Module graph summaries kept between runs.
    module_graphs: Arc<super::module_graph::ModuleGraphs>,
    /// Per-(file, name) `definition` rule answers kept between runs.
    nav_cache: Arc<super::navigation::NavCache>,
    /// The config items the key counts, saved so a later run can say which
    /// changed ([`Cold`]).
    items: ConfigItems,
    /// Why nothing saved could be used, when a cache was there.
    cold: Option<Cold>,
    /// This run's scoped items, saved for the next one to compare.
    scoped: Vec<ScopedItem>,
    /// Those that changed since the save: files a parse item matches parse
    /// anew and hold while the shape is the same; files an ignore item
    /// matches lint again.
    moved: Moved,
    /// Whether a file moved parse items match still parses as saved, asked
    /// once per run.
    same_shape: std::sync::RwLock<crate::fx_hash::FxHashMap<PathBuf, bool>>,
    /// Directories unchanged since the run that saved these results.
    unchanged: Option<Arc<Unchanged>>,
    /// The linter's revision when opened: saved reads are judged for that
    /// moment only ([`Cache::holds`]), so a cache kept across edits answers
    /// nothing saved.
    revision: u64,
    /// Whether this run asked for each saved module answer, and how many of
    /// those it was handed, still holding ([`KeptModules`]).
    answers_asked: Vec<AtomicBool>,
    answers_handed: AtomicUsize,
    answers_kept: AtomicBool,
    /// Saved input lists and catalogs handed to it ([`Cache::saved_programs`]).
    programs_handed: AtomicUsize,
    programs_kept: AtomicBool,
    /// The compiled config this run built, to keep ([`super::kept_build`]).
    kept: Option<Vec<u8>>,
    /// What vouches for the saved results, written with them ([`Stamp`]).
    stamp: Option<Vec<u8>>,
    /// What saves need to keep the `index` section, when an `index` rule is on.
    keeping: Option<super::kept_index::Keeping>,
    /// What runs of only the `index` rules filed, by file: its text hash and
    /// filings ([`Cache::keep_filed`]).
    filed_only: Mutex<HashMap<String, (u64, Vec<super::Filed>)>>,
}

/// Why a run found no saved results it could use.
#[derive(Debug, PartialEq, Eq)]
pub enum Cold {
    /// No `.dxcache` yet.
    Missing,
    /// Written in another format, or unreadable.
    Format,
    /// Written by another dxlint build.
    Dxlint,
    /// Items every result depends on changed: the edited or added ones as
    /// they read now, and the removed ones as they read then. Both empty:
    /// only their order changed.
    Config { changed: Vec<String>, removed: Vec<String> },
}

impl std::fmt::Display for Cold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let first = |list: &[String], what: &str| match list {
            [] => String::new(),
            [one] => format!("{what} {one}"),
            [one, rest @ ..] => format!("{what} {one} (+{} more)", rest.len()),
        };
        match self {
            Cold::Missing => write!(f, "no cache yet"),
            Cold::Format => write!(f, "cache in another format"),
            Cold::Dxlint => write!(f, "dxlint changed"),
            Cold::Config { changed, removed } if changed.is_empty() && removed.is_empty() => write!(f, "shared config items moved"),
            Cold::Config { changed, removed } => {
                let parts: Vec<String> = [first(changed, "changed"), first(removed, "removed")].into_iter().filter(|part| !part.is_empty()).collect();
                write!(f, "shared config {}", parts.join(", "))
            }
        }
    }
}

/// The config items a cache's key counts, labelled when written.
#[derive(Clone)]
struct ConfigItems {
    items: Arc<[crate::config::ast::SharedItem]>,
    sources: Arc<crate::config::source::SourceMap>,
}

impl ConfigItems {
    fn of(linter: &Linter) -> ConfigItems {
        ConfigItems { items: linter.shared_items.clone(), sources: linter.sources.clone() }
    }

    /// Each item as ``path:line `its first line` ``, with its hash. Paths
    /// below `root` are relative to it.
    fn labelled(&self, root: &Path) -> Vec<(String, u64)> {
        const HEAD: usize = 60;
        self.items.iter().map(|item| {
            let file = self.sources.get(item.at.file);
            let path = file.path.as_deref().map_or_else(|| file.name.clone(), |path| {
                path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
            });
            let start = (item.at.start as usize).min(file.text.len());
            let line = file.lines().line_of(start);
            let rest = &file.text[start..file.lines().line_end(&file.text, line).max(start)];
            let head: String = rest.trim_end().chars().take(HEAD).collect();
            (format!("{path}:{} `{head}`", line + 1), item.hash)
        }).collect()
    }
}

/// Which items differ between the `then` and `now` lists, matched by hash
/// (a moved item counts as unchanged). An edited item is only `changed`: a
/// removed item pairs with a changed one in its file.
fn config_changes(then: &[(String, u64)], now: &[(String, u64)]) -> Cold {
    fn counts(list: &[(String, u64)]) -> HashMap<u64, usize> {
        let mut counts = HashMap::new();
        for (_, hash) in list { *counts.entry(*hash).or_default() += 1 }
        counts
    }
    fn missing(list: &[(String, u64)], mut other: HashMap<u64, usize>) -> Vec<String> {
        list.iter().filter_map(|(label, hash)| match other.get_mut(hash) {
            Some(left) if *left > 0 => { *left -= 1; None }
            _ => Some(label.clone()),
        }).collect()
    }
    fn file(label: &str) -> &str {
        let at = label.split_once(" `").map_or(label, |(at, _)| at);
        at.rsplit_once(':').map_or(at, |(path, _)| path)
    }
    let changed = missing(now, counts(then));
    let mut unpaired: HashMap<&str, usize> = HashMap::new();
    for label in &changed { *unpaired.entry(file(label)).or_default() += 1 }
    let removed = missing(then, counts(now)).into_iter().filter(|old| match unpaired.get_mut(file(old)) {
        Some(left) if *left > 0 => { *left -= 1; false }
        _ => true,
    }).collect();
    Cold::Config { changed, removed }
}

impl Cache {
    /// The cache for `linter`'s rules: what was saved, if it was saved for
    /// exactly these rules and this dxlint, else an empty one.
    pub fn open(linter: &Linter) -> Cache {
        let path = path(&linter.root);
        let key = key(linter.fingerprint);
        let bytes = std::fs::read(&path).ok();
        let opened = bytes.as_deref().map(hash_bytes);
        if let Some(runs) = bytes.as_deref().and_then(decode_runs) { linter.commands.restore(runs) }
        let items = ConfigItems::of(linter);
        let saved = bytes.as_deref().and_then(|bytes| decode(bytes, key, &linter.root));
        let scoped = linter.fronts.items().to_vec();
        let then = saved.as_ref().and_then(|_| decode_config(sections(bytes.as_deref()?)?.config)).map(|(_, scoped)| scoped).unwrap_or_default();
        let moved = Moved::between(&then, &scoped);
        let keeping = super::kept_index::Keeping::of(linter, bytes.as_deref().and_then(sections).map(|parts| parts.index));
        let cold = match (&bytes, &saved) {
            (_, Some(_)) => None,
            (None, None) => Some(Cold::Missing),
            (Some(bytes), None) => Some(why_cold(bytes, key, &items, &linter.root)),
        };
        if let Some(Cold::Config { changed, removed }) = &cold {
            if std::env::var_os("DXLINT_RELINT_WHY").is_some() {
                for label in changed { eprintln!("relint all: changed {label}") }
                for label in removed { eprintln!("relint all: removed {label}") }
            }
        }
        let mut saved = saved.unwrap_or_default();
        if !saved.module_summaries.is_empty() {
            linter.module_graphs.preload_summaries(saved.module_summaries.iter().filter(|(path, ..)| {
                let rel = linter.relative(path);
                !moved.parse(&rel) && !moved.layer(&rel)
            }).cloned());
        }
        let tables = Tables::over(&mut saved, &linter.root)
            .unwrap_or_else(|| Tables { writer: Writer { root: linter.root.clone(), ..Writer::default() }, ..Tables::default() });
        let mut rules_now: RuleStates = linter.rules.iter().map(|rule| rule.name.clone()).zip(linter.rule_states.iter().copied()).collect();
        rules_now.sort_unstable();
        rules_now.dedup();
        Cache {
            commands: linter.commands.clone(),
            module_graphs: linter.module_graphs.clone(),
            nav_cache: linter.nav_cache.clone(),
            rules_now,
            opened,
            path,
            root: linter.root.clone(),
            key,
            dep_holds: saved.deps.iter().map(|_| OnceLock::new()).collect(),
            group_holds: saved.groups.iter().map(|_| OnceLock::new()).collect(),
            group_indexed: saved.groups.iter().map(|_| OnceLock::new()).collect(),
            group_reads: saved.groups.iter().map(|_| OnceLock::new()).collect(),
            scan_holds: saved.scans.iter().map(|_| OnceLock::new()).collect(),
            scan_reads: saved.scans.iter().map(|_| OnceLock::new()).collect(),
            answers_asked: saved.answers.iter().map(|_| AtomicBool::new(false)).collect(),
            listings: Default::default(),
            texts: Default::default(),
            kinds: Default::default(),
            requests: Default::default(),
            scanned_groups: Default::default(),
            current: Default::default(),
            saved,
            fresh: Mutex::default(),
            tables: Mutex::new(tables),
            compact: false,
            changed: AtomicBool::new(false),
            hits: AtomicUsize::new(0),
            partly: AtomicUsize::new(0),
            rules_rerun: AtomicUsize::new(0),
            items,
            cold,
            scoped,
            moved,
            same_shape: Default::default(),
            unchanged: None,
            revision: linter.revision(),
            answers_handed: AtomicUsize::new(0),
            answers_kept: AtomicBool::new(false),
            programs_handed: AtomicUsize::new(0),
            programs_kept: AtomicBool::new(false),
            kept: None,
            stamp: None,
            keeping,
            filed_only: Mutex::default(),
        }
    }

    /// Keeps what a run of only `rel`'s `index` rules filed for the text
    /// hashing `content`: the next save's index has it, though nothing else
    /// of a lint is kept.
    pub fn keep_filed(&self, rel: &str, content: u64, filed: &[super::Filed]) {
        if self.keeping.is_none() { return }
        self.filed_only.lock().expect("cache lock").insert(rel.to_owned(), (content, filed.to_vec()));
        self.changed.store(true, Ordering::Relaxed);
    }

    /// Keeps `kept`, a compiled config this run built ([`super::kept_build`]):
    /// worth a save of its own.
    pub fn keeping_build(mut self, kept: Option<Vec<u8>>) -> Cache {
        if kept.is_some() { self.changed.store(true, Ordering::Relaxed) }
        self.kept = kept;
        self
    }

    /// Saves `stamp` ([`Stamp::at_close`]) with the results.
    pub fn stamped(mut self, stamp: Option<Vec<u8>>) -> Cache {
        if stamp.is_some() { self.changed.store(true, Ordering::Relaxed) }
        self.stamp = stamp;
        self
    }

    /// Opens `linter`'s cache vouched by the last saved [`Quick`] directory
    /// listings when available, so unchanged files and program catalogs
    /// validate in milliseconds instead of re-reading every file from disk.
    pub fn open_vouched(linter: &Linter, has_buffers: bool) -> Cache {
        let unchanged = Quick::read(&linter.root).filter(|kept| kept.whole).and_then(|kept| {
            if kept.env.iter().any(|(name, hash)| super::reads::env_hash(name) != *hash) {
                return None;
            }
            let consulted = kept.consulted();
            let (now, _) = Quick::listings_now(&consulted, false)?;
            super::reads::touch_again(&consulted);
            let mut u = Unchanged::between(&kept, &now).with_buffers(has_buffers);
            if !kept.paths.is_empty() {
                u = u.with_ignores_changed();
            }
            Some(Arc::new(u))
        });
        let cache = Cache::open(linter).vouched(unchanged);
        cache.preload_graphs(linter);
        cache
    }

    /// Restores any saved module graphs whose listing/resolving reads still hold
    /// into `linter.module_graphs`, applying edits only for files that changed.
    pub fn preload_graphs(&self, linter: &Linter) -> usize {
        if self.saved.module_graphs.is_empty() { return 0 }
        let mut restored = 0;
        let unchanged = self.unchanged.as_deref();
        for sg in &self.saved.module_graphs {
            if sg.paths.iter().any(|path| {
                let rel = linter.relative(path);
                self.moved.parse(&rel) || self.moved.layer(&rel)
            }) {
                continue;
            }
            if !self.holds(linter, &sg.listing) || !self.holds(linter, &sg.resolving) {
                continue;
            }
            let to_check: Vec<usize> = (0..sg.paths.len()).filter(|&at| {
                let path = &sg.paths[at];
                !(unchanged.is_some_and(|u| u.entry(path, true)) && super::reads::overlaid(path).is_none())
            }).collect();
            let changed: Vec<PathBuf> = if to_check.len() <= 16 {
                to_check.iter().filter_map(|&at| {
                    let path = &sg.paths[at];
                    let (_, hash) = super::reads::read_unrecorded(path);
                    (hash != sg.hashes[at]).then(|| path.to_path_buf())
                }).collect()
            } else {
                let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8).min(to_check.len());
                let next = AtomicUsize::new(0);
                std::thread::scope(|scope| {
                    let handles: Vec<_> = (0..workers).map(|_| scope.spawn(|| {
                        let mut out = Vec::new();
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some(&at) = to_check.get(i) else { break };
                            let path = &sg.paths[at];
                            let (_, hash) = super::reads::read_unrecorded(path);
                            if hash != sg.hashes[at] {
                                out.push(path.to_path_buf());
                            }
                        }
                        out
                    })).collect();
                    handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
                })
            };
            let listing = Arc::new(self.reads(&sg.listing));
            let resolving = Arc::new(self.reads(&sg.resolving));
            if linter.restore_graph(super::module_graph::SavedGraph {
                root: sg.root.clone(),
                settings: sg.settings,
                listing,
                resolving,
                paths: sg.paths.clone(),
                hashes: sg.hashes.clone(),
                specifier_targets: sg.specifier_targets.clone(),
            }, &changed) {
                restored += 1;
            }
        }
        restored
    }

    /// Takes saved reads in `unchanged`'s directories as holding: they are
    /// the run's that saved these results ([`Quick::whole`]).
    pub fn vouched(mut self, unchanged: Option<Arc<Unchanged>>) -> Cache {
        self.unchanged = unchanged;
        self
    }

    /// Whether this cache has no saved per-file results yet (a cold fill).
    pub fn is_empty(&self) -> bool {
        self.saved.entries.is_empty()
    }

    /// The file this cache reads and writes, by name.
    pub fn file_name(&self) -> String {
        self.path.file_name().map_or_else(|| FILE_NAME.into(), |name| name.to_string_lossy().into_owned())
    }

    /// Why no saved result could be used, if none could.
    pub fn cold(&self) -> Option<&Cold> {
        self.cold.as_ref()
    }

    /// For a whole run that never asks what a result read ([`Self::reads_of`]):
    /// results keep their reads as table entries, far smaller than the reads.
    pub fn compacting(mut self) -> Cache {
        self.compact = true;
        self
    }

    /// Whether some saved result read `path`'s text.
    pub fn read_by_saved(&self, path: &Path) -> bool {
        self.saved.deps.iter().any(|dep| matches!(dep, Dep::Text(read, _) if **read == *path))
    }

    /// Whether a save would have something new to write.
    pub fn has_new(&self) -> bool {
        self.changed.load(Ordering::Relaxed)
    }

    /// Files whose results came from the cache this run.
    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }

    /// Files whose saved result held for unchanged rules this run, and the
    /// rules they ran again.
    pub fn partly(&self) -> (usize, usize) {
        (self.partly.load(Ordering::Relaxed), self.rules_rerun.load(Ordering::Relaxed))
    }

    /// The saved result for `rel` (a path relative to the config, `/`
    /// separated), if `text` and everything its lint read are unchanged.
    pub fn lookup(&self, linter: &Linter, rel: &str, text: &str) -> Option<Linted> {
        let path = crate::config::source::normalize_path(&self.root.join(rel));
        match self.find(linter, rel, &path, text)? {
            Found::Whole(found) => Some(linter.split(found)),
            Found::Partly { .. } => None,
        }
    }

    /// Saved whole-file result for `path` without reading it from disk, when
    /// the last whole run's directory listing vouches for `path` and every
    /// saved read still holds.
    pub fn unchanged_hit(&self, linter: &Linter, rel: &str, path: &Path) -> Option<Linted> {
        let unchanged = self.unchanged.as_deref()?;
        if !unchanged.entry(path, true) { return None }
        let entry = self.saved.entries.get(rel)?;
        if self.moved.ignore(&linter.relative(path)) || !self.reads_as_saved(linter, path, None) {
            return None;
        }
        let then = self.saved.rule_states.get(entry.state as usize)?;
        if *then == self.rules_now {
            if !self.holds(linter, &entry.refs) {
                if std::env::var_os("DXLINT_RELINT_WHY").is_some() {
                    eprintln!("relint {rel}: {}", self.broken(linter, &entry.refs).unwrap_or_else(|| "?".into()));
                }
                return None;
            }
            self.hits.fetch_add(1, Ordering::Relaxed);
            self.fresh.lock().expect("cache lock").insert(rel.to_string(), Fresh::Kept);
            return Some(linter.split(entry.diags.clone()));
        }
        // Rules changed since saved, but if none of the changed rules can apply
        // to this file (wrong language, `files`/`ignore`, or `off`), reuse the
        // unchanged rules' diagnostics without reading the file from disk.
        let was = |name: &str| then.binary_search_by(|(rule, _)| rule.as_str().cmp(name)).ok().map(|at| then[at].1);
        let rerun: Vec<bool> = linter.rules.iter().zip(&linter.rule_states).map(|(rule, state)| rule.lints() && was(&rule.name) != Some(*state)).collect();
        if linter.any_rule_applies(&linter.relative(path), &rerun) {
            return None;
        }
        if !self.holds(linter, &entry.refs) {
            if std::env::var_os("DXLINT_RELINT_WHY").is_some() {
                eprintln!("relint {rel}: {}", self.broken(linter, &entry.refs).unwrap_or_else(|| "?".into()));
            }
            return None;
        }
        let now = |name: &str| self.rules_now.binary_search_by(|(rule, _)| rule.as_str().cmp(name)).ok().map(|at| self.rules_now[at].1);
        let kept: Vec<Diagnostic> = entry.diags.iter().filter(|diag| was(&diag.rule) == now(&diag.rule)).cloned().collect();
        self.partly.fetch_add(1, Ordering::Relaxed);
        let linted = linter.split(kept);
        self.store_partly_unchanged(rel, entry.content, entry.tree, &entry.refs, &linted);
        Some(linted)
    }

    /// `rel`'s saved findings, its `filing` rules' among them, while its
    /// text, those rules and every non-index read of that lint still hold: what
    /// running them now would file, as a lint's own result holds. `Dep::Indexed`
    /// reads are ignored because `index` rules cannot call `indexed(...)`.
    pub fn kept_filing_diags<'a>(&'a self, linter: &Linter, rel: &str, path: &Path, filing: &[&str]) -> Option<&'a [Diagnostic]> {
        let entry = self.saved.entries.get(rel)?;
        let then = self.saved.rule_states.get(entry.state as usize)?;
        let state = |states: &RuleStates, name: &str| states.binary_search_by(|(rule, _)| rule.as_str().cmp(name)).ok().map(|at| states[at].1);
        let holds = filing.iter().all(|&rule| state(then, rule) == state(&self.rules_now, rule))
            && !self.moved.ignore(&linter.relative(path))
            && self.text_matches(path, entry.content)
            && self.reads_as_saved(linter, path, None)
            && if self.reads_index(&entry.refs) {
                self.holds_ignoring_index(linter, &entry.refs)
            } else {
                self.holds(linter, &entry.refs)
            };
        holds.then_some(entry.diags.as_slice())
    }

    /// Like [`Self::holds`], ignoring [`Dep::Indexed`] reads (used when
    /// verifying cached `index` rule filings, which never read `indexed(...)`).
    fn holds_ignoring_index(&self, linter: &Linter, refs: &Refs) -> bool {
        linter.revision() == self.revision
            && refs.deps.iter().all(|&i| matches!(self.saved.deps[i as usize], Dep::Indexed(..)) || self.dep_holds(linter, i))
            && refs.scans.iter().all(|&i| *self.scan_holds[i as usize].get_or_init(|| {
                let scan = &self.saved.scans[i as usize];
                let group = self.scanned_group(scan.files);
                group.deps.iter().all(|&dep| {
                    self.dep_holds(linter, dep) || self.scan_dep_holds(linter, scan, dep, &group)
                })
            }))
            && refs.groups.iter().all(|&i| {
                if self.reads_index(&self.saved.groups[i as usize]) {
                    self.holds_ignoring_index(linter, &self.saved.groups[i as usize])
                } else {
                    *self.group_holds[i as usize].get_or_init(|| self.holds(linter, &self.saved.groups[i as usize]))
                }
            })
    }

    /// Whether `refs` reach an index answer.
    fn reads_index(&self, refs: &Refs) -> bool {
        refs.deps.iter().any(|&i| matches!(self.saved.deps[i as usize], Dep::Indexed(..)))
            || refs.groups.iter().any(|&i| *self.group_indexed[i as usize].get_or_init(|| self.reads_index(&self.saved.groups[i as usize])))
    }

    /// Whether `path`'s current text matches `hash`, using the unchanged
    /// directory stamps or memoized file hash before reading disk.
    pub fn text_matches(&self, path: &Path, hash: u64) -> bool {
        if self.unchanged.as_deref().is_some_and(|u| u.entry(path, true)) { return true }
        self.text_hash(&super::reads::dep_path(path)) == hash
    }

    /// `path`'s result: saved, or for rules changed since it was saved,
    /// running only those.
    pub fn result(&self, run: &super::LintRun<'_>, linter: &Linter, rel: &str, path: &Path, text: &str) -> Option<Linted> {
        match self.find(linter, rel, path, text)? {
            Found::Whole(found) => Some(linter.split(found)),
            Found::Partly { kept, rerun } => {
                self.partly.fetch_add(1, Ordering::Relaxed);
                self.rules_rerun.fetch_add(rerun.iter().filter(|&&again| again).count(), Ordering::Relaxed);
                let (mut found, reads) = run.lint_rules_tracked(path, text, &rerun);
                found.extend(kept);
                linter.rejudge_ignore_names(&mut found, text);
                Diagnostic::dedup(&mut found);
                let linted = linter.split(found);
                if self.compact {
                    let saved_refs = &self.saved.entries.get(rel)?.refs;
                    self.store_partly(linter, rel, text, &linted, saved_refs, &reads);
                } else {
                    let earlier = self.saved_reads(rel)?;
                    let both = Reads { groups: vec![Arc::new(earlier), Arc::new(reads)], ..Default::default() };
                    self.store(linter, rel, text, &linted, Arc::new(both));
                }
                Some(linted)
            }
        }
    }

    fn find(&self, linter: &Linter, rel: &str, path: &Path, text: &str) -> Option<Found> {
        let entry = self.saved.entries.get(rel)?;
        let content = hash_bytes(text.as_bytes());
        let dp = super::reads::dep_path(path);
        if !self.texts.read().expect("cache texts").contains_key(&dp) {
            self.texts.write().expect("cache texts").insert(dp, content);
        }
        if entry.content != content || self.moved.ignore(&linter.relative(path)) || !self.reads_as_saved(linter, path, Some(text)) {
            return None;
        }
        if !self.holds(linter, &entry.refs) {
            if std::env::var_os("DXLINT_RELINT_WHY").is_some() {
                eprintln!("relint {rel}: {}", self.broken(linter, &entry.refs).unwrap_or_else(|| "?".into()));
            }
            return None;
        }
        let then = self.saved.rule_states.get(entry.state as usize)?;
        if *then == self.rules_now {
            self.hits.fetch_add(1, Ordering::Relaxed);
            self.fresh.lock().expect("cache lock").insert(rel.to_string(), Fresh::Kept);
            return Some(Found::Whole(entry.diags.clone()));
        }
        let was = |name: &str| then.binary_search_by(|(rule, _)| rule.as_str().cmp(name)).ok().map(|at| then[at].1);
        let now = |name: &str| self.rules_now.binary_search_by(|(rule, _)| rule.as_str().cmp(name)).ok().map(|at| self.rules_now[at].1);
        let kept = entry.diags.iter().filter(|diag| {
            let (old, new) = (was(&diag.rule), now(&diag.rule));
            // Reports of no rule are the file's own: they don't change.
            old == new
        }).cloned().collect();
        let rerun = linter.rules.iter().zip(&linter.rule_states).map(|(rule, state)| rule.lints() && was(&rule.name) != Some(*state)).collect();
        Some(Found::Partly { kept, rerun })
    }

    /// What `rel`'s current result read: this run's, else as saved.
    pub fn reads_of(&self, rel: &str) -> Option<Reads> {
        if let Some(Fresh::New { reads, .. }) = self.fresh.lock().expect("cache lock").get(rel) {
            return Some(Reads { groups: vec![reads.clone()], ..Default::default() });
        }
        self.saved_reads(rel)
    }

    /// What the saved lint of `rel` read (for callers that track reads on a
    /// hit, like the language server; a lint run doesn't need them).
    pub fn saved_reads(&self, rel: &str) -> Option<Reads> {
        Some(self.reads(&self.saved.entries.get(rel)?.refs))
    }

    fn holds(&self, linter: &Linter, refs: &Refs) -> bool {
        linter.revision() == self.revision
            && refs.deps.iter().all(|&i| self.dep_holds(linter, i))
            && refs.scans.iter().all(|&i| *self.scan_holds[i as usize].get_or_init(|| {
                let scan = &self.saved.scans[i as usize];
                let group = self.scanned_group(scan.files);
                group.deps.iter().all(|&dep| {
                    self.dep_holds(linter, dep) || self.scan_dep_holds(linter, scan, dep, &group)
                })
            }))
            && refs.groups.iter().all(|&i| *self.group_holds[i as usize].get_or_init(|| self.holds(linter, &self.saved.groups[i as usize])))
    }

    fn scanned_group(&self, files: u32) -> Arc<ScannedGroup> {
        if let Some(found) = self.scanned_groups.read().expect("cache scanned groups").get(&files) {
            return found.clone();
        }
        let deps = self.scanned(files);
        let mut text_paths = crate::fx_hash::FxHashSet::default();
        let mut listed_dirs = crate::fx_hash::FxHashSet::default();
        for &i in &deps {
            let dep = &self.saved.deps[i as usize];
            if dep.reads_text() {
                text_paths.insert(dep.path().as_os_str().to_os_string());
            } else if let Dep::List(dir, _) = dep {
                listed_dirs.insert(dir.as_os_str().to_os_string());
            }
        }
        let group = Arc::new(ScannedGroup { deps, text_paths, listed_dirs });
        self.scanned_groups.write().expect("cache scanned groups").insert(files, group.clone());
        group
    }

    fn request_paths(&self, request: &crate::names::modules::resolution::DiscoveryRequest) -> Option<Arc<[PathBuf]>> {
        if let Some(found) = self.requests.read().expect("cache requests").get(request) {
            return found.clone();
        }
        let found = super::reads::request_paths(request, &|path| self.path_kind(path))
            .map(|paths| paths.into_iter().map(|p| crate::config::source::normalize_path(&p)).collect::<Arc<[PathBuf]>>());
        self.requests.write().expect("cache requests").insert(request.clone(), found.clone());
        found
    }

    fn scan_dir_holds(
        &self,
        linter: &Linter,
        dir: &Path,
        scan: &SavedScan,
        group: &ScannedGroup,
        budget: &mut usize,
    ) -> bool {
        if !matches!(self.path_kind(dir), super::reads::PathKind::Directory) {
            // A missing/deleted directory cannot add new declarations; removed
            // files that existed before are checked by their own deps.
            return true;
        }
        let Some(listing) = self.listing(dir) else { return false };
        let Some((files, dirs)) = listing.plain_entries() else { return false };
        for name in files {
            let path = crate::config::source::normalize_path(&dir.join(name));
            if group.text_paths.contains(path.as_os_str()) { continue }
            if *budget == 0 { return false }
            *budget -= 1;
            if !linter.passes(&path, self.current_text(&super::reads::dep_path(&path)).as_deref(), &scan.test) {
                return false;
            }
        }
        for name in dirs {
            let sub = crate::config::source::normalize_path(&dir.join(name));
            if group.listed_dirs.contains(sub.as_os_str()) { continue }
            if *budget == 0 { return false }
            *budget -= 1;
            if !self.scan_dir_holds(linter, &sub, scan, group, budget) {
                return false;
            }
        }
        true
    }

    /// Whether a single broken dep inside `scan.files` still satisfies `scan.test`:
    /// re-tests modified/deleted files and, for `Ambient`/`Global`/`Declares`/`Augments`,
    /// tests only newly appeared files from a changed `Requested`, `List`, or `IsDir`
    /// rather than evicting every file in the program on a rename or folder/file creation.
    fn scan_dep_holds(
        &self,
        linter: &Linter,
        scan: &SavedScan,
        dep: u32,
        group: &ScannedGroup,
    ) -> bool {
        let saved = &self.saved.deps[dep as usize];
        if saved.reads_text() {
            return linter.passes(saved.path(), self.current_text(&super::reads::dep_path(saved.path())).as_deref(), &scan.test);
        }
        match saved {
            Dep::IsFile(path, _) => {
                linter.passes(path, self.current_text(&super::reads::dep_path(path)).as_deref(), &scan.test)
            }
            Dep::Requested(request, _) if !matches!(scan.test, ScanTest::Pulls { .. }) => {
                let Some(current) = self.request_paths(request) else { return false };
                current.iter().all(|norm| {
                    group.text_paths.contains(norm.as_os_str()) || linter.passes(norm, self.current_text(&super::reads::dep_path(norm)).as_deref(), &scan.test)
                })
            }
            Dep::List(dir, _) | Dep::IsDir(dir, _) if !matches!(scan.test, ScanTest::Pulls { .. }) => {
                let mut budget = SCAN_NEW_ENTRIES;
                self.scan_dir_holds(linter, dir, scan, group, &mut budget)
            }
            _ => false,
        }
    }

    /// The first read of `refs` that no longer holds, described (env
    /// `DXLINT_RELINT_WHY`).
    fn broken(&self, linter: &Linter, refs: &Refs) -> Option<String> {
        for &i in &refs.deps {
            if self.dep_holds(linter, i) { continue }
            let dep = &self.saved.deps[i as usize];
            return Some(match dep {
                Dep::Part(parts, read) => {
                    // A name as the file writes it, when one of its words hashes so.
                    let text = self.current_text(&parts.path);
                    let spelled = |name: crate::parts::Name| text.as_deref().and_then(|text| text
                        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).find(|word| crate::parts::name_hash(word) == name).map(str::to_owned))
                        .map_or_else(|| format!("Name({name})"), |word| format!("Name({word})"));
                    let failing: Vec<String> = read.iter()
                        .filter(|&one| !linter.holds(&Dep::Part(parts.clone(), Arc::new(crate::parts::PartReads::new([one])))))
                        .map(|one| match one {
                            crate::parts::Read::Statement(at) => parts.statements.get(at as usize)
                                .map_or_else(|| format!("statement {at}"), |part| format!("statement {at} at byte {} ({} members)", part.start, part.members.len())),
                            crate::parts::Read::Name(name) => spelled(name),
                            one => format!("{one:?}"),
                        }).take(4).collect();
                    let now = linter.parts_now(&parts.path, self.text_hash(&parts.path));
                    let named = |parts: Option<&crate::parts::FileParts>| parts.map_or("unparsed", |parts| if parts.failed { "failed" } else if parts.precise { "named" } else { "unnamed" });
                    let diff = now.as_deref().map_or_else(String::new, |now| format!("; {}", parts.diff(now).summary()));
                    format!("parts of {} ({}; was {}, now {}{diff})", parts.path.display(), failing.join(", "), named(Some(parts)), named(now.as_deref()))
                }
                Dep::Outside(path, bodies) => {
                    let why = match bodies.edit(self.current_text(path).as_ref()) {
                        None => "an edit outside the bodies it skipped",
                        Some(Some(_)) => "a body edit the parse did not confirm",
                        Some(None) => "unchanged",
                    };
                    format!("outside bodies of {} ({why}; it skipped {} bodies)", path.display(), bodies.len())
                }
                Dep::Indexed(read) => format!("index answer {} `{}`", read.index, read.key),
                dep => format!("{} of {}", dep_kind(dep), dep.path().display()),
            });
        }
        for &i in &refs.scans {
            if *self.scan_holds[i as usize].get().unwrap_or(&true) { continue }
            let scan = &self.saved.scans[i as usize];
            let group = self.scanned_group(scan.files);
            let file = group.deps.iter().copied()
                .filter(|&dep| !self.dep_holds(linter, dep))
                .find(|&dep| !self.scan_dep_holds(linter, scan, dep, &group))
                .map(|dep| &self.saved.deps[dep as usize]);
            let kind = match &scan.test {
                ScanTest::Global { name, .. } => format!("global {name}"),
                ScanTest::Ambient { .. } => "ambient".into(),
                ScanTest::Declares { name, .. } => format!("module declarations named {name}"),
                ScanTest::Augments { target, .. } => format!("augmentations of {}", target.display()),
                ScanTest::Pulls { .. } => "program pulls".into(),
            };
            return Some(format!("scan for {kind}: {}", file.map_or_else(|| "?".into(), |dep| format!("{} of {}", dep_kind(dep), dep.path().display()))));
        }
        refs.groups.iter().find_map(|&i| self.broken(linter, &self.saved.groups[i as usize]))
    }

    /// A scan's files group's deps, its nested listing groups' included.
    fn scanned(&self, files: u32) -> Vec<u32> {
        let (mut deps, mut seen, mut stack) = (Vec::new(), crate::fx_hash::FxHashSet::default(), vec![files]);
        while let Some(group) = stack.pop() {
            if !seen.insert(group) { continue }
            let refs = &self.saved.groups[group as usize];
            deps.extend_from_slice(&refs.deps);
            stack.extend_from_slice(&refs.groups);
        }
        deps
    }

    /// A changed file's text, read once however many scans test it.
    fn current_text(&self, path: &super::reads::DepPath) -> Option<Arc<str>> {
        if let Some(text) = self.current.read().expect("cache current texts").get(path) { return text.clone() }
        let text = super::reads::read_unrecorded(path).0;
        self.current.write().expect("cache current texts").insert(path.clone(), text.clone());
        text
    }

    fn dep_holds(&self, linter: &Linter, i: u32) -> bool {
        *self.dep_holds[i as usize].get_or_init(|| match &self.saved.deps[i as usize] {
            // As saved, while it parses as saved.
            dep if self.unchanged.as_ref().is_some_and(|unchanged| unchanged.vouches(dep)) => match dep {
                Dep::Text(path, _) | Dep::Outside(path, _) => self.reads_as_saved(linter, path, None),
                Dep::Part(parts, _) => self.reads_as_saved(linter, &parts.path, None),
                Dep::Module(..) => !self.moved.affects_modules() || self.dep_holds_checked(linter, dep),
                _ => true,
            },
            dep if self.unchanged.is_some() && std::env::var_os("DXLINT_QUICK_WHY").is_some() && {
                static TOLD: AtomicUsize = AtomicUsize::new(0);
                TOLD.fetch_add(1, Ordering::Relaxed) < 40
            } => {
                let path = match dep { Dep::Part(parts, _) => parts.path.to_path_buf(), Dep::Requested(request, _) => request.root.clone(), dep => dep.path().to_path_buf() };
                eprintln!("checked again: {} of {}", dep_kind(dep), path.display());
                self.dep_holds_checked(linter, dep)
            }
            dep => self.dep_holds_checked(linter, dep),
        })
    }

    fn dep_holds_checked(&self, linter: &Linter, dep: &Dep) -> bool {
        match dep {
            Dep::IsFile(path, found) => self.listed_file(path) == *found,
            // A text read that found nothing still finds nothing while no
            // file is there: its directory's listing answers that.
            Dep::Text(path, super::reads::MISSING) => !self.listed_file(path),
            Dep::Text(path, hash) => self.text_hash(path) == *hash && self.reads_as_saved(linter, path, None),
            // A part or the outside of an unchanged file holds; a changed one
            // needs a look.
            dep @ Dep::Part(parts, _) => self.text_hash(&parts.path) == parts.hash && self.reads_as_saved(linter, &parts.path, None) || linter.holds(dep),
            dep @ Dep::Outside(path, bodies) => self.text_hash(path) == bodies.hash && self.reads_as_saved(linter, path, None) || linter.holds(dep),
            Dep::Requested(request, hash) => super::reads::request_holds(request, *hash, &|path| self.path_kind(path)),
            Dep::Mentions(m) => self.text_hash(&m.path) == m.hash
                || self.current_text(&m.path).is_some_and(|t| t.contains(&*m.needle)) == m.found,
            dep => linter.holds(dep),
        }
    }

    /// Whether `path` reads as when saved: no moved layer or language
    /// matches it, and it parses as then ([`Cache::parses_as_saved`]).
    fn reads_as_saved(&self, linter: &Linter, path: &Path, text: Option<&str>) -> bool {
        self.moved.is_empty() || !self.moved.layer(&linter.relative(path)) && self.parses_as_saved(linter, path, text)
    }

    /// Whether `path` (with `text`, else its current one) parses as when
    /// saved: yes unless a parse item it matches changed since, and then
    /// when its parse has the saved shape. Asked once per file and run.
    fn parses_as_saved(&self, linter: &Linter, path: &Path, text: Option<&str>) -> bool {
        if self.moved.is_empty() { return true }
        let rel = linter.relative(path);
        if !self.moved.parse(&rel) { return true }
        if let Some(&same) = self.same_shape.read().expect("cache shapes").get(path) { return same }
        let saved = self.saved.entries.get(rel.to_string_lossy().replace('\\', "/").as_str()).map_or(0, |entry| entry.tree);
        let shape = |text: &str| linter.tree_shape(path, text) == saved;
        let same = saved != 0 && match text {
            Some(text) => shape(text),
            None => self.current_text(&super::reads::dep_path(path)).is_some_and(|text| shape(&text)),
        };
        self.same_shape.write().expect("cache shapes").insert(path.to_owned(), same);
        same
    }

    /// What is at `path`, probed once however many saved requests ask: every
    /// program lists the same library files.
    fn path_kind(&self, path: &Path) -> super::reads::PathKind {
        if let Some(&kind) = self.kinds.read().expect("cache kinds").get(path) { return kind }
        let kind = super::reads::path_kind(path);
        self.kinds.write().expect("cache kinds").insert(path.to_owned(), kind);
        kind
    }

    /// `path`'s content hash, read once however many saved reads ask.
    fn text_hash(&self, path: &super::reads::DepPath) -> u64 {
        if let Some(&seen) = self.texts.read().expect("cache texts").get(path) { return seen }
        let (_, hash) = super::reads::read_unrecorded(path);
        self.texts.write().expect("cache texts").insert(path.clone(), hash);
        hash
    }

    /// Whether `path` is a file, from its directory's listing (read once per
    /// run): saved probes are mostly module resolution candidates, many per
    /// directory, and one listing answers them all.
    fn listed_file(&self, path: &Path) -> bool {
        let Some(dir) = path.parent() else { return super::reads::is_file_unrecorded(path) };
        self.listing(dir).map_or_else(|| super::reads::is_file_unrecorded(path), |listing| super::reads::is_file_listed(path, &listing))
    }

    /// `dir`'s listing, read once per run ([`super::reads::list_known`]).
    fn listing(&self, dir: &Path) -> Option<Arc<super::reads::Listing>> {
        let key = dir.as_os_str();
        if let Some(listing) = self.listings.read().expect("cache listings").get(key) { return listing.clone() }
        let listing = super::reads::list_known(dir, &|parent| self.listing(parent)).map(Arc::new);
        self.listings.write().expect("cache listings").insert(key.to_os_string(), listing.clone());
        listing
    }

    /// Saved refs as reads, each group and scan built once.
    fn reads(&self, refs: &Refs) -> Reads {
        Reads {
            deps: refs.deps.iter().map(|&i| self.saved.deps[i as usize].clone()).collect(),
            groups: refs.groups.iter().map(|&i| self.group_reads(i)).collect(),
            scans: refs.scans.iter().map(|&i| self.scan_reads[i as usize].get_or_init(|| {
                let scan = &self.saved.scans[i as usize];
                let scan = Arc::new(Scan { files: self.group_reads(scan.files), test: scan.test.clone() });
                let mut tables = self.tables.lock().expect("cache tables");
                if tables.over { tables.scan_by_address.insert(Arc::as_ptr(&scan) as usize, (Arc::downgrade(&scan), i)); }
                scan
            }).clone()).collect(),
            ..Default::default()
        }
    }

    /// A saved group as reads; over the saved tables ([`Tables::over`]),
    /// interning it again gives its saved place.
    fn group_reads(&self, i: u32) -> Arc<Reads> {
        self.group_reads[i as usize].get_or_init(|| {
            let group = Arc::new(self.reads(&self.saved.groups[i as usize]));
            let mut tables = self.tables.lock().expect("cache tables");
            if tables.over { tables.by_address.insert(Arc::as_ptr(&group) as usize, (Arc::downgrade(&group), i)); }
            group
        }).clone()
    }

    /// Keeps `answers`, the module answers a run held at its end, for the
    /// next run; those it took from the saved ones stay as saved, and saved
    /// ones it never asked for go back as they were written, unless what
    /// they read changed ([`Cache::touched`]): those are checked, and gone
    /// when they no longer hold.
    pub(super) fn keep_answers(&self, linter: &Linter, answers: Vec<(super::program::ModuleKey, super::reads::Cached<Arc<[super::program::StableTarget]>>)>) {
        self.answers_kept.store(true, Ordering::Relaxed);
        let mut tables = self.tables.lock().expect("cache tables");
        let mut new = false;
        for (key, answer) in &answers {
            let Some(place) = linter.names.settings_place(key.settings) else { continue };
            new |= !tables.handed(&answer.reads);
            let refs = tables.answer_refs(&answer.reads);
            let Tables { writer, answer_bytes, .. } = &mut *tables;
            writer.into_section(answer_bytes, |w| w.answer(place, key.program, key.outside.as_deref(), &key.question, &answer.value, &refs));
            tables.answer_count += 1;
        }
        let unasked = self.saved.answers.iter().zip(&self.answers_asked).filter(|(_, asked)| !asked.load(Ordering::Relaxed)).map(|(saved, _)| saved);
        let mut touched = Touched::default();
        let mut dropped = false;
        for saved in unasked {
            // One numbering a since-edited text no longer has is never
            // asked again: its file's questions carry the new text.
            let renumbered = saved.layouts().any(|layout| !self.text_matches(&layout.path, layout.text));
            if renumbered || self.touched(&saved.refs, &mut touched) && !self.holds(linter, &saved.refs) {
                dropped = true;
                continue;
            }
            if tables.over {
                tables.answer_bytes.extend_from_slice(&self.saved.answer_bytes[saved.written.clone()]);
            } else {
                let refs = tables.saved_refs(&self.saved, &saved.refs);
                let Tables { writer, answer_bytes, .. } = &mut *tables;
                writer.into_section(answer_bytes, |w| w.answer(saved.place, saved.program, saved.outside.as_deref(), &saved.question, &saved.targets, &refs));
            }
            tables.answer_count += 1;
        }
        let asked = self.answers_asked.iter().filter(|asked| asked.load(Ordering::Relaxed)).count();
        // New answers, or saved ones gone, are worth a save.
        if new || dropped || asked != self.answers_handed.load(Ordering::Relaxed) { self.changed.store(true, Ordering::Relaxed) }
    }

    /// Whether `refs` read something a directory this run found changed
    /// could have changed ([`Unchanged::vouches`]); everything, without the
    /// last run's listings. Each group and scan is decided once.
    fn touched(&self, refs: &Refs, memo: &mut Touched) -> bool {
        let Some(unchanged) = &self.unchanged else { return true };
        if memo.groups.is_empty() {
            memo.groups = vec![None; self.saved.groups.len()];
            memo.scans = vec![None; self.saved.scans.len()];
        }
        refs.deps.iter().any(|&i| !unchanged.vouches(&self.saved.deps[i as usize]))
            || refs.scans.iter().any(|&i| match memo.scans[i as usize] {
                Some(touched) => touched,
                None => {
                    let files = self.saved.scans[i as usize].files;
                    let touched = self.touched(&Refs { groups: vec![files], ..Refs::default() }, memo);
                    memo.scans[i as usize] = Some(touched);
                    touched
                }
            })
            || refs.groups.iter().any(|&i| match memo.groups[i as usize] {
                Some(touched) => touched,
                None => {
                    let touched = self.touched(&self.saved.groups[i as usize], memo);
                    memo.groups[i as usize] = Some(touched);
                    touched
                }
            })
    }

    /// The saved input lists and catalogs whose reads still hold, as this
    /// run's ([`super::LintRun::answering_from`]): a run that changed no
    /// file's imports or ambient declarations walks and parses for neither.
    pub(super) fn saved_programs(&self, linter: &Linter) -> super::program::KeptPrograms {
        let mut kept = super::program::KeptPrograms::default();
        let (mut known, mut written) = (Vec::new(), Vec::new());
        for (saved, bytes) in &self.saved.programs {
            let Some(settings) = linter.names.settings_by_place(saved.place()) else { continue };
            if !self.holds(linter, saved.refs()) { continue }
            let reads = Arc::new(self.reads(saved.refs()));
            known.push((Arc::as_ptr(&reads) as usize, (Arc::downgrade(&reads), saved.refs().clone())));
            written.push((Arc::as_ptr(&reads) as usize, bytes.clone()));
            let settings = std::ptr::from_ref(settings) as usize;
            match saved {
                SavedProgram::Inputs { anchor, paths, .. } => {
                    let context = super::program::Context { anchor: anchor.clone(), settings };
                    kept.inputs.push((context, super::reads::Cached { value: paths.clone().map(Arc::new), reads }));
                }
                SavedProgram::Catalog { program, classes, declarations, texts, .. } => {
                    let key = super::program::CatalogKey { settings, program: *program, classes: *classes };
                    let catalog = super::program::Catalog::new(declarations.clone(), texts.iter().cloned().collect());
                    kept.catalogs.push((key, super::reads::Cached { value: Arc::new(catalog), reads }));
                }
            }
        }
        self.programs_handed.store(known.len(), Ordering::Relaxed);
        let mut tables = self.tables.lock().expect("cache tables");
        if tables.over {
            tables.known.extend(known);
            tables.programs_written.extend(written);
        }
        kept
    }

    /// Keeps the input lists and catalogs a run finished, for the next.
    pub(super) fn keep_programs(&self, linter: &Linter, kept: &super::program::KeptPrograms) {
        self.programs_kept.store(true, Ordering::Relaxed);
        let mut tables = self.tables.lock().expect("cache tables");
        let (mut handed, mut count) = (0, 0);
        // A handed one, unchanged, goes back as it was written.
        let mut as_written = |tables: &mut Tables, reads: &Arc<Reads>| {
            count += 1;
            if !tables.handed(reads) { return false }
            handed += 1;
            let Some(bytes) = tables.programs_written.get(&(Arc::as_ptr(reads) as usize)).cloned() else { return false };
            tables.program_bytes.extend_from_slice(&bytes);
            true
        };
        for (context, answer) in &kept.inputs {
            let Some(place) = linter.names.settings_place(context.settings) else { continue };
            if as_written(&mut tables, &answer.reads) { continue }
            let refs = tables.answer_refs(&answer.reads);
            let Tables { writer, program_bytes, .. } = &mut *tables;
            writer.into_section(program_bytes, |w| w.inputs(place, &context.anchor, answer.value.as_deref().map(Vec::as_slice), &refs));
        }
        for (key, answer) in &kept.catalogs {
            let (Some(place), Some((declarations, texts))) = (linter.names.settings_place(key.settings), answer.value.own()) else { continue };
            if as_written(&mut tables, &answer.reads) { continue }
            let refs = tables.answer_refs(&answer.reads);
            let Tables { writer, program_bytes, .. } = &mut *tables;
            writer.into_section(program_bytes, |w| w.catalog(place, key, declarations, texts, &refs));
        }
        tables.program_count += count as u64;
        if handed != count || handed != self.programs_handed.load(Ordering::Relaxed) { self.changed.store(true, Ordering::Relaxed) }
    }

    /// Remembers this run's result for `rel`, and the shape of its parse when
    /// a front item shapes it ([`Entry::tree`]).
    pub fn store(&self, linter: &Linter, rel: &str, text: &str, linted: &Linted, reads: Arc<Reads>) {
        let content = hash_bytes(text.as_bytes());
        let path = self.root.join(rel);
        let tree = if linter.front_state(&path) == 0 { 0 } else { linter.tree_shape(&path, text) };
        let diags = linted.found();
        let fresh = if self.compact {
            Fresh::Interned { content, tree, refs: self.tables.lock().expect("cache tables").result(&reads), diags }
        } else {
            Fresh::New { content, tree, reads, diags }
        };
        self.fresh.lock().expect("cache lock").insert(rel.to_string(), fresh);
        self.changed.store(true, Ordering::Relaxed);
    }

    /// Stores a partial-rule hit in compact mode by keeping `saved_refs` directly
    /// in `Tables` and interning only the newly run rules' `added` reads,
    /// avoiding reconstructing and re-interning the entire saved read graph.
    fn store_partly(&self, linter: &Linter, rel: &str, text: &str, linted: &Linted, saved_refs: &Refs, added: &Reads) {
        let content = hash_bytes(text.as_bytes());
        let path = self.root.join(rel);
        let tree = if linter.front_state(&path) == 0 { 0 } else { linter.tree_shape(&path, text) };
        let diags = linted.found();
        let refs = {
            let mut tables = self.tables.lock().expect("cache tables");
            let mut refs = tables.kept_refs(&self.saved, saved_refs);
            if !added.deps.is_empty() || !added.groups.is_empty() || !added.scans.is_empty() {
                let extra = tables.result(added);
                refs.deps.extend(extra.deps);
                refs.groups.extend(extra.groups);
                refs.scans.extend(extra.scans);
            }
            refs
        };
        self.fresh.lock().expect("cache lock").insert(rel.to_string(), Fresh::Interned { content, tree, refs, diags });
        self.changed.store(true, Ordering::Relaxed);
    }

    /// Stores a partial-rule hit for an unchanged file where no changed rule
    /// applies, without reading the file from disk or re-interning its reads.
    fn store_partly_unchanged(&self, rel: &str, content: u64, tree: u64, saved_refs: &Refs, linted: &Linted) {
        let diags = linted.found();
        let fresh = if self.compact {
            let refs = self.tables.lock().expect("cache tables").kept_refs(&self.saved, saved_refs);
            Fresh::Interned { content, tree, refs, diags }
        } else {
            Fresh::New { content, tree, reads: Arc::new(self.reads(saved_refs)), diags }
        };
        self.fresh.lock().expect("cache lock").insert(rel.to_string(), fresh);
        self.changed.store(true, Ordering::Relaxed);
    }

    /// Writes the cache: this run's results, plus (unless `prune`, for a
    /// run that saw every file) older results for files not seen this run,
    /// the newest any run saved for these rules: others write it meanwhile.
    /// Nothing is written when nothing changed, or when a newer dxlint
    /// wrote the file.
    pub fn save(self, prune: bool) -> io::Result<Save> {
        self.save_known(prune).map(|(save, _)| save)
    }

    /// [`Self::save`], with the hash of the file as this run left it when
    /// it is this run's results ([`Quick::save`]).
    pub fn save_known(self, prune: bool) -> io::Result<(Save, Option<u64>)> {
        let fresh = self.fresh.into_inner().unwrap_or_default();
        let pruned = prune && self.saved.entries.keys().any(|k| !fresh.contains_key(k));
        let new_summaries = self.saved.module_summaries.is_empty() && self.module_graphs.has_summaries();
        let live_graphs = self.module_graphs.export_graphs();
        let new_graphs = !live_graphs.is_empty() && self.saved.module_graphs.len() < live_graphs.len();
        let new_nav = self.nav_cache.has_fresh();
        if !self.changed.load(Ordering::Relaxed) && !pruned && !new_summaries && !new_graphs && !new_nav {
            return Ok((Save::Done, self.opened));
        }
        let on_disk = std::fs::read(&self.path).ok();
        let parts = on_disk.as_deref().and_then(sections);
        if let Some(newer) = Build::newer(parts.as_ref().map(|parts| parts.build)) {
            return Ok((Save::Outranked(newer), None));
        }
        let newer = if prune { None } else {
            on_disk.as_deref().filter(|bytes| Some(hash_bytes(bytes)) != self.opened)
                .and_then(|bytes| decode(bytes, self.key, &self.root))
        };
        let mut tables = self.tables.into_inner().unwrap_or_default();
        tables.writer.root = self.root.clone();
        let state_id = |states: &RuleStates, known: &mut Vec<RuleStates>| -> u32 {
            match known.iter().position(|seen| seen == states) {
                Some(at) => at as u32,
                None => { known.push(states.clone()); (known.len() - 1) as u32 }
            }
        };
        let mut known: Vec<RuleStates> = vec![self.rules_now.clone()];
        let mut entries: Vec<(&str, u64, u64, Refs, &[Diagnostic], u32)> = Vec::new();
        for (rel, f) in &fresh {
            entries.push(match f {
                Fresh::New { content, tree, reads, diags } => (rel, *content, *tree, tables.reads(reads), diags, 0),
                Fresh::Interned { content, tree, refs, diags } => (rel, *content, *tree, refs.clone(), diags, 0),
                Fresh::Kept => {
                    let e = &self.saved.entries[rel];
                    (rel, e.content, e.tree, tables.kept_refs(&self.saved, &e.refs), &e.diags, 0)
                }
            });
        }
        if !prune {
            tables.reading_another_save();
            for (rel, e) in self.saved.entries.iter().filter(|(k, _)| newer.is_none() && !fresh.contains_key(*k)) {
                let state = self.saved.rule_states.get(e.state as usize).map_or(0, |states| state_id(states, &mut known));
                entries.push((rel, e.content, e.tree, tables.kept_refs(&self.saved, &e.refs), &e.diags, state));
            }
            // Another run's save meanwhile: its tables are not these.
            for (rel, e) in newer.iter().flat_map(|newer| newer.entries.iter()).filter(|(k, _)| !fresh.contains_key(*k)) {
                let newer = newer.as_ref().expect("a newer save");
                let state = newer.rule_states.get(e.state as usize).map_or(0, |states| state_id(states, &mut known));
                entries.push((rel, e.content, e.tree, tables.saved_refs(newer, &e.refs), &e.diags, state));
            }
        }
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let only = self.filed_only.into_inner().unwrap_or_default();
        let index = self.keeping.as_ref()
            .map(|keeping| keeping.section(&self.root, entries.iter().map(|e| (e.0, e.1, e.4, fresh.contains_key(e.0))), &only))
            .unwrap_or_default();

        let mut nav_map: HashMap<(String, String), (u64, Refs, Vec<super::navigation::Definition>)> = HashMap::new();
        if !prune {
            for ((rel, name), entry) in &self.saved.nav_entries {
                if newer.is_none() {
                    let refs = tables.kept_refs(&self.saved, &entry.refs);
                    nav_map.insert((rel.clone(), name.clone()), (entry.content, refs, entry.defs.clone()));
                }
            }
            if let Some(newer) = &newer {
                for ((rel, name), entry) in &newer.nav_entries {
                    let refs = tables.saved_refs(newer, &entry.refs);
                    nav_map.insert((rel.clone(), name.clone()), (entry.content, refs, entry.defs.clone()));
                }
            }
        }
        for (rel, name, content, defs, reads) in self.nav_cache.export_fresh() {
            let refs = tables.answer_refs(&reads);
            nav_map.insert((rel, name), (content, refs, defs.to_vec()));
        }
        let mut nav_list: Vec<_> = nav_map.into_iter().collect();
        nav_list.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        // Carry forward saved answers/programs when this save didn't call keep_answers_in,
        // and intern all module graph refs BEFORE taking `tables.writer`.
        if !prune {
            if !self.answers_kept.load(Ordering::Relaxed) {
                let source = newer.as_ref().unwrap_or(&self.saved);
                for saved in &source.answers {
                    let refs = if newer.is_none() { tables.kept_refs(&self.saved, &saved.refs) } else { tables.saved_refs(source, &saved.refs) };
                    let Tables { writer, answer_bytes, .. } = &mut tables;
                    writer.into_section(answer_bytes, |w| w.answer(saved.place, saved.program, saved.outside.as_deref(), &saved.question, &saved.targets, &refs));
                    tables.answer_count += 1;
                }
            }
            if !self.programs_kept.load(Ordering::Relaxed) {
                let source = newer.as_ref().unwrap_or(&self.saved);
                for (saved, _) in &source.programs {
                    let refs = if newer.is_none() { tables.kept_refs(&self.saved, saved.refs()) } else { tables.saved_refs(source, saved.refs()) };
                    let Tables { writer, program_bytes, .. } = &mut tables;
                    match saved {
                        SavedProgram::Inputs { place, anchor, paths, .. } => {
                            writer.into_section(program_bytes, |w| w.inputs(*place, anchor, paths.as_deref(), &refs));
                        }
                        SavedProgram::Catalog { place, program, classes, declarations, texts, .. } => {
                            let key = super::program::CatalogKey { settings: 0, program: *program, classes: *classes };
                            let texts: crate::fx_hash::FxHashMap<_, _> = texts.iter().cloned().collect();
                            writer.into_section(program_bytes, |w| w.catalog(*place, &key, declarations, &texts, &refs));
                        }
                    }
                    tables.program_count += 1;
                }
            }
        }
        let mut graphs_map: HashMap<(super::reads::DepPath, u32), SavedModuleGraph> = HashMap::new();
        if !prune {
            let source = newer.as_ref().unwrap_or(&self.saved);
            for sg in &source.module_graphs {
                let listing = if newer.is_none() { tables.kept_refs(&self.saved, &sg.listing) } else { tables.saved_refs(source, &sg.listing) };
                let resolving = if newer.is_none() { tables.kept_refs(&self.saved, &sg.resolving) } else { tables.saved_refs(source, &sg.resolving) };
                graphs_map.insert((sg.root.clone(), sg.settings), SavedModuleGraph {
                    root: sg.root.clone(),
                    settings: sg.settings,
                    listing,
                    resolving,
                    paths: sg.paths.clone(),
                    hashes: sg.hashes.clone(),
                    specifier_targets: sg.specifier_targets.clone(),
                });
            }
        }
        for sg in live_graphs {
            let listing = tables.answer_refs(&sg.listing);
            let resolving = tables.answer_refs(&sg.resolving);
            graphs_map.insert((sg.root.clone(), sg.settings), SavedModuleGraph {
                root: sg.root,
                settings: sg.settings,
                listing,
                resolving,
                paths: sg.paths,
                hashes: sg.hashes,
                specifier_targets: sg.specifier_targets,
            });
        }
        let mut graphs_list: Vec<SavedModuleGraph> = graphs_map.into_values().collect();
        graphs_list.sort_unstable_by(|a, b| (&a.root, a.settings).cmp(&(&b.root, b.settings)));

        let mut w = std::mem::take(&mut tables.writer);
        w.var(known.len() as u64);
        for states in &known {
            w.var(states.len() as u64);
            for (rule, state) in states {
                w.str(rule);
                w.out.extend_from_slice(&state.to_le_bytes());
            }
        }
        w.var((tables.base_parts.len() + tables.parts.len()) as u64);
        w.out.extend_from_slice(&tables.part_prefix);
        for parts in &tables.parts {
            w.parts(parts);
        }
        w.var(u64::from(tables.dep_count));
        w.out.append(&mut tables.dep_bytes);
        // Groups name scans and scans name groups: both counts come first.
        w.var(u64::from(tables.scan_prefix_count) + tables.scans.len() as u64);
        w.var(u64::from(tables.group_count));
        w.out.append(&mut tables.group_bytes);
        w.out.extend_from_slice(&tables.scan_prefix);
        for s in &tables.scans {
            w.scan(s);
        }
        w.var(entries.len() as u64);
        for (rel, content, tree, refs, diags, state) in entries {
            w.str(rel);
            w.out.extend_from_slice(&content.to_le_bytes());
            w.var(tree);
            w.var(u64::from(state));
            w.refs(&refs);
            w.var(diags.len() as u64);
            for d in diags {
                w.diag(d);
            }
        }
        w.var(tables.answer_count);
        w.out.append(&mut tables.answer_bytes);
        w.var(tables.program_count);
        w.out.append(&mut tables.program_bytes);
        let mut summaries_map: crate::fx_hash::FxHashMap<super::reads::DepPath, super::module_graph::SavedSummary> = self.saved.module_summaries.into_iter()
            .map(|entry| (entry.0.clone(), entry)).collect();
        if let Some(newer) = newer {
            for entry in newer.module_summaries {
                summaries_map.insert(entry.0.clone(), entry);
            }
        }
        for entry in self.module_graphs.export_summaries() {
            summaries_map.insert(entry.0.clone(), entry);
        }
        let mut summaries: Vec<_> = summaries_map.into_values().collect();
        summaries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        w.var(summaries.len() as u64);
        for (path, hash, specifiers, links) in &summaries {
            w.module_summary(path, *hash, specifiers, links.as_deref());
        }
        w.var(nav_list.len() as u64);
        for ((rel, name), (content, refs, defs)) in &nav_list {
            w.str(rel);
            w.str(name);
            w.out.extend_from_slice(&content.to_le_bytes());
            w.refs(refs);
            w.nav_defs(defs);
        }
        w.var(graphs_list.len() as u64);
        for sg in &graphs_list {
            w.path(&sg.root);
            w.var(u64::from(sg.settings));
            w.refs(&sg.listing);
            w.refs(&sg.resolving);
            w.var(sg.paths.len() as u64);
            for (path, (&hash, targets)) in sg.paths.iter().zip(sg.hashes.iter().zip(&sg.specifier_targets)) {
                w.path(path);
                w.out.extend_from_slice(&hash.to_le_bytes());
                w.var(targets.len() as u64);
                for &target in targets {
                    w.var(target.map_or(0, |id| u64::from(id) + 1));
                }
            }
        }
        self.nav_cache.clear_fresh();
        // The newest mappings this build's mapper saved, and the compiled
        // config: this run's when it built one, else as kept.
        let own = parts.filter(|parts| parts.build.hash == Build::this().hash);
        let mapped = own.map(|parts| parts.mapped).unwrap_or_default();
        let kept = self.kept.as_deref().or(own.map(|parts| parts.kept)).unwrap_or_default();
        let mut header = Vec::new();
        let config = encode_config(&self.items.labelled(&self.root), &self.scoped);
        // The kept run vouches only for its own results ([`Quick::save`]),
        // as does a stamp ([`Stamp::at_close`]).
        w.header(&mut header, self.key, self.stamp.as_deref().unwrap_or_default(), &encode_runs(&self.commands.kept_runs()), mapped, &config, kept, &index);
        write_aside(&self.path, &header, &w.out)?;
        remove_build_files(&self.root);
        header.extend_from_slice(&w.out);
        Ok((Save::Done, Some(hash_bytes(&header))))
    }
}

impl super::program::KeptModules for Cache {
    fn module(&self, linter: &Linter, key: &super::program::ModuleKey) -> Option<super::reads::Cached<Arc<[super::program::StableTarget]>>> {
        let place = linter.names.settings_place(key.settings)?;
        let at = *self.saved.answer_index.get(&answer_key(place, key.program, key.outside.as_deref(), &key.question))? as usize;
        let saved = &self.saved.answers[at];
        if (saved.place, saved.program, &saved.outside, &saved.question) != (place, key.program, &key.outside, &key.question) { return None }
        let first = !self.answers_asked[at].swap(true, Ordering::Relaxed);
        if !self.holds(linter, &saved.refs) {
            if first && std::env::var_os("DXLINT_QUICK_WHY").is_some() {
                eprintln!("saved answer broke: {}", self.broken(linter, &saved.refs).unwrap_or_default());
            }
            return None;
        }
        if first { self.answers_handed.fetch_add(1, Ordering::Relaxed); }
        let reads = Arc::new(self.reads(&saved.refs));
        let mut tables = self.tables.lock().expect("cache tables");
        // Its saved refs stand only over the saved tables.
        if tables.over { tables.known.insert(Arc::as_ptr(&reads) as usize, (Arc::downgrade(&reads), saved.refs.clone())); }
        Some(super::reads::Cached { value: saved.targets.clone().into(), reads })
    }

    fn nav_defs(&self, linter: &Linter, rel: &str, name: &str, content: u64) -> Option<(Vec<super::navigation::Definition>, Arc<Reads>)> {
        let saved = self.saved.nav_entries.get(&(rel.to_owned(), name.to_owned()))?;
        if saved.content != content { return None }
        let rel_path = Path::new(rel);
        if self.moved.parse(rel_path) || self.moved.layer(rel_path) { return None }
        if !self.holds(linter, &saved.refs) { return None }
        let reads = Arc::new(self.reads(&saved.refs));
        let mut tables = self.tables.lock().expect("cache tables");
        if tables.over { tables.known.insert(Arc::as_ptr(&reads) as usize, (Arc::downgrade(&reads), saved.refs.clone())); }
        Some((saved.defs.clone(), reads))
    }
}

/// The last lint run of a config, kept for the next: every directory it
/// consulted as it listed then ([`super::reads::dir_listings`]) and the
/// single files it read outside them, under a key naming this dxlint and
/// what the run was asked; and, when nothing it printed varies, its output
/// and exit code to replay while every listing stays as it was. A file whose
/// length and modified time both stay put counts as unchanged, as for build
/// tools. Any other save of the results drops it.
pub struct Quick {
    pub key: u64,
    /// Each with whether files there were read ([`super::reads::touched_dirs`]),
    /// and its listing.
    pub dirs: Vec<(PathBuf, bool, Vec<super::reads::Listed>)>,
    pub paths: Vec<PathBuf>,
    pub paths_stamp: u64,
    /// Environment variables the run's commands read, each hashed
    /// ([`super::reads::env_hash`]).
    pub env: Vec<(String, u64)>,
    /// Whether the run linted the whole project, so every saved result is
    /// its own and its unchanged directories vouch for them ([`Unchanged`]).
    pub whole: bool,
    /// Exit code, stdout and stderr.
    pub output: Option<(u8, Vec<u8>, Vec<u8>)>,
}

impl Quick {
    /// A key for a run asked `asked`, by this dxlint.
    pub fn key(asked: &impl std::hash::Hash) -> u64 {
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&Build::this().hash, &mut hash);
        asked.hash(&mut hash);
        std::hash::Hasher::finish(&hash)
    }

    /// Each of `dirs` as it lists now, with the newest modified time there
    /// and what has it; `None` when one can't be read.
    pub fn listings_now(dirs: &[(PathBuf, bool)], times: bool) -> Option<(Vec<Vec<super::reads::Listed>>, (std::time::SystemTime, PathBuf))> {
        super::reads::dir_listings(dirs, FILE_NAME, times)
    }

    /// The directories as this run consulted them, for [`Quick::listings_now`].
    pub fn consulted(&self) -> Vec<(PathBuf, bool)> {
        self.dirs.iter().map(|(dir, read, _)| (dir.clone(), *read)).collect()
    }

    /// The run kept beside the config at `root`, reading only the front of
    /// the file; `None` when there is none from this dxlint.
    pub fn read(root: &Path) -> Option<Quick> {
        use std::io::Read;
        let mut file = std::fs::File::open(path(root)).ok()?;
        let mut head = [0u8; 28];
        file.read_exact(&mut head).ok()?;
        if &head[..4] != MAGIC || u64::from_le_bytes(head[4..12].try_into().ok()?) != Build::this().hash { return None }
        let len = usize::try_from(u64::from_le_bytes(head[20..28].try_into().ok()?)).ok()?;
        let mut bytes = vec![0u8; len];
        file.read_exact(&mut bytes).ok()?;
        Quick::decode(&bytes)
    }

    fn decode(bytes: &[u8]) -> Option<Quick> {
        let mut r = Reader::raw(bytes);
        let (key, paths_stamp, whole) = (r.u64()?, r.u64()?, r.u8()? != 0);
        let path = |r: &mut Reader<'_>| r.text().map(PathBuf::from);
        let entry = |r: &mut Reader<'_>| {
            let name = r.text()?;
            let kind = *LISTED_KINDS.get(r.u8()? as usize)?;
            Some(super::reads::Listed { name, kind, len: r.var()?, modified: r.var()? })
        };
        let dirs = (0..r.count()?).map(|_| {
            let (dir, read) = (path(&mut r)?, r.u8()? != 0);
            let entries = (0..r.count()?).map(|_| entry(&mut r)).collect::<Option<Vec<_>>>()?;
            Some((dir, read, entries))
        }).collect::<Option<Vec<_>>>()?;
        let paths = (0..r.count()?).map(|_| path(&mut r)).collect::<Option<Vec<_>>>()?;
        let env = (0..r.count()?).map(|_| {
            let name = r.text()?;
            Some((name, r.u64()?))
        }).collect::<Option<Vec<_>>>()?;
        let blob = |r: &mut Reader<'_>| { let len = usize::try_from(r.var()?).ok()?; r.take(len).map(<[u8]>::to_vec) };
        let output = match r.u8()? {
            0 => None,
            _ => Some((r.u8()?, blob(&mut r)?, blob(&mut r)?)),
        };
        Some(Quick { key, dirs, paths, paths_stamp, env, whole, output })
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&self.key.to_le_bytes());
        out.extend_from_slice(&self.paths_stamp.to_le_bytes());
        out.push(u8::from(self.whole));
        let path = |out: &mut Vec<u8>, path: &Path| write_text(out, &path.to_string_lossy());
        write_var(&mut out, self.dirs.len() as u64);
        for (dir, read, entries) in &self.dirs {
            path(&mut out, dir);
            out.push(u8::from(*read));
            write_var(&mut out, entries.len() as u64);
            for entry in entries {
                write_var(&mut out, entry.name.len() as u64);
                out.extend_from_slice(entry.name.as_bytes());
                out.push(LISTED_KINDS.iter().position(|kind| *kind == entry.kind).expect("listed kind") as u8);
                write_var(&mut out, entry.len);
                write_var(&mut out, entry.modified);
            }
        }
        write_var(&mut out, self.paths.len() as u64);
        for file in &self.paths { path(&mut out, file) }
        write_var(&mut out, self.env.len() as u64);
        for (name, hash) in &self.env {
            write_var(&mut out, name.len() as u64);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&hash.to_le_bytes());
        }
        match &self.output {
            None => out.push(0),
            Some((code, stdout, stderr)) => {
                out.extend_from_slice(&[1, *code]);
                for blob in [stdout, stderr] {
                    write_var(&mut out, blob.len() as u64);
                    out.extend_from_slice(blob);
                }
            }
        }
        out
    }

    /// Keeps this run in the cache file beside the config at `root`, while
    /// that file is the one its run left (`left`, [`Cache::save_known`]).
    pub fn save(&self, root: &Path, left: u64) -> io::Result<()> {
        let path = path(root);
        let Ok(bytes) = std::fs::read(&path) else { return Ok(()) };
        if hash_bytes(&bytes) != left { return Ok(()) }
        let Some(parts) = own_sections(&bytes) else { return Ok(()) };
        let encoded = self.encode();
        if encoded == parts.quick { return Ok(()) }
        let mut head = Vec::new();
        Writer::sections(&mut head, &encoded, parts.runs, parts.mapped, parts.config, parts.kept, parts.index);
        write_aside(&path, &head, parts.rest)
    }
}

/// A server's first look at a config's cache file, before any of its saves
/// ([`Stamp::note`]), so its last save can stamp the results the way a
/// whole lint run does ([`Stamp::at_close`]).
pub struct Stamp {
    /// Each directory a stamp then vouched, as it listed then, with whether
    /// files there were read; `None` when some saved result was not known
    /// to hold.
    listed: Option<crate::fx_hash::FxHashMap<PathBuf, (bool, Vec<super::reads::Listed>)>>,
}

fn stamps() -> &'static Mutex<crate::fx_hash::FxHashMap<PathBuf, Stamp>> {
    static STAMPS: std::sync::OnceLock<Mutex<crate::fx_hash::FxHashMap<PathBuf, Stamp>>> = std::sync::OnceLock::new();
    STAMPS.get_or_init(Default::default)
}

impl Stamp {
    /// Looks at `root`'s cache file the first time this process asks:
    /// every saved result holds when there is none, or when its stamp
    /// vouches for them all still.
    pub fn note(root: &Path) {
        let mut stamps = stamps().lock().expect("cache stamps");
        if stamps.contains_key(root) { return }
        let listed = if std::fs::metadata(path(root)).is_err() {
            Some(Default::default())
        } else {
            Quick::read(root).filter(|kept| kept.whole
                && kept.paths_stamp == super::reads::paths_stamp(&kept.paths)
                && kept.env.iter().all(|(name, hash)| super::reads::env_hash(name) == *hash)).and_then(|kept| {
                let consulted = kept.consulted();
                let (now, _) = Quick::listings_now(&consulted, false)?;
                let unchanged = Unchanged::between(&kept, &now);
                (unchanged.changed.is_empty() && unchanged.renamed.is_empty())
                    .then(|| consulted.into_iter().zip(now).map(|((dir, read), listing)| (dir, (read, listing))).collect())
            })
        };
        stamps.insert(root.to_path_buf(), Stamp { listed });
    }

    /// The stamp for `root`'s results as this process leaves them: every
    /// directory it consulted or the first stamp vouched, as listed before
    /// this process read there, else as listed now. `None` unless every
    /// saved result held at the start ([`Stamp::note`]), no file it lists
    /// changed since [`super::reads::started`], and no buffer overlaid a
    /// file there.
    pub fn at_close(root: &Path) -> Option<Vec<u8>> {
        let stamps = stamps().lock().expect("cache stamps");
        let listed = stamps.get(root)?.listed.as_ref()?;
        let mut consulted: crate::fx_hash::FxHashMap<PathBuf, bool> = super::reads::touched_dirs().into_iter().collect();
        for (dir, (read, _)) in listed { *consulted.entry(dir.clone()).or_default() |= *read }
        let overlaid = super::reads::ever_overlaid();
        if overlaid.iter().any(|path| path.parent().is_some_and(|dir| consulted.contains_key(dir))) { return None }
        let mut consulted: Vec<(PathBuf, bool)> = consulted.into_iter().collect();
        consulted.sort_unstable();
        // A listing without lengths and times can't stand for a directory read.
        let before = |(dir, read): &(PathBuf, bool)| listed.get(dir).is_some_and(|(was, _)| *was || !read);
        let fresh: Vec<(PathBuf, bool)> = consulted.iter().filter(|dir| !before(dir)).cloned().collect();
        let (now, (newest, _)) = Quick::listings_now(&fresh, true)?;
        if newest >= super::reads::started() { return None }
        let mut now: crate::fx_hash::FxHashMap<PathBuf, Vec<super::reads::Listed>> = fresh.into_iter().map(|(dir, _)| dir).zip(now).collect();
        let dirs = consulted.into_iter().filter_map(|(dir, read)| match now.remove(&dir) {
            Some(listing) => Some((dir, read, listing)),
            None => listed.get(&dir).map(|(was, listing)| (dir, *was, listing.clone())),
        }).collect();
        let paths_stamp = super::reads::paths_stamp(&[]);
        Some(Quick { key: 0, dirs, paths: Vec::new(), paths_stamp, env: super::reads::env_reads(), whole: true, output: None }.encode())
    }
}

const LISTED_KINDS: [super::reads::ListedKind; 4] = [super::reads::ListedKind::File, super::reads::ListedKind::Directory, super::reads::ListedKind::Link, super::reads::ListedKind::Unlistable];

/// What changed since the last whole run of a config ([`Quick`]), by
/// directory: a saved read whose entry, listing or walk is as it was holds
/// without being looked at.
pub struct Unchanged {
    dirs: crate::fx_hash::FxHashMap<std::ffi::OsString, DirChange>,
    /// Directories whose entries' names or kinds changed, and those where
    /// anything did.
    renamed: Vec<PathBuf>,
    changed: Vec<PathBuf>,
    /// Directories where a non-`.dx` file changed (edits to `.dx` alone do not
    /// alter source files on disk; `.dx` changes are tracked by `Moved`).
    non_config_changed: bool,
    /// Directories whose ignore files changed: walks below them may find
    /// other files.
    reignored: Vec<PathBuf>,
    /// An external ignore file or config above the project changed: file
    /// contents and plain listings stay vouched, while walks (`Requested`,
    /// `Discovered`) are checked again.
    ignores_changed: bool,
    /// Active unsaved editor buffers exist: directory listings and walks
    /// cannot be vouched blindly, and file deps check `reads::overlaid`.
    has_buffers: bool,
}

struct DirChange {
    /// Files there were read: a file's entry tells its length and time.
    read: bool,
    /// No entry added, removed or of another kind.
    names_same: bool,
    /// Entries that differ, lowercased: a path may name one in another case.
    entries: crate::fx_hash::FxHashSet<String>,
}

impl Unchanged {
    /// From the kept run's directories and their listings now.
    pub fn between(kept: &Quick, now: &[Vec<super::reads::Listed>]) -> Unchanged {
        let (mut dirs, mut renamed, mut changed, mut reignored) = (crate::fx_hash::FxHashMap::default(), Vec::new(), Vec::new(), Vec::new());
        let mut non_config_changed = false;
        let config_lower = crate::config::CONFIG_NAME.to_lowercase();
        for ((dir, read, then), now) in kept.dirs.iter().zip(now) {
            let mut entries = crate::fx_hash::FxHashSet::default();
            let mut names_same = then.len() == now.len();
            let (mut a, mut b) = (then.iter().peekable(), now.iter().peekable());
            loop {
                match (a.peek(), b.peek()) {
                    (None, None) => break,
                    (Some(x), Some(y)) if x.name == y.name => {
                        if x.kind != y.kind { names_same = false }
                        if x != y { entries.insert(x.name.to_lowercase()); }
                        a.next(); b.next();
                    }
                    (Some(x), Some(y)) if x.name < y.name => { names_same = false; entries.insert(x.name.to_lowercase()); a.next(); }
                    (Some(x), None) => { names_same = false; entries.insert(x.name.to_lowercase()); a.next(); }
                    (_, Some(y)) => { names_same = false; entries.insert(y.name.to_lowercase()); b.next(); }
                }
            }
            // An edited ignore file changes what a walk below finds.
            if entries.contains(".gitignore") || entries.contains(".ignore") {
                names_same = false;
                reignored.push(dir.clone());
            }
            if !names_same { renamed.push(dir.clone()) }
            if !entries.is_empty() {
                changed.push(dir.clone());
                if entries.iter().any(|name| name != &config_lower) {
                    non_config_changed = true;
                }
            }
            dirs.insert(crate::config::source::normalize_path(dir).into_os_string(), DirChange { read: *read, names_same, entries });
        }
        Unchanged { dirs, renamed, changed, non_config_changed, reignored, ignores_changed: false, has_buffers: false }
    }

    pub fn with_ignores_changed(mut self) -> Self {
        self.ignores_changed = true;
        self
    }

    pub fn with_buffers(mut self, has_buffers: bool) -> Self {
        self.has_buffers = has_buffers;
        self
    }

    fn dir(&self, dir: &Path) -> Option<&DirChange> {
        let key = dir.as_os_str();
        if let Some(found) = self.dirs.get(key) { return Some(found) }
        let bytes = key.as_encoded_bytes();
        if bytes.last().is_some_and(|&b| b == b'\\' || b == b'/') || (cfg!(windows) && bytes.contains(&b'/')) {
            return self.dirs.get(crate::config::source::normalize_path(dir).as_os_str());
        }
        None
    }

    /// Whether `path`'s entry in its directory is as it was; with `content`,
    /// its length and time too.
    fn entry(&self, path: &Path, content: bool) -> bool {
        if let Some(text) = path.to_str() {
            if let Some((dir, name)) = text.rsplit_once(['\\', '/']) {
                if !name.is_empty() && !dir.is_empty() {
                    if let Some(change) = self.dirs.get(std::ffi::OsStr::new(dir)) {
                        return (change.read || !content)
                            && (change.entries.is_empty() || !change.entries.contains(&name.to_lowercase()));
                    }
                }
            }
        }
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return false };
        self.dir(dir).is_some_and(|change| (change.read || !content)
            && (change.entries.is_empty() || !change.entries.contains(&name.to_string_lossy().to_lowercase())))
    }

    /// No directory consulted at or below `root` changed (`names`: in its
    /// entries' names and kinds), nor an ignore file above it.
    fn tree(&self, root: &Path, names: bool) -> bool {
        self.dir(root).is_some()
            && !(if names { &self.renamed } else { &self.changed }).iter().any(|dir| dir.starts_with(root))
            && !self.reignored.iter().any(|dir| root.starts_with(dir))
    }

    /// Whether `dep` holds because nothing it looked at changed.
    fn vouches(&self, dep: &Dep) -> bool {
        let unoverlaid = |path: &Path| !self.has_buffers || super::reads::overlaid(path).is_none();
        match dep {
            // Nothing there then: nothing there while the entry stays away.
            Dep::Text(path, super::reads::MISSING) => unoverlaid(path) && self.entry(path, false),
            Dep::Text(path, _) | Dep::Outside(path, _) => unoverlaid(path) && self.entry(path, true),
            Dep::Part(parts, _) => unoverlaid(&parts.path) && self.entry(&parts.path, true),
            Dep::Mentions(m) => unoverlaid(&m.path) && self.entry(&m.path, true),
            Dep::IsFile(path, _) | Dep::IsDir(path, _) | Dep::Link(path, _) => unoverlaid(path) && self.entry(path, false),
            Dep::List(dir, _) => !self.has_buffers && self.dir(dir).is_some_and(|change| change.names_same),
            // A walk sees names; a discovery reads what it finds.
            Dep::Requested(request, _) => !self.has_buffers && !self.ignores_changed && self.tree(&request.root, true),
            Dep::Discovered(found) => !self.has_buffers && !self.ignores_changed && self.tree(&found.dir, false),
            // A module answer depends on the program's files and configs;
            // hold when nothing consulted by the last whole-project run moved
            // (edits to `.dx` alone are checked separately via `Moved`).
            Dep::Module(ask, _) => !self.has_buffers && !self.non_config_changed && self.renamed.is_empty() && self.reignored.is_empty() && self.dir(&ask.root).is_some(),
            // The run's index answers it (`Linter::holds`): a hash compare.
            // No listing shows a variable: read it again.
            Dep::Indexed(..) | Dep::Env(..) => false,
        }
    }
}

/// Written aside and renamed over, so a reader never sees half a file.
fn write_aside(path: &Path, head: &[u8], body: &[u8]) -> io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() { std::fs::create_dir_all(dir)? }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let written = std::fs::File::create(&tmp).and_then(|mut file| { file.write_all(head)?; file.write_all(body) });
    written.and_then(|()| std::fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// A cache file's parts: the build that wrote it, the kept unchanged run
/// ([`Quick`], first so it reads without the rest), command runs, mappings,
/// what the key counts ([`encode_config`]) and the compiled config kept
/// ([`super::kept_build`]), which outlive its key, what `index` rules filed
/// ([`super::kept_index`]), then lint's key and results.
#[derive(Clone, Copy)]
struct Sections<'a> {
    build: Build,
    quick: &'a [u8],
    runs: &'a [u8],
    mapped: &'a [u8],
    config: &'a [u8],
    kept: &'a [u8],
    index: &'a [u8],
    rest: &'a [u8],
}

fn sections(bytes: &[u8]) -> Option<Sections<'_>> {
    let mut r = Reader::raw(bytes);
    if r.take(4)? != MAGIC { return None }
    let build = Build { hash: r.u64()?, made: r.u64()? };
    let mut section = || { let len = usize::try_from(r.u64()?).ok()?; r.take(len) };
    let (quick, runs, mapped, config, kept, index) = (section()?, section()?, section()?, section()?, section()?, section()?);
    Some(Sections { build, quick, runs, mapped, config, kept, index, rest: &bytes[r.at..] })
}

/// Takes back the command runs kept beside `linter`'s config, without the
/// rest of the cache (what [`Cache::open`] does with them too).
pub fn restore_runs(linter: &super::Linter) {
    if let Some(runs) = std::fs::read(path(&linter.root)).ok().as_deref().and_then(decode_runs) { linter.commands.restore(runs) }
}

/// What a search keeps beside the config at `root`: `commands`' finished
/// runs and, when given, a new `index` section ([`super::kept_index::Keeping`])
/// and compiled config ([`super::kept_build`]); every other section as the
/// file has it. Nothing is written when a newer dxlint wrote the file.
pub fn save_search(root: &Path, commands: &super::commands::Commands, index: Option<&[u8]>, kept: Option<&[u8]>) -> io::Result<Save> {
    let path = path(root);
    let bytes = std::fs::read(&path).ok();
    let parts = bytes.as_deref().and_then(sections);
    if let Some(newer) = Build::newer(parts.as_ref().map(|parts| parts.build)) { return Ok(Save::Outranked(newer)) }
    let runs = encode_runs(&commands.kept_runs());
    let index = index.or(parts.as_ref().map(|parts| parts.index)).unwrap_or_default();
    let mut head = Vec::new();
    match parts.as_ref().filter(|parts| parts.build.hash == Build::this().hash) {
        Some(own) => {
            Writer::sections(&mut head, own.quick, &runs, own.mapped, own.config, kept.unwrap_or(own.kept), index);
            write_aside(&path, &head, own.rest)?;
        }
        // Another build's lint results never pass as this one's; mappings and
        // the index outlive builds.
        None => {
            let mapped = parts.as_ref().map_or(&[][..], |parts| parts.mapped);
            Writer::sections(&mut head, &[], &runs, mapped, &[], kept.unwrap_or_default(), index);
            write_aside(&path, &head, &[0u8; 8])?;
        }
    }
    Ok(Save::Done)
}

/// What `index` rules filed, kept beside the config at `root` by any build
/// ([`super::kept_index`], whose key says whom it answers): read without
/// the rest of the file.
pub fn index_section(root: &Path) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path(root)).ok()?;
    let mut head = [0u8; 20];
    file.read_exact(&mut head).ok()?;
    if head[..4] != *MAGIC { return None }
    let mut len = [0u8; 8];
    // Past the quick run, command runs, mappings, config items and kept build.
    for _ in 0..5 {
        file.read_exact(&mut len).ok()?;
        file.seek(SeekFrom::Current(i64::try_from(u64::from_le_bytes(len)).ok()?)).ok()?;
    }
    file.read_exact(&mut len).ok()?;
    let mut index = vec![0; usize::try_from(u64::from_le_bytes(len)).ok()?];
    file.read_exact(&mut index).ok()?;
    (!index.is_empty()).then_some(index)
}

/// The compiled config kept beside the config at `root`, when this build
/// kept it ([`super::kept_build`]): read without the rest of the file.
pub fn kept_build(root: &Path) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path(root)).ok()?;
    let mut head = [0u8; 20];
    file.read_exact(&mut head).ok()?;
    let this = Build::this();
    let written = (u64::from_le_bytes(head[4..12].try_into().ok()?), u64::from_le_bytes(head[12..20].try_into().ok()?));
    if head[..4] != *MAGIC || written.0 != this.hash { return None }
    let mut len = [0u8; 8];
    // Past the quick run, command runs, mappings and config items.
    for _ in 0..4 {
        file.read_exact(&mut len).ok()?;
        file.seek(SeekFrom::Current(i64::try_from(u64::from_le_bytes(len)).ok()?)).ok()?;
    }
    file.read_exact(&mut len).ok()?;
    let mut kept = vec![0; usize::try_from(u64::from_le_bytes(len)).ok()?];
    file.read_exact(&mut kept).ok()?;
    (!kept.is_empty()).then_some(kept)
}

/// A mapper's config as it last built without errors, kept beside its
/// mappings: a later mapper whose config sources all read as then answers
/// from the cache, and builds (or restores `kept`) only on a miss.
#[derive(serde::Serialize, serde::Deserialize)]
struct MapConfig {
    /// The dxlint build that kept it: another may build it differently.
    build: u64,
    entry: PathBuf,
    between: Vec<PathBuf>,
    identity: u64,
    sources: super::kept_build::Sources,
    keys: Arc<MapKeys>,
    /// The build itself ([`super::kept_build::plain`]).
    kept: Option<Vec<u8>>,
}

/// A [`MappedCache`] opened from a kept [`MapConfig`] whose sources all read
/// as then: watched (armed before they were checked) and stamped.
pub struct FastMapped {
    pub identity: u64,
    pub sources: Vec<(PathBuf, super::reads::Stamp)>,
    pub watch: dx_core::watch::Watch,
    /// The kept build, for [`super::kept_build::from_bytes`].
    pub kept: Option<Vec<u8>>,
    pub cache: MappedCache,
}

/// A protocol method found to answer from one `map_file` of two of its
/// params: `(protocol key, method, path param, text param)`.
pub type ProtocolShape = (u64, String, String, String);

/// `dxlint map`'s results kept in `.dxcache`: per file, the text it mapped,
/// its mapping, and what else it was made from ([`MapKeys`]). Unlike lint's
/// results they outlive dxlint builds that leave the mapping engine as it was.
pub struct MappedCache {
    path: PathBuf,
    root: PathBuf,
    key: u64,
    keys: Arc<MapKeys>,
    config: Option<MapConfig>,
    protocol_shapes: Vec<ProtocolShape>,
    saved: HashMap<String, MappedEntry>,
    fresh: HashMap<String, MappedEntry>,
    dirty: bool,
}

struct MappedEntry {
    content: u64,
    /// The config items its parse could depend on ([`MapKeys::parse`]).
    parse: u64,
    /// The transforms that met a node of the file, with their states then.
    met: Vec<(String, u64)>,
    /// The other transforms' names and targets then.
    rest: u64,
    /// The helpers its run evaluated, by name, and their state then
    /// ([`MapKeys::evaluated`]).
    evaluated: Vec<u64>,
    helpers: u64,
    mapped: Mapped,
    /// Cached serialized JSON response of a pure protocol method over this
    /// mapping, keyed by `(protocol_key, method, extra_params)`.
    protocol: Option<(u64, Vec<u8>)>,
    /// Cached verdict of whether `parse`/`met`/`rest`/`helpers` still match
    /// [`MappedCache::keys`].
    valid: std::cell::Cell<Option<bool>>,
}

struct DecodedMapped {
    config: Option<MapConfig>,
    protocol_shapes: Vec<ProtocolShape>,
    entries: HashMap<String, MappedEntry>,
}

impl MappedCache {
    /// The saved mappings beside `root` without reading the config, when
    /// this build kept it for `(entry, between)` and its sources all read
    /// as then.
    pub fn open_fast(root: &Path, entry: &Path, between: &[PathBuf]) -> Option<FastMapped> {
        let path = path(root);
        let key = mapped_key();
        let bytes = std::fs::read(&path).ok()?;
        let decoded = decode_mapped(sections(&bytes)?.mapped, key)?;
        let config = decoded.config?;
        if config.build != Build::this().hash || config.entry != entry || config.between != between { return None }
        let watch = dx_core::watch::Watch::new(config.sources.paths().filter_map(Path::parent), false, dx_core::watch::Changes::Writes);
        config.sources.check(&crate::config::source::Disk)?;
        let sources = config.sources.paths().map(|source| (source.to_path_buf(), super::reads::stamp_unrecorded(source))).collect();
        let cache = MappedCache {
            path,
            root: root.to_path_buf(),
            key,
            keys: config.keys,
            config: None,
            protocol_shapes: decoded.protocol_shapes,
            saved: decoded.entries,
            fresh: HashMap::new(),
            dirty: false,
        };
        Some(FastMapped { identity: config.identity, sources, watch, kept: config.kept, cache })
    }

    /// The mappings saved beside the config at `root`, held to `keys`.
    pub fn open(root: &Path, keys: Arc<MapKeys>) -> MappedCache {
        let path = path(root);
        let key = mapped_key();
        let decoded = std::fs::read(&path).ok().and_then(|bytes| decode_mapped(sections(&bytes)?.mapped, key));
        let (saved, protocol_shapes) = match decoded {
            Some(decoded) => (decoded.entries, decoded.protocol_shapes),
            None => (HashMap::new(), Vec::new()),
        };
        MappedCache { path, root: root.to_path_buf(), key, keys, config: None, protocol_shapes, saved, fresh: HashMap::new(), dirty: false }
    }

    /// Keeps `linter`, the config at `entry` built without errors, for a
    /// later mapper's [`Self::open_fast`].
    pub fn keep_build(&mut self, entry: PathBuf, between: Vec<PathBuf>, linter: &Linter) {
        let kept = super::kept_build::plain(entry.clone()).encode(linter, &crate::config::source::Disk);
        self.config = Some(MapConfig {
            build: Build::this().hash,
            entry,
            between,
            identity: linter.identity,
            sources: super::kept_build::Sources::of(&linter.sources),
            keys: self.keys.clone(),
            kept,
        });
        self.dirty = true;
    }

    pub fn protocol_shapes(&self) -> &[ProtocolShape] {
        &self.protocol_shapes
    }

    pub fn record_protocol_shape(&mut self, protocol_key: u64, method: String, path_field: String, text_field: String) {
        if !self.protocol_shapes.iter().any(|(k, m, _, _)| *k == protocol_key && m == &method) {
            self.protocol_shapes.push((protocol_key, method, path_field, text_field));
            self.dirty = true;
        }
    }

    fn entry_valid(&self, rel: &str, entry: &MappedEntry) -> bool {
        if let Some(ok) = entry.valid.get() { return ok }
        let ok = entry.parse == self.keys.parse(Path::new(rel))
            && entry.met.iter().all(|(name, state)| self.keys.transform(name).is_some_and(|now| now.state == *state))
            && entry.rest == self.keys.rest(&entry.met)
            && entry.helpers == self.keys.evaluated(&entry.evaluated);
        entry.valid.set(Some(ok));
        ok
    }

    /// The saved mapping of `rel`, if `text` is what it mapped and nothing
    /// that could shape it changed. With the same text and parse items the
    /// file's tree is the same, so a transform that met none of its nodes
    /// stays out of it until its targets change.
    pub fn get_ref(&self, rel: &str, text: &str) -> Option<&Mapped> {
        let entry = self.fresh.get(rel).or_else(|| self.saved.get(rel))?;
        if entry.content != hash_bytes(text.as_bytes()) { return None }
        self.entry_valid(rel, entry).then_some(&entry.mapped)
    }

    /// Owned version of [`Self::get_ref`].
    pub fn get(&self, rel: &str, text: &str) -> Option<Mapped> {
        self.get_ref(rel, text).cloned()
    }

    /// The cached serialized protocol response for `rel` and `text` under
    /// `req_key`, when the underlying mapping still holds.
    pub fn get_protocol(&self, rel: &str, text: &str, req_key: u64) -> Option<&[u8]> {
        let entry = self.fresh.get(rel).or_else(|| self.saved.get(rel))?;
        if entry.content != hash_bytes(text.as_bytes()) { return None }
        let (key, bytes) = entry.protocol.as_ref()?;
        if *key != req_key { return None }
        self.entry_valid(rel, entry).then_some(bytes.as_slice())
    }

    /// Attaches a pure protocol response to the entry for `rel` when its text
    /// matches.
    pub fn store_protocol(&mut self, rel: &str, text: &str, req_key: u64, json: Vec<u8>) {
        let content = hash_bytes(text.as_bytes());
        if let Some(entry) = self.fresh.get_mut(rel).filter(|e| e.content == content) {
            entry.protocol = Some((req_key, json));
            self.dirty = true;
            return;
        }
        if let Some(mut entry) = self.saved.remove(rel) {
            if entry.content == content {
                entry.protocol = Some((req_key, json));
                self.fresh.insert(rel.to_owned(), entry);
                self.dirty = true;
            } else {
                self.saved.insert(rel.to_owned(), entry);
            }
        }
    }

    /// Keeps `mapped`, made from `text` by the transforms named in `met`,
    /// whose run evaluated the helpers named `evaluated`.
    pub fn store(&mut self, rel: &str, text: &str, mapped: &Mapped, met: &[String], evaluated: &[u64]) {
        let met: Vec<(String, u64)> = met.iter().filter_map(|name| Some((name.clone(), self.keys.transform(name)?.state))).collect();
        let rest = self.keys.rest(&met);
        let parse = self.keys.parse(Path::new(rel));
        let helpers = self.keys.evaluated(evaluated);
        self.fresh.insert(rel.to_owned(), MappedEntry {
            content: hash_bytes(text.as_bytes()),
            parse,
            met,
            rest,
            evaluated: evaluated.to_vec(),
            helpers,
            mapped: mapped.clone(),
            protocol: None,
            valid: std::cell::Cell::new(Some(true)),
        });
        self.dirty = true;
    }

    /// Writes this run's mappings over the newest saved ones, dropping files
    /// that are gone; lint's section stays as the file has it. Nothing is
    /// written when a newer dxlint wrote the file.
    pub fn save(self) -> io::Result<Save> {
        if !self.dirty { return Ok(Save::Done) }
        let bytes = std::fs::read(&self.path).ok();
        let parts = bytes.as_deref().and_then(sections);
        if let Some(newer) = Build::newer(parts.as_ref().map(|parts| parts.build)) { return Ok(Save::Outranked(newer)) }
        let own = parts.as_ref().filter(|parts| parts.build.hash == Build::this().hash);
        let decoded = parts.as_ref().and_then(|parts| decode_mapped(parts.mapped, self.key));
        let (mut entries, disk_config, mut shapes) = match decoded {
            Some(decoded) => (decoded.entries, decoded.config, decoded.protocol_shapes),
            None => (HashMap::new(), None, Vec::new()),
        };
        for shape in self.protocol_shapes {
            if !shapes.iter().any(|(k, m, _, _)| *k == shape.0 && m == &shape.1) {
                shapes.push(shape);
            }
        }
        let config = self.config.or(disk_config);
        entries.extend(self.fresh);
        entries.retain(|rel, _| super::reads::is_file_unrecorded(&self.root.join(rel)));
        let mapped = encode_mapped(self.key, config.as_ref(), &shapes, &entries);
        // Another build's lint results never pass as this one's; command
        // outputs outlive builds.
        let runs = parts.as_ref().map_or_else(|| encode_runs(&[]), |parts| parts.runs.to_vec());
        let (quick, config, kept, rest) = match own {
            Some(parts) => (parts.quick, parts.config, parts.kept, parts.rest),
            // No lint results: a key no run has.
            None => (&[][..], &[][..], &[][..], &[0u8; 8][..]),
        };
        // What `index` rules filed outlives builds, as mappings do.
        let index = parts.as_ref().map_or(&[][..], |parts| parts.index);
        let mut head = Vec::new();
        Writer::sections(&mut head, quick, &runs, &mapped, config, kept, index);
        write_aside(&self.path, &head, rest)?;
        Ok(Save::Done)
    }
}

fn encode_mapped(key: u64, config: Option<&MapConfig>, shapes: &[ProtocolShape], entries: &HashMap<String, MappedEntry>) -> Vec<u8> {
    use write_text as text;
    let mut out = key.to_le_bytes().to_vec();
    match config.and_then(|c| bincode::serialize(c).ok()) {
        Some(bytes) => {
            write_var(&mut out, bytes.len() as u64);
            out.extend_from_slice(&bytes);
        }
        None => write_var(&mut out, 0),
    }
    write_var(&mut out, shapes.len() as u64);
    for (pk, method, path_field, text_field) in shapes {
        out.extend_from_slice(&pk.to_le_bytes());
        text(&mut out, method);
        text(&mut out, path_field);
        text(&mut out, text_field);
    }
    write_var(&mut out, entries.len() as u64);
    for (rel, MappedEntry { content, parse, met, rest, evaluated, helpers, mapped, protocol, .. }) in entries {
        text(&mut out, rel);
        out.extend_from_slice(&content.to_le_bytes());
        out.extend_from_slice(&parse.to_le_bytes());
        write_var(&mut out, met.len() as u64);
        for (name, state) in met {
            text(&mut out, name);
            out.extend_from_slice(&state.to_le_bytes());
        }
        out.extend_from_slice(&rest.to_le_bytes());
        write_var(&mut out, evaluated.len() as u64);
        for name in evaluated { out.extend_from_slice(&name.to_le_bytes()) }
        out.extend_from_slice(&helpers.to_le_bytes());
        text(&mut out, &mapped.text);
        write_var(&mut out, mapped.pieces.len() as u64);
        for piece in &mapped.pieces {
            for at in [piece.output.start, piece.output.end, piece.source.start, piece.source.end] { write_var(&mut out, at as u64) }
            out.push(PIECE_KINDS.iter().position(|kind| *kind == piece.kind).expect("piece kind") as u8);
        }
        write_var(&mut out, mapped.problems.len() as u64);
        for problem in &mapped.problems {
            text(&mut out, &problem.message);
            write_var(&mut out, problem.start as u64);
            write_var(&mut out, problem.end as u64);
        }
        match protocol {
            Some((req_key, bytes)) => {
                out.push(1);
                out.extend_from_slice(&req_key.to_le_bytes());
                write_var(&mut out, bytes.len() as u64);
                out.extend_from_slice(bytes);
            }
            None => out.push(0),
        }
    }
    out
}

const PIECE_KINDS: [PieceKind; 4] = [PieceKind::Kept, PieceKind::Copy, PieceKind::Mirror, PieceKind::Renamed];

fn decode_mapped(bytes: &[u8], key: u64) -> Option<DecodedMapped> {
    let mut r = Reader::raw(bytes);
    if r.u64()? != key { return None }
    let config_len = usize::try_from(r.var()?).ok()?;
    let config = if config_len > 0 {
        bincode::deserialize(r.take(config_len)?).ok()
    } else {
        None
    };
    let protocol_shapes = (0..r.var()?).map(|_| Some((r.u64()?, r.text()?, r.text()?, r.text()?))).collect::<Option<Vec<_>>>()?;
    let at = |r: &mut Reader<'_>| usize::try_from(r.var()?).ok();
    let entries = (0..r.var()?).map(|_| {
        let rel = r.text()?;
        let content = r.u64()?;
        let parse = r.u64()?;
        let met = (0..r.var()?).map(|_| Some((r.text()?, r.u64()?))).collect::<Option<Vec<_>>>()?;
        let rest = r.u64()?;
        let evaluated = (0..r.var()?).map(|_| r.u64()).collect::<Option<Vec<_>>>()?;
        let helpers = r.u64()?;
        let mapped_text = r.text()?;
        let pieces = (0..r.var()?).map(|_| Some(Piece {
            output: at(&mut r)?..at(&mut r)?,
            source: at(&mut r)?..at(&mut r)?,
            kind: *PIECE_KINDS.get(usize::from(r.u8()?))?,
        })).collect::<Option<Vec<_>>>()?;
        let problems = (0..r.var()?).map(|_| Some(Problem { message: r.text()?, start: at(&mut r)?, end: at(&mut r)? })).collect::<Option<Vec<_>>>()?;
        let protocol = match r.u8()? {
            0 => None,
            1 => {
                let req_key = r.u64()?;
                let len = usize::try_from(r.var()?).ok()?;
                Some((req_key, r.take(len)?.to_vec()))
            }
            _ => return None,
        };
        Some((rel, MappedEntry {
            content, parse, met, rest, evaluated, helpers,
            mapped: Mapped { text: mapped_text, pieces, problems },
            protocol,
            valid: std::cell::Cell::new(None),
        }))
    }).collect::<Option<HashMap<_, _>>>()?;
    Some(DecodedMapped { config, protocol_shapes, entries })
}

/// The rule state the cache belongs to.
pub(crate) fn key(fingerprint: u64) -> u64 {
    hash_bytes(&[MAGIC.as_slice(), &fingerprint.to_le_bytes()].concat())
}

/// What every kept mapping holds to: the mapping engine
/// ([`super::map_keys::ENGINE`]); the rest is each entry's own.
fn mapped_key() -> u64 {
    hash_bytes(&[MAGIC.as_slice(), b"mapped ", super::map_keys::ENGINE.as_bytes()].concat())
}

/// A cache file's parts when this build wrote it: only its results and
/// mappings hold for it.
fn own_sections(bytes: &[u8]) -> Option<Sections<'_>> {
    sections(bytes).filter(|parts| parts.build.hash == Build::this().hash)
}

/// Why a cache file holds nothing for `key`.
fn why_cold(bytes: &[u8], key: u64, items: &ConfigItems, root: &Path) -> Cold {
    let Some(parts) = sections(bytes) else { return Cold::Format };
    if parts.build.hash != Build::this().hash { return Cold::Dxlint }
    if parts.config.is_empty() { return Cold::Missing }
    let saved_key = parts.rest.get(..8).and_then(|head| head.try_into().ok()).map(u64::from_le_bytes);
    let Some((then, _)) = decode_config(parts.config).filter(|_| saved_key != Some(key)) else { return Cold::Format };
    config_changes(&then, &items.labelled(root))
}

/// The section naming what the key counts, each config item's label and
/// hash, then the scoped items the key leaves out.
fn encode_config(items: &[(String, u64)], scoped: &[ScopedItem]) -> Vec<u8> {
    use write_text as text;
    let mut out = Vec::new();
    write_var(&mut out, items.len() as u64);
    for (label, hash) in items {
        text(&mut out, label);
        out.extend_from_slice(&hash.to_le_bytes());
    }
    write_var(&mut out, scoped.len() as u64);
    for item in scoped {
        out.push(SCOPED_KINDS.iter().position(|kind| *kind == item.kind).expect("scoped kind") as u8);
        write_var(&mut out, item.globs.len() as u64);
        for glob in &item.globs { text(&mut out, glob) }
        out.extend_from_slice(&item.hash.to_le_bytes());
    }
    out
}

const SCOPED_KINDS: [ScopedKind; 3] = [ScopedKind::Parse, ScopedKind::Ignore, ScopedKind::Layer];

fn decode_config(bytes: &[u8]) -> Option<(Vec<(String, u64)>, Vec<ScopedItem>)> {
    let mut r = Reader::raw(bytes);
    let items = (0..r.var()?).map(|_| Some((r.text()?, r.u64()?))).collect::<Option<Vec<_>>>()?;
    let scoped = (0..r.var()?).map(|_| Some(ScopedItem {
        kind: *SCOPED_KINDS.get(usize::from(r.u8()?))?,
        globs: (0..r.var()?).map(|_| r.text()).collect::<Option<Vec<_>>>()?,
        hash: r.u64()?,
    })).collect::<Option<Vec<_>>>()?;
    Some((items, scoped))
}

/// The tables being written: deps, groups and scans interned, groups and
/// scans by content.
#[derive(Default)]
struct Tables {
    /// Deps and groups go to bytes as they come, kept by hash: a whole run's
    /// reads are the biggest thing it holds otherwise.
    writer: Writer,
    dep_bytes: Vec<u8>,
    dep_count: u32,
    dep_ids: HashMap<u64, u32>,
    group_bytes: Vec<u8>,
    group_count: u32,
    group_ids: HashMap<u64, u32>,
    /// Results interned since dead addresses were last dropped.
    interned: u32,
    /// Groups already interned, by address or by saved index. A weak
    /// reference holds the address: no later group can take it, though what
    /// the group held is gone once its readers are.
    by_address: HashMap<usize, (std::sync::Weak<Reads>, u32)>,
    by_saved: HashMap<u32, u32>,
    scans: Vec<SavedScan>,
    scan_ids: HashMap<SavedScan, u32>,
    /// Scans already interned, as for groups.
    scan_by_address: HashMap<usize, (std::sync::Weak<Scan>, u32)>,
    scan_by_saved: HashMap<u32, u32>,
    /// File versions part reads name, by address.
    parts: Vec<Arc<crate::parts::FileParts>>,
    part_ids: HashMap<usize, u32>,
    /// Over a saved file's tables ([`Tables::over`]): its parts and scans,
    /// as written, come before this run's, and its refs stand as they are.
    over: bool,
    base_parts: Vec<Arc<crate::parts::FileParts>>,
    part_prefix: Vec<u8>,
    scan_prefix: Vec<u8>,
    scan_prefix_count: u32,
    /// Saved answers' reads handed to this run, by address, with their
    /// saved refs ([`Cache::saved_answers`]).
    known: HashMap<usize, (std::sync::Weak<Reads>, Refs)>,
    answer_bytes: Vec<u8>,
    answer_count: u64,
    program_bytes: Vec<u8>,
    program_count: u64,
    /// Handed input lists and catalogs as written, by their reads' address.
    programs_written: HashMap<usize, Arc<[u8]>>,
}

impl Tables {
    /// Tables that keep `saved`'s as written and add this run's after them:
    /// a run that changes a few results writes the rest without
    /// re-interning every saved read. `None` when a quarter of what it holds
    /// is no result's or answer's any more (then a save interns afresh,
    /// dropping that): the file never grows by more than a third.
    fn over(saved: &mut Saved, root: &Path) -> Option<Tables> {
        const LIVE: f64 = 0.75;
        if saved.live_share() < LIVE { return None }
        let written = saved.written.take()?;
        let mut writer = Writer { root: root.to_path_buf(), ..Writer::default() };
        for (id, text) in written.strings.iter().enumerate() { writer.string_ids.insert(text.clone(), id as u32); }
        writer.strings = written.strings;
        let part_ids = written.parts.iter().enumerate().map(|(id, parts)| (Arc::as_ptr(parts) as usize, id as u32)).collect();
        Some(Tables {
            writer,
            dep_bytes: written.dep_bytes,
            dep_count: saved.deps.len() as u32,
            group_bytes: written.group_bytes,
            group_count: saved.groups.len() as u32,
            part_ids,
            over: true,
            base_parts: written.parts,
            part_prefix: written.part_bytes,
            scan_prefix: written.scan_bytes,
            scan_prefix_count: saved.scans.len() as u32,
            ..Tables::default()
        })
    }

    /// A saved result's refs in these tables.
    fn kept_refs(&mut self, saved: &Saved, refs: &Refs) -> Refs {
        if self.over { refs.clone() } else { self.saved_refs(saved, refs) }
    }
    /// `reads` of one result, as table entries.
    fn result(&mut self, reads: &Reads) -> Refs {
        // A dead group can't be met again, and its address can go.
        const DROP_DEAD_EVERY: u32 = 64;
        self.interned += 1;
        if self.interned % DROP_DEAD_EVERY == 0 {
            self.by_address.retain(|_, (group, _)| group.strong_count() > 0);
            self.scan_by_address.retain(|_, (scan, _)| scan.strong_count() > 0);
        }
        self.reads(reads)
    }

    /// Saved indexes from now on are another save's.
    fn reading_another_save(&mut self) {
        self.by_saved.clear();
        self.scan_by_saved.clear();
    }

    fn scan(&mut self, scan: SavedScan) -> u32 {
        if let Some(&id) = self.scan_ids.get(&scan) {
            return id;
        }
        let id = self.scan_prefix_count + self.scans.len() as u32;
        self.scans.push(scan.clone());
        self.scan_ids.insert(scan, id);
        id
    }

    fn reads_scan(&mut self, s: &Arc<Scan>) -> u32 {
        let address = Arc::as_ptr(s) as usize;
        if let Some((_, id)) = self.scan_by_address.get(&address) {
            return *id;
        }
        let files = self.reads_group(&s.files);
        let id = self.scan(SavedScan { files, test: s.test.clone() });
        self.scan_by_address.insert(address, (Arc::downgrade(s), id));
        id
    }

    fn saved_scan(&mut self, from: &Saved, i: u32) -> u32 {
        if let Some(&id) = self.scan_by_saved.get(&i) {
            return id;
        }
        let saved = &from.scans[i as usize];
        let files = self.saved_group(from, saved.files);
        let id = self.scan(SavedScan { files, test: saved.test.clone() });
        self.scan_by_saved.insert(i, id);
        id
    }

    fn dep(&mut self, dep: &Dep) -> u32 {
        let hash = content_hash(dep);
        if let Some(&id) = self.dep_ids.get(&hash) {
            return id;
        }
        if let Dep::Part(parts, _) = dep {
            let address = Arc::as_ptr(parts) as usize;
            if !self.part_ids.contains_key(&address) {
                self.part_ids.insert(address, (self.base_parts.len() + self.parts.len()) as u32);
                self.parts.push(parts.clone());
            }
        }
        let id = self.dep_count;
        self.dep_count += 1;
        let Tables { writer, dep_bytes, part_ids, .. } = self;
        writer.into_section(dep_bytes, |w| w.dep(dep, part_ids));
        self.dep_ids.insert(hash, id);
        id
    }

    fn group(&mut self, refs: Refs) -> u32 {
        let hash = content_hash(&refs);
        if let Some(&id) = self.group_ids.get(&hash) {
            return id;
        }
        let id = self.group_count;
        self.group_count += 1;
        let Tables { writer, group_bytes, .. } = self;
        writer.into_section(group_bytes, |w| w.refs(&refs));
        self.group_ids.insert(hash, id);
        id
    }

    /// Whether `reads` are a saved answer's, handed to this run.
    fn handed(&self, reads: &Arc<Reads>) -> bool {
        self.known.contains_key(&(Arc::as_ptr(reads) as usize))
    }

    /// A run-shared answer's reads as table entries: a handed one's as saved.
    fn answer_refs(&mut self, reads: &Arc<Reads>) -> Refs {
        match self.known.get(&(Arc::as_ptr(reads) as usize)) {
            Some((handed, refs)) if handed.strong_count() > 0 => refs.clone(),
            _ => self.reads(reads),
        }
    }

    fn reads(&mut self, reads: &Reads) -> Refs {
        let deps = reads.deps.iter().map(|d| self.dep(d)).collect();
        let groups = reads.groups.iter().map(|g| self.reads_group(g)).collect();
        let scans = reads.scans.iter().map(|s| self.reads_scan(s)).collect();
        sorted(Refs { deps, groups, scans })
    }

    fn reads_group(&mut self, g: &Arc<Reads>) -> u32 {
        let address = Arc::as_ptr(g) as usize;
        if let Some((_, id)) = self.by_address.get(&address) {
            return *id;
        }
        let refs = self.reads(g);
        let id = self.group(refs);
        self.by_address.insert(address, (Arc::downgrade(g), id));
        id
    }

    fn saved_refs(&mut self, saved: &Saved, refs: &Refs) -> Refs {
        let deps = refs.deps.iter().map(|&i| self.dep(&saved.deps[i as usize])).collect();
        let groups = refs.groups.iter().map(|&i| self.saved_group(saved, i)).collect();
        let scans = refs.scans.iter().map(|&i| self.saved_scan(saved, i)).collect();
        sorted(Refs { deps, groups, scans })
    }

    fn saved_group(&mut self, saved: &Saved, i: u32) -> u32 {
        if let Some(&id) = self.by_saved.get(&i) {
            return id;
        }
        let refs = self.saved_refs(saved, &saved.groups[i as usize]);
        let id = self.group(refs);
        self.by_saved.insert(i, id);
        id
    }
}

fn content_hash(value: &impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

fn sorted(mut refs: Refs) -> Refs {
    refs.deps.sort_unstable();
    refs.deps.dedup();
    refs.groups.sort_unstable();
    refs.groups.dedup();
    refs.scans.sort_unstable();
    refs.scans.dedup();
    refs
}

// ---- encoding ------------------------------------------------------------------

const SEVERITIES: [Severity; 5] = [Severity::Off, Severity::Hint, Severity::Info, Severity::Warn, Severity::Error];

/// Encodes the body, then [`Writer::finish`] puts the header and string
/// table in front: every string (rule, message, directory, file name) is
/// stored once.
#[derive(Default)]
struct Writer {
    out: Vec<u8>,
    root: PathBuf,
    strings: Vec<String>,
    string_ids: HashMap<String, u32>,
}

pub(super) fn write_var(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// `text`, length first: strings of a section without a string table.
pub(super) fn write_text(out: &mut Vec<u8>, text: &str) {
    write_var(out, text.len() as u64);
    out.extend_from_slice(text.as_bytes());
}

impl Writer {
    /// What goes in front of the body: the sections that outlive the key,
    /// then the key and strings.
    #[allow(clippy::too_many_arguments)]
    fn header(&self, header: &mut Vec<u8>, key: u64, quick: &[u8], runs: &[u8], mapped: &[u8], config: &[u8], kept: &[u8], index: &[u8]) {
        Writer::sections(header, quick, runs, mapped, config, kept, index);
        header.extend_from_slice(&key.to_le_bytes());
        write_var(header, self.strings.len() as u64);
        for s in &self.strings {
            write_var(header, s.len() as u64);
            header.extend_from_slice(s.as_bytes());
        }
    }

    fn sections(header: &mut Vec<u8>, quick: &[u8], runs: &[u8], mapped: &[u8], config: &[u8], kept: &[u8], index: &[u8]) {
        let build = Build::this();
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&build.hash.to_le_bytes());
        header.extend_from_slice(&build.made.to_le_bytes());
        for section in [quick, runs, mapped, config, kept, index] {
            header.extend_from_slice(&(section.len() as u64).to_le_bytes());
            header.extend_from_slice(section);
        }
    }

    /// What `write` writes, into `section` instead of the body.
    fn into_section(&mut self, section: &mut Vec<u8>, write: impl FnOnce(&mut Self)) {
        std::mem::swap(&mut self.out, section);
        write(self);
        std::mem::swap(&mut self.out, section);
    }

    fn var(&mut self, v: u64) {
        write_var(&mut self.out, v);
    }

    fn str(&mut self, s: &str) {
        let id = match self.string_ids.get(s) {
            Some(&id) => id,
            None => {
                let id = self.strings.len() as u32;
                self.strings.push(s.to_string());
                self.string_ids.insert(s.to_string(), id);
                id
            }
        };
        self.var(u64::from(id));
    }

    fn layout(&mut self, layout: &super::program::Layout) {
        self.path(&layout.path);
        self.out.extend_from_slice(&layout.text.to_le_bytes());
    }

    /// A directory and a name; paths below the root are kept relative.
    fn path(&mut self, p: &Path) {
        let root = std::mem::take(&mut self.root);
        let (flag, p) = match p.strip_prefix(&root) {
            Ok(rel) => (0, rel),
            Err(_) => (1, p),
        };
        self.out.push(flag);
        match (p.parent(), p.file_name()) {
            (Some(dir), Some(name)) => {
                self.str(&dir.to_string_lossy());
                self.str(&name.to_string_lossy());
            }
            _ => {
                self.str(&p.to_string_lossy());
                self.str("");
            }
        }
        self.root = root;
    }

    /// Sorted ids, as gaps (mostly one byte each).
    fn ids(&mut self, ids: &[u32]) {
        self.var(ids.len() as u64);
        let mut last = 0;
        for &id in ids {
            self.var(u64::from(id - last));
            last = id;
        }
    }

    fn refs(&mut self, refs: &Refs) {
        self.ids(&refs.deps);
        self.ids(&refs.groups);
        self.ids(&refs.scans);
    }

    /// A module answer ([`Reader::answer`]).
    fn answer(&mut self, place: (u32, u32), program: u64, outside: Option<&Path>, question: &super::program::StableQuestion, targets: &[super::program::StableTarget], refs: &Refs) {
        use super::program::{StableQuestion as Q, StableTarget as T};
        self.var(u64::from(place.0));
        self.var(u64::from(place.1));
        self.out.extend_from_slice(&program.to_le_bytes());
        match outside {
            None => self.out.push(0),
            Some(path) => { self.out.push(1); self.path(path) }
        }
        let kind = |kind: &crate::names::modules::index::PublicationKind| match kind {
            crate::names::modules::index::PublicationKind::Exports => 0,
            crate::names::modules::index::PublicationKind::Globals => 1,
        };
        match question {
            Q::Publication { kind: of, path, scope, name, class } => {
                self.out.extend_from_slice(&[0, kind(of)]);
                self.layout(path);
                self.var(u64::from(*scope));
                self.str(name);
                self.out.extend_from_slice(&class.to_le_bytes());
            }
            Q::Global { name, class } => { self.out.push(1); self.str(name); self.out.extend_from_slice(&class.to_le_bytes()) }
            Q::Scopes { path, scope } => { self.out.push(2); self.layout(path); self.var(u64::from(*scope)) }
            Q::GlobalReach { path, scope, class } => { self.out.push(3); self.layout(path); self.var(u64::from(*scope)); self.out.extend_from_slice(&class.to_le_bytes()) }
            Q::Resolve { directory, specifier } => { self.out.push(4); self.path(directory); self.str(specifier) }
            Q::Augmentations { classes } => { self.out.push(5); self.out.extend_from_slice(&classes.to_le_bytes()) }
            Q::ResolveProgram { specifier } => { self.out.push(6); self.str(specifier) }
        }
        self.var(targets.len() as u64);
        for target in targets {
            let (tag, layout, at) = match target { T::Node(layout, at) => (0, layout, at), T::Scope(layout, at) => (1, layout, at) };
            self.out.push(tag);
            self.layout(layout);
            self.var(u64::from(*at));
        }
        self.refs(refs);
    }

    /// A program's input list ([`Reader::program`]).
    fn inputs(&mut self, place: (u32, u32), anchor: &Path, paths: Option<&[PathBuf]>, refs: &Refs) {
        self.out.push(0);
        self.var(u64::from(place.0));
        self.var(u64::from(place.1));
        self.path(anchor);
        match paths {
            None => self.out.push(0),
            Some(paths) => {
                self.out.push(1);
                self.var(paths.len() as u64);
                for path in paths { self.path(path) }
            }
        }
        self.refs(refs);
    }

    /// A program's ambient catalog ([`Reader::program`]).
    fn catalog(&mut self, place: (u32, u32), key: &super::program::CatalogKey, declarations: &[super::program::Declaration],
        texts: &crate::fx_hash::FxHashMap<super::reads::DepPath, u64>, refs: &Refs) {
        self.out.push(1);
        self.var(u64::from(place.0));
        self.var(u64::from(place.1));
        self.out.extend_from_slice(&key.program.to_le_bytes());
        self.out.extend_from_slice(&key.classes.to_le_bytes());
        self.var(declarations.len() as u64);
        for declaration in declarations {
            self.path(&declaration.path);
            self.var(u64::from(declaration.scope));
            self.var(u64::from(declaration.node));
            self.out.extend_from_slice(&declaration.classes.to_le_bytes());
            self.str(&declaration.name);
            match &declaration.source {
                None => self.out.push(0),
                Some(source) => { self.out.push(1); self.str(source) }
            }
        }
        self.var(texts.len() as u64);
        for (path, hash) in texts {
            self.path(path);
            self.out.extend_from_slice(&hash.to_le_bytes());
        }
        self.refs(refs);
    }

    fn module_summary(&mut self, path: &Path, hash: u64, specifiers: &[Box<str>], links: Option<&super::module_graph::Links>) {
        self.path(path);
        self.out.extend_from_slice(&hash.to_le_bytes());
        self.var(specifiers.len() as u64);
        for s in specifiers { self.str(s); }
        match links {
            None => self.out.push(0),
            Some(links) => {
                self.out.push(1);
                self.var(links.uses.len() as u64);
                for (spec, name) in &links.uses { self.str(spec); self.str(name); }
                for list in [&links.whole, &links.published, &links.stars] {
                    self.var(list.len() as u64);
                    for s in list { self.str(s); }
                }
                self.var(links.forwards.len() as u64);
                for (published, spec, forwarded) in &links.forwards { self.str(published); self.str(spec); self.str(forwarded); }
            }
        }
    }

    fn nav_defs(&mut self, defs: &[super::navigation::Definition]) {
        self.var(defs.len() as u64);
        for d in defs {
            self.var(d.start as u64);
            self.var(d.end.saturating_sub(d.start) as u64);
            self.var(d.places.len() as u64);
            for p in &d.places {
                self.path(&p.file);
                self.var(p.start as u64);
                self.var(p.end.saturating_sub(p.start) as u64);
            }
            let opt = |this: &mut Self, value: &Option<String>| match value {
                None => this.out.push(0),
                Some(s) => { this.out.push(1); this.str(s); }
            };
            opt(self, &d.alias);
            opt(self, &d.exported_as);
            self.out.push(u8::from(d.member));
            opt(self, &d.spells);
        }
    }

    fn scan(&mut self, s: &SavedScan) {
        self.var(u64::from(s.files));
        let words = match &s.test {
            ScanTest::Ambient { hints, classes } => {
                self.out.push(0);
                self.var(*classes);
                hints
            }
            ScanTest::Global { name, hints } => {
                self.out.push(1);
                self.str(name);
                hints
            }
            ScanTest::Pulls { settings, anchor, found, required } => {
                self.out.push(2);
                self.var(u64::from(*settings));
                self.path(anchor);
                self.var(found.len() as u64);
                for (path, hash) in found.iter() {
                    self.path(path);
                    self.out.extend_from_slice(&hash.to_le_bytes());
                }
                self.var(required.len() as u64);
                for (path, specs) in required.iter() {
                    self.path(path);
                    self.var(specs.len() as u64);
                    for spec in specs.iter() {
                        self.str(spec);
                    }
                }
                return;
            }
            ScanTest::Declares { name, classes, hints } => {
                self.out.push(3);
                self.str(name);
                self.var(*classes);
                hints
            }
            ScanTest::Augments { settings, anchor, target, classes, hints } => {
                self.out.push(4);
                self.var(u64::from(*settings));
                self.path(anchor);
                self.path(target);
                self.var(*classes);
                hints
            }
        };
        self.var(words.len() as u64);
        for word in words {
            self.str(word);
        }
    }

    fn bodies(&mut self, bodies: &super::reads::Bodies) {
        let (len, ranges) = bodies.parts();
        self.out.extend_from_slice(&bodies.hash.to_le_bytes());
        self.var(len as u64);
        self.var(ranges.len() as u64);
        for &(start, end, before, after) in ranges {
            self.var(u64::from(start));
            self.var(u64::from(end));
            self.out.extend_from_slice(&before.to_le_bytes());
            self.out.extend_from_slice(&after.to_le_bytes());
        }
    }

    fn names(&mut self, names: &[crate::parts::Name]) {
        self.var(names.len() as u64);
        for name in names { self.out.extend_from_slice(&name.to_le_bytes()) }
    }

    /// One file version part reads name ([`crate::parts::FileParts`]).
    fn parts(&mut self, parts: &crate::parts::FileParts) {
        self.path(&parts.path);
        self.out.extend_from_slice(&parts.hash.to_le_bytes());
        self.out.extend_from_slice(&parts.outside.to_le_bytes());
        self.out.push(u8::from(parts.precise) | u8::from(parts.failed) << 1 | u8::from(parts.coarse.is_some()) << 2 | u8::from(parts.modules.is_some()) << 3);
        if let Some(bodies) = &parts.coarse { self.bodies(bodies) }
        if let Some(modules) = parts.modules { self.out.extend_from_slice(&modules.to_le_bytes()) }
        for list in [&parts.statements, &parts.bodies] {
            self.var(list.len() as u64);
            for part in list.iter() {
                self.var(u64::from(part.start));
                self.var(u64::from(part.end));
                self.out.extend_from_slice(&part.hash.to_le_bytes());
                self.out.extend_from_slice(&part.raw_hash.to_le_bytes());
                self.out.push(u8::from(part.computed));
                self.names(&part.declares);
                self.names(&part.mentions);
                self.var(part.refers.len() as u64);
                for &index in part.refers.iter() { self.var(u64::from(index)) }
                self.out.extend_from_slice(&part.shell.to_le_bytes());
                self.var(part.members.len() as u64);
                for member in part.members.iter() {
                    self.var(u64::from(member.start));
                    self.var(u64::from(member.end));
                    self.out.extend_from_slice(&member.hash.to_le_bytes());
                    self.out.extend_from_slice(&member.raw_hash.to_le_bytes());
                    self.out.push(u8::from(member.computed));
                    self.names(&member.declares);
                    self.names(&member.mentions);
                }
            }
        }
        let mut declared: Vec<(&u32, &crate::parts::Name)> = parts.declared.iter().collect();
        declared.sort_unstable();
        self.var(declared.len() as u64);
        for (&node, &name) in declared {
            self.var(u64::from(node));
            self.out.extend_from_slice(&name.to_le_bytes());
        }
    }

    fn dep(&mut self, d: &Dep, parts: &HashMap<usize, u32>) {
        if let Dep::Part(version, read) = d {
            self.out.push(8);
            self.path(&version.path);
            self.var(u64::from(parts[&(Arc::as_ptr(version) as usize)]));
            for indices in [&read.statements, &read.bodies, &read.uses_of, &read.shells, &read.raw_statements] {
                self.var(indices.len() as u64);
                for &index in indices.iter() { self.var(u64::from(index)) }
            }
            for pairs in [&read.members, &read.raw_members] {
                self.var(pairs.len() as u64);
                for &(index, member) in pairs.iter() {
                    self.var(u64::from(index));
                    self.var(u64::from(member));
                }
            }
            self.names(&read.names);
            self.names(&read.uses);
            self.out.push(u8::from(read.whole) | u8::from(read.modules) << 1);
            return;
        }
        let (tag, a) = match d {
            Dep::Text(_, h) => (0, *h),
            Dep::Outside(_, bodies) => (7, bodies.hash),
            Dep::IsFile(_, found) => (1, u64::from(*found)),
            Dep::IsDir(_, found) => (2, u64::from(*found)),
            Dep::List(_, h) => (3, *h),
            Dep::Discovered(found) => (5, found.hash),
            Dep::Requested(_, hash) => (6, *hash),
            Dep::Module(_, hash) => (9, *hash),
            Dep::Link(_, hash) => (10, *hash),
            Dep::Mentions(m) => (11, m.hash),
            Dep::Indexed(read) => (12, read.hash),
            Dep::Env(read) => (13, read.hash),
            Dep::Part(..) => unreachable!("written above"),
        };
        self.out.push(tag);
        self.path(d.path());
        self.out.extend_from_slice(&a.to_le_bytes());
        if let Dep::Indexed(read) = d {
            self.str(&read.index);
            self.str(&read.key);
        }
        if let Dep::Env(read) = d {
            self.str(&read.name);
        }
        if let Dep::Mentions(m) = d {
            self.out.push(u8::from(m.found));
            self.str(&m.needle);
        }
        if let Dep::Discovered(found) = d {
            self.str(found.name);
        }
        if let Dep::Requested(request, _) = d {
            for list in [&request.include, &request.exclude, &request.extensions] {
                self.var(list.len() as u64);
                for value in list { self.str(value); }
            }
        }
        if let Dep::Module(ask, _) = d {
            self.var(u64::from(ask.settings));
            self.out.push(u8::from(ask.exports));
            self.str(&ask.module);
            for list in [&ask.stop, &ask.ignore] {
                self.var(list.len() as u64);
                for value in list.iter() { self.str(value); }
            }
        }
        if let Dep::Outside(_, bodies) = d {
            let (len, ranges) = bodies.parts();
            self.var(len as u64);
            self.var(ranges.len() as u64);
            for &(start, end, before, after) in ranges {
                self.var(u64::from(start));
                self.var(u64::from(end));
                self.out.extend_from_slice(&before.to_le_bytes());
                self.out.extend_from_slice(&after.to_le_bytes());
            }
        }
    }

    fn diag(&mut self, d: &Diagnostic) {
        self.str(&d.rule);
        self.out.push(SEVERITIES.iter().position(|s| *s == d.severity).unwrap_or(0) as u8);
        self.str(&d.message);
        self.var(d.message_index.map_or(0, |index| index as u64 + 1));
        self.var(d.start as u64);
        self.var(d.end as u64);
        match &d.fix {
            None => self.var(0),
            Some(fix) => {
                self.var(1);
                self.fix(fix);
            }
        }
        self.var(d.suggestions.len() as u64);
        for suggestion in &d.suggestions {
            self.str(&suggestion.title);
            self.fix(&suggestion.fix);
        }
    }

    fn fix(&mut self, fix: &Fix) {
        self.var(fix.range.start as u64);
        self.var(fix.range.end as u64);
        self.var(fix.edits.len() as u64);
        for e in &fix.edits {
            self.var(e.start as u64);
            self.var(e.end as u64);
            self.str(&e.text);
        }
        self.var(fix.placeholders.len() as u64);
        for range in &fix.placeholders {
            self.var(range.start as u64);
            self.var(range.end as u64);
        }
        self.var(u64::from(fix.moved.is_some()));
        if let Some(moved) = &fix.moved {
            self.str(&moved.to_string_lossy());
        }
    }
}

/// The file's command runs: they sit before its key, as they outlive it.
fn encode_runs(runs: &[super::commands::KeptRun]) -> Vec<u8> {
    use write_text as text;
    fn texts(out: &mut Vec<u8>, list: &[String]) {
        write_var(out, list.len() as u64);
        for item in list { text(out, item) }
    }
    let mut out = Vec::new();
    write_var(&mut out, RUNS_FORMAT);
    write_var(&mut out, runs.len() as u64);
    for run in runs {
        text(&mut out, &run.name);
        texts(&mut out, &run.argv);
        texts(&mut out, &run.args);
        text(&mut out, &run.payload);
        for list in [&run.inputs, &run.env] {
            write_var(&mut out, list.len() as u64);
            for (name, hash) in list {
                text(&mut out, name);
                out.extend_from_slice(&hash.to_le_bytes());
            }
        }
        out.extend_from_slice(&run.dxlint.unwrap_or(super::reads::MISSING).to_le_bytes());
    }
    out
}

/// Leads the runs section: runs saved in another shape (before a nested
/// dxlint's build was kept with them) are dropped, not misread.
const RUNS_FORMAT: u64 = 0x5255_4e53_0002;

fn decode_runs(bytes: &[u8]) -> Option<Vec<super::commands::KeptRun>> {
    let mut r = Reader::raw(sections(bytes)?.runs);
    fn texts(r: &mut Reader<'_>) -> Option<Vec<String>> {
        (0..r.var()?).map(|_| r.text()).collect()
    }
    fn hashed(r: &mut Reader<'_>) -> Option<Vec<(String, u64)>> {
        (0..r.var()?).map(|_| Some((r.text()?, r.u64()?))).collect()
    }
    if r.var()? != RUNS_FORMAT { return None }
    (0..r.var()?).map(|_| Some(super::commands::KeptRun {
        name: r.text()?,
        argv: texts(&mut r)?,
        args: texts(&mut r)?,
        payload: r.text()?.into(),
        inputs: hashed(&mut r)?,
        env: hashed(&mut r)?,
        dxlint: Some(r.u64()?).filter(|&build| build != super::reads::MISSING),
    })).collect()
}

fn decode(bytes: &[u8], key: u64, root: &Path) -> Option<Saved> {
    let mut r = Reader { bytes: own_sections(bytes)?.rest, at: 0, root, strings: Vec::new(), interned: Default::default() };
    if r.u64()? != key {
        return None;
    }
    for _ in 0..r.var()? {
        let n = usize::try_from(r.var()?).ok()?;
        let s = String::from_utf8(r.take(n)?.to_vec()).ok()?;
        r.strings.push(s);
    }
    let rule_states = (0..r.var()?).map(|_| (0..r.var()?).map(|_| Some((r.str()?, r.u64()?))).collect::<Option<RuleStates>>()).collect::<Option<Vec<_>>>()?;
    let part_count = r.var()?;
    let at = r.at;
    let parts = (0..part_count).map(|_| r.parts().map(|parts| Arc::new(parts.lasting()))).collect::<Option<Vec<_>>>()?;
    let part_bytes = r.bytes[at..r.at].to_vec();
    let dep_count = r.var()?;
    let at = r.at;
    let deps = (0..dep_count).map(|_| r.dep(&parts)).collect::<Option<Vec<_>>>()?;
    let dep_bytes = r.bytes[at..r.at].to_vec();
    let scan_count = usize::try_from(r.var()?).ok()?;
    let mut groups = Vec::new();
    let group_count = r.var()?;
    let at = r.at;
    for _ in 0..group_count {
        let refs = r.refs(deps.len(), groups.len(), scan_count)?;
        groups.push(refs);
    }
    let group_bytes = r.bytes[at..r.at].to_vec();
    let at = r.at;
    let scans = (0..scan_count).map(|_| r.scan(&groups)).collect::<Option<Vec<_>>>()?;
    let scan_bytes = r.bytes[at..r.at].to_vec();
    let written = Written { strings: r.strings.clone(), parts, part_bytes, dep_bytes, group_bytes, scan_bytes };
    let entries_at = r.at;
    let mut entries = HashMap::new();
    for _ in 0..r.var()? {
        let rel = r.str()?;
        let content = r.u64()?;
        let tree = r.var()?;
        let state = u32::try_from(r.var()?).ok()?;
        let refs = r.refs(deps.len(), groups.len(), scans.len())?;
        let diags = (0..r.var()?).map(|_| r.diag()).collect::<Option<Vec<_>>>()?;
        entries.insert(rel, Entry { content, tree, refs, diags, state });
    }
    let answer_count = r.count()?;
    let start = r.at;
    let mut answers = Vec::with_capacity(answer_count);
    let mut answer_index = crate::fx_hash::FxHashMap::default();
    for _ in 0..answer_count {
        let mut answer = r.answer(deps.len(), groups.len(), scans.len())?;
        let at = answer.written.start;
        answer.written = at - start..r.at - start;
        answer_index.insert(answer_key(answer.place, answer.program, answer.outside.as_deref(), &answer.question), u32::try_from(answers.len()).ok()?);
        answers.push(answer);
    }
    let answer_bytes = r.bytes[start..r.at].to_vec();
    let programs_at = r.at;
    let programs = (0..r.count()?).map(|_| {
        let at = r.at;
        let program = r.program(deps.len(), groups.len(), scans.len())?;
        Some((program, r.bytes[at..r.at].into()))
    }).collect::<Option<Vec<_>>>()?;
    let summaries_at = r.at;
    let module_summaries = (0..r.count()?).map(|_| r.module_summary()).collect::<Option<Vec<_>>>()?;
    let nav_count = r.count()?;
    let mut nav_entries = HashMap::with_capacity(nav_count);
    for _ in 0..nav_count {
        let rel = r.str()?;
        let name = r.str()?;
        let content = r.u64()?;
        let refs = r.refs(deps.len(), groups.len(), scans.len())?;
        let defs = r.nav_defs()?;
        nav_entries.insert((rel, name), SavedNav { content, defs, refs });
    }
    let graph_count = r.count()?;
    let mut module_graphs = Vec::with_capacity(graph_count);
    for _ in 0..graph_count {
        let root = r.dep_path()?;
        let settings = u32::try_from(r.var()?).ok()?;
        let listing = r.refs(deps.len(), groups.len(), scans.len())?;
        let resolving = r.refs(deps.len(), groups.len(), scans.len())?;
        let file_count = r.count()?;
        let mut paths = Vec::with_capacity(file_count);
        let mut hashes = Vec::with_capacity(file_count);
        let mut specifier_targets = Vec::with_capacity(file_count);
        for _ in 0..file_count {
            paths.push(r.dep_path()?);
            hashes.push(r.u64()?);
            let tcount = r.count()?;
            let mut targets = Vec::with_capacity(tcount);
            for _ in 0..tcount {
                let raw = r.var()?;
                targets.push(if raw == 0 { None } else { Some(u32::try_from(raw - 1).ok()?) });
            }
            specifier_targets.push(targets);
        }
        module_graphs.push(SavedModuleGraph { root, settings, listing, resolving, paths, hashes, specifier_targets });
    }
    if std::env::var_os("DXLINT_CACHE_STATS").is_some() {
        let mb = |bytes: usize| bytes as f64 / 1048576.0;
        let strings: usize = written.strings.iter().map(String::len).sum();
        eprintln!("cache: strings {} ({:.1} MB), parts {} ({:.1} MB), deps {} ({:.1} MB), groups {} ({:.1} MB), scans {} ({:.1} MB), entries {} ({:.1} MB), answers {} ({:.1} MB), programs {} ({:.1} MB), summaries {} ({:.1} MB), nav {}, graphs {}",
            written.strings.len(), mb(strings), written.parts.len(), mb(written.part_bytes.len()), deps.len(), mb(written.dep_bytes.len()),
            groups.len(), mb(written.group_bytes.len()), scans.len(), mb(written.scan_bytes.len()), entries.len(), mb(start - entries_at),
            answers.len(), mb(answer_bytes.len()), programs.len(), mb(summaries_at - programs_at), module_summaries.len(), mb(r.at - summaries_at), nav_entries.len(), module_graphs.len());
    }
    Some(Saved { deps, groups, scans, rule_states, entries, written: Some(written), answers, answer_bytes, answer_index, programs, module_summaries, nav_entries, module_graphs })
}

pub(super) struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    root: &'a Path,
    strings: Vec<String>,
    /// Interned paths by how they are written (root flag, directory and name
    /// string ids): most are written many times.
    interned: crate::fx_hash::FxHashMap<(u8, u64, u64), super::reads::DepPath>,
}

impl<'a> Reader<'a> {
    /// A reader of a section without a string table or paths.
    pub(super) fn raw(bytes: &'a [u8]) -> Self {
        Reader { bytes, at: 0, root: Path::new(""), strings: Vec::new(), interned: Default::default() }
    }

    /// Whether every byte was read.
    pub(super) fn done(&self) -> bool {
        self.at == self.bytes.len()
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let out = self.bytes.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(out)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    pub(super) fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    /// What [`write_text`] wrote.
    pub(super) fn text(&mut self) -> Option<String> {
        let len = usize::try_from(self.var()?).ok()?;
        String::from_utf8(self.take(len)?.to_vec()).ok()
    }

    pub(super) fn var(&mut self) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.u8()?;
            v |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }

    fn str(&mut self) -> Option<String> {
        let id = usize::try_from(self.var()?).ok()?;
        self.strings.get(id).cloned()
    }

    /// Sorted ids below `limit`, written as gaps.
    fn ids(&mut self, limit: usize) -> Option<Vec<u32>> {
        let mut last = 0u64;
        let n = self.var()?;
        let mut out = Vec::new();
        for _ in 0..n {
            last = last.checked_add(self.var()?)?;
            if last >= limit as u64 {
                return None;
            }
            out.push(last as u32);
        }
        Some(out)
    }

    fn refs(&mut self, deps: usize, groups: usize, scans: usize) -> Option<Refs> {
        Some(Refs { deps: self.ids(deps)?, groups: self.ids(groups)?, scans: self.ids(scans)? })
    }

    /// A scan, whose files group holds deps and listing groups, no scans.
    fn scan(&mut self, groups: &[Refs]) -> Option<SavedScan> {
        let files = u32::try_from(self.var()?).ok()?;
        if !groups.get(files as usize)?.scans.is_empty() { return None }
        enum Head { Ambient(u64), Global(Box<str>), Declares(Box<str>, u64), Augments(u32, super::reads::DepPath, super::reads::DepPath, u64) }
        let head = match self.u8()? {
            0 => Head::Ambient(self.var()?),
            1 => Head::Global(self.str()?.into()),
            3 => Head::Declares(self.str()?.into(), self.var()?),
            4 => Head::Augments(u32::try_from(self.var()?).ok()?, self.dep_path()?, self.dep_path()?, self.var()?),
            2 => {
                let settings = u32::try_from(self.var()?).ok()?;
                let anchor = self.dep_path()?;
                let found = (0..self.count()?).map(|_| Some((self.dep_path()?, self.u64()?))).collect::<Option<_>>()?;
                let required = (0..self.count()?).map(|_| {
                    let path = self.dep_path()?;
                    let specs: Box<[Box<str>]> = (0..self.count()?).map(|_| self.str().map(Box::from)).collect::<Option<_>>()?;
                    Some((path, specs))
                }).collect::<Option<_>>()?;
                return Some(SavedScan { files, test: ScanTest::Pulls { settings, anchor, found, required } });
            }
            _ => return None,
        };
        let hints: Box<[Box<str>]> = (0..self.var()?).map(|_| self.str().map(Box::from)).collect::<Option<_>>()?;
        let test = match head {
            Head::Ambient(classes) => ScanTest::Ambient { hints, classes },
            Head::Global(name) => ScanTest::Global { name, hints },
            Head::Declares(name, classes) => ScanTest::Declares { name, classes, hints },
            Head::Augments(settings, anchor, target, classes) => ScanTest::Augments { settings, anchor, target, classes, hints },
        };
        Some(SavedScan { files, test })
    }

    /// A written [`super::program::Layout`].
    fn layout(&mut self) -> Option<super::program::Layout> {
        Some(super::program::Layout { path: self.dep_path()?, text: self.u64()? })
    }

    /// A written path, interned ([`super::reads::dep_path`]).
    fn dep_path(&mut self) -> Option<super::reads::DepPath> {
        let flag = self.u8()?;
        let (dir, name) = (self.var()?, self.var()?);
        if let Some(found) = self.interned.get(&(flag, dir, name)) { return Some(found.clone()) }
        let text = |id: u64| self.strings.get(usize::try_from(id).ok()?).map(String::as_str);
        let mut p = match flag {
            0 => {
                let d = text(dir)?;
                if d.is_empty() { self.root.to_path_buf() } else { self.root.join(d) }
            }
            1 => PathBuf::from(text(dir)?),
            _ => return None,
        };
        let name_text = text(name)?;
        if !name_text.is_empty() {
            p.push(name_text);
        }
        let interned = super::reads::dep_path(&p);
        self.interned.insert((flag, dir, name), interned.clone());
        Some(interned)
    }

    pub(super) fn count(&mut self) -> Option<usize> {
        let count = usize::try_from(self.var()?).ok()?;
        (count <= self.bytes.len().saturating_sub(self.at)).then_some(count)
    }

    fn bodies(&mut self) -> Option<super::reads::Bodies> {
        let hash = self.u64()?;
        let len = usize::try_from(self.var()?).ok()?;
        let count = self.count()?;
        let ranges = (0..count).map(|_| Some((u32::try_from(self.var()?).ok()?, u32::try_from(self.var()?).ok()?, self.u64()?, self.u64()?)))
            .collect::<Option<Vec<_>>>()?;
        Some(super::reads::Bodies::from_parts(hash, len, ranges))
    }

    fn name(&mut self) -> Option<crate::parts::Name> {
        Some(crate::parts::Name::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn names(&mut self) -> Option<Box<[crate::parts::Name]>> {
        let count = self.count()?;
        (0..count).map(|_| self.name()).collect()
    }

    fn parts(&mut self) -> Option<crate::parts::FileParts> {
        let path = self.dep_path()?;
        let (hash, outside) = (self.u64()?, self.u64()?);
        let flags = self.u8()?;
        let coarse = if flags & 4 != 0 { Some(Arc::new(self.bodies()?)) } else { None };
        let modules = if flags & 8 != 0 { Some(self.u64()?) } else { None };
        let mut lists = Vec::new();
        for _ in 0..2 {
            let count = self.count()?;
            let list = (0..count).map(|_| {
                let (start, end) = (u32::try_from(self.var()?).ok()?, u32::try_from(self.var()?).ok()?);
                let (hash, raw_hash) = (self.u64()?, self.u64()?);
                let computed = self.u8()? != 0;
                let (declares, mentions) = (self.names()?, self.names()?);
                let refers_count = self.count()?;
                let refers = (0..refers_count).map(|_| u32::try_from(self.var()?).ok()).collect::<Option<Box<[u32]>>>()?;
                let shell = self.u64()?;
                let member_count = self.count()?;
                let members = (0..member_count).map(|_| {
                    let (start, end) = (u32::try_from(self.var()?).ok()?, u32::try_from(self.var()?).ok()?);
                    let (hash, raw_hash) = (self.u64()?, self.u64()?);
                    let computed = self.u8()? != 0;
                    let (declares, mentions) = (self.names()?, self.names()?);
                    Some(crate::parts::Member { start, end, hash, raw_hash, computed, declares, mentions })
                }).collect::<Option<Box<[_]>>>()?;
                Some(crate::parts::Part { start, end, hash, raw_hash, declares, computed, mentions, refers, shell, members })
            }).collect::<Option<Vec<_>>>()?;
            lists.push(list);
        }
        let bodies = lists.pop()?;
        let statements = lists.pop()?;
        let count = self.count()?;
        let declared = (0..count).map(|_| Some((u32::try_from(self.var()?).ok()?, self.name()?))).collect::<Option<crate::fx_hash::FxHashMap<u32, crate::parts::Name>>>()?;
        Some(crate::parts::FileParts::new((path, hash), outside, statements, bodies, (flags & 1 != 0, flags & 2 != 0), declared, coarse, modules))
    }

    fn dep(&mut self, parts: &[Arc<crate::parts::FileParts>]) -> Option<Dep> {
        let tag = self.u8()?;
        let path = self.dep_path()?;
        if tag == 8 {
            let version = parts.get(usize::try_from(self.var()?).ok()?)?.clone();
            let mut indices = Vec::new();
            for _ in 0..5 {
                let count = self.count()?;
                indices.push((0..count).map(|_| u32::try_from(self.var()?).ok()).collect::<Option<Box<[u32]>>>()?);
            }
            let count = self.count()?;
            let members = (0..count).map(|_| Some((u32::try_from(self.var()?).ok()?, u32::try_from(self.var()?).ok()?))).collect::<Option<Box<[_]>>>()?;
            let count = self.count()?;
            let raw_members = (0..count).map(|_| Some((u32::try_from(self.var()?).ok()?, u32::try_from(self.var()?).ok()?))).collect::<Option<Box<[_]>>>()?;
            let (names, uses) = (self.names()?, self.names()?);
            let flags = self.u8()?;
            let (whole, modules) = (flags & 1 != 0, flags & 2 != 0);
            let raw_statements = indices.pop()?;
            let shells = indices.pop()?;
            let uses_of = indices.pop()?;
            let bodies = indices.pop()?;
            let statements = indices.pop()?;
            let read = crate::parts::PartReads { statements, shells, members, raw_statements, raw_members, bodies, names, uses, uses_of, modules, whole };
            return Some(Dep::Part(version, Arc::new(read)));
        }
        let a = self.u64()?;
        Some(match tag {
            0 => Dep::Text(path, a),
            1 => Dep::IsFile(path, a != 0),
            2 => Dep::IsDir(path, a != 0),
            3 => Dep::List(path, a),
            // An unknown discovery (another build's front end) drops the entry.
            5 => Dep::Discovered(Arc::new(super::reads::Discovered { name: super::reads::discovery_name(&self.str()?)?, dir: path, hash: a })),
            6 => {
                let request = crate::names::modules::resolution::DiscoveryRequest { root: path.to_path_buf(), include: self.string_list()?, exclude: self.string_list()?, extensions: self.string_list()? };
                Dep::Requested(std::sync::Arc::new(request), a)
            }
            7 => {
                let len = usize::try_from(self.var()?).ok()?;
                let count = usize::try_from(self.var()?).ok()?;
                if count > self.bytes.len().saturating_sub(self.at) { return None; }
                let ranges = (0..count).map(|_| Some((u32::try_from(self.var()?).ok()?, u32::try_from(self.var()?).ok()?, self.u64()?, self.u64()?)))
                    .collect::<Option<Vec<_>>>()?;
                Dep::Outside(path, std::sync::Arc::new(super::reads::Bodies::from_parts(a, len, ranges)))
            }
            9 => {
                let settings = u32::try_from(self.var()?).ok()?;
                let exports = *self.bytes.get(self.at)? != 0;
                self.at += 1;
                let module = self.str()?.into();
                let ask = super::reads::ModuleAsk { root: path, settings, module, stop: self.string_list()?.into(), ignore: self.string_list()?.into(), exports };
                Dep::Module(std::sync::Arc::new(ask), a)
            }
            10 => Dep::Link(path, a),
            11 => {
                let found = self.u8()? != 0;
                let needle = self.str()?.into();
                Dep::Mentions(Arc::new(super::reads::TextMention { path, hash: a, needle, found }))
            }
            12 => {
                let index = self.str()?.into();
                let key = self.str()?.into();
                Dep::Indexed(Arc::new(super::reads::IndexRead { root: path, index, key, hash: a }))
            }
            13 => Dep::Env(Arc::new(super::reads::EnvRead { root: path, name: self.str()?.into(), hash: a })),
            _ => return None,
        })
    }

    fn answer(&mut self, deps: usize, groups: usize, scans: usize) -> Option<SavedAnswer> {
        use super::program::{StableQuestion as Q, StableTarget as T};
        let start = self.at;
        let place = (u32::try_from(self.var()?).ok()?, u32::try_from(self.var()?).ok()?);
        let program = self.u64()?;
        let outside = match self.u8()? { 0 => None, _ => Some(self.dep_path()?.to_path_buf()) };
        let kind = |tag: u8| match tag {
            0 => Some(crate::names::modules::index::PublicationKind::Exports),
            1 => Some(crate::names::modules::index::PublicationKind::Globals),
            _ => None,
        };
        let question = match self.u8()? {
            0 => Q::Publication { kind: kind(self.u8()?)?, path: self.layout()?, scope: u32::try_from(self.var()?).ok()?, name: self.str()?.into(), class: self.u64()? },
            1 => Q::Global { name: self.str()?.into(), class: self.u64()? },
            2 => Q::Scopes { path: self.layout()?, scope: u32::try_from(self.var()?).ok()? },
            3 => Q::GlobalReach { path: self.layout()?, scope: u32::try_from(self.var()?).ok()?, class: self.u64()? },
            4 => Q::Resolve { directory: self.dep_path()?, specifier: self.str()?.into() },
            5 => Q::Augmentations { classes: self.u64()? },
            6 => Q::ResolveProgram { specifier: self.str()?.into() },
            _ => return None,
        };
        let targets = (0..self.count()?).map(|_| match self.u8()? {
            0 => Some(T::Node(self.layout()?, u32::try_from(self.var()?).ok()?)),
            1 => Some(T::Scope(self.layout()?, u32::try_from(self.var()?).ok()?)),
            _ => None,
        }).collect::<Option<Vec<_>>>()?;
        let refs = self.refs(deps, groups, scans)?;
        Some(SavedAnswer { place, program, outside, question, targets, refs, written: start..self.at })
    }

    fn program(&mut self, deps: usize, groups: usize, scans: usize) -> Option<SavedProgram> {
        let tag = self.u8()?;
        let place = (u32::try_from(self.var()?).ok()?, u32::try_from(self.var()?).ok()?);
        Some(match tag {
            0 => {
                let anchor = self.dep_path()?.to_path_buf();
                let paths = match self.u8()? {
                    0 => None,
                    _ => Some((0..self.count()?).map(|_| self.dep_path().map(|path| path.to_path_buf())).collect::<Option<Vec<_>>>()?),
                };
                SavedProgram::Inputs { place, anchor, paths, refs: self.refs(deps, groups, scans)? }
            }
            1 => {
                let (program, classes) = (self.u64()?, self.u64()?);
                let declarations = (0..self.count()?).map(|_| Some(super::program::Declaration {
                    path: self.dep_path()?,
                    scope: u32::try_from(self.var()?).ok()?,
                    node: u32::try_from(self.var()?).ok()?,
                    classes: self.u64()?,
                    name: self.str()?,
                    source: match self.u8()? { 0 => None, _ => Some(self.str()?) },
                })).collect::<Option<Vec<_>>>()?;
                let texts = (0..self.count()?).map(|_| Some((self.dep_path()?, self.u64()?))).collect::<Option<Vec<_>>>()?;
                SavedProgram::Catalog { place, program, classes, declarations, texts, refs: self.refs(deps, groups, scans)? }
            }
            _ => return None,
        })
    }

    fn module_summary(&mut self) -> Option<super::module_graph::SavedSummary> {
        let path = self.dep_path()?;
        let hash = self.u64()?;
        let specifiers: Arc<[Box<str>]> = self.string_list()?.into();
        let links = match self.u8()? {
            0 => None,
            1 => {
                let uses = (0..self.count()?).map(|_| Some((self.str()?.into(), self.str()?.into()))).collect::<Option<Vec<_>>>()?;
                let whole = self.string_list()?;
                let published = self.string_list()?;
                let stars = self.string_list()?;
                let forwards = (0..self.count()?).map(|_| Some((self.str()?.into(), self.str()?.into(), self.str()?.into()))).collect::<Option<Vec<_>>>()?;
                Some(Arc::new(super::module_graph::Links { uses, whole, published, forwards, stars }))
            }
            _ => return None,
        };
        Some((path, hash, specifiers, links))
    }

    fn nav_defs(&mut self) -> Option<Vec<super::navigation::Definition>> {
        (0..self.count()?).map(|_| {
            let start = usize::try_from(self.var()?).ok()?;
            let end = start.checked_add(usize::try_from(self.var()?).ok()?)?;
            let places = (0..self.count()?).map(|_| {
                let file = self.dep_path()?.to_path_buf();
                let start = usize::try_from(self.var()?).ok()?;
                let end = start.checked_add(usize::try_from(self.var()?).ok()?)?;
                Some(super::navigation::Place { file, start, end })
            }).collect::<Option<Vec<_>>>()?;
            let opt = |this: &mut Self| match this.u8()? {
                0 => Some(None),
                1 => Some(Some(this.str()?)),
                _ => None,
            };
            let alias = opt(self)?;
            let exported_as = opt(self)?;
            let member = self.u8()? != 0;
            let spells = opt(self)?;
            Some(super::navigation::Definition { start, end, places, alias, exported_as, member, spells })
        }).collect()
    }

    fn string_list(&mut self) -> Option<Vec<Box<str>>> {
        let count = usize::try_from(self.var()?).ok()?;
        if count > self.bytes.len().saturating_sub(self.at) { return None; }
        (0..count).map(|_| self.str().map(String::into_boxed_str)).collect()
    }

    fn diag(&mut self) -> Option<Diagnostic> {
        let rule = self.str()?;
        let severity = *SEVERITIES.get(self.u8()? as usize)?;
        let message = self.str()?;
        let message_index = self.var()?.checked_sub(1).map(|index| index as usize);
        let start = self.var()? as usize;
        let end = self.var()? as usize;
        let fix = match self.var()? {
            0 => None,
            _ => Some(self.fix()?),
        };
        let count = usize::try_from(self.var()?).ok()?;
        if count > self.bytes.len().saturating_sub(self.at) { return None; }
        let suggestions = (0..count).map(|_| Some(Suggestion { title: self.str()?, fix: self.fix()? })).collect::<Option<Vec<_>>>()?;
        Some(Diagnostic { rule, severity, message, message_index, start, end, fix, suggestions })
    }

    fn fix(&mut self) -> Option<Fix> {
        let range = self.var()? as usize..self.var()? as usize;
        let count = usize::try_from(self.var()?).ok()?;
        if count > self.bytes.len().saturating_sub(self.at) { return None; }
        let edits = (0..count)
            .map(|_| Some(Edit { start: self.var()? as usize, end: self.var()? as usize, text: self.str()? }))
            .collect::<Option<Vec<_>>>()?;
        let count = usize::try_from(self.var()?).ok()?;
        if count > self.bytes.len().saturating_sub(self.at) { return None; }
        let placeholders = (0..count).map(|_| Some(self.var()? as usize..self.var()? as usize)).collect::<Option<Vec<_>>>()?;
        let moved = match self.var()? {
            0 => None,
            _ => Some(std::path::PathBuf::from(self.str()?)),
        };
        Some(Fix { range, edits, placeholders, moved })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join("dxlint-cache-tests").join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("tmp dir");
        root
    }

    /// A linter without front items, for storing results no parse shapes.
    fn plain() -> &'static Linter {
        static PLAIN: OnceLock<Linter> = OnceLock::new();
        PLAIN.get_or_init(|| crate::engine::tests::linter_at(&std::env::temp_dir(), ""))
    }

    fn store(cache: &Cache, rel: &str) {
        cache.store(plain(), rel, rel, &Linted::default(), Arc::default());
    }

    #[test]
    fn unchanged_directories_vouch_only_for_reads_nothing_they_list_can_have_changed() {
        use super::super::reads::{Listed, ListedKind};
        let file = |name: &str, len: u64| Listed { name: name.into(), kind: ListedKind::File, len, modified: 7 };
        let (top, sub) = (PathBuf::from("/p"), PathBuf::from("/p/sub"));
        let then = vec![vec![file(".ignore", 8), file("a.ts", 3)], vec![file("g.d.ts", 5), file("h.ts", 2)]];
        let kept = Quick { key: 0, dirs: vec![(top.clone(), true, then[0].clone()), (sub.clone(), true, then[1].clone())], paths: Vec::new(), paths_stamp: 0, env: Vec::new(), whole: true, output: None };
        let walk = |root: &Path| Dep::Requested(Arc::new(crate::names::modules::resolution::DiscoveryRequest { root: root.to_path_buf(), include: Vec::new(), exclude: Vec::new(), extensions: Vec::new() }), 1);
        let text = |path: &str| Dep::Text(super::super::reads::dep_path(Path::new(path)), 1);
        // One file's length moved: reads of it break, its neighbours' and walks hold.
        let edited = Unchanged::between(&kept, &[then[0].clone(), vec![file("g.d.ts", 6), file("h.ts", 2)]]);
        assert!(!edited.vouches(&text("/p/sub/g.d.ts")) && edited.vouches(&text("/p/sub/h.ts")));
        assert!(edited.vouches(&walk(&top)) && edited.vouches(&walk(&sub)));
        // Any name in another case counts as the changed one.
        assert!(!edited.vouches(&text("/p/sub/G.D.TS")));
        // An ignore file above a walk changes what it finds, names alike.
        let reignored = Unchanged::between(&kept, &[vec![file(".ignore", 9), file("a.ts", 3)], then[1].clone()]);
        assert!(!reignored.vouches(&walk(&sub)) && !reignored.vouches(&walk(&top)) && reignored.vouches(&text("/p/sub/h.ts")));
        // A new entry: walks and listings break, reads of other entries hold.
        let added = Unchanged::between(&kept, &[then[0].clone(), vec![file("g.d.ts", 5), file("h.ts", 2), file("new.ts", 1)]]);
        assert!(!added.vouches(&walk(&top)) && added.vouches(&text("/p/sub/h.ts")));
        // A directory no run consulted vouches for nothing.
        assert!(!edited.vouches(&text("/q/x.ts")));
    }

    /// A result found before its file changed, saved as the process closes,
    /// is checked again by the next one: no stamp vouches for it.
    #[test]
    fn a_closing_stamp_never_vouches_for_a_result_older_than_its_files() {
        let root = project("stamp-after-edit");
        let read = root.join("read.t");
        std::fs::write(&read, "before").expect("write");
        Stamp::note(&root);
        let linter = crate::engine::tests::linter_at(&root, "");
        let hash = super::super::reads::read_unrecorded(&read).1;
        let cache = Cache::open(&linter);
        let ((), reading) = super::super::reads::track(|| super::super::reads::note(Dep::Text(super::super::reads::dep_path(&read), hash)));
        cache.store(&linter, "a.t", "text", &crate::engine::Linted::default(), Arc::new(reading));
        std::fs::write(&read, "after the result").expect("write");
        cache.stamped(Stamp::at_close(&root)).save(false).expect("save");
        let linter = crate::engine::tests::linter_at(&root, "");
        assert!(Cache::open_vouched(&linter, false).lookup(&linter, "a.t", "text").is_none());
    }

    #[test]
    fn a_cache_made_for_other_shared_items_names_them() {
        let root = project("cold");
        // Matchers with blocks: everyone's (one-line ones are scoped).
        let config = |word: &str, rule: &str, extra: &str| format!("in .t match word /{word}/ {{\n  match deep /q/\n}}\n{extra}\nin word rule spot warn \"{rule}\"");
        let digits = "in .t match digits /[0-9]+/ {\n  match deeper /q/\n}";
        let open = |text: &str| {
            let linter = crate::engine::tests::linter_at(&root, text);
            let cache = Cache::open(&linter);
            (linter, cache)
        };
        let (_, first) = open(&config("[a-z]+", "spot", digits));
        assert_eq!(first.cold(), Some(&Cold::Missing));
        store(&first, "a");
        first.save(false).expect("save");
        // A rule's own line keeps the rest: no cold start.
        let (_, rule_edit) = open(&config("[a-z]+", "spotted", digits));
        assert_eq!(rule_edit.cold(), None);
        let (_, edited) = open(&config("[a-y]+", "spot", digits));
        let Some(Cold::Config { changed, removed }) = edited.cold() else { panic!("{:?}", edited.cold()) };
        assert!(matches!(&changed[..], [one] if one.starts_with("test.dx:") && one.contains("match")) && removed.is_empty(), "{changed:?} {removed:?}");
        let (_, gone) = open(&config("[a-z]+", "spot", ""));
        let Some(Cold::Config { changed, removed }) = gone.cold() else { panic!("{:?}", gone.cold()) };
        assert!(changed.is_empty() && matches!(&removed[..], [one] if one.contains("match")), "{changed:?} {removed:?}");
        // Moving an item changes the key, not what any item says.
        let (_, moved) = open(&format!("{digits}\n{}", config("[a-z]+", "spot", "")));
        assert_eq!(moved.cold(), Some(&Cold::Config { changed: vec![], removed: vec![] }));
    }

    #[test]
    fn a_save_keeps_what_another_writer_saved_since_it_opened() {
        let root = project("merge");
        let linter = crate::engine::tests::linter_at(&root, "");
        let (first, second) = (Cache::open(&linter), Cache::open(&linter));
        store(&first, "first");
        store(&second, "second");
        first.save(false).expect("save");
        second.save(false).expect("save");
        let saved = Cache::open(&linter);
        assert!(saved.lookup(&linter, "first", "first").is_some());
        assert!(saved.lookup(&linter, "second", "second").is_some());
    }

    #[test]
    fn lint_and_map_saves_keep_each_others_results() {
        let root = project("mapped");
        std::fs::write(root.join("a.t"), "a").expect("input");
        let linter = crate::engine::tests::linter_at(&root, "");
        let mapping = Mapped {
            text: "b".into(),
            pieces: vec![Piece { output: 0..1, source: 0..1, kind: PieceKind::Mirror }],
            problems: vec![Problem { message: "m".into(), start: 0, end: 1 }],
        };
        let keys = Arc::new(MapKeys::new(&crate::config::ast::Config::default()));
        let open = || MappedCache::open(&root, keys.clone());
        let mut mapped = open();
        mapped.store("a.t", "a", &mapping, &[], &[]);
        mapped.save().expect("save");
        let lint = Cache::open(&linter);
        store(&lint, "first");
        lint.save(true).expect("save");
        assert_eq!(open().get("a.t", "a"), Some(mapping.clone()));
        let mut again = open();
        again.store("a.t", "changed", &mapping, &[], &[]);
        again.save().expect("save");
        assert!(Cache::open(&linter).lookup(&linter, "first", "first").is_some());
        assert_eq!(open().get("a.t", "a"), None);
    }

    #[test]
    fn mappings_outlive_a_new_build() {
        let root = project("mapped-builds");
        for name in ["a.t", "b.t"] { std::fs::write(root.join(name), "x").expect("input") }
        let mapping = Mapped { text: "b".into(), pieces: Vec::new(), problems: Vec::new() };
        let keys = Arc::new(MapKeys::new(&crate::config::ast::Config::default()));
        let mut mapped = MappedCache::open(&root, keys.clone());
        mapped.store("a.t", "a", &mapping, &[], &[]);
        mapped.save().expect("save");
        written_by(&path(&root), Build { hash: Build::this().hash ^ 1, made: 0 });
        assert_eq!(MappedCache::open(&root, keys.clone()).get("a.t", "a"), Some(mapping.clone()), "an older build's mapping holds");
        let mut more = MappedCache::open(&root, keys.clone());
        more.store("b.t", "b", &mapping, &[], &[]);
        more.save().expect("save");
        assert_eq!(MappedCache::open(&root, keys).get("a.t", "a"), Some(mapping), "and survives this build's save");
    }

    #[test]
    fn command_outputs_outlive_a_change_of_rules_until_their_input_changes() {
        let root = project("command-runs");
        std::fs::write(root.join("input.txt"), "one").expect("input");
        // Each run appends to `runs`: how many there were shows through its length.
        let command = r#"command counted "node -e \"const fs=require('fs');fs.appendFileSync('runs','x');console.log('dxlint-input input.txt');console.log('payload')\"""#;
        let runs = || std::fs::read_to_string(root.join("runs")).map_or(0, |text| text.len());
        let answer = |linter: &Linter| linter.commands.answer("counted", &[]);
        let linter = crate::engine::tests::linter_at(&root, command);
        let first = Cache::open(&linter);
        assert_eq!(answer(&linter), super::super::commands::Answer::Ready("payload\n".into()));
        store(&first, "a");
        first.save(false).expect("save");
        assert_eq!(runs(), 1);
        // Other rules: results are gone, the output is not.
        let other = crate::engine::tests::linter_at(&root, &format!("{command}\nlang t \"*.t\""));
        let second = Cache::open(&other);
        assert!(second.lookup(&other, "a", "a").is_none());
        assert_eq!(answer(&other), super::super::commands::Answer::Ready("payload\n".into()));
        assert_eq!(runs(), 1);
        std::fs::write(root.join("input.txt"), "two").expect("input");
        let changed = crate::engine::tests::linter_at(&root, command);
        let _opened = Cache::open(&changed);
        answer(&changed);
        assert_eq!(runs(), 2);
    }

    /// Makes the cache file at `path` read as `build` wrote it.
    fn written_by(path: &Path, build: Build) {
        let mut bytes = std::fs::read(path).expect("cache");
        bytes[4..12].copy_from_slice(&build.hash.to_le_bytes());
        bytes[12..20].copy_from_slice(&build.made.to_le_bytes());
        std::fs::write(path, bytes).expect("cache");
    }

    #[test]
    fn an_older_dxlint_never_saves_over_a_newer_ones_cache() {
        let root = project("newer-build");
        let linter = crate::engine::tests::linter_at(&root, "");
        let first = Cache::open(&linter);
        store(&first, "a");
        first.save(false).expect("save");
        let this = Build::this();
        written_by(&path(&root), Build { hash: this.hash ^ 1, made: this.made + 1 });
        let newer = std::fs::read(path(&root)).expect("cache");
        let lint = Cache::open(&linter);
        assert_eq!(lint.cold(), Some(&Cold::Dxlint));
        store(&lint, "b");
        lint.save(false).expect("save");
        let mut mapped = MappedCache::open(&root, Arc::new(MapKeys::new(&crate::config::ast::Config::default())));
        mapped.store("a", "a", &Mapped { text: "b".into(), pieces: Vec::new(), problems: Vec::new() }, &[], &[]);
        mapped.save().expect("save");
        assert_eq!(std::fs::read(path(&root)).expect("cache"), newer);
    }

    #[test]
    fn a_new_build_keeps_command_outputs_and_says_why_it_starts_cold() {
        let root = project("new-build");
        std::fs::write(root.join("input.txt"), "one").expect("input");
        let command = r#"command counted "node -e \"const fs=require('fs');fs.appendFileSync('runs','x');console.log('dxlint-input input.txt');console.log('payload')\"""#;
        let runs = || std::fs::read_to_string(root.join("runs")).map_or(0, |text| text.len());
        let linter = crate::engine::tests::linter_at(&root, command);
        let first = Cache::open(&linter);
        assert_eq!(linter.commands.answer("counted", &[]), super::super::commands::Answer::Ready("payload\n".into()));
        store(&first, "a");
        first.save(false).expect("save");
        // What this build saved, as an older build would have left it.
        written_by(&path(&root), Build { hash: Build::this().hash ^ 1, made: 0 });
        let next = crate::engine::tests::linter_at(&root, command);
        let opened = Cache::open(&next);
        assert_eq!(opened.cold(), Some(&Cold::Dxlint));
        assert!(opened.lookup(&next, "a", "a").is_none());
        assert_eq!(next.commands.answer("counted", &[]), super::super::commands::Answer::Ready("payload\n".into()));
        assert_eq!(runs(), 1);
        store(&opened, "a");
        opened.save(false).expect("save");
        let bytes = std::fs::read(path(&root)).expect("cache");
        assert_eq!(sections(&bytes).map(|parts| parts.build), Some(Build::this()), "a newer build takes the file over");
    }

    #[test]
    fn a_save_removes_the_files_earlier_dxlints_kept_per_build() {
        let root = project("build-files");
        let builds: Vec<PathBuf> = (1..=2).map(|n| root.join(format!("{FILE_NAME}-{n:016x}"))).collect();
        for build in &builds { std::fs::write(build, "old").expect("build file") }
        let claims = root.join(format!("{FILE_NAME}-claims.json"));
        std::fs::write(&claims, "{}").expect("claims");
        let linter = crate::engine::tests::linter_at(&root, "");
        let cache = Cache::open(&linter);
        store(&cache, "a");
        cache.save(false).expect("save");
        assert!(builds.iter().all(|build| !build.exists()));
        assert!(claims.exists() && path(&root).exists());
    }

    #[test]
    fn a_parser_extension_for_some_files_keeps_results_whose_parse_it_left_alone() {
        let root = project("fronts");
        let config = |opener: &str, extra: &str| format!(concat!(
            "import .ts\nlang js \"*.ts\" \"*.wts\"\n",
            "extend parser ts {{\n  files \"*.wts\"\n  node ts_implicit_member {{ property: property_name }}\n",
            "  production primary_expression |= ts_implicit_member\n  production ts_implicit_member = \"{}\" property:property_name\n{}}}\n",
        ), opener, extra);
        let files = [("plain.ts", "f(x);\n"), ("same.wts", "f(x);\n"), ("uses.wts", "f(.x);\n")];
        let open = |text: &str| {
            let linter = crate::engine::tests::linter_at(&root, text);
            let cache = Cache::open(&linter);
            (linter, cache)
        };
        let (linter, first) = open(&config(".", ""));
        for (rel, text) in files { first.store(&linter, rel, text, &Linted::default(), Arc::default()) }
        first.save(false).expect("save");
        let kept = |linter: &Linter, cache: &Cache| files.map(|(rel, text)| cache.lookup(linter, rel, text).is_some());
        let (linter, edited) = open(&config("?.", ""));
        assert_eq!(edited.cold(), None);
        assert_eq!(kept(&linter, &edited), [true, true, false]);
        // A token change lexes every file: everyone's.
        let (_, tokens) = open(&config(".", "  token punctuator |= \"|>\"\n"));
        assert!(matches!(tokens.cold(), Some(Cold::Config { .. })), "{:?}", tokens.cold());
    }

    #[test]
    fn reordered_parser_extensions_parse_their_files_again() {
        let root = project("fronts-order");
        let extension = |node: &str| format!(
            "extend parser ts {{\n  files \"*.wts\"\n  node {node} {{ property: property_name }}\n  production primary_expression |= {node}\n  production {node} = \".\" property:property_name\n}}\n");
        let config = |first: &str, second: &str| format!("import .ts\nlang js \"*.ts\" \"*.wts\"\n{}{}", extension(first), extension(second));
        let open = |text: &str| {
            let linter = crate::engine::tests::linter_at(&root, text);
            let cache = Cache::open(&linter);
            (linter, cache)
        };
        let (linter, first) = open(&config("ts_dot_a", "ts_dot_b"));
        first.store(&linter, "uses.wts", "f(.x);\n", &Linted::default(), Arc::default());
        first.save(false).expect("save");
        // The later `|=` is tried first: swapped, `.x` reads as the other node.
        let (linter, swapped) = open(&config("ts_dot_b", "ts_dot_a"));
        assert!(swapped.lookup(&linter, "uses.wts", "f(.x);\n").is_none());
    }

    #[test]
    fn layer_and_language_edits_lint_again_only_their_languages_files() {
        let root = project("layer-edit");
        let config = |word: &str, globs: &str| format!(concat!(
            "lang q {}\nmatch q_word /{}/\nin .q match q_name (q_word)\nin q_name rule q-names warn \"{{text}}\"\n",
            "in .t match t_word /[a-z]+/\nin t_word rule t-words warn \"{{text}}\"\n"), globs, word);
        let open = |text: &str| {
            let linter = crate::engine::tests::linter_at(&root, text);
            let cache = Cache::open(&linter);
            (linter, cache)
        };
        let files = ["a.t", "b.q"];
        let (linter, first) = open(&config("[a-z]+", "\"*.q\""));
        for rel in files { first.store(&linter, rel, rel, &Linted::default(), Arc::default()) }
        first.save(false).expect("save");
        let kept = |text: &str| {
            let (linter, cache) = open(text);
            assert_eq!(cache.cold(), None, "{text}");
            files.map(|rel| cache.lookup(&linter, rel, rel).is_some())
        };
        // `q_word` shows up only inside `q_name`'s pattern: `.q` files.
        assert_eq!(kept(&config("[a-y]+", "\"*.q\"")), [true, false]);
        assert_eq!(kept(&config("[a-z]+", "\"*.q\" \"*.qq\"")), [true, false]);
        assert_eq!(kept(&config("[a-z]+", "\"*.q\"")), [true, true]);
    }

    #[test]
    fn an_ignore_edit_lints_again_only_the_files_it_matched_or_matches() {
        let root = project("ignore-edit");
        let open = |text: &str| {
            let linter = crate::engine::tests::linter_at(&root, text);
            let cache = Cache::open(&linter);
            (linter, cache)
        };
        let (linter, first) = open("ignore \"gen/**\"\n");
        for rel in ["gen/a.t", "src/b.t", "src/c.t"] { first.store(&linter, rel, rel, &Linted::default(), Arc::default()) }
        first.save(false).expect("save");
        let (linter, edited) = open("ignore \"src/c.t\"\n");
        assert_eq!(edited.cold(), None);
        let kept: Vec<bool> = ["gen/a.t", "src/b.t", "src/c.t"].iter().map(|rel| edited.lookup(&linter, rel, rel).is_some()).collect();
        assert_eq!(kept, [false, true, false]);
    }

    #[test]
    fn results_interned_as_they_come_save_what_they_read() {
        let root = project("interned");
        let linter = crate::engine::tests::linter_at(&root, "");
        let compact = Cache::open(&linter).compacting();
        let read = |path: &str| Dep::Text(super::super::reads::dep_path(&root.join(path)), 1);
        // Groups die between results, and their addresses may come back.
        for rel in ["a", "b"] {
            let group = Arc::new(Reads { deps: vec![read(rel)], ..Default::default() });
            compact.store(plain(), rel, rel, &Linted::default(), Arc::new(Reads { groups: vec![group], ..Default::default() }));
        }
        compact.save(true).expect("save");
        let saved = Cache::open(&linter);
        for rel in ["a", "b"] {
            let reads = saved.saved_reads(rel).expect("saved");
            assert_eq!(reads.groups.len(), 1, "{rel}");
            assert_eq!(reads.groups[0].deps, vec![read(rel)], "{rel}");
        }
    }

    #[test]
    fn saved_scans_break_when_the_listing_that_chose_their_files_does() {
        let root = project("scan-listing");
        let (user, added) = (root.join("user.ts"), root.join("added.ts"));
        std::fs::write(&user, "g();").expect("user");
        let linter = crate::engine::tests::linter_at(&root, "");
        let path = |path: &Path| super::super::reads::dep_path(path);
        // Scans of one program share the listing that chose their files.
        let listing = Arc::new(Reads { deps: vec![Dep::IsFile(path(&added), false)], ..Default::default() });
        let scan = Arc::new(Scan {
            files: Scan::files(vec![Dep::Text(path(&user), hash_bytes(b"g();"))], &listing),
            test: ScanTest::Global { name: "g".into(), hints: Box::default() },
        });
        let first = Cache::open(&linter);
        first.store(plain(), "user.ts", "g();", &Linted::default(), Arc::new(Reads { scans: vec![scan], ..Default::default() }));
        first.save(false).expect("save");
        assert!(Cache::open(&linter).lookup(&linter, "user.ts", "g();").is_some());
        std::fs::write(&added, "declare function g(): void;").expect("added");
        assert!(Cache::open(&linter).lookup(&linter, "user.ts", "g();").is_none());
    }

    #[test]
    fn a_whole_run_forgets_files_it_did_not_see_whoever_saved_them() {
        let root = project("prune");
        let linter = crate::engine::tests::linter_at(&root, "");
        let whole = Cache::open(&linter);
        let other = Cache::open(&linter);
        store(&other, "gone");
        other.save(false).expect("save");
        store(&whole, "seen");
        whole.save(true).expect("save");
        let saved = Cache::open(&linter);
        assert!(saved.lookup(&linter, "seen", "seen").is_some());
        assert!(saved.lookup(&linter, "gone", "gone").is_none());
    }

    #[test]
    fn cached_fixes_keep_declared_range_priority() {
        let root = Path::new("/root");
        let linter = crate::engine::tests::linter(r#"
            in .t match outer /a/ inner:/b/ /c/ {
                rule outer warn "outer" fix as "abX"
            }
            in outer.inner rule inner warn "inner" fix as "B"
        "#);
        let diagnostics = linter.lint(&root.join("file.t"), "abc");
        let mut writer = Writer { out: Vec::new(), root: root.to_path_buf(), strings: Vec::new(), string_ids: HashMap::new() };
        for diagnostic in &diagnostics {
            writer.diag(diagnostic);
        }
        let mut reader = Reader { bytes: &writer.out, at: 0, root, strings: writer.strings, interned: Default::default() };
        let cached: Vec<_> = (0..diagnostics.len()).map(|_| reader.diag().expect("cached diagnostic")).collect();
        assert_eq!(crate::engine::apply_fixes("abc", &cached).text, "abX");
    }
    #[test]
    fn part_reads_keep_what_they_read_and_of_which_version_when_saved() {
        use crate::parts::{name_hash, FileParts, Member, Part, PartReads, Read};
        let root = Path::new("/root/cached-parts");
        let member = Member { start: 2, end: 8, hash: 4, raw_hash: 4, computed: false, declares: [name_hash("m")].into(), mentions: [name_hash("b")].into() };
        let statement = Part { start: 0, end: 9, hash: 1, raw_hash: 1, declares: [name_hash("a")].into(), mentions: [name_hash("a"), name_hash("b")].into(), refers: [1].into(), computed: false,
            shell: 5, members: [member].into() };
        let file = super::super::reads::dep_path(&root.join("f.ts"));
        let parts = Arc::new(FileParts::new((file.clone(), 7), 8, vec![statement, Part { start: 9, end: 20, hash: 2, ..Part::default() }], Vec::new(), (true, false),
            [(3, name_hash("a"))].into_iter().collect(), None, Some(11)));
        let read = Arc::new(PartReads::new([Read::Statement(1), Read::Shell(0), Read::Member(0, 0), Read::Name(name_hash("a")), Read::UsesOf(3), Read::Modules]));
        let dep = Dep::Part(parts.clone(), read.clone());
        let mut writer = Writer { out: Vec::new(), root: root.to_path_buf(), strings: Vec::new(), string_ids: HashMap::new() };
        writer.parts(&parts);
        writer.dep(&dep, &[(Arc::as_ptr(&parts) as usize, 0)].into_iter().collect());
        let mut reader = Reader { bytes: &writer.out, at: 0, root, strings: writer.strings, interned: Default::default() };
        let version = Arc::new(reader.parts().expect("cached parts"));
        let Some(Dep::Part(back, reads)) = reader.dep(std::slice::from_ref(&version)) else { panic!("a part read") };
        assert_eq!(*reads, *read);
        assert!(back.precise && back.hash == 7 && back.statements.len() == 2 && back.path == file && back.modules == Some(11));
        assert_eq!((back.statements[0].shell, &back.statements[0].members), (5, &parts.statements[0].members));
        // The version judges an unrelated new statement as before.
        let added = FileParts::new((file.clone(), 9), 10, vec![Part { hash: 1, ..back.statements[0].clone() }, Part { hash: 2, ..Part::default() }, Part { hash: 3, declares: [name_hash("c")].into(), ..Part::default() }],
            Vec::new(), (false, false), Default::default(), None, Some(11));
        assert!(back.holds_all(&back.diff(&added), &reads, false));
    }

    #[test]
    fn requested_discovery_keeps_its_replay_policy_when_saved() {
        let root = Path::new("/root/cached-engine-inputs");
        let first = root.join("src/first.ts");
        super::super::reads::set_buffer(&first, "");
        let request = crate::names::modules::resolution::DiscoveryRequest { root: root.to_owned(), include: vec!["src/**".into()], exclude: vec!["generated/**".into()], extensions: vec![".ts".into()] };
        let (_, reads) = super::super::reads::track(|| super::super::reads::requested(&request));
        let mut writer = Writer { out: Vec::new(), root: root.to_path_buf(), strings: Vec::new(), string_ids: HashMap::new() };
        writer.dep(&reads.deps[0], &HashMap::new());
        let mut reader = Reader { bytes: &writer.out, at: 0, root, strings: writer.strings, interned: Default::default() };
        let dep = reader.dep(&[]).expect("cached discovery");
        assert!(dep.holds());
        let added = root.join("src/second.ts");
        super::super::reads::set_buffer(&added, "");
        assert!(!dep.holds());
        super::super::reads::drop_buffer(&first);
        super::super::reads::drop_buffer(&added);
    }
}
