//! `definition` and `references` rules: where editors go to a node's
//! definition and what they list as its references. Like hovers they run
//! on request, never as linting.
//!
//! A `definition` rule answers places (`{ file, offset, end }`), or
//! `{ places, alias?, exported_as?, member?, spells? }`, or null. A
//! `references` rule answers the places themselves, or a search
//! `{ targets, names, files?, local?, member? }`: every node in the
//! candidate files spelling one of `names` whose definition is one of
//! `targets`. A search is sound or nothing: a spelling node whose
//! definition is unknown (no places), or one declaring another member while
//! `member` searches, makes the whole answer unknown, so the asker falls
//! back to another source.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use serde_json::Value;

use super::reads::{self, hash_bytes, Reads};
use super::{LintRun, Linter};
use crate::config::ast::RuleKind;
use crate::config::source::normalize_path;
use crate::fx_hash::FxHashMap;

/// `DXLINT_NAV_WHY=1`: logs why `references` returned `None` or how many candidate
/// files it checked, to stderr.
pub(super) fn nav_why() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DXLINT_NAV_WHY").is_some())
}

/// One seed specification `(matcher, field_label, optional_exact_text)` used
/// to discover locally renamed bindings in narrowed candidate files.
pub(super) type Seed = (u32, u16, Option<Box<str>>);

/// Above this many files to verify, a search answers unknown instead.
pub const MAX_CANDIDATE_FILES: usize = 2000;

/// Definition answers by cursor kept before [`NavCache`] starts over.
const OFFSETS_KEPT: usize = 2048;

/// Per-`(rel_path, name)` `definition` rule answers cached in memory across
/// asks and persisted in `.dxcache`. Each entry records the file's content hash
/// and the `Reads` its evaluation touched, so edits invalidate it soundly.
#[derive(Default)]
pub struct NavCache {
    by_name: RwLock<FxHashMap<(String, String), NavEntry>>,
    by_offset: RwLock<FxHashMap<(String, usize), OffsetEntry>>,
    dirty: AtomicBool,
}

#[derive(Clone)]
struct NavEntry {
    content: u64,
    defs: Arc<[Definition]>,
    reads: Arc<Reads>,
    verified_rev: Arc<AtomicU64>,
    verified_ov: Arc<AtomicU64>,
    fresh: bool,
}

#[derive(Clone)]
struct OffsetEntry {
    content: u64,
    revision: u64,
    places: Option<Arc<[Place]>>,
}

/// Exported fresh cache entry for `.dxcache`: `(rel, name, content, defs, reads)`.
pub(super) type FreshNavEntry = (String, String, u64, Arc<[Definition]>, Arc<Reads>);

impl NavCache {
    pub(super) fn has_fresh(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    pub(super) fn export_fresh(&self) -> Vec<FreshNavEntry> {
        let guard = self.by_name.read().expect("nav cache");
        guard.iter()
            .filter(|(_, entry)| entry.fresh)
            .map(|((rel, name), entry)| (rel.clone(), name.clone(), entry.content, entry.defs.clone(), entry.reads.clone()))
            .collect()
    }

    pub(super) fn clear_fresh(&self) {
        self.dirty.store(false, Ordering::Relaxed);
    }

    fn get_name(&self, linter: &Linter, run: &LintRun<'_>, rel: &str, name: &str, content: u64) -> Option<Arc<[Definition]>> {
        let rev = linter.revision();
        let ov = reads::overlays_changed();
        let found = {
            let guard = self.by_name.read().expect("nav cache");
            guard.get(&(rel.to_owned(), name.to_owned())).cloned()
        };
        if let Some(entry) = found {
            if entry.content == content {
                let prev_rev = entry.verified_rev.load(Ordering::Relaxed);
                let prev_ov = entry.verified_ov.load(Ordering::Relaxed);
                if prev_rev == rev && prev_ov == ov {
                    return Some(entry.defs);
                }
                if linter.reads_hold_since(prev_rev, prev_ov, &entry.reads) {
                    entry.verified_rev.store(rev, Ordering::Relaxed);
                    entry.verified_ov.store(ov, Ordering::Relaxed);
                    return Some(entry.defs);
                }
            }
        }
        if let Some((defs, reads)) = run.programs.nav_defs(linter, rel, name, content) {
            let defs: Arc<[Definition]> = defs.into();
            let entry = NavEntry {
                content,
                defs: defs.clone(),
                reads,
                verified_rev: Arc::new(AtomicU64::new(rev)),
                verified_ov: Arc::new(AtomicU64::new(ov)),
                fresh: false,
            };
            self.by_name.write().expect("nav cache").insert((rel.to_owned(), name.to_owned()), entry);
            return Some(defs);
        }
        None
    }

    fn put_name(&self, rel: String, name: String, content: u64, defs: Arc<[Definition]>, reads: Arc<Reads>, rev: u64) {
        let ov = reads::overlays_changed();
        self.by_name.write().expect("nav cache").insert(
            (rel, name),
            NavEntry {
                content,
                defs,
                reads,
                verified_rev: Arc::new(AtomicU64::new(rev)),
                verified_ov: Arc::new(AtomicU64::new(ov)),
                fresh: true,
            },
        );
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn get_offset(&self, linter: &Linter, rel: &str, offset: usize, content: u64) -> Option<Option<Vec<Place>>> {
        let rev = linter.revision();
        let entry = self.by_offset.read().expect("nav offset cache").get(&(rel.to_owned(), offset)).cloned()?;
        if entry.content != content || entry.revision != rev { return None }
        Some(entry.places.as_ref().map(|p| p.to_vec()))
    }

    fn put_offset(&self, rel: String, offset: usize, content: u64, places: Option<Vec<Place>>, rev: u64) {
        let mut guard = self.by_offset.write().expect("nav offset cache");
        if guard.len() > OFFSETS_KEPT { guard.clear() }
        guard.insert((rel, offset), OffsetEntry {
            content,
            revision: rev,
            places: places.map(Arc::from),
        });
    }
}

/// A byte range in a file.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Place {
    pub file: PathBuf,
    pub start: usize,
    pub end: usize,
}

/// The texts of a project's files, as whoever asks sees them.
pub trait Texts {
    fn text(&self, path: &Path) -> Option<Arc<str>>;
    /// Every file `linter` lints whose text may hold one of `names` (more
    /// is fine), or None when they can't be listed.
    fn holding(&self, linter: &Linter, names: &[String]) -> Option<Vec<PathBuf>>;
}

/// What a `definition` rule answered for one node.
#[derive(Clone, Debug, PartialEq)]
pub struct Definition {
    pub start: usize,
    pub end: usize,
    /// Empty: the rule matched the node but can't place what it names.
    pub places: Vec<Place>,
    /// The same thing's name in this file (`import { a as b }`).
    pub alias: Option<String>,
    /// Its name in files importing this one (`export { a as b }`).
    pub exported_as: Option<String>,
    /// The node declares a member of its name.
    pub member: bool,
    /// The name the node spells, when not its text (a quoted key).
    pub spells: Option<String>,
}

impl Definition {
    fn read(start: usize, end: usize, payload: &Value, root: &Path) -> Self {
        let text = |key: &str| payload.get(key).and_then(Value::as_str).map(str::to_owned);
        match payload {
            Value::Object(map) if map.contains_key("places") || map.contains_key("spells") => Definition {
                start, end,
                places: places(map.get("places"), root),
                alias: text("alias"),
                exported_as: text("exported_as"),
                member: payload["member"].as_bool().unwrap_or(false),
                spells: text("spells"),
            },
            Value::Null => Definition { start, end, places: Vec::new(), alias: None, exported_as: None, member: false, spells: None },
            other => Definition { start, end, places: places(Some(other), root), alias: None, exported_as: None, member: false, spells: None },
        }
    }

    /// The name this node spells in `text`.
    fn spelling<'t>(&'t self, text: &'t str) -> &'t str {
        self.spells.as_deref().unwrap_or_else(|| text.get(self.start..self.end).unwrap_or_default())
    }
}

/// A `{ file, offset, end }` object; `file` relative to `root` unless absolute.
fn place(value: &Value, root: &Path) -> Option<Place> {
    let path = Path::new(value["file"].as_str()?);
    let file = normalize_path(&if path.is_absolute() { path.to_path_buf() } else { root.join(path) });
    let start = value["offset"].as_u64()? as usize;
    let end = value["end"].as_u64().map_or(start, |end| end as usize);
    Some(Place { file, start, end })
}

fn places(value: Option<&Value>, root: &Path) -> Vec<Place> {
    match value {
        Some(Value::Array(items)) => items.iter().filter_map(|item| place(item, root)).collect(),
        Some(one) => place(one, root).into_iter().collect(),
        None => Vec::new(),
    }
}

/// Whether `byte` is an ASCII word byte (`A-Z`, `a-z`, `0-9`, `_`).
#[inline]
pub fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Where `needle` occurs in `haystack` as a whole word: a word byte at
/// either end of it may not touch another.
fn spelled_offsets<'a>(haystack: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    let (starts, ends) = (needle.first().is_some_and(|&byte| is_word_byte(byte)), needle.last().is_some_and(|&byte| is_word_byte(byte)));
    memchr::memmem::find_iter(haystack, needle).filter(move |&at| {
        !needle.is_empty()
            && (!starts || at == 0 || !is_word_byte(haystack[at - 1]))
            && (!ends || haystack.get(at + needle.len()).is_none_or(|&byte| !is_word_byte(byte)))
    })
}

/// Whether `haystack` holds `needle` as a whole word ([`spelled_offsets`]).
pub fn contains_spelled(haystack: &[u8], needle: &[u8]) -> bool {
    spelled_offsets(haystack, needle).next().is_some()
}

/// Every byte offset where one of `names` occurs in `text` as a whole word.
fn spelled_at(text: &str, names: &[String]) -> Vec<usize> {
    let mut offsets: Vec<usize> = names.iter().flat_map(|name| spelled_offsets(text.as_bytes(), name.as_bytes())).collect();
    offsets.sort_unstable();
    offsets.dedup();
    offsets
}

impl Linter {
    /// Whether this config declares any `definition` rule.
    pub fn has_definition(&self) -> bool {
        self.rules.iter().any(|rule| matches!(rule.kind, RuleKind::Definition))
    }

    /// Whether this config declares any `references` rule.
    pub fn has_references(&self) -> bool {
        self.rules.iter().any(|rule| matches!(rule.kind, RuleKind::References))
    }

    /// Whether any `definition` or `references` rule reads the symbol index.
    pub fn nav_reads_index(&self) -> bool {
        self.rules.iter().any(|rule| matches!(rule.kind, RuleKind::Definition | RuleKind::References) && rule.reads_index)
    }

    /// `kind`'s rule answers in `text`: per node, the one defined last, as
    /// `(start, end, payload)` in text order. With `offsets` (sorted), only
    /// nodes covering one of them.
    fn navigation_answers(&self, run: &LintRun<'_>, path: &Path, text: &str, kind: fn(&RuleKind) -> bool, offsets: Option<&[usize]>, seeds: &[Seed]) -> Vec<(usize, usize, Value)> {
        let only: Vec<bool> = self.rules.iter().map(|rule| kind(&rule.kind)).collect();
        if !only.contains(&true) || (offsets.is_some_and(<[usize]>::is_empty) && seeds.is_empty()) { return Vec::new() }
        let order: HashMap<&str, usize> = self.rules.iter().enumerate().map(|(i, rule)| (rule.name.as_str(), i)).collect();
        let found = match offsets {
            Some(offsets) => run.lint_only_at_with_seeds(path, text, &only, offsets, seeds),
            None => run.lint_only(path, text, &only),
        };
        let mut by_node: HashMap<(usize, usize), (usize, Value)> = HashMap::new();
        for found in found {
            let Ok(payload) = serde_json::from_str::<Value>(&found.message) else { continue };
            let rank = order.get(found.rule.as_str()).copied().unwrap_or(0);
            let slot = by_node.entry((found.start, found.end)).or_insert((rank, payload.clone()));
            if rank >= slot.0 { *slot = (rank, payload) }
        }
        let mut answers: Vec<(usize, usize, Value)> = by_node.into_iter().map(|((start, end), (_, payload))| (start, end, payload)).collect();
        answers.sort_by_key(|&(start, end, _)| (start, std::cmp::Reverse(end)));
        answers
    }

    /// Every node's `definition` answer in `text` (all nodes, or with
    /// `offsets` the innermost one covering each offset).
    pub fn definitions(&self, run: &LintRun<'_>, path: &Path, text: &str, offsets: Option<&[usize]>) -> Vec<Definition> {
        let answers = self.navigation_answers(run, path, text, |kind| matches!(kind, RuleKind::Definition), offsets, &[]);
        let all = answers.iter().map(|(start, end, payload)| Definition::read(*start, *end, payload, &self.root));
        let Some(offsets) = offsets else { return all.collect() };
        let all: Vec<Definition> = all.collect();
        let mut innermost: Vec<Definition> = Vec::new();
        for &offset in offsets {
            let covering = all.iter().filter(|d| d.start <= offset && offset <= d.end).min_by_key(|d| d.end - d.start);
            if let Some(found) = covering.filter(|found| !innermost.iter().any(|d| d.start == found.start && d.end == found.end)) {
                innermost.push(found.clone());
            }
        }
        innermost
    }

    /// `definition` answers for seed `(matcher, field, text?)` child nodes in
    /// `text`, cached in `NavCache` so repeated default-export queries reuse
    /// them across candidate files.
    fn cached_seed_definitions(&self, run: &LintRun<'_>, file: &Path, rel: &str, text: &str, content: u64, seeds: &[Seed], seed_key: &str) -> Vec<Definition> {
        if seeds.is_empty() { return Vec::new() }
        if let Some(defs) = self.nav_cache.get_name(self, run, rel, seed_key, content) {
            return defs.to_vec();
        }
        let rev = self.revision();
        let (computed, mut reads) = reads::track(|| {
            let answers = self.navigation_answers(run, file, text, |kind| matches!(kind, RuleKind::Definition), Some(&[]), seeds);
            answers.iter().map(|(start, end, payload)| Definition::read(*start, *end, payload, &self.root)).collect::<Vec<_>>()
        });
        let mut target_files: Vec<PathBuf> = computed.iter()
            .flat_map(|d| d.places.iter().map(|p| p.file.clone()))
            .filter(|p| p != file)
            .collect();
        target_files.sort_unstable();
        target_files.dedup();
        for target in target_files {
            let (_, hash) = run.programs.text(rev, &target);
            reads.deps.push(reads::Dep::Text(reads::dep_path(&target), hash));
        }
        if !computed.iter().any(|d| d.places.is_empty()) {
            self.nav_cache.put_name(rel.to_owned(), seed_key.to_owned(), content, computed.clone().into(), Arc::new(reads), rev);
        }
        computed
    }

    /// Where the node at `offset` is defined; None when unknown.
    pub fn definition(&self, run: &LintRun<'_>, path: &Path, text: &str, offset: usize) -> Option<Vec<Place>> {
        let rel = self.relative(path).to_string_lossy().replace('\\', "/");
        let content = hash_bytes(text.as_bytes());
        if let Some(cached) = self.nav_cache.get_offset(self, &rel, offset, content) {
            return cached;
        }
        let rev = self.revision();
        let places = self.definitions(run, path, text, Some(&[offset])).into_iter().next().map(|d| d.places).unwrap_or_default();
        let found = (!places.is_empty()).then_some(places);
        if found.is_some() {
            self.nav_cache.put_offset(rel, offset, content, found.clone(), rev);
        }
        found
    }

    /// Cached or freshly computed `definition` answers for `names` in `file`
    /// (already filtered to nodes spelling one of `names`).
    fn cached_definitions_for(&self, run: &LintRun<'_>, file: &Path, rel: &str, text: &str, content: u64, names: &[String]) -> Vec<Definition> {
        let rev = self.revision();
        let mut out = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        for name in names {
            if let Some(defs) = self.nav_cache.get_name(self, run, rel, name, content) {
                out.extend(defs.iter().cloned());
            } else {
                missing.push(name.clone());
            }
        }
        if missing.is_empty() {
            return out;
        }
        let offsets = spelled_at(text, &missing);
        if offsets.is_empty() {
            let empty_reads = Arc::new(Reads::default());
            for name in missing {
                self.nav_cache.put_name(rel.to_owned(), name, content, Arc::from([]), empty_reads.clone(), rev);
            }
            return out;
        }
        let (computed, mut reads) = reads::track(|| self.definitions(run, file, text, Some(&offsets)));
        // `Definition::places` stores exact byte offsets in target files:
        // a comment or blank line added to a target file shifts its offsets
        // even when structural `Dep::Part` reads still hold, so depend on
        // each referenced target file's exact text hash.
        let mut target_files: Vec<PathBuf> = computed.iter()
            .flat_map(|d| d.places.iter().map(|p| p.file.clone()))
            .filter(|p| p != file)
            .collect();
        target_files.sort_unstable();
        target_files.dedup();
        for target in target_files {
            let (_, hash) = run.programs.text(rev, &target);
            reads.deps.push(reads::Dep::Text(reads::dep_path(&target), hash));
        }
        let reads = Arc::new(reads);
        for name in &missing {
            let matched: Vec<Definition> = computed.iter()
                .filter(|d| d.spelling(text) == name.as_str())
                .cloned()
                .collect();
            if !matched.iter().any(|d| d.places.is_empty()) {
                self.nav_cache.put_name(rel.to_owned(), name.clone(), content, matched.clone().into(), reads.clone(), rev);
            }
            out.extend(matched);
        }
        out
    }

    /// Every node's `references` answer in `text`, raw, in text order.
    pub fn reference_answers(&self, run: &LintRun<'_>, path: &Path, text: &str) -> Vec<(usize, usize, Value)> {
        self.navigation_answers(run, path, text, |kind| matches!(kind, RuleKind::References), None, &[])
    }

    /// The references of the node at `offset`, sorted; None when unknown or
    /// `cancelled`.
    #[allow(clippy::too_many_arguments)]
    pub fn references(&self, run: &LintRun<'_>, path: &Path, text: &str, offset: usize, include_declaration: bool, texts: &(dyn Texts + Sync), cancelled: &(dyn Fn() -> bool + Sync)) -> Option<Vec<Place>> {
        let answers = self.navigation_answers(run, path, text, |kind| matches!(kind, RuleKind::References), Some(&[offset]), &[]);
        let (_, _, answer) = match answers.into_iter().filter(|(start, end, _)| *start <= offset && offset <= *end).min_by_key(|(start, end, _)| end - start) {
            Some(found) => found,
            None => {
                if nav_why() { eprintln!("dxlint nav: {}@{offset} -> rule returned null/no match", self.relative(path).display()); }
                return None;
            }
        };
        if nav_why() && answer.is_null() {
            eprintln!("dxlint nav: {}@{offset} -> rule returned explicit null", self.relative(path).display());
        }
        self.resolve_references(run, path, &answer, include_declaration, texts, cancelled)
    }

    /// What a `references` answer lists (see the module docs).
    pub fn resolve_references(&self, run: &LintRun<'_>, path: &Path, answer: &Value, include_declaration: bool, texts: &(dyn Texts + Sync), cancelled: &(dyn Fn() -> bool + Sync)) -> Option<Vec<Place>> {
        let root = &self.root;
        let mut found = match answer {
            Value::Array(_) => places(Some(answer), root),
            Value::Object(search) => {
                let targets = places(search.get("targets"), root);
                let names: Vec<String> = search.get("names").and_then(Value::as_array).into_iter().flatten()
                    .filter_map(Value::as_str).filter(|name| !name.is_empty()).map(str::to_owned).collect();
                if targets.is_empty() || names.is_empty() { return None }
                let files: Option<Vec<PathBuf>> = search.get("files").and_then(Value::as_array).map(|files| files.iter().filter_map(Value::as_str)
                    .map(|file| { let file = Path::new(file); normalize_path(&if file.is_absolute() { file.to_path_buf() } else { root.join(file) }) })
                    .collect());
                let mut seed_key = String::new();
                let seeds: Vec<Seed> = search.get("seed").and_then(Value::as_array).into_iter().flatten()
                    .filter_map(|pair| {
                        let arr = pair.as_array()?;
                        let matcher_name = arr.first()?.as_str()?;
                        let field_name = arr.get(1)?.as_str()?;
                        let matcher = self.grammar.matcher(matcher_name)?;
                        let label = self.grammar.labels.get(field_name)?;
                        let text = arr.get(2).and_then(Value::as_str).map(Box::<str>::from);
                        if seed_key.is_empty() { seed_key.push_str("\0seed:"); } else { seed_key.push(','); }
                        seed_key.push_str(matcher_name);
                        seed_key.push('.');
                        seed_key.push_str(field_name);
                        if let Some(t) = text.as_deref() {
                            seed_key.push('=');
                            seed_key.push_str(t);
                        }
                        Some((matcher, label, text))
                    })
                    .collect();
                let local = search.get("local").filter(|local| local.is_array());
                let skip: HashSet<PathBuf> = local.map(|_| normalize_path(path)).into_iter().collect();
                let search = Search {
                    targets: &targets,
                    member: search.get("member").and_then(Value::as_bool).unwrap_or(false),
                    top_level: search.get("top_level").and_then(Value::as_bool).unwrap_or(false),
                    seeds: &seeds,
                    seed_key: &seed_key,
                    skip: &skip,
                    texts,
                    cancelled,
                };
                let mut found = places(local, root);
                found.extend(search.run(self, run, names, files)?);
                if include_declaration {
                    found.extend(targets.iter().cloned());
                } else {
                    found.retain(|place| !targets.contains(place));
                }
                found
            }
            _ => return None,
        };
        found.sort();
        found.dedup();
        Some(found)
    }
}

/// One search for the nodes defined as `targets`.
struct Search<'a> {
    targets: &'a [Place],
    member: bool,
    /// Searching for a top-level non-member binding: unresolved member/index
    /// holes (`obj["X"]`, `{ X }`) cannot reference a top-level binding directly.
    top_level: bool,
    /// Optional `(matcher, field, text?)` entries evaluated in candidate files
    /// to find local aliases not spelling any of `names` (e.g. default imports).
    seeds: &'a [Seed],
    seed_key: &'a str,
    /// Files the answer already covers.
    skip: &'a HashSet<PathBuf>,
    texts: &'a (dyn Texts + Sync),
    cancelled: &'a (dyn Fn() -> bool + Sync),
}

impl Search<'_> {
    fn defines_target(&self, places: &[Place]) -> bool {
        places.iter().any(|place| self.targets.iter().any(|target| place.file == target.file && place.start <= target.end && target.start <= place.end))
    }

    /// Searches `files` (None: every file holding them) for `names`, then
    /// every file for the targets' own names and the names forwarded exports
    /// take on the way.
    fn run(&self, linter: &Linter, run: &LintRun<'_>, names: Vec<String>, files: Option<Vec<PathBuf>>) -> Option<Vec<Place>> {
        let mut found = Vec::new();
        let mut asked: HashSet<String> = names.iter().cloned().collect();
        let mut own: Vec<String> = self.targets.iter()
            .filter_map(|target| Some(self.texts.text(&target.file)?.get(target.start..target.end)?.to_owned()))
            .filter(|name| !name.is_empty() && !asked.contains(name))
            .collect();
        own.dedup();
        // Per file, the names searched there: a file met in a later round
        // is searched for every name asked so far.
        let mut searched: HashMap<PathBuf, HashSet<String>> = HashMap::new();
        let mut files = files;
        let mut new = names;
        loop {
            let narrowed = files.is_some();
            let files_now = match files.take() {
                Some(files) => files,
                None => self.texts.holding(linter, &new)?,
            };
            if nav_why() {
                eprintln!("dxlint nav: search names={new:?} member={} narrowed={narrowed} files={}", self.member, files_now.len());
            }
            if files_now.len() > MAX_CANDIDATE_FILES {
                if nav_why() { eprintln!("dxlint nav: ABORT too many candidate files ({} > {MAX_CANDIDATE_FILES})", files_now.len()); }
                return None;
            }
            let mut candidates: Vec<(PathBuf, Vec<String>)> = Vec::new();
            for file in files_now.iter().filter(|file| !self.skip.contains(*file)) {
                if (self.cancelled)() { return None }
                let done = searched.entry(file.clone()).or_default();
                let names: Vec<String> = asked.iter().filter(|name| !done.contains(*name)).cloned().collect();
                if names.is_empty() { continue }
                done.extend(names.iter().cloned());
                candidates.push((file.clone(), names));
            }
            let mut forwarded = Vec::new();
            let check_one = |file: &Path, names: &[String], local_found: &mut Vec<Place>| -> Option<Vec<String>> {
                let Some(text) = self.texts.text(file) else { return Some(Vec::new()) };
                if self.seeds.is_empty() && !names.iter().any(|name| contains_spelled(text.as_bytes(), name.as_bytes())) {
                    return Some(Vec::new());
                }
                let rel = linter.relative(file).to_string_lossy().replace('\\', "/");
                let content = hash_bytes(text.as_bytes());
                self.file(linter, run, file, &rel, &text, content, names, local_found)
            };
            let threads = if candidates.len() < 4 {
                1
            } else {
                std::thread::available_parallelism().map_or(2, usize::from).clamp(2, 16).min(candidates.len())
            };
            if threads <= 1 {
                for (file, names) in &candidates {
                    if (self.cancelled)() { return None }
                    forwarded.extend(check_one(file, names, &mut found)?);
                }
            } else {
                let queue = super::WorkSteal::new(candidates.len(), threads);
                let aborted = AtomicBool::new(false);
                let results = std::thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(threads);
                    for worker_id in 0..threads {
                        let (queue, aborted, candidates, check_one) = (&queue, &aborted, &candidates, &check_one);
                        handles.push(std::thread::Builder::new().stack_size(super::WORKER_STACK).spawn_scoped(scope, move || {
                            let _worker = super::worker_active();
                            let _pool = crate::alloc::own_pool_in(crate::alloc::Family::Editor);
                            let mut local_found = Vec::new();
                            let mut local_forwarded = Vec::new();
                            loop {
                                if aborted.load(Ordering::Relaxed) || (self.cancelled)() {
                                    aborted.store(true, Ordering::Relaxed);
                                    break;
                                }
                                let Some(i) = queue.next(worker_id) else { break };
                                let Some((file, names)) = candidates.get(i) else { break };
                                match check_one(file, names, &mut local_found) {
                                    Some(more) => local_forwarded.extend(more),
                                    None => {
                                        aborted.store(true, Ordering::Relaxed);
                                        break;
                                    }
                                }
                            }
                            crate::alloc::trim();
                            (local_found, local_forwarded)
                        }).expect("nav worker"));
                    }
                    handles.into_iter().map(|h| h.join().expect("nav worker")).collect::<Vec<_>>()
                });
                if aborted.load(Ordering::Relaxed) { return None }
                for (local_found, local_forwarded) in results {
                    found.extend(local_found);
                    forwarded.extend(local_forwarded);
                }
            }
            forwarded.append(&mut own);
            forwarded.retain(|name| asked.insert(name.clone()));
            if forwarded.is_empty() { return Some(found) }
            new = forwarded;
        }
    }

    /// The nodes of one file spelling `names` that name a target, then the
    /// file's own aliases of them; the names exports forward them as.
    #[allow(clippy::too_many_arguments)]
    fn file(&self, linter: &Linter, run: &LintRun<'_>, file: &Path, rel: &str, text: &str, content: u64, names: &[String], found: &mut Vec<Place>) -> Option<Vec<String>> {
        let mut forwarded = Vec::new();
        let mut names: Vec<String> = names.to_vec();
        let mut done: HashSet<String> = HashSet::new();
        if !self.seeds.is_empty() {
            for definition in linter.cached_seed_definitions(run, file, rel, text, content, self.seeds, self.seed_key) {
                if self.defines_target(&definition.places) {
                    found.push(Place { file: file.to_path_buf(), start: definition.start, end: definition.end });
                    if let Some(alias) = definition.alias {
                        if !names.contains(&alias) {
                            names.push(alias);
                        }
                    }
                    forwarded.extend(definition.exported_as.clone());
                }
            }
        }
        while !names.is_empty() {
            let mut aliases = Vec::new();
            for definition in linter.cached_definitions_for(run, file, rel, text, content, &names) {
                if !names.iter().any(|name| name == definition.spelling(text)) { continue }
                if definition.places.is_empty() {
                    if self.top_level && definition.member {
                        continue;
                    }
                    if nav_why() { eprintln!("dxlint nav: ABORT empty places in {rel}@{}..{} spelling={:?}", definition.start, definition.end, definition.spelling(text)); }
                    return None;
                }
                if self.defines_target(&definition.places) {
                    found.push(Place { file: file.to_path_buf(), start: definition.start, end: definition.end });
                    aliases.extend(definition.alias.clone());
                    forwarded.extend(definition.exported_as.clone());
                } else if self.member && definition.member {
                    if nav_why() { eprintln!("dxlint nav: ABORT other member decl in {rel}@{}..{} spelling={:?}", definition.start, definition.end, definition.spelling(text)); }
                    return None;
                }
            }
            done.extend(names);
            aliases.retain(|alias| !done.contains(alias));
            names = aliases;
        }
        Some(forwarded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::cache::Cache;

    #[test]
    fn contains_spelled_respects_word_boundaries() {
        assert!(contains_spelled(b"@Bound\nfoo()", b"Bound"));
        assert!(contains_spelled(b"obj.Bound + 1", b"Bound"));
        assert!(contains_spelled(b"\"Bound\"", b"Bound"));
        assert!(!contains_spelled(b"BoundingBox lowerBound Bound_1", b"Bound"));
        assert_eq!(spelled_at("BoundingBox @Bound lowerBound obj.Bound", &["Bound".into()]), vec![13, 34]);
    }

    #[test]
    fn nav_cache_persists_to_dxcache_and_invalidates_on_edit() {
        let root = normalize_path(&std::env::temp_dir().join("dxlint-nav-cache-tests").join("persist-invalidate"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("tmp dir");

        let config = "import .ts\nrule * off\nignore \"**/tsconfig.json\"\nrule ts-nav-*\n";
        let def_path = root.join("def.ts");
        let use_path = root.join("use.ts");
        std::fs::write(root.join("tsconfig.json"), r#"{"compilerOptions":{"strict":true,"types":[],"lib":[],"module":"esnext","moduleResolution":"bundler"}}"#).expect("tsconfig");
        let def_text = "export function greet() { return 1; }\n";
        let use_text = "import { greet } from './def';\nexport const x = greet();\n";
        std::fs::write(&def_path, def_text).expect("def");
        std::fs::write(&use_path, use_text).expect("use");

        struct MapTexts(HashMap<PathBuf, Arc<str>>);
        impl Texts for MapTexts {
            fn text(&self, path: &Path) -> Option<Arc<str>> {
                self.0.get(&normalize_path(path)).cloned()
            }
            fn holding(&self, _linter: &Linter, names: &[String]) -> Option<Vec<PathBuf>> {
                Some(self.0.iter()
                    .filter(|(_, text)| names.iter().any(|n| contains_spelled(text.as_bytes(), n.as_bytes())))
                    .map(|(p, _)| p.clone())
                    .collect())
            }
        }

        let make_texts = |d: &str, u: &str| MapTexts(HashMap::from([
            (def_path.clone(), Arc::from(d)),
            (use_path.clone(), Arc::from(u)),
        ]));

        // Cold run: compute references and save `.dxcache` (nav entries and module graphs included).
        let linter1 = crate::engine::tests::linter_at(&root, config);
        let cache1 = Arc::new(Cache::open_vouched(&linter1, false));
        let run1 = linter1.run().serial().answering_from(Some(&cache1));
        let texts1 = make_texts(def_text, use_text);
        let offset = def_text.find("greet").expect("greet");
        let refs1 = linter1.references(&run1, &def_path, def_text, offset, true, &texts1, &|| false).expect("refs1");
        assert_eq!(refs1.len(), 3, "expected decl + import + call: {refs1:?}");
        run1.keep_answers_in(&cache1);
        drop(run1);
        Arc::try_unwrap(cache1).ok().expect("sole cache owner").save_known(false).expect("save cache1");

        // Warm run in a fresh Linter: should load nav_entries and module_graphs from `.dxcache`.
        let linter2 = crate::engine::tests::linter_at(&root, config);
        let cache2 = Arc::new(Cache::open_vouched(&linter2, false));
        let run2 = linter2.run().serial().answering_from(Some(&cache2));
        let refs2 = linter2.references(&run2, &def_path, def_text, offset, true, &texts1, &|| false).expect("refs2");
        assert_eq!(refs2, refs1);

        // Edit use.ts on disk: adding another call must invalidate the cached entry and report 4 refs.
        let use_text2 = "import { greet } from './def';\nexport const x = greet() + greet();\n";
        std::fs::write(&use_path, use_text2).expect("use2");
        linter2.invalidate(std::slice::from_ref(&use_path));
        let texts2 = make_texts(def_text, use_text2);
        let refs3 = linter2.references(&run2, &def_path, def_text, offset, true, &texts2, &|| false).expect("refs3");
        assert_eq!(refs3.len(), 4, "expected decl + import + 2 calls after edit: {refs3:?}");

        // Edit def.ts on disk (shift declaration offset): cached target reads must invalidate cleanly.
        let def_text2 = "// shifted line\nexport function greet() { return 1; }\n";
        std::fs::write(&def_path, def_text2).expect("def2");
        linter2.invalidate(std::slice::from_ref(&def_path));
        let texts3 = make_texts(def_text2, use_text2);
        let offset2 = def_text2.find("greet").expect("greet2");
        let refs4 = linter2.references(&run2, &def_path, def_text2, offset2, true, &texts3, &|| false).expect("refs4");
        assert_eq!(refs4.len(), 4, "expected 4 refs after def shift: {refs4:?}");
        assert!(refs4.iter().any(|p| p.file == def_path && p.start == offset2));
    }

    /// A cache kept open across an edit (a server's navigation run) judged
    /// what its saved answers read before the edit: it answers nothing saved
    /// after it, so readers of the edited file are found again.
    #[test]
    fn a_cache_kept_across_an_edit_answers_nothing_saved() {
        let root = normalize_path(&std::env::temp_dir().join("dxlint-nav-cache-tests").join("judged-once"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("tmp dir");
        let config = "import .ts\nrule * off\nignore \"**/tsconfig.json\"\nrule ts-nav-*\n";
        let (def_path, use_path) = (root.join("def.ts"), root.join("use.ts"));
        std::fs::write(root.join("tsconfig.json"), r#"{"compilerOptions":{"strict":true,"types":[],"lib":[],"module":"esnext","moduleResolution":"bundler"}}"#).expect("tsconfig");
        let use_text = "import { greet } from './def';\nexport const x = greet();\n";
        let def_text = "export function greet() { return 1; }\n";
        std::fs::write(&def_path, def_text).expect("def");
        std::fs::write(&use_path, use_text).expect("use");
        struct Both(Vec<(PathBuf, Arc<str>)>);
        impl Texts for Both {
            fn text(&self, path: &Path) -> Option<Arc<str>> {
                self.0.iter().find(|(at, _)| *at == normalize_path(path)).map(|(_, text)| text.clone())
            }
            fn holding(&self, _: &Linter, names: &[String]) -> Option<Vec<PathBuf>> {
                Some(self.0.iter().filter(|(_, text)| names.iter().any(|name| text.contains(name.as_str()))).map(|(at, _)| at.clone()).collect())
            }
        }
        let texts = |def: &str| Both(vec![(def_path.clone(), Arc::from(def)), (use_path.clone(), Arc::from(use_text))]);
        let refs = |linter: &Linter, run: &LintRun<'_>, def: &str| {
            linter.references(run, &def_path, def, def.find("greet").expect("greet"), true, &texts(def), &|| false).expect("references")
        };

        let first = crate::engine::tests::linter_at(&root, config);
        let cache = Arc::new(Cache::open(&first));
        let run = first.run().serial().answering_from(Some(&cache));
        assert_eq!(refs(&first, &run, def_text).len(), 3);
        drop(run);
        Arc::try_unwrap(cache).ok().expect("sole cache owner").save_known(false).expect("save");

        let linter = crate::engine::tests::linter_at(&root, config);
        let cache = Arc::new(Cache::open(&linter));
        let run = linter.run().serial().answering_from(Some(&cache));
        assert_eq!(refs(&linter, &run, def_text).len(), 3, "use.ts answered from the saved cache");
        let moved = format!("// moved down\n{def_text}");
        std::fs::write(&def_path, &moved).expect("def moved");
        linter.invalidate(std::slice::from_ref(&def_path));
        let found = refs(&linter, &run, &moved);
        assert_eq!(found.iter().filter(|place| place.file == use_path).count(), 2, "use.ts's import and call: {found:?}");
    }
}
