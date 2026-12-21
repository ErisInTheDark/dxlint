//! The only door from native code to the filesystem. Inside [`track`],
//! every read is recorded as a [`Dep`], so a lint result can be reused for
//! exactly as long as everything it read still reads the same (see
//! `engine::cache`). Open editor buffers ([`set_buffer`]) are read in place
//! of the disk.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

/// A policy-filtered discovery of a program's input files.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DiscoveryRequest {
    pub root: PathBuf,
    pub include: Vec<Box<str>>,
    pub exclude: Vec<Box<str>>,
    pub extensions: Vec<Box<str>>,
}

/// A path a [`Dep`] names, interned: a run records the same few thousand
/// paths in millions of reads, so each is stored once.
/// Equal paths are one allocation, so comparing is a pointer check and hashing
/// reads the bytes: run-wide answers are keyed by these millions of times, and
/// a [`Path`]'s own hash parses every component. A thin pointer, so a
/// [`Dep`] naming one stays small.
#[derive(Clone, Debug)]
pub struct DepPath(Arc<Box<Path>>);

const _: () = assert!(std::mem::size_of::<Dep>() == 24, "a dep stays three words: millions are kept");

impl std::ops::Deref for DepPath {
    type Target = Path;
    fn deref(&self) -> &Path { &self.0 }
}
impl AsRef<Path> for DepPath {
    fn as_ref(&self) -> &Path { &self.0 }
}

/// An interned path, found by its content.
struct InternedPath(Arc<Box<Path>>);

impl std::borrow::Borrow<Path> for InternedPath {
    fn borrow(&self) -> &Path { &self.0 }
}
impl PartialEq for InternedPath {
    fn eq(&self, other: &InternedPath) -> bool { **self.0 == **other.0 }
}
impl Eq for InternedPath {}
impl Hash for InternedPath {
    fn hash<H: Hasher>(&self, state: &mut H) { (**self.0).hash(state) }
}
impl PartialEq for DepPath {
    fn eq(&self, other: &DepPath) -> bool { Arc::ptr_eq(&self.0, &other.0) }
}
impl Eq for DepPath {}
impl Hash for DepPath {
    fn hash<H: Hasher>(&self, state: &mut H) { Arc::as_ptr(&self.0).cast::<u8>().hash(state) }
}
impl PartialOrd for DepPath {
    fn partial_cmp(&self, other: &DepPath) -> Option<std::cmp::Ordering> { Some(self.cmp(other)) }
}
impl Ord for DepPath {
    fn cmp(&self, other: &DepPath) -> std::cmp::Ordering { self.0.cmp(&other.0) }
}

/// The interned [`DepPath`] for `path`.
pub fn dep_path(path: &Path) -> DepPath {
    /// Interned paths; ones nothing else holds any more (resolution probes
    /// of missing files, finished lints' reads) are swept whenever the set
    /// doubles, so it stays proportional to the live paths.
    #[derive(Default)]
    struct Interned {
        paths: crate::fx_hash::FxHashSet<InternedPath>,
        sweep_at: usize,
    }
    const FIRST_SWEEP: usize = 4096;
    static PATHS: OnceLock<RwLock<Interned>> = OnceLock::new();
    let interned = PATHS.get_or_init(Default::default);
    if let Some(found) = interned.read().expect("dep paths").paths.get(path) { return DepPath(found.0.clone()) }
    let mut interned = interned.write().expect("dep paths");
    if let Some(found) = interned.paths.get(path) { return DepPath(found.0.clone()) }
    crate::alloc::lasting(|| {
        if interned.paths.len() >= interned.sweep_at {
            interned.paths.retain(|held| Arc::strong_count(&held.0) > 1);
            interned.sweep_at = (interned.paths.len() * 2).max(FIRST_SWEEP);
        }
        let path = Arc::new(Box::<Path>::from(path));
        interned.paths.insert(InternedPath(path.clone()));
        DepPath(path)
    })
}

/// One thing a lint read, with what it read.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Dep {
    /// A file's content hash ([`MISSING`] when unreadable).
    Text(DepPath, u64),
    IsFile(DepPath, bool),
    IsDir(DepPath, bool),
    /// A directory's entry names, hashed.
    List(DepPath, u64),
    /// The files below a directory a [`Discovery`] finds (rare: boxed, so
    /// as not to size every dep).
    Discovered(Arc<Discovered>),
    /// The program's input files a policy-filtered discovery finds,
    /// retaining its request for cache replay.
    Requested(Arc<DiscoveryRequest>, u64),
    /// A file's content outside its declarations' bodies: work that never
    /// entered a body holds while edits stay inside one.
    Outside(DepPath, Arc<Bodies>),
    /// Parts of a version of a file ([`crate::parts`], which names the
    /// file): it holds while edits leave those parts reading the same.
    Part(Arc<crate::parts::FileParts>, Arc<crate::parts::PartReads>),
    /// What a program's import graph answers for a module, hashed: any file
    /// could change it, but only a changed answer breaks the read
    /// ([`Linter::holds`]).
    Module(Arc<ModuleAsk>, u64),
    /// Where a directory link leads, hashed ([`MISSING`] when it is none).
    Link(DepPath, u64),
    /// Whether a file's text mentions a substring (e.g. `@deprecated`), so
    /// trivia-immune part hashes stay sound when comment markers appear/vanish.
    Mentions(Arc<TextMention>),
    /// What the project's `index` rules filed under one key, hashed: like
    /// [`Dep::Module`], any file could change it, but only a changed answer
    /// breaks the read (`Linter::holds`).
    Indexed(Arc<IndexRead>),
    /// An environment variable a program dxlint ran said it read.
    Env(Arc<EnvRead>),
}

/// A [`Dep::Env`]: variable `name`'s value hashed ([`env_hash`]), read for
/// the project at `root`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EnvRead {
    pub root: DepPath,
    pub name: Box<str>,
    pub hash: u64,
}

/// A [`Dep::Indexed`]: what `indexed(index, key)` answered for the project
/// at `root`, hashed.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IndexRead {
    pub root: DepPath,
    pub index: Box<str>,
    pub key: Box<str>,
    pub hash: u64,
}

/// A [`Dep::Mentions`]: whether `path` (hashing `hash` when recorded)
/// contained `needle`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TextMention {
    pub path: DepPath,
    pub hash: u64,
    pub needle: Box<str>,
    pub found: bool,
}

/// A question to a program's import graph (`module_graph`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModuleAsk {
    /// The directory whose program (its configuration and references) the
    /// graph covers: the config root, as one file's own program sees only
    /// what it references, never what imports it.
    pub root: DepPath,
    /// The resolution profile's place (`Names::settings_at`).
    pub settings: u32,
    /// The module, relative to the root and `/` separated.
    pub module: Box<str>,
    pub stop: Box<[Box<str>]>,
    pub ignore: Box<[Box<str>]>,
    /// Also who reads each name the module publishes.
    pub exports: bool,
}

/// A [`Dep::Discovered`]: what discovery `name` found below `dir`, hashed.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Discovered {
    pub name: &'static str,
    pub dir: DepPath,
    pub hash: u64,
}

/// A file's text as [`Dep::Outside`] reads it: the whole text's hash, and
/// the bodies other files see only by entering them, each with hashes of
/// the text before and after it.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Bodies {
    pub hash: u64,
    len: usize,
    /// (start, end, hash before start, hash after end), outermost only.
    ranges: Box<[(u32, u32, u64, u64)]>,
    /// `ranges` hashed once: reads note bodies per step into one, and
    /// hashing every range each time dominated editor lints.
    digest: u64,
}

impl Hash for Bodies {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.hash.hash(state);
        self.digest.hash(state);
    }
}

fn digest(ranges: &[(u32, u32, u64, u64)]) -> u64 {
    use std::hash::BuildHasher;
    crate::fx_hash::FxBuild::default().hash_one(ranges)
}

/// A text's whole hash and the hashes of all its prefixes and suffixes, so
/// [`Bodies::edit`] checks any body's surroundings without rehashing them.
struct TextHashes {
    whole: u64,
    /// `prefix[i]`: the bytes before `i`.
    prefix: Vec<u64>,
    /// `suffix[i]`: the bytes from `i`.
    suffix: Vec<u64>,
}

const SURROUNDING: u64 = 0x9E37_79B9_7F4A_7C15;

impl TextHashes {
    fn new(bytes: &[u8]) -> TextHashes {
        let mut prefix = Vec::with_capacity(bytes.len() + 1);
        prefix.push(0u64);
        for &b in bytes { prefix.push(prefix[prefix.len() - 1].wrapping_mul(SURROUNDING).wrapping_add(u64::from(b) + 1)) }
        let mut suffix = vec![0u64; bytes.len() + 1];
        for i in (0..bytes.len()).rev() { suffix[i] = suffix[i + 1].wrapping_mul(SURROUNDING).wrapping_add(u64::from(bytes[i]) + 1) }
        TextHashes { whole: hash_bytes(bytes), prefix, suffix }
    }

    /// `text`'s hashes, kept for the last text asked on this thread (an
    /// editor's checks ask about one file's text many times).
    fn of(text: &Arc<str>) -> std::rc::Rc<TextHashes> {
        thread_local! {
            static LAST: RefCell<Option<(Arc<str>, std::rc::Rc<TextHashes>)>> = const { RefCell::new(None) };
        }
        LAST.with(|last| {
            let mut last = last.borrow_mut();
            if let Some((kept, hashes)) = &*last {
                if Arc::ptr_eq(kept, text) { return hashes.clone() }
            }
            let hashes = std::rc::Rc::new(TextHashes::new(text.as_bytes()));
            *last = Some((text.clone(), hashes.clone()));
            hashes
        })
    }
}

impl Bodies {
    pub fn new(text: &str, mut ranges: Vec<(u32, u32)>) -> Bodies {
        ranges.sort_unstable();
        let mut outermost: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            if outermost.last().is_some_and(|&(_, last)| start < last) { continue }
            outermost.push((start, end));
        }
        let bytes = text.as_bytes();
        let hashes = TextHashes::new(bytes);
        let ranges: Box<[_]> = outermost.into_iter()
            .filter(|&(start, end)| start <= end && end as usize <= bytes.len())
            .map(|(start, end)| (start, end, hashes.prefix[start as usize], hashes.suffix[end as usize]))
            .collect();
        Bodies { hash: hashes.whole, len: bytes.len(), digest: digest(&ranges), ranges }
    }

    /// The recorded text's length and the bodies with their surroundings'
    /// hashes, for saving ([`Bodies::from_parts`] reads them back).
    pub fn parts(&self) -> (usize, &[(u32, u32, u64, u64)]) {
        (self.len, &self.ranges)
    }

    pub fn from_parts(hash: u64, len: usize, ranges: Vec<(u32, u32, u64, u64)>) -> Bodies {
        Bodies { hash, len, digest: digest(&ranges), ranges: ranges.into() }
    }

    /// The outermost bodies' byte ranges.
    pub fn spans(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.ranges.iter().map(|&(start, end, ..)| (start, end))
    }

    /// Whether byte `offset` lies inside a body.
    pub fn contains(&self, offset: u32) -> bool {
        self.body_at(offset).is_some()
    }

    /// The index of the body holding byte `offset`.
    pub fn body_at(&self, offset: u32) -> Option<usize> {
        let after = self.ranges.partition_point(|&(start, ..)| start <= offset);
        (after > 0 && offset < self.ranges[after - 1].1).then(|| after - 1)
    }

    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    /// The same read with body `index` read too: edits inside it no longer
    /// hold. The other bodies keep their recorded surroundings.
    pub fn exposing(&self, index: usize) -> Bodies {
        let ranges: Box<[_]> = self.ranges.iter().enumerate().filter(|&(i, _)| i != index).map(|(_, &range)| range).collect();
        Bodies { hash: self.hash, len: self.len, digest: digest(&ranges), ranges }
    }

    /// How `text` differs from the recorded text: not at all (`Some(None)`),
    /// only inside one body (`Some(Some(range))`, the body's range in
    /// `text`, which a parse must confirm), or elsewhere (`None`).
    pub fn edit(&self, text: Option<&Arc<str>>) -> Option<Option<(u32, u32)>> {
        let Some(text) = text else { return (self.hash == MISSING).then_some(None) };
        let hashes = TextHashes::of(text);
        if hashes.whole == self.hash { return Some(None) }
        let len = text.len();
        self.ranges.iter().find(|&&(start, end, before, after)| {
            let tail = self.len - end as usize;
            len >= start as usize + tail && hashes.prefix[start as usize] == before && hashes.suffix[len - tail] == after
        }).map(|&(start, end, ..)| Some((start, u32::try_from(len - (self.len - end as usize)).unwrap_or(u32::MAX))))
    }
}

impl Dep {
    pub fn path(&self) -> &Path {
        match self {
            Dep::Text(p, _) | Dep::IsFile(p, _) | Dep::IsDir(p, _) | Dep::List(p, _) | Dep::Outside(p, _) | Dep::Link(p, _) => p,
            Dep::Discovered(found) => &found.dir,
            Dep::Part(parts, _) => &parts.path,
            Dep::Requested(request, _) => &request.root,
            Dep::Module(ask, _) => &ask.root,
            Dep::Indexed(read) => &read.root,
            Dep::Mentions(m) => &m.path,
            Dep::Env(read) => &read.root,
        }
    }

    /// Could a change to the file `changed` (edited, created or deleted)
    /// change this dep's answer?
    pub fn touches(&self, changed: &Path) -> bool {
        match self {
            Dep::Module(..) | Dep::Indexed(..) => true,
            Dep::Env(..) => false,
            Dep::List(dir, _) | Dep::IsDir(dir, _) => changed.starts_with(dir),
            Dep::Discovered(found) => changed.starts_with(&found.dir),
            Dep::Requested(request, _) => changed.starts_with(&request.root),
            dep => dep.path() == changed,
        }
    }

    /// Whether it reads a file's text (rather than which files exist).
    pub fn reads_text(&self) -> bool {
        matches!(self, Dep::Text(..) | Dep::Outside(..) | Dep::Part(..) | Dep::Mentions(..))
    }

    /// Could `path` appearing or disappearing change this dep's answer?
    /// Listings filtered by path answer exactly; the rest assume so.
    pub fn admits(&self, path: &Path) -> bool {
        match self {
            Dep::Requested(request, _) => request_admits(request, path),
            Dep::Discovered(found) => discovery(found.name).is_none_or(|d| (d.wanted)(path)),
            _ => true,
        }
    }

    /// Whether the dep still holds.
    pub fn holds(&self) -> bool {
        match self {
            Dep::Text(p, h) => content(p).1 == *h,
            // An edit inside a body needs a parse to confirm: the engine's
            // `Linter::holds` does that.
            Dep::Outside(p, bodies) => content(p).1 == bodies.hash,
            // What changed needs a parse to tell: the engine's `Linter::holds`.
            Dep::Part(parts, _) => content(&parts.path).1 == parts.hash,
            Dep::IsFile(p, b) => file_exists(p) == *b,
            Dep::IsDir(p, b) => directory_exists(p) == *b,
            Dep::Link(p, h) => link_hash(resolve_link(p).as_deref()) == *h,
            Dep::List(p, h) => listing(p).1 == *h,
            Dep::Discovered(found) => discovery(found.name).is_some_and(|d| walk(d, &found.dir, 1).1 == found.hash),
            Dep::Requested(request, hash) => request_walk(request).map_or(MISSING, |(_, current)| current) == *hash,
            // The graph and the index are the engine's: `Linter::holds`.
            Dep::Module(..) | Dep::Indexed(..) => false,
            Dep::Mentions(m) => {
                let (text, hash) = content(&m.path);
                hash == m.hash || text.is_some_and(|t| t.contains(&*m.needle)) == m.found
            }
            Dep::Env(read) => env_hash(&read.name) == read.hash,
        }
    }
}

/// Environment variable `name`'s value hashed ([`MISSING`] when unset), as
/// a program this process starts would see it; noted among the variables
/// this process read ([`env_reads`]).
pub fn env_hash(name: &str) -> u64 {
    let hash = std::env::var_os(name).map_or(MISSING, |value| hash_bytes(value.as_encoded_bytes()).max(1));
    env_read_set().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(name.into(), hash);
    hash
}

fn env_read_set() -> &'static std::sync::Mutex<std::collections::BTreeMap<String, u64>> {
    static READ: OnceLock<std::sync::Mutex<std::collections::BTreeMap<String, u64>>> = OnceLock::new();
    READ.get_or_init(Default::default)
}

/// Every variable [`env_hash`] read so far, by name, with its hash.
pub fn env_reads() -> Vec<(String, u64)> {
    env_read_set().lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().map(|(name, hash)| (name.clone(), *hash)).collect()
}

/// The hash of something that is not there.
pub const MISSING: u64 = 0;

/// The hash of `path`'s bytes on disk, editor buffers aside (what a program
/// the engine runs sees), unrecorded.
pub fn disk_hash(path: &Path) -> u64 {
    let bytes = std::fs::read(path);
    touch_read(path, bytes.is_ok());
    bytes.map_or(MISSING, |bytes| hash_bytes(&bytes))
}

// ---- command reports ---------------------------------------------------------------

/// Names the file a dxlint running inside a command (one a config declares)
/// reports to: which dxlint it is, then each file it read. The command's
/// answer came partly from that dxlint, so it holds only while those do.
pub const COMMAND_REPORT: &str = "DXLINT_COMMAND_REPORT";
const REPORTED_BUILD: &str = "dxlint ";

/// This executable's bytes hashed: equal for every copy of one build. A
/// dxlint that cannot read itself gets one no other process has.
pub fn build_hash() -> u64 {
    static HASH: OnceLock<u64> = OnceLock::new();
    *HASH.get_or_init(|| std::env::current_exe().ok().and_then(|exe| std::fs::read(exe).ok())
        .map_or_else(|| std::process::id().into(), |bytes| hash_bytes(&bytes)))
}

/// Writes a [`COMMAND_REPORT`] file: the build first, then each path once.
struct Reporter {
    file: std::fs::File,
    sent: HashSet<PathBuf>,
}

impl Reporter {
    fn open(path: &Path) -> Option<Reporter> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?;
        file.write_all(format!("{REPORTED_BUILD}{:x}\n", build_hash()).as_bytes()).ok()?;
        Some(Reporter { file, sent: HashSet::new() })
    }

    fn send(&mut self, path: &Path) {
        use std::io::Write;
        if self.sent.contains(path) { return }
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
        // One write per line: nested dxlints may append to one file at once.
        if self.file.write_all(format!("{}\n", absolute.display()).as_bytes()).is_ok() {
            self.sent.insert(path.to_owned());
        }
    }
}

/// Tells the command this process runs inside, if any, that its answer
/// depends on the file at `path`.
pub fn report_input(path: &Path) {
    static REPORTER: OnceLock<Option<std::sync::Mutex<Reporter>>> = OnceLock::new();
    let reporter = REPORTER.get_or_init(|| Reporter::open(Path::new(&std::env::var_os(COMMAND_REPORT)?)).map(std::sync::Mutex::new));
    if let Some(reporter) = reporter {
        reporter.lock().unwrap_or_else(std::sync::PoisonError::into_inner).send(path);
    }
}

/// What the dxlints inside a command reported ([`report_input`]).
#[derive(Debug, Default, PartialEq)]
pub struct Report {
    /// Their build ([`build_hash`]); [`MISSING`] when they differ.
    pub build: Option<u64>,
    pub inputs: Vec<PathBuf>,
}

/// Reads the report at `path` and removes it.
pub fn take_report(path: &Path) -> Report {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let _ = std::fs::remove_file(path);
    let mut report = Report::default();
    for line in text.lines().filter(|line| !line.is_empty()) {
        match line.strip_prefix(REPORTED_BUILD) {
            Some(hex) => {
                let build = u64::from_str_radix(hex, 16).unwrap_or(MISSING);
                report.build = Some(if report.build.is_none_or(|seen| seen == build) { build } else { MISSING });
            }
            None => report.inputs.push(PathBuf::from(line)),
        }
    }
    report.inputs.sort();
    report.inputs.dedup();
    report
}

pub fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish().max(1)
}

// ---- recording ---------------------------------------------------------------

/// What some work read: its own deps, plus the reads of the shared answers
/// it used (kept whole: many lints share them), plus its scans.
#[derive(Debug, Default)]
pub struct Reads {
    pub deps: Vec<Dep>,
    pub groups: Vec<Arc<Reads>>,
    pub scans: Vec<Arc<Scan>>,
    /// [`Reads::names`], once.
    pub names: std::sync::OnceLock<Names>,
}

/// The file names some reads (their groups and scans too) read, as blooms:
/// a check against a few changed files skips reads that name none of them.
#[derive(Clone, Copy, Debug, Default)]
pub struct Names {
    /// Names of files whose text was read.
    pub texts: u64,
    /// Names of files whose existence was read.
    pub files: u64,
    /// Whether a directory's listing (or a walk below it) was read.
    pub dirs: bool,
    /// Whether an import graph was read: any changed file may matter.
    pub modules: bool,
}

impl Names {
    /// The bloom bit of file name `name`.
    pub fn bit(path: &Path) -> u64 {
        use std::hash::BuildHasher;
        1 << (crate::fx_hash::FxBuild::default().hash_one(path.file_name()) % 64)
    }
}

/// A lookup over many files that asked each one only `test` (a program's
/// globals, its ambient modules): it holds while every file reads the same,
/// or passes `test` as it reads now. The listing that chose the files holds
/// while every file added below it passes too (only a check against known
/// changes can tell which were added: see the engine's `Stale`).
#[derive(Debug)]
pub struct Scan {
    /// The scanned files' [`Dep::Text`] reads, and as groups the listing's
    /// reads that chose them (nothing else): one listing chooses the files
    /// of many scans, so they share it ([`Scan::files`]).
    pub files: Arc<Reads>,
    pub test: ScanTest,
}

/// What a [`Scan`] asked each file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ScanTest {
    /// It declares no ambient module of `classes`: its text holds none of
    /// `hints` (when there are some), or it opens no module scope of those
    /// classes (the engine answers that, see `Linter::passes`).
    Ambient { hints: Box<[Box<str>]>, classes: u64 },
    /// It declares no module scope of `classes` answering for module `name`:
    /// its text holds none of `hints` (when there are some), or none of its
    /// module scopes is named so (the engine answers that, see
    /// `Linter::passes`).
    Declares { name: Box<str>, classes: u64, hints: Box<[Box<str>]> },
    /// None of its module scopes of `classes` augments `target`: its text
    /// holds none of `hints` (when there are some), or none of its scopes
    /// has a source that profile `settings`, in the program at `anchor`,
    /// resolves to `target` (the engine answers that, see `Linter::passes`).
    Augments { settings: u32, anchor: DepPath, target: DepPath, classes: u64, hints: Box<[Box<str>]> },
    /// It cannot declare global `name`: its text holds none of `hints`, and
    /// lacks `name` or never mentions it as a global (the engine answers
    /// that, see `Linter::passes`).
    Global { name: Box<str>, hints: Box<[Box<str>]> },
    /// It pulls in the same files as before: the specifiers profile
    /// `settings`' patterns find in it hash as `found` says per file (the
    /// engine answers that, see `Linter::passes`).
    Pulls {
        settings: u32,
        anchor: DepPath,
        found: Box<[(DepPath, u64)]>,
        required: Box<[(DepPath, Box<[Box<str>]>)]>,
    },
}

impl Scan {
    /// Scanned files: their `texts` reads and the `listing` that chose them.
    pub fn files(texts: Vec<Dep>, listing: &Arc<Reads>) -> Arc<Reads> {
        let groups = if listing.is_empty() { Vec::new() } else { vec![listing.clone()] };
        Arc::new(Reads { deps: texts, groups, ..Default::default() })
    }

    /// Whether every scanned file reads the same or passes the test now;
    /// `passes(path)` answers for a changed file.
    pub fn holds(&self, passes: impl Fn(&Path) -> bool) -> bool {
        !self.files.any(&mut |dep| !(dep.holds() || dep.reads_text() && passes(dep.path())))
    }
}

/// An answer and its dependencies; every consumer records those reads.
#[derive(Clone)]
pub struct Cached<T> {
    pub value: T,
    pub reads: Arc<Reads>,
}

impl<T: Clone> Cached<T> {
    pub fn compute(f: impl FnOnce() -> T) -> Self {
        let (value, reads) = track(f);
        Cached { value, reads: Arc::new(reads) }
    }

    pub fn get(&self) -> T {
        self.as_ref().clone()
    }

    pub fn as_ref(&self) -> &T {
        note_group(&self.reads);
        &self.value
    }
}

impl Reads {
    pub fn is_empty(&self) -> bool {
        self.deps.is_empty() && self.groups.is_empty() && self.scans.is_empty()
    }

    /// Whether these reads (groups too) only ask which files exist: no
    /// texts, modules or scans.
    pub fn only_lists(&self) -> bool {
        let names = self.names();
        names.texts == 0 && !names.modules && self.scans_free()
    }

    fn scans_free(&self) -> bool {
        self.scans.is_empty() && self.groups.iter().all(|group| group.scans_free())
    }

    /// Whether these reads (groups and scans too) never ask which files
    /// exist.
    pub fn lists_nothing(&self) -> bool {
        let names = self.names();
        names.files == 0 && !names.dirs && !names.modules
    }

    /// The file names these reads read.
    pub fn names(&self) -> Names {
        *self.names.get_or_init(|| {
            let mut names = Names::default();
            for dep in &self.deps {
                match dep {
                    Dep::Text(path, _) | Dep::Outside(path, _) => names.texts |= Names::bit(path),
                    Dep::Part(parts, _) => names.texts |= Names::bit(&parts.path),
                    Dep::Mentions(m) => names.texts |= Names::bit(&m.path),
                    Dep::IsFile(path, _) => names.files |= Names::bit(path),
                    Dep::IsDir(..) | Dep::List(..) | Dep::Discovered(..) | Dep::Requested(..) | Dep::Link(..) => names.dirs = true,
                    Dep::Module(..) | Dep::Indexed(..) => names.modules = true,
                    Dep::Env(..) => {}
                }
            }
            for inner in self.groups.iter().map(|group| group.names()).chain(self.scans.iter().map(|scan| scan.files.names())) {
                names.texts |= inner.texts;
                names.files |= inner.files;
                names.dirs |= inner.dirs;
                names.modules |= inner.modules;
            }
            names
        })
    }

    /// Whether `f` is true for any dep, looking into each group once (and
    /// into no scan: a scan's files are read only for its test).
    pub fn any(&self, f: &mut impl FnMut(&Dep) -> bool) -> bool {
        self.any_in(f, &mut HashSet::new())
    }

    fn any_in(&self, f: &mut impl FnMut(&Dep) -> bool, seen: &mut HashSet<*const Reads>) -> bool {
        self.deps.iter().any(&mut *f) || self.groups.iter().any(|g| seen.insert(Arc::as_ptr(g)) && g.any_in(f, seen))
    }

    /// Whether every dep and scan holds, looking into each group and scan
    /// once.
    pub fn holds(&self, dep: &mut impl FnMut(&Dep) -> bool, scan: &mut impl FnMut(&Scan) -> bool) -> bool {
        self.holds_in(dep, scan, &mut HashSet::new())
    }

    fn holds_in(&self, dep: &mut impl FnMut(&Dep) -> bool, scan: &mut impl FnMut(&Scan) -> bool, seen: &mut HashSet<*const ()>) -> bool {
        self.deps.iter().all(&mut *dep)
            && self.scans.iter().all(|s| !seen.insert(Arc::as_ptr(s).cast()) || scan(s))
            && self.groups.iter().all(|g| !seen.insert(Arc::as_ptr(g).cast()) || g.holds_in(dep, scan, seen))
    }
}

#[derive(Default)]
struct Frame {
    /// This frame's [`frame_id`].
    id: u64,
    /// Fx-hashed: deterministic order, so recorded reads need no sort.
    deps: crate::fx_hash::FxHashSet<Dep>,
    groups: Vec<Arc<Reads>>,
    /// `groups` by address: shared answers are used many times per frame.
    group_set: crate::fx_hash::FxHashSet<*const Reads>,
    scans: Vec<Arc<Scan>>,
    scan_set: crate::fx_hash::FxHashSet<*const Scan>,
}

thread_local! {
    static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
    static FRAME_IDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Whether a [`track`] frame is active on this thread.
#[inline]
pub fn is_tracking() -> bool {
    FRAMES.with(|f| !f.borrow().is_empty())
}

/// The innermost [`track`] frame on this thread, unique among every frame
/// this thread opened; 0 with none. Skipping a read already recorded is
/// safe only within one frame: each keeps its own.
#[inline]
pub fn frame_id() -> u64 {
    FRAMES.with(|f| f.borrow().last().map_or(0, |frame| frame.id))
}

/// Runs `f`, returning what it read. An enclosing `track` does not see
/// these reads, unless they are passed on with [`note_group`].
pub fn track<R>(f: impl FnOnce() -> R) -> (R, Reads) {
    /// Pops the frame if `f` panics.
    struct Unwinding(bool);
    impl Drop for Unwinding {
        fn drop(&mut self) {
            if self.0 {
                FRAMES.with(|f| f.borrow_mut().pop());
                crate::parts::end();
            }
        }
    }
    let id = FRAME_IDS.with(|ids| { ids.set(ids.get() + 1); ids.get() });
    FRAMES.with(|f| f.borrow_mut().push(Frame { id, ..Frame::default() }));
    crate::parts::begin();
    let mut unwinding = Unwinding(true);
    let r = f();
    unwinding.0 = false;
    let parts = crate::parts::end();
    let mut frame = FRAMES.with(|f| f.borrow_mut().pop()).unwrap_or_default();
    // One question often reads the same of many files (a global name's
    // absence in every library file): those reads share one copy.
    let mut distinct: Vec<Arc<crate::parts::PartReads>> = Vec::new();
    for (owner, read) in parts {
        // Owners name their unit's interned path.
        frame.deps.insert(match owner.parts() {
            Some(parts) => Dep::Part(parts, match distinct.iter().find(|kept| ***kept == read) {
                Some(kept) => kept.clone(),
                None => {
                    let read = Arc::new(read);
                    distinct.push(read.clone());
                    read
                }
            }),
            None => Dep::Text(owner.path.clone(), owner.hash),
        });
    }
    let deps: Vec<Dep> = frame.deps.into_iter().collect();
    (r, Reads { deps, groups: frame.groups, scans: frame.scans, ..Default::default() })
}

/// Records a read for the innermost `track`, if any.
pub fn note(dep: Dep) {
    FRAMES.with(|f| {
        if let Some(frame) = f.borrow_mut().last_mut() {
            frame.deps.insert(dep);
        }
    });
}

/// Records the reads a shared answer was computed from, when work uses it.
pub fn note_group(group: &Arc<Reads>) {
    if group.is_empty() {
        return;
    }
    FRAMES.with(|f| {
        if let Some(frame) = f.borrow_mut().last_mut() {
            if frame.group_set.insert(Arc::as_ptr(group)) {
                frame.groups.push(group.clone());
            }
        }
    });
}

/// Runs `f`, splitting what it read: which files exist (listing reads, for
/// a [`Scan`] over the listed files to hold: a new file then breaks only
/// lookups it could change), and the rest, for the caller to note. Groups
/// wholly of one kind stay shared groups of that part.
pub fn track_listing<R>(f: impl FnOnce() -> R) -> (R, Arc<Reads>, Arc<Reads>) {
    let (r, reads) = track(f);
    let mut kept = Reads::default();
    let (mut listing, mut listed) = (Vec::new(), Vec::new());
    let mut seen = HashSet::new();
    // Deduplicated by hash (interned paths hash by address), not sorted:
    // ordering compares paths component by component, and a program's
    // list reads thousands of them.
    let mut once = crate::fx_hash::FxHashSet::default();
    let mut stack = vec![&reads];
    while let Some(next) = stack.pop() {
        for dep in &next.deps {
            if !once.insert(dep) { continue }
            if dep.reads_text() { kept.deps.push(dep.clone()) } else { listing.push(dep.clone()) }
        }
        kept.scans.extend(next.scans.iter().cloned());
        for group in next.groups.iter().filter(|group| seen.insert(Arc::as_ptr(group))) {
            if group.only_lists() { listed.push(group.clone()) }
            else if group.lists_nothing() { kept.groups.push(group.clone()) }
            else { stack.push(&**group) }
        }
    }
    (r, Arc::new(kept), Arc::new(Reads { deps: listing, groups: listed, ..Default::default() }))
}

/// `reads` sharing every group and scan with equal ones already kept: a
/// long-lived host keeps each file's reads, and files linted in different
/// runs hold the same shared answers' reads as separate copies otherwise.
/// Kept reads are copied into the allocator's lasting pool: the lint that
/// made them frees all of its own memory.
pub fn kept(reads: Reads) -> Arc<Reads> {
    keep(Arc::new(reads))
}

fn keep(reads: Arc<Reads>) -> Arc<Reads> {
    let _owner = crate::alloc::heap::Owner::enter(crate::alloc::heap::KEPT);
    crate::alloc::lasting(|| {
        let mut kept = KEPT.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
        kept.sweep();
        let mut seen = crate::fx_hash::FxHashMap::default();
        kept.reads(reads, &mut seen)
    })
}

static KEPT: OnceLock<std::sync::Mutex<Kept>> = OnceLock::new();

/// Whether this process keeps every file's reads ([`kept`]).
static HOST_KEEPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This process keeps every file's reads: run-shared answers' reads are
/// kept as they are made ([`shared`]), so files share them, not copies.
pub fn host_keeps_reads() {
    HOST_KEEPS.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The reads of a run-shared answer, as every file using it notes them:
/// the kept copy when this process keeps reads.
pub fn shared(reads: Arc<Reads>) -> Arc<Reads> {
    if !HOST_KEEPS.load(std::sync::atomic::Ordering::Relaxed) || reads.is_empty() { return reads }
    keep(reads)
}

/// What [`kept`] reads hold now, by dep kind: for `DXLINT_HEAP_STATS`.
pub fn kept_census() -> String {
    let Some(kept) = KEPT.get() else { return String::new() };
    let kept = kept.lock().unwrap_or_else(|e| e.into_inner());
    const KINDS: [&str; 13] = ["text", "is file", "is dir", "list", "discovered", "requested", "outside", "part", "module", "link", "mentions", "indexed", "env"];
    let (mut held, mut groups, mut scans, mut deps) = (0usize, 0usize, 0usize, [0usize; KINDS.len()]);
    for reads in kept.groups.values().flatten().filter_map(std::sync::Weak::upgrade) {
        held += 1;
        groups += reads.groups.len();
        scans += reads.scans.len();
        for dep in &reads.deps {
            deps[match dep {
                Dep::Text(..) => 0, Dep::IsFile(..) => 1, Dep::IsDir(..) => 2, Dep::List(..) => 3,
                Dep::Discovered(..) => 4, Dep::Requested(..) => 5, Dep::Outside(..) => 6, Dep::Part(..) => 7, Dep::Module(..) => 8,
                Dep::Link(..) => 9, Dep::Mentions(..) => 10, Dep::Indexed(..) => 11, Dep::Env(..) => 12,
            }] += 1;
        }
    }
    let kinds: Vec<String> = KINDS.iter().zip(deps).filter(|(_, count)| *count > 0).map(|(kind, count)| format!("{kind} {count}")).collect();
    format!("kept reads: {held} sets ({} bytes a dep), {groups} group links, {scans} scan links, deps: {}", std::mem::size_of::<Dep>(), kinds.join(", "))
}

/// Kept groups and scans by content hash; children are compared by
/// address, being kept first.
#[derive(Default)]
struct Kept {
    groups: crate::fx_hash::FxHashMap<u64, Vec<std::sync::Weak<Reads>>>,
    scans: crate::fx_hash::FxHashMap<u64, Vec<std::sync::Weak<Scan>>>,
    part_reads: crate::fx_hash::FxHashMap<u64, Vec<std::sync::Weak<crate::parts::PartReads>>>,
    /// The kept groups by address (a live one at an address is that one).
    held: crate::fx_hash::FxHashMap<usize, std::sync::Weak<Reads>>,
    entries: usize,
    sweep_at: usize,
}

impl Kept {
    /// Drops entries nothing holds any more, whenever they doubled.
    fn sweep(&mut self) {
        if self.entries < self.sweep_at { return }
        self.groups.retain(|_, list| { list.retain(|weak| weak.strong_count() > 0); !list.is_empty() });
        self.scans.retain(|_, list| { list.retain(|weak| weak.strong_count() > 0); !list.is_empty() });
        self.part_reads.retain(|_, list| { list.retain(|weak| weak.strong_count() > 0); !list.is_empty() });
        self.held.retain(|_, weak| weak.strong_count() > 0);
        self.entries = self.groups.values().map(Vec::len).sum::<usize>() + self.scans.values().map(Vec::len).sum::<usize>()
            + self.part_reads.values().map(Vec::len).sum::<usize>();
        self.sweep_at = (self.entries * 2).max(4096);
    }

    /// The kept copy of `read`, shared by every kept read equal to it.
    fn part_reads(&mut self, read: &Arc<crate::parts::PartReads>) -> Arc<crate::parts::PartReads> {
        use std::hash::BuildHasher;
        let key = crate::fx_hash::FxBuild::default().hash_one(&**read);
        let list = self.part_reads.entry(key).or_default();
        if let Some(found) = list.iter().filter_map(std::sync::Weak::upgrade).find(|held| **held == **read) { return found }
        let _owner = crate::alloc::heap::Owner::enter(crate::alloc::heap::PART_READS);
        let copy = Arc::new((**read).clone());
        list.push(Arc::downgrade(&copy));
        self.entries += 1;
        copy
    }

    fn reads(&mut self, reads: Arc<Reads>, seen: &mut crate::fx_hash::FxHashMap<*const Reads, Arc<Reads>>) -> Arc<Reads> {
        if let Some(found) = seen.get(&Arc::as_ptr(&reads)) { return found.clone() }
        // Already kept (a run-shared answer's, see `shared`): as it is.
        if self.held.get(&(Arc::as_ptr(&reads) as usize)).is_some_and(|held| held.strong_count() > 0) { return reads }
        let groups: Vec<Arc<Reads>> = reads.groups.iter().map(|group| self.reads(group.clone(), seen)).collect();
        let scans: Vec<Arc<Scan>> = reads.scans.iter().map(|scan| self.scan(scan, seen)).collect();
        let mut hasher = crate::fx_hash::FxHasher::default();
        // Paths are interned: their addresses hash much faster than their
        // components, and a path that is not interned only misses sharing.
        for dep in &reads.deps {
            std::mem::discriminant(dep).hash(&mut hasher);
            let path = match dep {
                Dep::Requested(request, _) => { std::ptr::hash(Arc::as_ptr(request), &mut hasher); continue }
                Dep::Module(ask, _) => { std::ptr::hash(Arc::as_ptr(ask), &mut hasher); continue }
                Dep::Indexed(read) => { read.hash(&mut hasher); continue }
                Dep::Env(read) => { read.hash(&mut hasher); continue }
                Dep::Text(path, _) | Dep::IsFile(path, _) | Dep::IsDir(path, _) | Dep::List(path, _) | Dep::Outside(path, _)
                    | Dep::Link(path, _) => path,
                Dep::Discovered(found) => &found.dir,
                Dep::Part(parts, _) => &parts.path,
                Dep::Mentions(m) => &m.path,
            };
            Arc::as_ptr(&path.0).cast::<u8>().hash(&mut hasher);
        }
        for group in &groups { Arc::as_ptr(group).hash(&mut hasher) }
        for scan in &scans { Arc::as_ptr(scan).hash(&mut hasher) }
        let key = hasher.finish();
        let same = |held: &Reads| held.deps == reads.deps
            && held.groups.len() == groups.len() && held.groups.iter().zip(&groups).all(|(a, b)| Arc::ptr_eq(a, b))
            && held.scans.len() == scans.len() && held.scans.iter().zip(&scans).all(|(a, b)| Arc::ptr_eq(a, b));
        let held = self.groups.get(&key).and_then(|list| list.iter().filter_map(std::sync::Weak::upgrade).find(|held| same(held)));
        let found = held.unwrap_or_else(|| {
            // Many answers read the same parts of a file: one copy each.
            let deps = reads.deps.iter().map(|dep| match dep {
                Dep::Part(parts, read) => Dep::Part(parts.clone(), self.part_reads(read)),
                dep => dep.clone(),
            }).collect();
            let found = Arc::new(Reads { deps, groups, scans, ..Default::default() });
            self.groups.entry(key).or_default().push(Arc::downgrade(&found));
            self.held.insert(Arc::as_ptr(&found) as usize, Arc::downgrade(&found));
            self.entries += 1;
            found
        });
        seen.insert(Arc::as_ptr(&reads), found.clone());
        found
    }

    fn scan(&mut self, scan: &Arc<Scan>, seen: &mut crate::fx_hash::FxHashMap<*const Reads, Arc<Reads>>) -> Arc<Scan> {
        let files = self.reads(scan.files.clone(), seen);
        let mut hasher = crate::fx_hash::FxHasher::default();
        Arc::as_ptr(&files).hash(&mut hasher);
        scan.test.hash(&mut hasher);
        let list = self.scans.entry(hasher.finish()).or_default();
        if let Some(found) = list.iter().filter_map(std::sync::Weak::upgrade).find(|held| Arc::ptr_eq(&held.files, &files) && held.test == scan.test) {
            return found;
        }
        let found = Arc::new(Scan { files, test: scan.test.clone() });
        list.push(Arc::downgrade(&found));
        self.entries += 1;
        found
    }
}

/// Records a scan for the innermost `track`, if any.
pub fn note_scan(scan: &Arc<Scan>) {
    FRAMES.with(|f| {
        if let Some(frame) = f.borrow_mut().last_mut() {
            if frame.scan_set.insert(Arc::as_ptr(scan)) {
                frame.scans.push(scan.clone());
            }
        }
    });
}

// ---- editor buffers ----------------------------------------------------------------

#[derive(Default)]
struct Buffers {
    texts: HashMap<PathBuf, Arc<str>>,
    /// Files that read as absent whatever is on disk (`hide_file`).
    hidden: std::collections::HashSet<PathBuf>,
    /// Child reference counts include descendants: inserting `a/b.ts`
    /// supplies `a` in its parent without scanning all open files.
    directories: HashMap<PathBuf, HashMap<OsString, usize>>,
    /// Every path this process ever read through an overlay: results saved
    /// from them may say what no disk listing shows ([`ever_overlaid`]).
    ever: std::collections::HashSet<PathBuf>,
    /// Recent overlay mutations `(seq, path, stayed)`, capped so incremental
    /// staleness checks can skip rescanning disk on single-file edits.
    history: std::collections::VecDeque<(u64, PathBuf, bool)>,
}

const OVERLAY_HISTORY_KEPT: usize = 256;

impl Buffers {
    fn index(&mut self, path: &Path, add: bool) {
        let mut child = path;
        while let (Some(parent), Some(name)) = (child.parent(), child.file_name()) {
            if add {
                *self.directories.entry(parent.to_path_buf()).or_default().entry(name.to_os_string()).or_default() += 1;
            } else if let Some(children) = self.directories.get_mut(parent) {
                if let Some(count) = children.get_mut(name) {
                    *count -= 1;
                    if *count == 0 {
                        children.remove(name);
                    }
                }
                if children.is_empty() {
                    self.directories.remove(parent);
                }
            }
            child = parent;
        }
    }

    fn files_under(&self, dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut dirs = vec![dir.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            if let Some(children) = self.directories.get(&dir) {
                for name in children.keys() {
                    let path = dir.join(name);
                    if self.texts.contains_key(&path) {
                        files.push(path.clone());
                    }
                    if self.directories.contains_key(&path) {
                        dirs.push(path);
                    }
                }
            }
        }
        files.sort_unstable();
        files
    }
}

/// Counts overlay changes ([`overlays_changed`]).
static OVERLAYS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn buffers() -> &'static RwLock<Buffers> {
    static BUFFERS: OnceLock<RwLock<Buffers>> = OnceLock::new();
    BUFFERS.get_or_init(Default::default)
}

/// Changes [`buffers`], counted in [`overlays_changed`] once done.
fn change_buffers(path: &Path, stayed: bool, change: impl FnOnce(&mut Buffers)) {
    let mut guard = buffers().write().expect("buffers lock");
    change(&mut guard);
    let seq = OVERLAYS.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
    guard.history.push_back((seq, path.to_path_buf(), stayed));
    if guard.history.len() > OVERLAY_HISTORY_KEPT {
        guard.history.pop_front();
    }
}

/// Changes so far to what files read as through overlays: equal counts
/// mean no buffer was set, dropped or hidden in between.
pub fn overlays_changed() -> u64 {
    OVERLAYS.load(std::sync::atomic::Ordering::Acquire)
}

/// Every path whose overlay changed after `since`, with whether it stayed
/// present throughout; `None` when the log no longer reaches back to `since`.
pub fn overlays_changed_since(since: u64) -> Option<Vec<(PathBuf, bool)>> {
    let now = overlays_changed();
    if now == since {
        return Some(Vec::new());
    }
    if now < since {
        return None;
    }
    let guard = buffers().read().ok()?;
    let newer: Vec<_> = guard.history.iter().filter(|(seq, ..)| *seq > since).collect();
    if newer.len() as u64 != now.saturating_sub(since) {
        return None;
    }
    let mut changed: Vec<(PathBuf, bool)> = Vec::new();
    for (_, path, stayed) in newer {
        match changed.iter_mut().find(|(seen, _)| seen == path) {
            Some((_, all)) => *all &= *stayed,
            None => changed.push((path.clone(), *stayed)),
        }
    }
    Some(changed)
}

/// From now on, `path` reads as `text` (an unsaved editor buffer).
pub fn set_buffer(path: &Path, text: &str) {
    let existed = path.is_file();
    change_buffers(path, existed, |buffers| {
        buffers.ever.insert(path.to_path_buf());
        if buffers.texts.insert(path.to_path_buf(), text.into()).is_none() {
            buffers.index(path, true);
        }
    });
}

/// Every path a buffer or [`hide_file`] ever overlaid in this process.
pub fn ever_overlaid() -> Vec<PathBuf> {
    buffers().read().map(|buffers| buffers.ever.iter().cloned().collect()).unwrap_or_default()
}

/// When this process started looking at files: [`mark_started`] at its
/// start, else the first ask.
pub fn started() -> std::time::SystemTime {
    *STARTED.get_or_init(std::time::SystemTime::now)
}

/// Records now as [`started`], before anything is read.
pub fn mark_started() {
    started();
}

static STARTED: OnceLock<std::time::SystemTime> = OnceLock::new();

/// `path` reads from disk again, also when it was hidden.
pub fn drop_buffer(path: &Path) {
    change_buffers(path, false, |buffers| {
        if buffers.texts.remove(path).is_some() {
            buffers.index(path, false);
        }
        buffers.hidden.remove(path);
    });
}

pub fn buffer(path: &Path) -> Option<Arc<str>> {
    buffers().read().ok()?.texts.get(path).cloned()
}

/// From now on, `path` reads as absent, whatever is on disk.
pub fn hide_file(path: &Path) {
    change_buffers(path, false, |buffers| {
        buffers.ever.insert(path.to_path_buf());
        buffers.hidden.insert(path.to_path_buf());
    });
}

/// `path`'s overlay, if any: `Some(Some(text))` for a buffer, `Some(None)`
/// for a hidden file; `None` reads the disk.
pub fn overlaid(path: &Path) -> Option<Option<Arc<str>>> {
    match overlay(path) {
        Overlay::Text(text) => Some(Some(text)),
        Overlay::Hidden => Some(None),
        Overlay::Disk => None,
    }
}

/// What a path reads as over the disk.
enum Overlay {
    Text(Arc<str>),
    Hidden,
    Disk,
}

fn overlay(path: &Path) -> Overlay {
    let Ok(buffers) = buffers().read() else { return Overlay::Disk };
    match buffers.texts.get(path) {
        Some(text) => Overlay::Text(text.clone()),
        None if buffers.hidden.contains(path) => Overlay::Hidden,
        None => Overlay::Disk,
    }
}

// ---- unchanged runs ----------------------------------------------------------------

/// Every directory whose entries this process asked the disk about, and
/// whether a file there was read (else only names were probed or listed).
/// When each of them lists as it did ([`dirs_stamp`]), nothing a run read
/// can have changed. Never cleared: another run in this process only makes
/// the set stricter.
/// Keyed by path (component-wise: `a/b` and `a\b` are one directory).
fn touched() -> &'static std::sync::Mutex<crate::fx_hash::FxHashMap<PathBuf, bool>> {
    static TOUCHED: OnceLock<std::sync::Mutex<crate::fx_hash::FxHashMap<PathBuf, bool>>> = OnceLock::new();
    TOUCHED.get_or_init(Default::default)
}

fn touch(dir: &Path, read: bool) {
    // Resolution probes many names in one folder in a row.
    thread_local! {
        static LAST: RefCell<(std::ffi::OsString, bool)> = RefCell::default();
    }
    let dir = dir.as_os_str();
    let repeat = LAST.with(|last| {
        let mut last = last.borrow_mut();
        if last.0.as_os_str() == dir && (last.1 || !read) { return true }
        dir.clone_into(&mut last.0);
        last.1 = read;
        false
    });
    if repeat { return }
    let mut touched = touched().lock().expect("touched directories");
    match touched.get_mut(Path::new(dir)) {
        Some(was) => *was |= read,
        None => { touched.insert(PathBuf::from(dir), read); }
    }
}

/// A file read: what its directory holds counts, lengths and times too.
fn touch_parent(path: &Path) {
    if let Some(dir) = path.parent() { touch(dir, true) }
}

/// A read that found a file counts its length and time; one that found
/// nothing only its name (`C:\package.json` missing must not tie a run to
/// `C:\pagefile.sys`).
fn touch_read(path: &Path, found: bool) {
    if found { touch_parent(path) } else { touch_probed(path) }
}

/// A name probed: only which entries its directory has counts.
fn touch_probed(path: &Path) {
    if let Some(dir) = path.parent() { touch(dir, false) }
}

/// A listed directory: its entries, and whether it is there at all.
fn touch_listed(dir: &Path) {
    touch(dir, false);
    touch_probed(dir);
}

fn touch_walked(entry: &ignore::DirEntry) {
    if entry.file_type().is_some_and(|kind| kind.is_dir()) { touch(entry.path(), false) }
}

/// Records that a caller outside this module read files of `dir` (a walk
/// of the files to lint, a config's own files).
pub fn touch_dir(dir: &Path) {
    touch(dir, true);
    touch_probed(dir);
}

/// Records `dir`'s ancestors as listed: a walk from `dir` reads their
/// ignore files ([`dir_listings`] keeps those files' lengths and times).
pub fn touch_walk_root(dir: &Path) {
    for ancestor in dir.ancestors() { touch(ancestor, false) }
}

/// Records `dir` and every directory below it, files read (the library a
/// config reads).
pub fn touch_tree(dir: &Path) {
    touch_dir(dir);
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) { touch_tree(&entry.path()) }
    }
}

/// The directories touched so far, sorted, each with whether a file there
/// was read.
pub fn touched_dirs() -> Vec<(PathBuf, bool)> {
    let mut dirs: Vec<(PathBuf, bool)> = touched().lock().expect("touched directories").iter().map(|(dir, read)| (dir.clone(), *read)).collect();
    dirs.sort_unstable();
    dirs
}

/// One entry of a directory as [`dir_listings`] saw it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Listed {
    pub name: String,
    pub kind: ListedKind,
    /// A file's length and modified time (100 ns ticks) in a directory
    /// whose files were read, else 0; where a link leads, by hash.
    pub len: u64,
    pub modified: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ListedKind {
    File,
    Directory,
    Link,
    /// The directory could not be listed (a file there, no access): the
    /// one entry, its name the error kind.
    Unlistable,
}

/// How each of `dirs` lists now (one listing per directory, no file
/// opened), sorted by name: entries whose name starts with `skip` don't
/// count. With them, the newest modified time among the files seen and the
/// directories themselves (an entry added or removed moves its
/// directory's) when `times`, and what has it. `None` when a listed entry
/// can't be read. `dirs` sorted: a directory whose listed parent lacks it
/// is missing without asking the disk (resolution probes many such).
pub fn dir_listings(dirs: &[(PathBuf, bool)], skip: &str, times: bool) -> Option<(Vec<Vec<Listed>>, (std::time::SystemTime, PathBuf))> {
    let missing = || vec![Listed { name: format!("{:?}", std::io::ErrorKind::NotFound), kind: ListedKind::Unlistable, len: 0, modified: 0 }];
    let mut at: crate::fx_hash::FxHashMap<&Path, usize> = crate::fx_hash::FxHashMap::default();
    at.reserve(dirs.len());
    for (idx, (dir, _)) in dirs.iter().enumerate() {
        at.insert(dir.as_path(), idx);
    }
    // Only parents that actually have a child in `dirs` need a lowercase lookup set.
    let mut is_parent = vec![false; dirs.len()];
    let mut by_depth: Vec<(usize, usize)> = Vec::with_capacity(dirs.len());
    for (idx, (dir, _)) in dirs.iter().enumerate() {
        if let Some(&parent_idx) = dir.parent().and_then(|p| at.get(p)) {
            is_parent[parent_idx] = true;
        }
        by_depth.push((dir.components().count(), idx));
    }
    by_depth.sort_unstable();

    let mut listings: Vec<Vec<Listed>> = vec![Vec::new(); dirs.len()];
    let mut parent_names: Vec<Option<crate::fx_hash::FxHashSet<String>>> = vec![None; dirs.len()];
    let mut parent_missing = vec![false; dirs.len()];
    let mut newest = (std::time::SystemTime::UNIX_EPOCH, PathBuf::new());

    let read_one = |dir: &Path, read: bool| -> Option<(Vec<Listed>, (std::time::SystemTime, PathBuf))> {
        let mut local_newest = (std::time::SystemTime::UNIX_EPOCH, PathBuf::new());
        if times {
            if let Some(modified) = std::fs::metadata(dir).ok().and_then(|metadata| metadata.modified().ok()) {
                if modified > local_newest.0 { local_newest = (modified, dir.to_path_buf()) }
            }
        }
        let listed = match std::fs::read_dir(dir) {
            Ok(listed) => listed,
            // A file, a folder this user may not read: what reads there met.
            Err(error) => {
                return Some((vec![Listed { name: format!("{:?}", error.kind()), kind: ListedKind::Unlistable, len: 0, modified: 0 }], local_newest));
            }
        };
        let mut entries = Vec::new();
        for entry in listed {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(skip) { continue }
            let kind = entry.file_type().ok()?;
            let ticks = |modified: std::time::SystemTime| modified.duration_since(std::time::UNIX_EPOCH).map_or(0, |since| u64::try_from(since.as_nanos() / 100).unwrap_or(u64::MAX));
            // An ignore file decides what a walk of the directory finds.
            let ignores = name == ".gitignore" || name == ".ignore";
            let (kind, len, modified) = if kind.is_file() && !read && !ignores {
                (ListedKind::File, 0, 0)
            } else if kind.is_file() {
                let metadata = entry.metadata().ok()?;
                let modified = metadata.modified().ok()?;
                if modified > local_newest.0 { local_newest = (modified, entry.path()) }
                (ListedKind::File, metadata.len(), ticks(modified))
            } else if kind.is_symlink() {
                // Where a link leads, and a file it leads to as for a file.
                let target = std::fs::read_link(entry.path()).ok()?;
                let to = hash_bytes(target.as_os_str().as_encoded_bytes());
                match std::fs::metadata(entry.path()) {
                    Ok(metadata) if metadata.is_file() => {
                        let modified = metadata.modified().ok()?;
                        if modified > local_newest.0 { local_newest = (modified, entry.path()) }
                        (ListedKind::Link, to ^ metadata.len().rotate_left(17), ticks(modified))
                    }
                    _ => (ListedKind::Link, to, 0),
                }
            } else {
                (ListedKind::Directory, 0, 0)
            };
            entries.push(Listed { name, kind, len, modified });
        }
        entries.sort_unstable();
        Some((entries, local_newest))
    };

    let mut pos = 0;
    while pos < by_depth.len() {
        let depth = by_depth[pos].0;
        let end = by_depth[pos..].partition_point(|&(d, _)| d == depth) + pos;
        let mut to_read = Vec::new();
        for &(_, idx) in &by_depth[pos..end] {
            let (dir, _) = &dirs[idx];
            let lacked = dir.parent().zip(dir.file_name()).and_then(|(parent, name)| {
                let &pidx = at.get(parent)?;
                if parent_missing[pidx] { return Some(true) }
                let names = parent_names[pidx].as_ref()?;
                let lacked = match name.to_str() {
                    Some(s) if s.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) => !names.contains(s),
                    _ => !names.contains(&name.to_string_lossy().to_lowercase()),
                };
                Some(lacked)
            }).unwrap_or(false);
            if lacked {
                listings[idx] = missing();
                if is_parent[idx] { parent_missing[idx] = true; }
            } else {
                to_read.push(idx);
            }
        }
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8).min(to_read.len());
        let mut results: Vec<(usize, Option<(Vec<Listed>, (std::time::SystemTime, PathBuf))>)> = if workers <= 1 || to_read.len() <= 8 {
            to_read.iter().map(|&idx| (idx, read_one(&dirs[idx].0, dirs[idx].1))).collect()
        } else {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let failed = std::sync::atomic::AtomicBool::new(false);
            let chunks: Vec<Vec<(usize, Option<(Vec<Listed>, (std::time::SystemTime, PathBuf))>)>> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..workers).map(|_| scope.spawn(|| {
                    let mut out = Vec::new();
                    loop {
                        if failed.load(std::sync::atomic::Ordering::Relaxed) { break }
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&idx) = to_read.get(i) else { break };
                        let res = read_one(&dirs[idx].0, dirs[idx].1);
                        if res.is_none() { failed.store(true, std::sync::atomic::Ordering::Relaxed); }
                        out.push((idx, res));
                    }
                    out
                })).collect();
                handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
            });
            let mut merged: Vec<_> = chunks.into_iter().flatten().collect();
            merged.sort_unstable_by_key(|(idx, _)| *idx);
            merged
        };
        for (idx, res) in results.drain(..) {
            let (entries, local_newest) = res?;
            if local_newest.0 > newest.0 { newest = local_newest; }
            if is_parent[idx] {
                match entries.as_slice() {
                    [Listed { kind: ListedKind::Unlistable, name: why, .. }] if why == "NotFound" || why == "NotADirectory" => {
                        parent_missing[idx] = true;
                    }
                    [Listed { kind: ListedKind::Unlistable, .. }] => {}
                    _ => {
                        parent_names[idx] = Some(entries.iter().map(|e| e.name.to_lowercase()).collect());
                    }
                }
            }
            listings[idx] = entries;
        }
        pos = end;
    }
    Some((listings, newest))
}

/// Records `dirs` as consulted by this run (a run relying on their being
/// unchanged since an earlier one depends on them as that one did).
pub fn touch_again(dirs: &[(PathBuf, bool)]) {
    for (dir, read) in dirs { touch(dir, *read) }
}

/// What is at each of `paths` now: kind, and a file's length and modified
/// time (single files a run depends on outside the directories it lists).
pub fn paths_stamp(paths: &[PathBuf]) -> u64 {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    for path in paths {
        path.hash(&mut hash);
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => (1u8, metadata.len(), metadata.modified().ok()).hash(&mut hash),
            Ok(_) => 2u8.hash(&mut hash),
            Err(_) => 0u8.hash(&mut hash),
        }
    }
    hash.finish()
}

// ---- reading -----------------------------------------------------------------------

fn text(path: &Path) -> Option<Arc<str>> {
    match overlay(path) {
        Overlay::Text(text) => Some(text),
        Overlay::Hidden => None,
        Overlay::Disk => {
            let text = std::fs::read_to_string(path).ok();
            touch_read(path, text.is_some());
            if text.is_some() { report_input(path) }
            text.map(Into::into)
        }
    }
}

/// A file's text and its hash ([`MISSING`] when unreadable).
fn content(path: &Path) -> (Option<Arc<str>>, u64) {
    match overlay(path) {
        Overlay::Text(text) => {
            let hash = buffer_hash(&text);
            (Some(text), hash)
        }
        Overlay::Hidden => (None, MISSING),
        Overlay::Disk => {
            let text: Option<Arc<str>> = std::fs::read_to_string(path).ok().map(Into::into);
            touch_read(path, text.is_some());
            if text.is_some() { report_input(path) }
            let hash = text.as_deref().map_or(MISSING, |t| hash_bytes(t.as_bytes()));
            (text, hash)
        }
    }
}

/// Reads files ahead on background threads so a later read finds them in the
/// system's file cache: a cold file is mostly waiting (tens of milliseconds
/// where a scanner checks each one), which these threads do instead, several
/// at once.
/// Nothing they read is recorded or kept.
#[derive(Default)]
pub struct Warmer {
    queue: OnceLock<Option<std::sync::mpsc::Sender<PathBuf>>>,
    stopped: Arc<std::sync::atomic::AtomicBool>,
}

/// Reads a [`Warmer`] keeps in flight.
const WARMING_READS: usize = 4;

impl Warmer {
    pub fn warm(&self, path: &Path) {
        let queue = self.queue.get_or_init(|| {
            let (sender, paths) = std::sync::mpsc::channel::<PathBuf>();
            let paths = Arc::new(std::sync::Mutex::new(paths));
            let started = (0..WARMING_READS).filter(|_| {
                let (paths, stopped) = (paths.clone(), self.stopped.clone());
                std::thread::Builder::new().name("dxlint-warm".into()).spawn(move || loop {
                    let Ok(path) = paths.lock().map_err(drop).and_then(|paths| paths.recv().map_err(drop)) else { break };
                    if stopped.load(std::sync::atomic::Ordering::Relaxed) { break }
                    if let Ok(mut file) = std::fs::File::open(&path) { let _ = std::io::copy(&mut file, &mut std::io::sink()); }
                }).is_ok()
            }).count();
            (started > 0).then_some(sender)
        });
        if let Some(sender) = queue { let _ = sender.send(path.to_owned()); }
    }

    /// Lets the threads read what is queued and end, instead of stopping them.
    pub fn detach(mut self) {
        drop(self.queue.take());
    }
}

impl Drop for Warmer {
    fn drop(&mut self) {
        if self.queue.get().is_some() { self.stopped.store(true, std::sync::atomic::Ordering::Relaxed) }
    }
}

/// An open buffer's text hash, kept for the last buffer asked on this
/// thread (an editor's checks ask about the edited file's many times).
fn buffer_hash(text: &Arc<str>) -> u64 {
    thread_local! {
        static LAST: RefCell<Option<(Arc<str>, u64)>> = const { RefCell::new(None) };
    }
    LAST.with(|last| {
        let mut last = last.borrow_mut();
        if let Some((kept, hash)) = &*last {
            if Arc::ptr_eq(kept, text) { return *hash }
        }
        let hash = hash_bytes(text.as_bytes());
        *last = Some((text.clone(), hash));
        hash
    })
}

/// Whether a file exists (an open buffer counts), unrecorded.
pub fn exists_unrecorded(path: &Path) -> bool {
    file_exists(path)
}

fn file_exists(path: &Path) -> bool {
    match overlay(path) {
        Overlay::Text(_) => true,
        Overlay::Hidden => false,
        Overlay::Disk => disk_kind(path) == DiskKind::File,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DiskKind { Missing, File, Directory }

/// What is at `path`. Module resolution probes thousands of paths: on Windows
/// `Path::is_file` opens each one, where its attributes are a far cheaper ask.
fn disk_kind(path: &Path) -> DiskKind {
    touch_probed(path);
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn GetFileAttributesW(name: *const u16) -> u32;
        }
        const INVALID: u32 = u32::MAX;
        const DIRECTORY: u32 = 0x10;
        const REPARSE_POINT: u32 = 0x400;
        /// Longer paths need the verbatim form `std` builds.
        const SHORT_PATH: usize = 240;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        if wide.len() < SHORT_PATH {
            // SAFETY: `wide` is a live nul-terminated UTF-16 string.
            let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
            if attributes == INVALID { return DiskKind::Missing }
            if attributes & REPARSE_POINT == 0 {
                return if attributes & DIRECTORY != 0 { DiskKind::Directory } else { DiskKind::File };
            }
        }
    }
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => DiskKind::File,
        Ok(metadata) if metadata.is_dir() => DiskKind::Directory,
        _ => DiskKind::Missing,
    }
}

/// A file's text, recorded.
pub fn read(path: &Path) -> Option<Arc<str>> {
    let (text, hash) = content(path);
    note(Dep::Text(dep_path(path), hash));
    text
}

/// A file's text and hash, unrecorded: for callers that record something
/// finer (a summary records its fingerprint).
pub fn read_unrecorded(path: &Path) -> (Option<Arc<str>>, u64) {
    content(path)
}

/// Up to `limit` bytes from the start of `path` on disk, unrecorded and past
/// any overlay: a small file a long-lived process polls that no lint result
/// depends on (a host's change token). `None` when it can't be read.
pub fn peek_unrecorded(path: &Path, limit: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::with_capacity(limit);
    std::fs::File::open(path).ok()?.take(limit as u64).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// What a file looks like without reading it, unrecorded: an open or held
/// buffer by its text, a disk file by its length and modified time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stamp {
    Missing,
    Buffer(u64),
    Disk(u64, Option<std::time::SystemTime>),
}

/// `path`'s [`Stamp`]: a long-lived process asks it to notice edits far
/// more cheaply than reading the file again.
pub fn stamp_unrecorded(path: &Path) -> Stamp {
    match overlay(path) {
        Overlay::Text(text) => Stamp::Buffer(buffer_hash(&text)),
        Overlay::Hidden => Stamp::Missing,
        Overlay::Disk => {
            touch_parent(path);
            match std::fs::metadata(path) {
                Ok(metadata) if metadata.is_file() => Stamp::Disk(metadata.len(), metadata.modified().ok()),
                _ => Stamp::Missing,
            }
        }
    }
}

/// Whether `path` is a file, unrecorded: for callers that record the
/// [`Dep::IsFile`] themselves (a run's shared probe).
pub fn is_file_unrecorded(path: &Path) -> bool {
    file_exists(path)
}

/// One directory's entries by name, read once: plain files, plain directories,
/// and names whose answer needs a real probe (links, entries of unknown type).
#[derive(Default)]
pub struct Listing {
    files: crate::fx_hash::FxHashSet<std::ffi::OsString>,
    dirs: crate::fx_hash::FxHashSet<std::ffi::OsString>,
    unsure: crate::fx_hash::FxHashSet<std::ffi::OsString>,
    /// Lowercased names, for case-insensitive file systems.
    folded: crate::fx_hash::FxHashSet<String>,
}

impl Listing {
    /// If the directory holds only plain files (no subdirectories or uncertain
    /// entries like symlinks), yields their names.
    pub fn flat_files(&self) -> Option<impl Iterator<Item = &std::ffi::OsStr>> {
        (self.dirs.is_empty() && self.unsure.is_empty()).then(|| self.files.iter().map(std::ffi::OsString::as_os_str))
    }

    /// If the directory holds no uncertain entries (like symlinks), yields its
    /// plain file names and plain subdirectory names.
    pub fn plain_entries(&self) -> Option<(&crate::fx_hash::FxHashSet<std::ffi::OsString>, &crate::fx_hash::FxHashSet<std::ffi::OsString>)> {
        self.unsure.is_empty().then_some((&self.files, &self.dirs))
    }
}

/// `dir`'s listing, unrecorded (empty when there is no such directory);
/// `None` when it cannot be read.
pub fn list_unrecorded(dir: &Path) -> Option<Listing> {
    let mut listing = Listing::default();
    touch_listed(dir);
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(listing),
        Err(_) => return None,
    };
    for entry in entries {
        let entry = entry.ok()?;
        let name = entry.file_name();
        listing.folded.insert(name.to_string_lossy().to_lowercase());
        match entry.file_type() {
            Ok(kind) if kind.is_file() => { listing.files.insert(name); }
            Ok(kind) if kind.is_dir() => { listing.dirs.insert(name); }
            _ => { listing.unsure.insert(name); }
        }
    }
    Some(listing)
}

/// `dir`'s listing like [`list_unrecorded`], but empty without touching the
/// disk when `listed` (the caller's memo of listings, itself built with this)
/// shows `dir`'s parent has no entry of its name: resolution asks after
/// `node_modules/<package>` under every folder, and opening each missing one
/// is the costly part.
pub fn list_known(dir: &Path, listed: &dyn Fn(&Path) -> Option<Arc<Listing>>) -> Option<Listing> {
    if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
        if listed(parent).is_some_and(|listing| lacks_entry(&listing, name)) { return Some(Listing::default()) }
    }
    list_unrecorded(dir)
}

/// The highest folder holding `path` that its listed parent surely lacks
/// ([`list_known`]'s test): a file probed under it is missing with it, so
/// one read of that folder stands for every such probe. `None` when the
/// folder holding `path` exists or may.
pub fn missing_ancestor(path: &Path, listed: &dyn Fn(&Path) -> Option<Arc<Listing>>) -> Option<PathBuf> {
    let mut missing = None;
    let mut dir = path.parent()?;
    while let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
        // An editor's buffers can hold files in a folder the disk lacks.
        if buffers().read().expect("buffers lock").directories.contains_key(dir) { break }
        // Windows drops a name's trailing dots and spaces when opening it
        // (`a/...` opens `a`): such a name is no folder a listing can rule out.
        if name.to_str().is_none_or(|name| name.ends_with(['.', ' '])) { break }
        if !listed(parent).is_some_and(|listing| lacks_entry(&listing, name)) { break }
        missing = Some(dir);
        dir = parent;
    }
    missing.map(Path::to_path_buf)
}

/// Whether `listing` surely has no entry `name`, even ignoring case.
fn lacks_entry(listing: &Listing, name: &std::ffi::OsStr) -> bool {
    if listing.files.contains(name) || listing.unsure.contains(name) { return false }
    match name.to_str() {
        // Most probed names are lowercase already: no copy to fold them.
        Some(name) if name.bytes().all(|byte| byte.is_ascii() && !byte.is_ascii_uppercase()) => !listing.folded.contains(name),
        _ => !listing.folded.contains(&name.to_string_lossy().to_lowercase()),
    }
}

/// Whether `path` is a file, unrecorded, answered from its directory's
/// `listing` where that is certain (an exact plain-file name, or no entry
/// of that name even ignoring case); a real probe otherwise.
pub fn is_file_listed(path: &Path, listing: &Listing) -> bool {
    match overlay(path) {
        Overlay::Text(_) => return true,
        Overlay::Hidden => return false,
        Overlay::Disk => {}
    }
    let Some(name) = path.file_name() else { return file_exists(path) };
    if listing.files.contains(name) { return true }
    if listing.dirs.contains(name) || lacks_entry(listing, name) { return false }
    file_exists(path)
}

pub fn is_file(path: &Path) -> bool {
    let found = file_exists(path);
    note(Dep::IsFile(dep_path(path), found));
    found
}

pub fn is_dir(path: &Path) -> bool {
    let found = directory_exists(path);
    note(Dep::IsDir(dep_path(path), found));
    found
}

/// Whether `path` is a directory, unrecorded.
pub fn is_dir_unrecorded(path: &Path) -> bool {
    directory_exists(path)
}

/// Whether `path` is a directory, unrecorded, answered from its parent's
/// `listing` where that is certain (an exact plain-dir name, or no entry
/// of that name even ignoring case); a real probe otherwise.
pub fn is_dir_listed(path: &Path, listing: &Listing) -> bool {
    if buffers().read().is_ok_and(|b| b.directories.contains_key(path)) {
        return true;
    }
    let Some(name) = path.file_name() else { return directory_exists(path) };
    if listing.dirs.contains(name) { return true }
    if listing.files.contains(name) || lacks_entry(listing, name) { return false }
    directory_exists(path)
}

/// Whether `path` may be a symlink or junction, from its parent directory's
/// `listing`. When `listing` holds no unsure entries (and `path`'s name is
/// normal), `path` is surely no link, so callers can skip `read_link`.
pub fn may_be_link(path: &Path, listing: &Listing) -> bool {
    let Some(name) = path.file_name() else { return true };
    if name.to_str().is_none_or(|name| name.ends_with(['.', ' '])) { return true }
    if listing.unsure.is_empty() { return false }
    if listing.unsure.contains(name) { return true }
    #[cfg(windows)]
    {
        let folded = name.to_string_lossy().to_lowercase();
        listing.unsure.iter().any(|entry| entry.to_string_lossy().to_lowercase() == folded)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Where the directory link (symlink or junction) at `dir` finally leads,
/// recorded; `None` when `dir` is no link.
pub fn link_target(dir: &Path) -> Option<PathBuf> {
    let target = resolve_link(dir);
    note(Dep::Link(dep_path(dir), link_hash(target.as_deref())));
    target
}

/// Where the directory link (symlink or junction) at `dir` finally leads,
/// unrecorded; `None` when `dir` is no link.
pub fn resolve_link_unrecorded(dir: &Path) -> Option<PathBuf> {
    resolve_link(dir)
}

/// Records a previously resolved directory link ([`Dep::Link`]).
pub fn note_link(dir: &Path, target: Option<&Path>) {
    note(Dep::Link(dep_path(dir), link_hash(target)));
}

fn link_hash(target: Option<&Path>) -> u64 {
    target.map_or(MISSING, |target| hash_bytes(target.as_os_str().as_encoded_bytes()))
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        Some(plain) if !plain.starts_with("UNC\\") => PathBuf::from(plain),
        _ => path,
    }
}

fn resolve_link(dir: &Path) -> Option<PathBuf> {
    /// Links to links, as far as a resolver follows them.
    const MAX_HOPS: usize = 8;
    let mut at = dir.to_path_buf();
    let mut followed = false;
    for _ in 0..MAX_HOPS {
        touch_probed(&at);
        let Ok(target) = std::fs::read_link(&at) else { break };
        // Junctions answer in the verbatim form (`\\?\C:\...`).
        let target = strip_verbatim(target);
        let joined = if target.is_absolute() {
            target
        } else {
            let parent = at.parent()?;
            // A relative symlink target resolves against the real parent
            // directory when an ancestor component is itself a link (e.g. a
            // linked package whose own `node_modules` holds a relative link).
            let base = if parent.ancestors().any(|anc| std::fs::read_link(anc).is_ok()) {
                std::fs::canonicalize(parent).ok().map(strip_verbatim).unwrap_or_else(|| parent.to_path_buf())
            } else {
                parent.to_path_buf()
            };
            base.join(target)
        };
        at = joined.components().fold(PathBuf::new(), |mut path, part| {
            match part {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => { path.pop(); }
                part => path.push(part),
            }
            path
        });
        followed = true;
    }
    followed.then_some(at)
}

fn directory_exists(path: &Path) -> bool {
    buffers().read().expect("buffers lock").directories.contains_key(path) || disk_kind(path) == DiskKind::Directory
}

fn listing(dir: &Path) -> (Vec<String>, u64) {
    touch_listed(dir);
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    {
        let buffers = buffers().read().expect("buffers lock");
        if let Some(children) = buffers.directories.get(dir) {
            names.extend(children.keys().map(|name| name.to_string_lossy().into_owned()));
        }
        if !buffers.hidden.is_empty() {
            names.retain(|name| !buffers.hidden.contains(&dir.join(name)) || buffers.texts.contains_key(&dir.join(name)));
        }
    }
    names.sort_unstable();
    names.dedup();
    let hash = if names.is_empty() && !directory_exists(dir) { MISSING } else { hash_bytes(names.join("\n").as_bytes()) };
    (names, hash)
}

/// A directory's entry names, sorted.
pub fn list(dir: &Path) -> Vec<String> {
    let (names, hash) = listing(dir);
    note(Dep::List(dep_path(dir), hash));
    names
}

// ---- discovery ---------------------------------------------------------------------

/// A search for the files below a directory that matter to every file
/// there (a program's inputs). Registered by name, so a recorded
/// [`Dep::Discovered`] can be checked again later.
pub struct Discovery {
    pub name: &'static str,
    /// A cheap test on the path, before the file is read.
    pub wanted: fn(&Path) -> bool,
    pub matches: fn(&Path, &str) -> bool,
}

fn discovery(name: &str) -> Option<&'static Discovery> {
    std::iter::once(&PROGRAM_FILES).find(|d| d.name == name)
}

static PROGRAM_FILES: Discovery = Discovery { name: "engine:program-inputs", wanted: |_| true, matches: |_, _| true };

pub fn requested(request: &DiscoveryRequest) -> Option<Vec<PathBuf>> {
    let found = request_walk(request);
    let hash = found.as_ref().map_or(MISSING, |(_, hash)| *hash);
    note(Dep::Requested(Arc::new(request.clone()), hash));
    found.map(|(paths, _)| paths)
}

/// Like [`requested`], answering single-filename probes (such as default
/// library lookups) from cached directory listings when certain, avoiding
/// repeated `GetFileAttributesW` syscalls and glob compilation.
pub fn requested_listed(request: &DiscoveryRequest, listed: &dyn Fn(&Path) -> Option<Arc<Listing>>) -> Option<Vec<PathBuf>> {
    if request.include.len() == 1 && request.exclude.is_empty() && request.extensions.is_empty() {
        let name = &*request.include[0];
        if !name.is_empty()
            && !name.contains(['*', '?', '[', ']', '{', '}', '/', '\\'])
            && buffers().read().ok().is_some_and(|b| b.texts.is_empty())
        {
            if let Some(listing) = listed(&request.root) {
                let name_os = std::ffi::OsStr::new(name);
                let found = if listing.files.contains(name_os) {
                    Some(vec![request.root.join(name)])
                } else if lacks_entry(&listing, name_os) {
                    Some(Vec::new())
                } else {
                    None
                };
                if let Some(found) = found {
                    touch_listed(&request.root);
                    touch_walk_root(&request.root);
                    let mut hash = std::collections::hash_map::DefaultHasher::new();
                    found.hash(&mut hash);
                    let hash = hash.finish().max(1);
                    note(Dep::Requested(Arc::new(request.clone()), hash));
                    return Some(found);
                }
            }
        }
    }
    requested(request)
}

fn request_globs(request: &DiscoveryRequest) -> Option<(crate::path_globs::PathGlobs, crate::path_globs::PathGlobs)> {
    let include = crate::path_globs::PathGlobs::new(request.include.iter().map(|glob| &**glob)).ok()?;
    let exclude = crate::path_globs::PathGlobs::new(request.exclude.iter().flat_map(|glob| [Some(&**glob), glob.strip_suffix("/**")].into_iter().flatten())).ok()?;
    Some((include, exclude))
}

/// Whether `path` passes `request`'s filters (gitignore aside).
fn request_wants(request: &DiscoveryRequest, (include, exclude): &(crate::path_globs::PathGlobs, crate::path_globs::PathGlobs), path: &Path) -> bool {
    let Some(rel) = path.strip_prefix(&request.root).ok() else { return false };
    let extension = request.extensions.is_empty() || request.extensions.iter().any(|ext| path.to_string_lossy().ends_with(&**ext));
    extension && (include.is_empty() || include.matches(rel)) && !exclude.matches(rel)
}

fn request_admits(request: &DiscoveryRequest, path: &Path) -> bool {
    request_globs(request).is_none_or(|globs| request_wants(request, &globs, path))
}

fn request_walk(request: &DiscoveryRequest) -> Option<(Vec<PathBuf>, u64)> {
    request_walk_probing(request, &disk_kind)
}

/// Whether a recorded request still finds what it found, `probe` answering
/// what is at a path: a caller checking many requests probes each path once.
pub fn request_holds(request: &DiscoveryRequest, hash: u64, probe: &dyn Fn(&Path) -> PathKind) -> bool {
    request_walk_probing(request, &|path| probe(path)).map_or(MISSING, |(_, current)| current) == hash
}

/// The current files matching `request`, using `probe` to inspect paths.
pub fn request_paths(request: &DiscoveryRequest, probe: &dyn Fn(&Path) -> PathKind) -> Option<Vec<PathBuf>> {
    request_walk_probing(request, &|path| probe(path)).map(|(paths, _)| paths)
}

/// What is at a path, for [`request_holds`]'s probe ([`path_kind`]).
pub type PathKind = DiskKind;

pub fn path_kind(path: &Path) -> PathKind {
    disk_kind(path)
}

fn request_walk_probing(request: &DiscoveryRequest, disk_kind: &dyn Fn(&Path) -> DiskKind) -> Option<(Vec<PathBuf>, u64)> {
    // What a walk finds depends on every name below the root, and on the
    // ignore files above it.
    touch_listed(&request.root);
    touch_walk_root(&request.root);
    let globs = request_globs(request)?;
    let exclude = globs.1.clone();
    let wanted = |path: &Path| request_wants(request, &globs, path);
    let mut found = Vec::new();
    // Includes naming files outright (a program's library files, one
    // request each) need no walk of their directory.
    let literal_files = request.include.iter().map(|glob| {
        if glob.is_empty() || glob.contains(['*', '?', '[', '{']) { return None }
        let path = glob.split('/').fold(request.root.clone(), |path, part| path.join(part));
        match disk_kind(&path) {
            DiskKind::File => Some(Some(path)),
            DiskKind::Missing => Some(None),
            DiskKind::Directory => None,
        }
    }).collect::<Option<Vec<_>>>();
    match disk_kind(&request.root) {
        DiskKind::Directory if literal_files.is_some() => {
            // As the walk would: no file below an excluded directory.
            let under_excluded = |path: &Path| path.strip_prefix(&request.root).is_ok_and(|rel| rel.ancestors().skip(1)
                .any(|dir| !dir.as_os_str().is_empty() && exclude.matches(dir)));
            found.extend(literal_files.into_iter().flatten().flatten().filter(|path| wanted(path) && !under_excluded(path)));
        }
        DiskKind::Directory => {
            let root = request.root.clone();
            let dirs_excluded = exclude.clone();
            let mut walker = ignore::WalkBuilder::new(&request.root);
            let mut overrides = ignore::overrides::OverrideBuilder::new(&request.root);
            // An override keeps ignored directories an include names, but ignores
            // everything else: only for includes that all name a directory.
            let literal_part = |glob: &str| !glob.split('/').next().unwrap_or_default().contains(['*', '?', '[', '{']);
            let named = if request.include.iter().all(|glob| literal_part(glob)) { &*request.include } else { &[] };
            for glob in named {
                let mut prefix = String::new();
                for part in glob.split('/').take_while(|part| !part.contains(['*', '?', '[', '{'])) {
                    if !prefix.is_empty() { prefix.push('/'); }
                    prefix.push_str(part);
                    overrides.add(&prefix).ok()?;
                }
                if !prefix.is_empty() {
                    overrides.add(&format!("{prefix}/**")).ok()?;
                }
            }
            walker.overrides(overrides.build().ok()?);
            walker.filter_entry(move |entry| entry.path().strip_prefix(&root).is_ok_and(|rel| !dirs_excluded.matches(rel)));
            touch_listed(&request.root);
            for entry in walker.build() {
                let entry = entry.ok()?;
                touch_walked(&entry);
                if entry.file_type().is_some_and(|kind| kind.is_file()) && wanted(entry.path()) { found.push(entry.into_path()); }
            }
        }
        DiskKind::Missing => {}
        DiskKind::File => return None,
    }
    let buffers = buffers().read().ok()?;
    found.extend(buffers.files_under(&request.root).into_iter().filter(|path| wanted(path)));
    found.sort_unstable();
    found.dedup();
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    found.hash(&mut hash);
    Some((found, hash.finish().max(1)))
}

/// A registered discovery's name with its `'static` lifetime (decoding a
/// cached [`Dep::Discovered`]).
pub fn discovery_name(name: &str) -> Option<&'static str> {
    discovery(name).map(|d| d.name)
}

/// The latest [`discover`] answer per discovery and directory, to tell
/// whether an edit changed it without walking again ([`discovery_changed`]).
type Walks = HashMap<(&'static str, PathBuf), Arc<HashSet<PathBuf>>>;

fn walks() -> &'static RwLock<Walks> {
    static WALKS: OnceLock<RwLock<Walks>> = OnceLock::new();
    WALKS.get_or_init(Default::default)
}

fn walk(d: &Discovery, dir: &Path, jobs: usize) -> (Vec<PathBuf>, u64) {
    let found_at = |path: &Path| (d.wanted)(path) && text(path).is_some_and(|text| (d.matches)(path, &text));
    touch_listed(dir);
    touch_walk_root(dir);
    let mut found = if jobs <= 1 {
        ignore::WalkBuilder::new(dir).build().flatten()
            .inspect(touch_walked)
            .filter(|entry| found_at(entry.path())).map(|entry| entry.into_path()).collect::<Vec<_>>()
    } else {
        let found = std::sync::Mutex::new(Vec::new());
        ignore::WalkBuilder::new(dir).threads(jobs).build_parallel().run(|| {
            Box::new(|entry| {
                if let Ok(entry) = entry {
                    touch_walked(&entry);
                    if found_at(entry.path()) {
                        found.lock().expect("discovered files").push(entry.into_path());
                    }
                }
                ignore::WalkState::Continue
            })
        });
        found.into_inner().expect("discovered files")
    };
    let buffers = buffers().read().expect("buffers lock");
    let mut seen: HashSet<PathBuf> = found.iter().cloned().collect();
    for path in buffers.files_under(dir) {
        if (d.wanted)(&path) && buffers.texts.get(&path).is_some_and(|text| (d.matches)(&path, text)) && seen.insert(path.clone()) {
            found.push(path);
        }
    }
    found.sort_unstable();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    found.hash(&mut h);
    let hash = h.finish();
    (found, hash)
}

/// The files below `dir` (gitignore respected) that `d` finds, in lexical
/// path order, including unsaved editor buffers; recorded.
pub fn discover(d: &'static Discovery, dir: &Path, jobs: usize) -> Vec<PathBuf> {
    let (found, hash) = walk(d, dir, jobs);
    walks().write().expect("walks lock").insert((d.name, dir.to_path_buf()), Arc::new(found.iter().cloned().collect()));
    note(Dep::Discovered(Arc::new(Discovered { name: d.name, dir: dep_path(dir), hash })));
    found
}

/// The walked directories whose [`discover`] answer for `d` the `changed`
/// files change: a file that starts or stops matching (or is created or
/// deleted as one).
pub fn discovery_changed(d: &Discovery, changed: &[PathBuf]) -> Vec<PathBuf> {
    let walks = walks().read().map(|w| w.clone()).unwrap_or_default();
    let matching: Vec<(&PathBuf, bool)> = changed.iter().map(|p| (p, (d.wanted)(p) && text(p).is_some_and(|t| (d.matches)(p, &t)))).collect();
    walks
        .into_iter()
        .filter(|((name, dir), known)| *name == d.name && matching.iter().any(|(p, now)| p.starts_with(dir) && *now != known.contains(*p)))
        .map(|((_, dir), _)| dir)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_names_the_build_once_and_each_read_once() {
        let path = std::env::temp_dir().join(format!("dxlint-report-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut reporter = Reporter::open(&path).expect("report file");
        for read in ["a.txt", "b.txt", "a.txt"] { reporter.send(Path::new(read)) }
        drop(reporter);
        // A second dxlint, of another build, reports to the same file.
        std::fs::write(&path, format!("{}dxlint {:x}\n", std::fs::read_to_string(&path).expect("report"), build_hash() ^ 1)).expect("append");
        let absolute = |name: &str| std::path::absolute(name).expect("absolute");
        assert_eq!(take_report(&path), Report { build: Some(MISSING), inputs: vec![absolute("a.txt"), absolute("b.txt")] });
        assert!(!path.exists(), "a taken report is removed");
        std::fs::write(&path, format!("dxlint {:x}\n", build_hash())).expect("report");
        assert_eq!(take_report(&path).build, Some(build_hash()));
    }

    #[test]
    fn disk_kind_tells_files_directories_and_missing_paths_apart() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(disk_kind(&root.join("Cargo.toml")) == DiskKind::File);
        assert!(disk_kind(&root.join("src")) == DiskKind::Directory);
        assert!(disk_kind(&root.join("no-such-entry")) == DiskKind::Missing);
        assert!(disk_kind(&root.join("Cargo.toml/below-a-file")) == DiskKind::Missing);
    }

    #[test]
    fn every_tracking_frame_has_its_own_id_and_the_outer_one_returns() {
        let ((outer, first, second, back), _) = track(|| {
            let outer = frame_id();
            let (first, _) = track(frame_id);
            let (second, _) = track(frame_id);
            (outer, first, second, frame_id())
        });
        assert!(outer != 0 && first != outer && second != outer && first != second);
        assert_eq!(back, outer);
        assert_eq!(frame_id(), 0);
    }

    #[test]
    fn kept_reads_share_equal_groups_made_by_separate_lints() {
        let path = dep_path(Path::new("/root/engine-kept/shared.ts"));
        // Two runs computing the same shared answer: equal reads, two copies.
        let answer = || Arc::new(Reads { deps: vec![Dep::Text(path.clone(), 7)], ..Default::default() });
        let file = |own: u64| Reads { deps: vec![Dep::Text(dep_path(Path::new("/root/engine-kept/own.ts")), own)], groups: vec![answer()], ..Default::default() };
        let (first, second) = (kept(file(1)), kept(file(2)));
        assert!(Arc::ptr_eq(&first.groups[0], &second.groups[0]));
        // A different answer stays its own.
        let other = kept(Reads { groups: vec![Arc::new(Reads { deps: vec![Dep::Text(path.clone(), 8)], ..Default::default() })], ..Default::default() });
        assert!(!Arc::ptr_eq(&first.groups[0], &other.groups[0]));
    }

    #[test]
    fn requested_discovery_replays_its_filters_and_tracks_membership() {
        let root = PathBuf::from("/root/engine-requested-inputs");
        let included = root.join("src/first.ts");
        let excluded = root.join("src/generated/skip.ts");
        let other = root.join("src/skip.json");
        let outside = root.join("outside/skip.ts");
        for path in [&included, &excluded, &other, &outside] { set_buffer(path, ""); }
        let request = DiscoveryRequest { root, include: vec!["src/**".into()], exclude: vec!["src/generated/**".into()], extensions: vec![".ts".into()] };
        let (paths, reads) = track(|| requested(&request).unwrap());
        assert_eq!(paths, vec![included.clone()]);
        assert!(reads.deps.iter().all(|dep| dep.holds()));
        set_buffer(&included, "changed text, same membership");
        assert!(reads.deps.iter().all(|dep| dep.holds()));
        let added = request.root.join("src/second.ts");
        set_buffer(&added, "");
        assert!(reads.deps.iter().any(|dep| !dep.holds()));
        for path in [&included, &excluded, &other, &outside, &added] { drop_buffer(path); }
    }

    #[test]
    fn a_directory_named_by_one_include_keeps_the_other_includes_files() {
        let dir = std::env::temp_dir().join(format!("dxlint-requested-mixed-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        let files = [dir.join("a/x.ts"), dir.join("b/y.ts")];
        for file in &files { std::fs::write(file, "").unwrap(); }
        let request = DiscoveryRequest { root: dir.clone(), include: vec!["**/*.ts".into(), "a/**/*.ts".into()], exclude: vec![], extensions: vec![] };
        let (paths, _) = track(|| requested(&request).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(paths.len(), 2, "{paths:?}");
    }

    #[test]
    fn exact_requested_files_override_ignores_without_widening_membership() {
        let dir = std::env::temp_dir().join(format!("dxlint-requested-files-{}", std::process::id()));
        let library = dir.join("node_modules/typescript/lib");
        std::fs::create_dir_all(&library).unwrap();
        std::fs::write(dir.join(".ignore"), "node_modules/\n").unwrap();
        std::fs::write(library.join(".ignore"), "*.d.ts\n").unwrap();
        let included = library.join("lib.es2023.d.ts");
        let other = library.join("lib.dom.d.ts");
        std::fs::write(&included, "").unwrap();
        std::fs::write(&other, "").unwrap();
        let requests = [
            DiscoveryRequest { root: dir.clone(), include: vec!["node_modules/typescript/lib/lib.es2023.d.ts".into()], exclude: vec![], extensions: vec![] },
            DiscoveryRequest { root: library.clone(), include: vec!["lib.es2023.d.ts".into()], exclude: vec![], extensions: vec![] },
        ];
        let (_, reads) = track(|| {
            for request in &requests { assert_eq!(requested(request), Some(vec![included.clone()])); }
            let subtree = DiscoveryRequest {
                root: dir.clone(), include: vec!["node_modules/typescript/lib/**".into()],
                exclude: vec!["node_modules/typescript/lib/lib.dom.d.ts".into()], extensions: vec![".d.ts".into()],
            };
            assert_eq!(requested(&subtree), Some(vec![included.clone()]));
        });
        assert!(reads.deps.iter().all(|dep| dep.holds()));
        std::fs::write(&included, "changed text").unwrap();
        assert!(reads.deps.iter().all(|dep| dep.holds()));
        std::fs::remove_file(&included).unwrap();
        assert!(reads.deps.iter().all(|dep| !dep.holds()));
        std::fs::remove_file(&other).unwrap();
        std::fs::remove_file(library.join(".ignore")).unwrap();
        std::fs::remove_file(dir.join(".ignore")).unwrap();
        std::fs::remove_dir(&library).unwrap();
        std::fs::remove_dir(library.parent().unwrap()).unwrap();
        std::fs::remove_dir(dir.join("node_modules")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn folders_their_parent_lacks_list_empty_and_present_ones_list_their_files() {
        struct Memo(std::cell::RefCell<HashMap<PathBuf, Option<Arc<Listing>>>>);
        impl Memo {
            fn get(&self, dir: &Path) -> Option<Arc<Listing>> {
                if let Some(known) = self.0.borrow().get(dir) { return known.clone() }
                let listing = list_known(dir, &|parent| self.get(parent)).map(Arc::new);
                self.0.borrow_mut().insert(dir.to_owned(), listing.clone());
                listing
            }
        }
        let dir = std::env::temp_dir().join(format!("dxlint-known-missing-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Present")).unwrap();
        std::fs::write(dir.join("Present").join("a.ts"), "a").unwrap();
        let memo = Memo(Default::default());
        let missing = dir.join("missing").join("node_modules").join("pkg");
        assert!(!is_file_listed(&missing.join("package.json"), &memo.get(&missing).unwrap()));
        assert!(is_file_listed(&dir.join("Present").join("a.ts"), &memo.get(&dir.join("Present")).unwrap()));
        // One read of the highest missing folder stands for probes inside it,
        // and holds while it stays missing; present folders and names the OS
        // would rewrite (`...` opens its parent on Windows) stand for none.
        let listed = |parent: &Path| memo.get(parent);
        let folder = missing_ancestor(&missing.join("package.json"), &listed).expect("a missing folder");
        assert_eq!(folder, dir.join("missing"));
        assert!(Dep::IsDir(dep_path(&folder), false).holds());
        assert_eq!(missing_ancestor(&dir.join("Present").join("b.ts"), &listed), None);
        assert_eq!(missing_ancestor(&dir.join("Present").join("...").join("b.ts"), &listed), None);
        if Path::new(&dir.to_string_lossy().to_uppercase()).is_dir() {
            // Case-insensitive file system: another casing names the same folder.
            assert!(is_file_listed(&dir.join("present").join("a.ts"), &memo.get(&dir.join("present")).unwrap()));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn hidden_files_read_as_absent_over_the_disk() {
        let dir = std::env::temp_dir().join(format!("dxlint-hidden-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("kept.ts"), "kept").unwrap();
        std::fs::write(dir.join("gone.ts"), "gone").unwrap();
        hide_file(&dir.join("gone.ts"));
        assert!(read(&dir.join("gone.ts")).is_none());
        assert!(!is_file(&dir.join("gone.ts")));
        assert!(!is_file_listed(&dir.join("gone.ts"), &list_unrecorded(&dir).unwrap()));
        assert_eq!(list(&dir), ["kept.ts"]);
        assert_eq!(read(&dir.join("kept.ts")).as_deref(), Some("kept"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn buffered_directories_merge_with_disk_and_invalidate_reads() {
        let dir = std::env::temp_dir().join(format!("dxlint-buffer-directories-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("disk.txt"), "").unwrap();
        let file = dir.join("virtual/nested/globals.d.ts");
        let other = dir.join("virtual/other.ts");
        set_buffer(&file, "declare const PackedGlobal: number;");
        set_buffer(&other, "export {};");
        set_buffer(&other, "export const replacement = 1;");
        set_buffer(&dir.join("disk.txt"), "buffer wins");
        let (_, reads) = track(|| {
            assert!(is_dir(&dir.join("virtual")));
            assert!(is_dir(&dir.join("virtual/nested")));
            assert_eq!(list(&dir), ["disk.txt", "virtual"]);
            assert_eq!(list(&dir.join("virtual")), ["nested", "other.ts"]);
        });
        assert!(reads.deps.iter().all(|dep| dep.holds()));
        assert!(reads.deps.iter().filter(|dep| matches!(dep, Dep::IsDir(..) | Dep::List(..))).all(|dep| dep.touches(&file)));
        drop_buffer(&file);
        assert!(!is_dir(&dir.join("virtual/nested")));
        assert!(reads.deps.iter().any(|dep| !dep.holds()));
        assert_eq!(list(&dir.join("virtual")), ["other.ts"]);
        drop_buffer(&other);
        assert!(!is_dir(&dir.join("virtual")));
        assert_eq!(list(&dir), ["disk.txt"]);
        drop_buffer(&dir.join("disk.txt"));
        std::fs::remove_file(dir.join("disk.txt")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn shared_reads_reach_their_users_as_groups() {
        let dir = std::env::temp_dir().join(format!("dxlint-reads-{}", std::process::id()));
        let file = dir.join("a.ts");
        let (_, shared) = track(|| is_file(&file));
        let shared = Arc::new(shared);
        let ((), reads) = track(|| {
            note_group(&shared);
            note_group(&shared);
            is_dir(&dir);
        });
        assert_eq!(reads.deps, vec![Dep::IsDir(dep_path(&dir), false)]);
        assert_eq!(reads.groups.len(), 1);
        assert!(reads.any(&mut |d| *d == Dep::IsFile(dep_path(&file), false)));
        // Outside any scope nothing is recorded (and nothing breaks).
        note(Dep::IsDir(dep_path(Path::new("x")), true));
    }

    #[test]
    fn buffers_read_instead_of_the_disk() {
        let path = std::env::temp_dir().join(format!("dxlint-buffer-{}.ts", std::process::id()));
        assert!(!Dep::IsFile(dep_path(&path), true).holds());
        set_buffer(&path, "declare global {}");
        let (text, reads) = track(|| read(&path));
        assert_eq!(text.as_deref(), Some("declare global {}"));
        assert!(reads.deps[0].holds() && Dep::IsFile(dep_path(&path), true).holds());
        drop_buffer(&path);
        assert!(!reads.deps[0].holds());
    }
}
