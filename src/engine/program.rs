use std::ffi::OsString;
use std::hash::Hash;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::ThreadId;

use crate::names::question::Known;
use crate::fx_hash::FxHashMap;

use super::{Profile, reads::{self, Cached, Reads}};

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Context {
    /// The program's configuration file, else its directory
    /// (`program_anchor`): files of one project share their input list.
    pub anchor: PathBuf,
    pub settings: usize,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct CatalogKey {
    pub settings: usize,
    /// The program's identity (`program_identity` in [`super::world`]).
    pub program: u64,
    pub classes: u64,
}

#[derive(Clone)]
pub(super) struct Declaration {
    /// Shared with every other catalog naming the file (a run keeps many
    /// catalogs of the same program).
    pub path: reads::DepPath,
    pub scope: u32,
    pub node: u32,
    pub classes: u64,
    pub name: String,
    pub source: Option<String>,
}

/// A program's ambient declarations. A linted file outside the program's
/// inputs sees the program's shared catalog as its `base` plus its own
/// declarations after it, as if listed last.
pub(super) struct Catalog {
    base: Option<Arc<Catalog>>,
    declarations: Vec<Declaration>,
    names: FxHashMap<String, Vec<usize>>,
    wildcards: Vec<usize>,
    sources: Vec<usize>,
    texts: FxHashMap<reads::DepPath, u64>,
    /// Groups of reads that built it, split once ([`Catalog::split`]).
    splits: Mutex<Vec<(Arc<Reads>, Arc<CatalogReads>)>>,
}

/// What a catalog read, split by who needs it: every asker depends on the
/// program, but only on the declarations it asked about.
pub(super) struct CatalogReads {
    /// Every asker's: the program and its inputs.
    pub base: Arc<Reads>,
    /// The files it scanned, for questions about which of them declare
    /// what (as each reads: a module-declaring one by its declarations).
    pub files: Vec<Arc<Reads>>,
    /// Each module-declaring file's read of its module declarations.
    pub declared: FxHashMap<reads::DepPath, reads::Dep>,
}

impl CatalogReads {
    /// `reads` without the catalog's scan and declaration reads, which
    /// [`CatalogReads::files`] and [`CatalogReads::declared`] collect;
    /// `group` splits a group.
    pub fn split(reads: &Reads, group: &mut dyn FnMut(&Arc<Reads>) -> Arc<CatalogReads>) -> CatalogReads {
        let mut declared = FxHashMap::default();
        let mut files = Vec::new();
        let deps = reads.deps.iter().filter(|dep| match dep {
            reads::Dep::Part(parts, read) if read.modules && read.iter().nth(1).is_none() => {
                declared.insert(parts.path.clone(), (*dep).clone());
                false
            }
            _ => true,
        }).cloned().collect();
        let scans = reads.scans.iter().filter(|scan| match scan.test {
            reads::ScanTest::Ambient { .. } => {
                files.push(scan.files.clone());
                false
            }
            _ => true,
        }).cloned().collect();
        let groups = reads.groups.iter().map(|inner| {
            let split = group(inner);
            files.extend(split.files.iter().cloned());
            declared.extend(split.declared.iter().map(|(path, dep)| (path.clone(), dep.clone())));
            split.base.clone()
        }).collect();
        CatalogReads { base: Arc::new(Reads { deps, groups, scans, ..Default::default() }), files, declared }
    }
}

impl Catalog {
    pub fn new(declarations: Vec<Declaration>, texts: FxHashMap<reads::DepPath, u64>) -> Self {
        let mut names = FxHashMap::<String, Vec<usize>>::default();
        let mut wildcards = Vec::new();
        let mut sources = Vec::new();
        for (index, declaration) in declarations.iter().enumerate() {
            names.entry(declaration.name.clone()).or_default().push(index);
            if declaration.source.is_some() {
                sources.push(index);
            } else if declaration.name.contains('*') {
                wildcards.push(index);
            }
        }
        Self { base: None, declarations, names, wildcards, sources, texts, splits: Mutex::default() }
    }

    /// `base` with `declarations` (of files outside its program) after its own.
    pub fn over(base: Arc<Catalog>, declarations: Vec<Declaration>, texts: FxHashMap<reads::DepPath, u64>) -> Self {
        Self { base: Some(base), ..Self::new(declarations, texts) }
    }

    /// Whether a module scope named `declared` (with `source` when it
    /// augments one) answers questions about module `name`.
    pub fn matches(declared: &str, source: Option<&str>, name: &str) -> bool {
        declared == name || source.is_none() && declared.contains('*') && crate::path_globs::wildcard(declared, name)
    }

    /// `group` (of the reads that built it) split, once per group: every
    /// world asking a shared catalog shares the split.
    pub fn split(&self, group: &Arc<Reads>) -> Arc<CatalogReads> {
        if let Some((_, split)) = self.splits.lock().expect("catalog splits").iter().find(|(kept, _)| Arc::ptr_eq(kept, group)) {
            return split.clone();
        }
        let split = CatalogReads::split(group, &mut |inner| self.split(inner));
        // A group holding nothing of the catalog stays itself (it is shared).
        let split = Arc::new(if split.files.is_empty() && split.declared.is_empty() {
            CatalogReads { base: group.clone(), ..split }
        } else { split });
        let mut splits = self.splits.lock().expect("catalog splits");
        if splits.len() >= 64 { splits.clear() }
        splits.push((group.clone(), split.clone()));
        split
    }

    /// Its declarations and the texts they came from; `None` over a base.
    pub fn own(&self) -> Option<(&[Declaration], &FxHashMap<reads::DepPath, u64>)> {
        self.base.is_none().then_some((&self.declarations, &self.texts))
    }

    /// Whether it read `path`, if at all, with text `hash`.
    fn reads_text_as(&self, path: &std::path::Path, hash: u64) -> bool {
        self.texts.get(&super::reads::dep_path(path)).is_none_or(|&stored| stored == hash)
    }

    fn includes_text(&self, path: &std::path::Path, hash: u64) -> bool {
        self.texts.get(&super::reads::dep_path(path)).map_or_else(|| self.base.as_ref().is_some_and(|base| base.includes_text(path, hash)), |&stored| stored == hash)
    }

    /// The catalogs in declaration order: the base's first.
    fn layers(&self) -> impl Iterator<Item = &Catalog> {
        self.base.as_deref().into_iter().chain(std::iter::once(self))
    }

    fn own_named<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a Declaration> + use<'a> {
        self.names.get(name).into_iter().flatten().map(|&index| &self.declarations[index])
    }

    pub fn named<'a, 'n>(&'a self, name: &'n str, classes: u64) -> impl Iterator<Item = &'a Declaration> + use<'a, 'n> {
        self.layers().flat_map(move |layer| layer.own_named(name))
            .filter(move |declaration| declaration.classes & classes != 0)
    }

    pub fn ambient<'a>(&'a self, name: &str, classes: u64) -> Option<&'a Declaration> {
        self.named(name, classes).find(|declaration| declaration.source.is_none()).or_else(|| {
            self.layers().flat_map(|layer| layer.wildcards.iter().map(|&index| &layer.declarations[index]))
                .find(|declaration| declaration.classes & classes != 0 && crate::path_globs::wildcard(&declaration.name, name))
        })
    }

    pub fn candidates<'a>(&'a self, name: Option<&'a str>, classes: u64) -> impl Iterator<Item = &'a Declaration> {
        let named = name.into_iter().flat_map(move |name| self.layers().flat_map(move |layer| layer.own_named(name)));
        let augment = name.is_none();
        let augmented = self.layers().filter(move |_| augment)
            .flat_map(|layer| layer.sources.iter().map(|&index| &layer.declarations[index]));
        named.chain(augmented).filter(move |declaration| declaration.classes & classes != 0)
    }

    /// Whether any layer holds an augmentation declaration matching `classes`.
    pub fn has_augmentations(&self, classes: u64) -> bool {
        self.layers().any(|layer| layer.sources.iter().any(|&index| layer.declarations[index].classes & classes != 0))
    }
}

enum Entry<V> {
    Building(ThreadId),
    Ready(Cached<V>),
}

thread_local! {
    /// Unknown answers this thread got because the answer was still being
    /// built (by itself, or by a thread waiting on it): a cycle, so callers
    /// must not keep unknowns computed meanwhile ([`reentries`]).
    static REENTRIES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// This thread's count of answers cut short by a build in progress.
pub(super) fn reentries() -> u64 {
    REENTRIES.with(std::cell::Cell::get)
}

struct Memo<K, V> {
    entries: Mutex<FxHashMap<K, Entry<V>>>,
    changed: Condvar,
}

impl<K, V> Default for Memo<K, V> {
    fn default() -> Self {
        Self { entries: Mutex::default(), changed: Condvar::new() }
    }
}

impl<K: Clone + Eq + Hash, V: Clone> Memo<K, V> {
    fn get(&self, key: K, profile: Option<&Profile>, accepts: impl Fn(&Cached<V>) -> bool, build: impl FnOnce() -> Known<V>) -> Known<V> {
        let owner = std::thread::current().id();
        let mut entries = self.entries.lock().expect("program cache");
        loop {
            match entries.get(&key) {
                Some(Entry::Ready(answer)) => {
                    if let Some(profile) = profile { Profile::add(&profile.catalogue_read_validations, 1); }
                    // Validation can read every source: never under the lock.
                    let answer = answer.clone();
                    drop(entries);
                    if accepts(&answer) {
                        return Known::Yes(answer.get());
                    }
                    entries = self.entries.lock().expect("program cache");
                    match entries.get(&key) {
                        Some(Entry::Ready(current)) if Arc::ptr_eq(&current.reads, &answer.reads) => {
                            entries.insert(key.clone(), Entry::Building(owner));
                            break;
                        }
                        _ => continue,
                    }
                }
                Some(Entry::Building(thread)) if *thread == owner => {
                    REENTRIES.with(|count| count.set(count.get() + 1));
                    return Known::Unknown;
                }
                Some(Entry::Building(_)) => {
                    if entries.values().any(|entry| matches!(entry, Entry::Building(thread) if *thread == owner)) {
                        REENTRIES.with(|count| count.set(count.get() + 1));
                        return Known::Unknown;
                    }
                    let _parked = super::park_worker();
                    entries = self.changed.wait(entries).expect("program cache");
                }
                _ => {
                    entries.insert(key.clone(), Entry::Building(owner));
                    break;
                }
            }
        }
        drop(entries);
        let lease = Build { memo: self, key };
        if let Some(profile) = profile { Profile::add(&profile.program_catalogue_builds, 1); }
        let answer = Cached::compute(build);
        reads::note_group(&answer.reads);
        match answer.value {
            Known::Yes(value) => {
                lease.publish(Cached { value: value.clone(), reads: answer.reads });
                Known::Yes(value)
            }
            _ => Known::Unknown,
        }
    }

    fn clear(&mut self) {
        self.entries.get_mut().expect("program cache").clear();
    }

    fn ready(&self) -> Vec<(K, Cached<V>)> {
        self.entries.lock().expect("program cache").iter()
            .filter_map(|(key, entry)| match entry { Entry::Ready(answer) => Some((key.clone(), answer.clone())), Entry::Building(_) => None })
            .collect()
    }

    /// Takes `answer` for `key` unless one is there already.
    fn preload(&self, key: K, answer: Cached<V>) {
        self.entries.lock().expect("program cache").entry(key).or_insert(Entry::Ready(answer));
    }
}

impl<K: Eq + Hash + Clone, V: Clone> Memo<(u64, K), V> {
    /// Like [`Self::carry`], cloning kept entries from a shared reference when
    /// another thread still holds the previous snapshot.
    fn carry_ref(&self, to: u64, keep: &mut Keep<'_>) -> Self {
        let entries = self.entries.lock().expect("program cache").iter().filter_map(|((revision, key), entry)| match entry {
            Entry::Ready(answer) if keep(*revision, Some(&answer.reads), None) => Some(((to, key.clone()), Entry::Ready(answer.clone()))),
            _ => None,
        }).collect();
        Memo { entries: Mutex::new(entries), changed: Condvar::new() }
    }
}

impl<K: Eq + Hash, V> Memo<(u64, K), V> {
    /// The finished answers `keep` accepts, moved to revision `to`.
    fn carry(self, to: u64, keep: &mut Keep<'_>) -> Self {
        let entries = self.entries.into_inner().expect("program cache").into_iter().filter_map(|((revision, key), entry)| match entry {
            Entry::Ready(answer) if keep(revision, Some(&answer.reads), None) => Some(((to, key), Entry::Ready(answer))),
            _ => None,
        }).collect();
        Memo { entries: Mutex::new(entries), changed: Condvar::new() }
    }
}

/// Whether an answer kept at a revision still holds: its reads, or the
/// file it is about.
pub(super) type Keep<'k> = dyn FnMut(u64, Option<&Reads>, Option<&std::path::Path>) -> bool + 'k;

/// The entries of a run-wide map `keep` accepts, moved to revision `to`.
fn carried<K: Eq + Hash, V>(map: RwLock<FxHashMap<K, V>>, mut judge: impl FnMut(K, V) -> Option<(K, V)>) -> RwLock<FxHashMap<K, V>> {
    RwLock::new(map.into_inner().expect("run map").into_iter().filter_map(|(key, value)| judge(key, value)).collect())
}

/// The answers of a map holding each with its revision that `keep`
/// accepts, moved to revision `to` where they lie.
fn carried_in_place<K, V>(map: RwLock<FxHashMap<K, (u64, Cached<V>)>>, to: u64, keep: &mut Keep<'_>) -> RwLock<FxHashMap<K, (u64, Cached<V>)>> {
    let mut map = map.into_inner().expect("run map");
    map.retain(|_, (at, answer)| {
        let kept = keep(*at, Some(&answer.reads), None);
        *at = to;
        kept
    });
    RwLock::new(map)
}

type SurveySlots = FxHashMap<(usize, u64), Arc<std::sync::OnceLock<Cached<Surveyed>>>>;

/// The candidates and sketches a carried run keeps of those built from
/// `surveys`: those of surveys gone are dropped, and those of surveys whose
/// `patched` inputs were read again match those inputs' texts now.
fn patch_surveyed(surveys: &SurveySlots, patched: &FxHashMap<(usize, u64), Vec<usize>>,
    candidates: Slots<(usize, u64, Box<str>), Arc<[u32]>>, words: Slots<(usize, u64), Words>)
    -> (Slots<(usize, u64, Box<str>), Arc<[u32]>>, Slots<(usize, u64), Words>) {
    let survey = |key: &(usize, u64)| surveys.get(key).and_then(|slot| slot.get()).map(|surveyed| &surveyed.value);
    fn ready<V>(cached: Cached<V>) -> Arc<std::sync::OnceLock<Cached<V>>> { Arc::new(std::sync::OnceLock::from(cached)) }
    // Each input read again, sketched alone: names are tested against it,
    // not against every input.
    let alone: FxHashMap<(usize, u64), Vec<(usize, (Survey, Sketches))>> = patched.iter().filter_map(|(key, changed)| {
        let surveyed = survey(key)?;
        Some((*key, changed.iter().map(|&at| {
            let one: Survey = Arc::from([surveyed.sources[at].clone()]);
            let sketches = Sketches::of(&one);
            (at, (one, sketches))
        }).collect()))
    }).collect();
    let words = words.into_inner().expect("run slots").into_iter().filter(|(key, _)| surveys.contains_key(key)).map(|(key, slot)| {
        let (Some(changed), Some(surveyed), Some(built)) = (patched.get(&key), survey(&key), slot.get()) else { return (key, slot) };
        let mut sketches = (*built.value).clone();
        for &at in changed { sketches.add(at, surveyed.sources[at].1.as_deref()) }
        let now = ready(Cached { value: Arc::new(sketches), reads: built.reads.clone() });
        (key, now)
    }).collect();
    let candidates = candidates.into_inner().expect("run slots").into_iter().filter_map(|((settings, program, name), slot)| {
        let key = (settings, program);
        if !surveys.contains_key(&key) { return None }
        let (Some(alone), Some(surveyed), Some(found)) = (alone.get(&key), survey(&key), slot.get()) else { return Some(((settings, program, name), slot)) };
        let flips: Vec<(u32, bool)> = alone.iter()
            .map(|(at, text)| (u32::try_from(*at).expect("inputs fit u32"), surveyed.may_publish(*at, &name, text)))
            .filter(|&(at, member)| found.value.binary_search(&at).is_ok() != member).collect();
        if flips.is_empty() { return Some(((settings, program, name), slot)) }
        let mut list: Vec<u32> = found.value.iter().copied().filter(|at| !flips.iter().any(|(flipped, _)| flipped == at)).collect();
        list.extend(flips.iter().filter(|(_, member)| *member).map(|(at, _)| *at));
        list.sort_unstable();
        let now = ready(Cached { value: list.into(), reads: found.reads.clone() });
        Some(((settings, program, name), now))
    }).collect();
    (Mutex::new(candidates), Mutex::new(words))
}

struct Build<'a, K: Eq + Hash, V> {
    memo: &'a Memo<K, V>,
    key: K,
}

impl<K: Clone + Eq + Hash, V> Build<'_, K, V> {
    fn publish(self, answer: Cached<V>) {
        self.memo.entries.lock().expect("program cache").insert(self.key.clone(), Entry::Ready(answer));
    }
}

impl<K: Eq + Hash, V> Drop for Build<'_, K, V> {
    fn drop(&mut self) {
        let mut entries = self.memo.entries.lock().expect("program cache");
        if matches!(entries.get(&self.key), Some(Entry::Building(thread)) if *thread == std::thread::current().id()) {
            entries.remove(&self.key);
        }
        self.memo.changed.notify_all();
    }
}

/// A program's input list; `None` when it cannot be known (a default
/// library missing, say). Unknown is kept like an answer: every lookup
/// asking again would redo the whole collection, per file and per name.
pub(super) type Inputs = Option<Arc<Vec<PathBuf>>>;

fn inputs(answer: Known<Inputs>) -> Known<Arc<Vec<PathBuf>>> {
    match answer {
        Known::Yes(Some(paths)) => Known::Yes(paths),
        _ => Known::Unknown,
    }
}

#[derive(Default)]
pub(super) struct Programs {
    paths: Memo<Context, Inputs>,
    /// Per program: the revision and overlay count its kept list was last
    /// found holding at. Until files are invalidated or overlaid nothing it
    /// read can change, so it is checked once per such state, not per
    /// asking file.
    checked: Mutex<FxHashMap<Context, (u64, u64)>>,
    /// Input lists by content: files in different directories of one
    /// program share one list.
    inputs: Mutex<FxHashMap<u64, Vec<std::sync::Weak<Vec<PathBuf>>>>>,
    catalogs: Memo<CatalogKey, Arc<Catalog>>,
    /// As `checked`, per catalog.
    catalogs_checked: Mutex<FxHashMap<CatalogKey, (u64, u64)>>,
}

/// The input lists and catalogs a run of [`Programs`] finished, as a saved
/// run hands them to the next ([`super::cache`]).
#[derive(Default)]
pub(super) struct KeptPrograms {
    pub inputs: Vec<(Context, Cached<Inputs>)>,
    pub catalogs: Vec<(CatalogKey, Cached<Arc<Catalog>>)>,
}

impl Programs {
    pub(super) fn kept(&self) -> KeptPrograms {
        KeptPrograms { inputs: self.paths.ready(), catalogs: self.catalogs.ready() }
    }

    /// Takes `kept` as found at `revision`: whoever hands them checked that
    /// their reads hold.
    pub(super) fn preload(&self, kept: KeptPrograms, revision: u64) {
        let state = (revision, reads::overlays_changed());
        for (context, answer) in kept.inputs {
            self.checked.lock().expect("program checks").insert(context.clone(), state);
            self.paths.preload(context, answer);
        }
        for (key, answer) in kept.catalogs {
            self.catalogs_checked.lock().expect("catalog checks").insert(key.clone(), state);
            self.catalogs.preload(key, answer);
        }
    }

    /// `holds`: whether an answer's reads still hold (receiving the previous
    /// verified `(revision, overlays_changed)` state when available so callers
    /// can validate incrementally), asked once per `revision` and overlay change.
    pub fn paths(&self, context: Context, revision: u64, holds: impl Fn(Option<(u64, u64)>, &Reads) -> bool, build: impl FnOnce() -> Known<Vec<PathBuf>>) -> Known<Arc<Vec<PathBuf>>> {
        let state = (revision, reads::overlays_changed());
        let prev = self.checked.lock().expect("program checks").get(&context).copied();
        let checked = prev == Some(state);
        // Kept already split as each run's listed inputs split them
        // ([`reads::track_listing`]), so runs share the parts, not copies.
        let answer = inputs(self.paths.get(context.clone(), None, |answer| checked || holds(prev, &answer.reads), || {
            let (found, kept, listing) = reads::track_listing(build);
            reads::note_group(&kept);
            reads::note_group(&listing);
            Known::Yes(found.known().map(|paths| self.intern(paths)))
        }));
        self.checked.lock().expect("program checks").insert(context, state);
        answer
    }

    fn intern(&self, paths: Vec<PathBuf>) -> Arc<Vec<PathBuf>> {
        let key = std::hash::BuildHasher::hash_one(&crate::fx_hash::FxBuild::default(), &paths);
        let mut inputs = self.inputs.lock().expect("program inputs");
        let lists = inputs.entry(key).or_default();
        lists.retain(|list| list.strong_count() > 0);
        if let Some(same) = lists.iter().filter_map(std::sync::Weak::upgrade).find(|list| **list == paths) { return same }
        let list = Arc::new(paths);
        lists.push(Arc::downgrade(&list));
        list
    }

    /// `holds` as for [`Self::paths`]; `linted`, the linted file's path and
    /// text hash: a catalog that read another text of it is built again,
    /// checked or not.
    pub fn catalog(&self, key: CatalogKey, revision: u64, profile: Option<&Profile>, linted: (&std::path::Path, u64), holds: impl Fn(Option<(u64, u64)>, &Reads) -> bool, build: impl FnOnce() -> Known<Catalog>) -> Known<Arc<Catalog>> {
        let state = (revision, reads::overlays_changed());
        let prev = self.catalogs_checked.lock().expect("catalog checks").get(&key).copied();
        let checked = prev == Some(state);
        let (path, hash) = linted;
        let accepts = |answer: &Cached<Arc<Catalog>>| answer.value.reads_text_as(path, hash) && (checked || holds(prev, &answer.reads));
        let answer = self.catalogs.get(key.clone(), profile, accepts, || match build() {
            Known::Yes(catalog) => Known::Yes(Arc::new(catalog)),
            Known::Unknown => Known::Unknown,
        });
        self.catalogs_checked.lock().expect("catalog checks").insert(key, state);
        answer
    }

    pub fn clear(&mut self) {
        self.paths.clear();
        self.catalogs.clear();
        self.checked.get_mut().expect("program checks").clear();
        self.catalogs_checked.get_mut().expect("catalog checks").clear();
    }
}

/// Run-wide answers computed once per key, however many threads ask at once.
type Slots<K, V> = Mutex<FxHashMap<K, Arc<std::sync::OnceLock<Cached<V>>>>>;

/// `key`'s answer in `slots`: the first asker computes it, the rest wait.
fn once<K: Eq + Hash, V: Clone>(slots: &Slots<K, V>, key: K, compute: impl FnOnce() -> V) -> Cached<V> {
    let slot = slots.lock().expect("run slots").entry(key).or_default().clone();
    slot.get_or_init(|| Cached::compute(compute)).clone()
}

/// What one file's text pulls into a program ([`Snapshot::pulled`]).
pub(super) struct Pulled {
    /// The text's hash.
    pub hash: u64,
    pub specifiers: Vec<String>,
    /// It may publish globals, so it joins a program that reaches it.
    pub joins: bool,
    /// It may declare an ambient module scope.
    pub ambient: bool,
}

/// Full parsed tree + line index + resolved names cached per file during a
/// navigation run so subsequent unseen-symbol queries skip re-parsing and
/// re-resolving local names for any file already visited in the session.
pub(super) struct NavParsed {
    pub hash: u64,
    pub plan: u64,
    pub parsed: super::units::ParsedFile,
    pub lines: crate::line_index::LineIndex,
    pub names: std::sync::OnceLock<reads::Cached<Arc<crate::names::Resolved>>>,
}

#[derive(Default)]
pub(super) struct Snapshot {
    /// The linter's revision when the run began: answers kept without one
    /// ([`Slots`]) are at least this fresh.
    revision: u64,
    paths: Memo<(u64, Context), Inputs>,
    catalogs: Memo<(u64, CatalogKey), Arc<Catalog>>,
    // Read-mostly maps every lint thread consults: read locks on hits.
    units: RwLock<FxHashMap<OsString, (u64, Arc<UnitSlot>)>>,
    /// Full trees + resolved names cached for navigation queries (`offsets.is_some()`).
    nav_parsed: RwLock<FxHashMap<OsString, (u64, Arc<NavParsed>)>>,
    /// Shared module answers, with the revision each holds at.
    modules: RwLock<FxHashMap<ModuleKey, (u64, Cached<Arc<[StableTarget]>>)>>,
    /// Per program and scope classes, the augmentations each module scope
    /// (by path and scope) receives.
    augmentations: RwLock<FxHashMap<ModuleKey, (u64, Cached<Arc<Augmentations>>)>>,
    /// Program inputs (by input list hash) whose units were loaded in parallel.
    prefetched: Mutex<FxHashMap<u64, Arc<std::sync::OnceLock<()>>>>,
    /// Each listed program's inputs as a set: every world asks whether its
    /// linted file is one.
    input_sets: RwLock<FxHashMap<(u64, u64), Arc<crate::fx_hash::FxHashSet<OsString>>>>,
    /// Which needles each text (by path and hash) spells, sharing one `Arc<TextMention>`.
    mentions: RwLock<FxHashMap<(reads::DepPath, u64), Vec<Arc<reads::TextMention>>>>,
    pub(super) text_holds: TextHolds,
    /// [`Snapshot::listed_inputs`] by (revision, program).
    listed: RwLock<FxHashMap<(u64, u64), (Arc<Vec<PathBuf>>, Arc<Reads>, Arc<Reads>)>>,
    /// [`Snapshot::anchor`] by (revision, settings, directory).
    anchors: RwLock<FxHashMap<(u64, usize, OsString), Cached<PathBuf>>>,
    /// Directory listings answering module resolution's file probes (`None`:
    /// unreadable).
    listings: RwLock<FxHashMap<OsString, (u64, Option<Arc<reads::Listing>>)>>,
    /// Directory link targets (symlinks/junctions), resolved once per revision.
    links: RwLock<FxHashMap<OsString, (u64, Option<PathBuf>)>>,
    texts: RwLock<FxHashMap<OsString, (u64, Option<Arc<str>>, u64)>>,
    /// Files read ahead for this run ([`Snapshot::warm`]).
    warmer: reads::Warmer,
    warmed: Mutex<crate::fx_hash::FxHashSet<OsString>>,
    /// [`Snapshot::pulled`] by settings -> path, with the revision each holds at.
    pulled: RwLock<FxHashMap<usize, FxHashMap<OsString, (u64, Arc<Pulled>)>>>,
    /// Relative specifier resolutions during `pulled_inputs`, shared across all
    /// programs in the run with zero-alloc lookups on hits.
    pulled_relative: RwLock<FxHashMap<usize, FxHashMap<OsString, FxHashMap<Box<str>, (u64, Cached<Option<PathBuf>>)>>>>,
    /// Config `Paths`/`Base` bare specifier resolutions, shared across all
    /// sibling programs with the same `Configuration::resolution_key` (zero-alloc on hits).
    config_resolves: RwLock<FxHashMap<(usize, u64), FxHashMap<Box<str>, (u64, Cached<Option<PathBuf>>)>>>,
    /// Package (`node_modules`) bare specifier resolutions, shared across all
    /// subdirectories and sibling programs sharing the same existing ancestor
    /// package directories (zero-alloc on hits).
    pulled_packages: RwLock<FxHashMap<(usize, bool, u64), FxHashMap<Box<str>, (u64, Cached<PackageProbe>)>>>,
    /// Whether each file's text may declare an ambient module, shared across
    /// all programs in the run (zero-alloc on hits).
    ambient: RwLock<FxHashMap<usize, FxHashMap<OsString, (u64, Option<(u64, bool)>)>>>,
    /// Ambient module declarations per `(path, classes)`, shared across all
    /// sibling programs while `path`'s text hash matches (including the opener's
    /// `modules_read` `Dep` so sibling programs skip `load_unit` + `parts_now`).
    module_decls: RwLock<FxHashMap<(reads::DepPath, u64), (u64, u64, Cached<Option<(Arc<[Declaration]>, reads::Dep)>>)>>,
    /// Program-independent `Publication { kind: Exports }` answers (those that
    /// touched no program-specific query other than empty `module_scopes` checks
    /// on `checked_scopes`), shared across all sibling programs.
    unaugmented_exports: RwLock<FxHashMap<UnaugmentedExportKey, (u64, UnaugmentedExport)>>,
    /// Per program (settings, identity) and global name: the inputs whose
    /// text may publish it, as positions in the program's survey.
    candidates: Slots<(usize, u64, Box<str>), Arc<[u32]>>,
    /// Per program: every input's text, read once. Its reads (inputs' texts
    /// and listing) are its value's, not the answer's: users record them as
    /// a scan. A carried run keeps a survey only while its listing holds,
    /// and the candidates and sketches built from it with it.
    surveys: Slots<(usize, u64), Surveyed>,
    /// Per surveyed program, the inputs each word occurs in.
    words: Slots<(usize, u64), Words>,
    /// Program configurations by revision, settings and program directory.
    configurations: RwLock<FxHashMap<(u64, usize, OsString), Cached<Arc<crate::names::modules::resolution::Configuration>>>>,
    /// Metadata parsed from those texts, by text hash (`None`: malformed).
    metadata: RwLock<FxHashMap<OsString, (u64, Option<Arc<crate::names::modules::resolution::Json>>)>>,
    /// What each package directory offers, by root, subpath and conditions:
    /// importers in every directory below it share the probes (and their
    /// reads, kept once instead of in every importer's answer).
    packages: RwLock<FxHashMap<PackageKey, Cached<PackageProbe>>>,
    /// Values of other files' nodes, by stable leaf under one program: every
    /// linted file reading a declaration in a shared module computes the
    /// same value ([`super::world`]'s `shared_value`). `None`: unknown, and
    /// unknown for every linted file alike.
    answers: RwLock<FxHashMap<ProgramKey, Arc<ProgramAnswers>>>,
    /// Other files' tested roots: (root's file, root, owners in the file).
    tested: RwLock<FxHashMap<TestedKey, Cached<Arc<[TestedRoot]>>>>,
    /// Frames those values are read in, interned run-wide.
    frames: RwLock<(FxHashMap<Arc<StableBinding>, u32>, Vec<Arc<StableBinding>>)>,
    products: RwLock<(FxHashMap<Arc<StableProduct>, u32>, Vec<Arc<StableProduct>>)>,
    modified: RwLock<(FxHashMap<Arc<StableModified>, u32>, Vec<Arc<StableModified>>)>,
    /// An editor's run: each file's last lint, for its next one.
    pub(super) editor: Option<super::editing::Memories>,
    /// Lints finished so far.
    lints: std::sync::atomic::AtomicU64,
    /// When set ([`Snapshot::retire_idle`]), each program's last use, in
    /// [`Self::lints`].
    uses: Mutex<Option<FxHashMap<(usize, u64), u64>>>,
    /// With [`Snapshot::keep_retired`], the module answers of programs
    /// retired mid-run, for the run's end ([`Snapshot::module_answers`]).
    retired: Mutex<Option<Vec<(ModuleKey, Cached<Arc<[StableTarget]>>)>>>,
    /// A saved run's module answers, taken when asked ([`Snapshot::module_answer`]).
    kept: RwLock<Option<Arc<dyn KeptModules>>>,
}

/// Module and navigation answers a saved run kept ([`super::cache::Cache`]).
pub(super) trait KeptModules: Send + Sync {
    /// `key`'s saved answer, when what it read still holds.
    fn module(&self, linter: &super::Linter, key: &ModuleKey) -> Option<Cached<Arc<[StableTarget]>>>;
    /// Saved `definition` rule answers for `(rel, name)` on text hashing `content`.
    fn nav_defs(&self, _linter: &super::Linter, _rel: &str, _name: &str, _content: u64) -> Option<(Vec<super::navigation::Definition>, Arc<Reads>)> {
        None
    }
}

/// Lints a program or unit may sit unused before it goes. Too few costs
/// computing it again, never a different answer.
const PROGRAM_IDLE_LINTS: u64 = 512;
const UNIT_IDLE_LINTS: u64 = 512;
/// Lints between sweeps of the run's units.
const UNIT_SWEEP_LINTS: u64 = 16;

/// A file as its node and scope numbers count it: its path and the text
/// they were numbered in. An edit renumbers the file, so a number kept under
/// one text never names a node of another (kept answers hold by what they
/// read, which an edit elsewhere in the file leaves standing).
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Layout {
    pub path: reads::DepPath,
    pub text: u64,
}

/// A leaf by file path: the same node in another world's file ids.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct StableModified {
    pub source: StableLeaf,
    pub required: Option<bool>,
    pub flags: Box<[(Box<str>, bool)]>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct StableProductElement {
    pub site: StableLeaf,
    pub value: Option<StableValue>,
    pub optional: bool,
    pub repeated: bool,
    pub values: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct StableProduct {
    pub shape: crate::names::question::ProductShapeId,
    pub source: StableLeaf,
    pub array: bool,
    pub elements: Box<[StableProductElement]>,
    pub readonly: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum StableLeaf {
    Node(Layout, u32, StableFrame),
    Scope(Layout, u32, StableFrame),
    Traits(u64, StableFrame),
    Key(StableKey, StableFrame),
    Product(u32, StableFrame),
    Modified(u32, StableFrame),
    Globals(Layout, u32, StableFrame),
}

/// A frame every world builds alike: none, or one built only from other
/// files' nodes and run-wide values ([`Snapshot::stable_frame`] ids).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum StableFrame {
    Root,
    Bound(u32),
}

/// A frame by stable parts: instantiating `owner` through a stable leaf or
/// with arguments every world evaluates alike.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct StableBinding {
    pub parent: StableFrame,
    pub owner: (Layout, u32),
    pub through: Option<StableLeaf>,
    /// (overlay, slots).
    pub args: Option<(bool, Box<[Option<StableValue>]>)>,
    pub classes: u64,
}

/// A value's rows by stable leaf, and how far they are normalized.
pub(super) type StableValue = (Arc<[Box<[StableLeaf]>]>, crate::names::question::Normal);

/// (settings, program, outside).
type ProgramKey = (usize, u64, Option<PathBuf>);

/// Shards per [`ProgramAnswers`] table: reduces `RwLock` contention across
/// lint workers while keeping per-program memory and retirement cheap.
const ANSWER_SHARDS: usize = 4;

/// Budget steps past which a shared answer is kept from its first asking
/// rather than its second: one that costly is cheaper to hold than to
/// redo even if few files ask it (about 1% of cold CPU on wayward).
pub(super) const KEEP_FIRST_STEPS: u64 = 12;

fn key_hash(key: &impl std::hash::Hash) -> u64 {
    std::hash::BuildHasher::hash_one(&crate::fx_hash::FxBuild::default(), key)
}

fn shard_for(hash: u64) -> usize {
    ((hash >> 32) as usize) & (ANSWER_SHARDS - 1)
}

/// What every linted file of one program derives alike. A table per program
/// keeps its keys short, and goes whole when the program is done.
#[derive(Default)]
pub(super) struct ProgramAnswers {
    values: [RwLock<FxHashMap<ValueKey, Cached<Option<StableValue>>>>; ANSWER_SHARDS],
    /// Facts derived from those values, the same way.
    facts: [RwLock<FxHashMap<RunFactKey, Cached<StableFact>>>; ANSWER_SHARDS],
    /// Hashes of keys answered once (sharded alongside values/facts): an answer
    /// is kept from its second asking on, so what only one file asks is never held.
    asked: [Mutex<crate::fx_hash::FxHashSet<u64>>; ANSWER_SHARDS],
}

impl ProgramAnswers {
    /// Whether an answer for `hash` is worth keeping: it was asked before.
    fn asked_again(&self, hash: u64, shard: usize) -> bool {
        !self.asked[shard].lock().expect("run asks").insert(hash)
    }

    pub(super) fn value_answer(&self, key: &ValueKey) -> Option<Cached<Option<StableValue>>> {
        self.values[shard_for(key_hash(key))].read().expect("run values").get(key).cloned()
    }

    /// `eager`: kept from its first asking (see [`KEEP_FIRST_STEPS`]).
    pub(super) fn keep_value(&self, key: ValueKey, answer: Cached<Option<StableValue>>, eager: bool) {
        let hash = key_hash(&key);
        let shard = shard_for(hash);
        if !eager && !self.asked_again(hash, shard) { return }
        self.values[shard].write().expect("run values").insert(key, answer);
    }

    pub(super) fn fact_answer(&self, key: &RunFactKey) -> Option<Cached<StableFact>> {
        self.facts[shard_for(key_hash(key))].read().expect("run facts").get(key).cloned()
    }

    pub(super) fn keep_fact(&self, key: RunFactKey, answer: Cached<StableFact>, eager: bool) {
        let hash = key_hash(&key);
        let shard = shard_for(hash);
        if !eager && !self.asked_again(hash, shard) { return }
        self.facts[shard].write().expect("run facts").insert(key, answer);
    }

    fn carry(&self, to: u64, keep: &mut Keep<'_>) -> ProgramAnswers {
        let mut out = ProgramAnswers::default();
        for shard in &self.values {
            for ((at, leaf), answer) in shard.read().expect("run values").iter() {
                if keep(*at, Some(&answer.reads), None) {
                    let key = (to, leaf.clone());
                    let shard = shard_for(key_hash(&key));
                    out.values[shard].get_mut().expect("run values").insert(key, answer.clone());
                }
            }
        }
        for shard in &self.facts {
            for ((at, fact), answer) in shard.read().expect("run facts").iter() {
                if keep(*at, Some(&answer.reads), None) {
                    let key = (to, fact.clone());
                    let shard = shard_for(key_hash(&key));
                    out.facts[shard].get_mut().expect("run facts").insert(key, answer.clone());
                }
            }
        }
        out
    }
}

/// (revision, leaf).
pub(super) type ValueKey = (u64, StableLeaf);

/// A [`crate::names::question::FactKey`] by path.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum StableFactKey {
    Trait(StableLeaf, u16),
    Optional(StableLeaf),
    Closed(StableLeaf),
    MemberKey(StableLeaf, StableKey),
    Members(StableLeaf),
    Accepts(StableValue, StableValue),
}

/// (revision, fact).
pub(super) type RunFactKey = (u64, StableFactKey);

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum StableKey {
    Text(Box<str>),
    Ordinal(u32),
    Symbol(Layout, u32),
    Domain(crate::config::ast::values::KeyDomain),
}

#[derive(Clone)]
pub(super) struct StableSource {
    pub site: StableLeaf,
    pub value: Option<crate::names::Value>,
    pub origin: crate::names::values::MemberOrigin,
    pub edits: Option<u32>,
}

#[derive(Clone)]
pub(super) struct StableMember {
    pub key: StableKey,
    pub sources: Box<[StableSource]>,
    pub required: Known<bool>,
}

#[derive(Clone)]
pub(super) enum StableFact {
    Flag(bool),
    Member(Option<StableMember>),
    Members(Box<[StableMember]>),
}

/// (revision, settings, scanned file).
pub(super) type TestedKey = (u64, usize, Layout);
pub(super) type TestedRoot = (Layout, u32, Vec<u32>);

type PackageProbe = crate::names::modules::resolution::Probe<std::path::PathBuf>;

/// (revision, settings, package root, subpath, conditions).
pub(super) type PackageKey = (u64, usize, std::path::PathBuf, Box<str>, Box<[Box<str>]>);

/// A shared module question ([`crate::semantic::modules::SharedQuestion`])
/// with files by path, under one program.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct ModuleKey {
    pub settings: usize,
    /// The program's identity: a hash of its input paths (0 for questions
    /// no program changes).
    pub program: u64,
    /// The linted file when it is outside the program's inputs (and the
    /// question depends on the program).
    pub outside: Option<PathBuf>,
    pub question: StableQuestion,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum StableQuestion {
    Publication { kind: crate::names::modules::index::PublicationKind, path: Layout, scope: u32, name: Box<str>, class: u64 },
    Global { name: Box<str>, class: u64 },
    /// Every scope merged into module scope `scope` of `path`.
    Scopes { path: Layout, scope: u32 },
    /// The files `scope` of `path` pulls in through its global links.
    GlobalReach { path: Layout, scope: u32, class: u64 },
    /// The module scope `specifier` names, imported from a file in `directory`.
    Resolve { directory: reads::DepPath, specifier: Box<str> },
    /// The module scope `specifier` names anywhere in the program (resolved
    /// without consulting the importer's directory, e.g. config `paths`).
    ResolveProgram { specifier: Box<str> },
    /// Every augmentation of the program's module scopes in `classes`.
    Augmentations { classes: u64 },
}

/// A program's inputs with their texts (`None`: unreadable) and which global
/// names each may publish.
pub(super) type Survey = Arc<[(PathBuf, Option<Arc<str>>, Publishes)]>;

/// Which global names a surveyed input's text may publish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Publishes {
    /// Any: it holds a name-independent hint, or can't be read.
    Any,
    /// Those it spells.
    Spelled,
    /// None: a module declaring nothing global ([`crate::names::modules::resolution::joins`]).
    Nothing,
}

impl Publishes {
    /// Whether a text it holds (`spelled`: the text spells the name) may
    /// publish that name.
    pub fn name(self, spelled: bool) -> bool {
        match self {
            Publishes::Any => true,
            Publishes::Spelled => spelled,
            Publishes::Nothing => false,
        }
    }
}

/// A program's input list (when known), its reads other than which files
/// exist, and those listing reads ([`reads::track_listing`]).
pub(super) type ListedInputs = (Known<Arc<Vec<PathBuf>>>, Arc<Reads>, Arc<Reads>);

/// A survey, with what it read for the scans of lookups over it: the
/// inputs' [`reads::Dep::Text`] reads, in survey order, and the listing's
/// as a group ([`reads::Scan::files`]).
#[derive(Clone)]
pub(super) struct Surveyed {
    pub sources: Survey,
    pub reads: Arc<Reads>,
    /// The name-independent publication hints each text was checked for.
    pub hints: Arc<[Box<str>]>,
    /// The patterns deciding whether a text may publish globals at all.
    pub publishers: Arc<[Box<str>]>,
    pub modules: Arc<[Box<str>]>,
}

/// Which global names text (`None`: unreadable) may publish.
pub(super) fn publishes(text: Option<&str>, hints: &[Box<str>], publishers: &[Box<str>], modules: &[Box<str>]) -> Publishes {
    match text {
        Some(text) if !hints.iter().any(|hint| text.contains(&**hint)) => {
            if crate::names::modules::resolution::joins(publishers, modules, text) { Publishes::Spelled } else { Publishes::Nothing }
        }
        _ => Publishes::Any,
    }
}

impl Surveyed {
    /// The inputs whose text changed, by the editor's `keep`.
    fn changed(&self, revision: u64, keep: &mut Keep<'_>) -> Vec<usize> {
        self.sources.iter().enumerate().filter(|(_, (path, ..))| !keep(revision, None, Some(path))).map(|(at, _)| at).collect()
    }

    /// This survey with inputs `changed` read again.
    fn patched(&self, changed: &[usize]) -> Surveyed {
        let mut sources = self.sources.to_vec();
        let mut deps = self.reads.deps.clone();
        for &at in changed {
            let (path, text, published) = &mut sources[at];
            let (now, hash) = reads::read_unrecorded(path);
            *published = publishes(now.as_deref(), &self.hints, &self.publishers, &self.modules);
            *text = now;
            if let Some(reads::Dep::Text(_, read)) = deps.get_mut(at) { *read = hash }
        }
        Surveyed {
            sources: sources.into(),
            reads: Arc::new(Reads { deps, groups: self.reads.groups.clone(), ..Default::default() }),
            hints: self.hints.clone(), publishers: self.publishers.clone(), modules: self.modules.clone(),
        }
    }

    /// Whether input `at`'s text may publish global `name` (`text`: its
    /// sketch alone).
    fn may_publish(&self, at: usize, name: &str, text: &(Survey, Sketches)) -> bool {
        let mut holds = [false];
        text.1.mark(name, &text.0, &mut holds, &TextHolds::default());
        self.sources[at].2.name(holds[0])
    }
}

/// The byte trigrams each surveyed input's text holds, hashed into a fixed
/// set of bits (2 KiB per input): a name can only occur in a text holding
/// every trigram of it, so only those texts are searched. Kept per bit (the
/// inputs holding it), so a name's candidates are a few rows ANDed together
/// instead of a test of every input.
#[derive(Clone)]
pub(super) struct Sketches {
    /// Words per row: one bit per input.
    width: usize,
    /// Row `bit` is `rows[bit * width..][..width]`.
    rows: Box<[u64]>,
    /// The inputs with a readable text.
    readable: Box<[u64]>,
}

const SKETCH_BITS: usize = 256 * 64;

pub(super) type Words = Arc<Sketches>;

/// Which texts spell which global names: programs of one run mostly share
/// their libraries, so each pair is searched once. By the text's address,
/// which a run's survey keeps alive.
#[derive(Default)]
pub(super) struct TextHolds(RwLock<FxHashMap<Box<str>, FxHashMap<usize, bool>>>);

impl TextHolds {
    fn holds(&self, name: &str, text: &Arc<str>, search: impl FnOnce() -> bool) -> bool {
        let at = Arc::as_ptr(text).cast::<u8>() as usize;
        if let Some(found) = self.0.read().expect("run text holds").get(name).and_then(|texts| texts.get(&at)) { return *found }
        let found = search();
        self.0.write().expect("run text holds").entry(name.into()).or_default().insert(at, found);
        found
    }
}

fn trigram_bit(gram: &[u8]) -> usize {
    let packed = u32::from(gram[0]) | u32::from(gram[1]) << 8 | u32::from(gram[2]) << 16;
    (packed.wrapping_mul(0x9E37_79B1) >> 15) as usize % SKETCH_BITS
}

impl Sketches {
    /// Marks in `holding` (one flag per input of `survey`, which these
    /// sketches were built from) exactly the inputs whose text contains
    /// `name`, as a substring search of every text would.
    pub(super) fn mark(&self, name: &str, survey: &Survey, holding: &mut [bool], known: &TextHolds) {
        let finder = memchr::memmem::Finder::new(name.as_bytes());
        let mut candidates = self.readable.to_vec();
        for bit in name.as_bytes().windows(3).map(trigram_bit) {
            for (word, row) in candidates.iter_mut().zip(&self.rows[bit * self.width..][..self.width]) { *word &= row }
        }
        for (index, mut word) in candidates.into_iter().enumerate() {
            while word != 0 {
                let input = index * 64 + word.trailing_zeros() as usize;
                word &= word - 1;
                let (Some((_, Some(text), _)), Some(holds)) = (survey.get(input), holding.get_mut(input)) else { continue };
                if known.holds(name, text, || finder.find(text.as_bytes()).is_some()) { *holds = true }
            }
        }
    }

    fn of(survey: &Survey) -> Sketches {
        let width = survey.len().div_ceil(64);
        let mut sketches = Sketches { width, rows: vec![0u64; SKETCH_BITS * width].into(), readable: vec![0u64; width].into() };
        for (input, (_, text, published)) in survey.iter().enumerate() {
            // Only `Publishes::Spelled` consults the trigram sketch (`Publishes::name`).
            if matches!(published, Publishes::Spelled) {
                sketches.add(input, text.as_deref());
            }
        }
        sketches
    }

    /// Adds input `input`'s text: its trigrams join those it held (a superset
    /// still marks exactly, see [`Sketches::mark`]).
    fn add(&mut self, input: usize, text: Option<&str>) {
        let Some(text) = text else { return };
        let (word, mask) = (input / 64, 1u64 << (input % 64));
        self.readable[word] |= mask;
        for gram in text.as_bytes().windows(3) { self.rows[trigram_bit(gram) * self.width + word] |= mask }
    }
}

/// The trigram sketches of `survey`'s texts.
pub(super) fn sketch_texts(survey: &Survey) -> Words {
    Arc::new(Sketches::of(survey))
}

/// Module scope (path, scope) -> the scopes that augment it.
pub(super) type Augmentations = FxHashMap<(Layout, u32), Vec<(Layout, u32)>>;

/// A module answer's target with its file by path.
#[derive(Clone)]
pub(super) enum StableTarget {
    Node(Layout, u32),
    Scope(Layout, u32),
}

/// Key for [`Snapshot::unaugmented_exports`]:
/// `(settings, config_extensions_hash, layout, scope, name, class)`.
pub(super) type UnaugmentedExportKey = (usize, u64, Layout, u32, Box<str>, u64);

/// A program-independent `Publication { kind: Exports }` answer valid in any
/// program where every scope in `checked_scopes` has no augmentations.
#[derive(Clone)]
pub(super) struct UnaugmentedExport {
    pub targets: Arc<[StableTarget]>,
    pub own_reads: Arc<Reads>,
    pub checked_scopes: Box<[(Layout, u32)]>,
}

/// One file's run unit: its text hash and the unit, when it parses.
#[derive(Default)]
struct UnitSlot {
    loaded: std::sync::OnceLock<(u64, Option<Arc<super::units::Unit>>)>,
    /// [`Snapshot::lints`] when a lint last asked for this unit.
    last_asked: std::sync::atomic::AtomicU64,
}

impl Snapshot {
    pub(super) fn retire_idle(&self) {
        *self.uses.lock().expect("program uses") = Some(Default::default());
    }

    /// A lint is using program (`settings`, `program`).
    pub(super) fn using_program(&self, settings: usize, program: u64) {
        if let Some(uses) = &mut *self.uses.lock().expect("program uses") {
            uses.insert((settings, program), self.lints.load(std::sync::atomic::Ordering::Relaxed));
        }
    }

    /// A lint ended: programs and units idle since long are dropped, here
    /// and from `kept`, the units kept between runs.
    pub(super) fn lint_ended(&self, kept: &Mutex<FxHashMap<PathBuf, Arc<super::units::Unit>>>) {
        let now = self.lints.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let retired: Vec<(usize, u64)> = {
            let mut guard = self.uses.lock().expect("program uses");
            let Some(uses) = &mut *guard else { return };
            let idle: Vec<_> = uses.iter().filter(|(_, &last)| last + PROGRAM_IDLE_LINTS < now).map(|(&key, _)| key).collect();
            for key in &idle { uses.remove(key); }
            idle
        };
        if !retired.is_empty() {
            for (settings, program) in retired { self.forget_program(settings, program) }
            // Drop raw text/mention/scan scratch caches from retired programs
            // (active units and surveys already keep their own `Arc<str>`).
            self.texts.write().expect("run texts").clear();
            self.tested.write().expect("run tested").clear();
            self.mentions.write().expect("run mentions").clear();
            // A program's worth of pages went free: the system can have them.
            crate::alloc::trim();
            crate::alloc::release();
        }
        if now % UNIT_SWEEP_LINTS == 0 {
            let mut forgotten = Vec::new();
            self.units.write().expect("run units").retain(|path, (_, slot)| {
                let keep = slot.last_asked.load(std::sync::atomic::Ordering::Relaxed) + UNIT_IDLE_LINTS >= now;
                if !keep { forgotten.push(PathBuf::from(path)) }
                keep
            });
            let mut kept = kept.lock().expect("unit cache");
            for path in forgotten { kept.remove(&path); }
        }
    }

    /// Drops what the run keeps for one program alone.
    fn forget_program(&self, settings: usize, program: u64) {
        let other = |s: usize, p: u64| s != settings || p != program;
        self.answers.write().expect("run answers").retain(|key, _| other(key.0, key.1));
        let mut retired = self.retired.lock().expect("retired answers");
        self.modules.write().expect("run modules").retain(|key, (_, answer)| {
            let keep = other(key.settings, key.program);
            if let (false, Some(retired)) = (keep, retired.as_mut()) { retired.push((key.clone(), answer.clone())) }
            keep
        });
        self.augmentations.write().expect("run augmentations").retain(|key, _| other(key.settings, key.program));
        self.candidates.lock().expect("run slots").retain(|key, _| other(key.0, key.1));
        self.surveys.lock().expect("run slots").retain(|key, _| other(key.0, key.1));
        self.words.lock().expect("run slots").retain(|key, _| other(key.0, key.1));
        self.input_sets.write().expect("run input sets").retain(|key, _| key.1 != program);
        self.listed.write().expect("run listed").retain(|key, _| key.1 != program);
    }

    pub(super) fn new(revision: u64) -> Snapshot {
        Snapshot { revision, ..Default::default() }
    }

    /// From now on, module answers of retired programs are kept for
    /// [`Snapshot::module_answers`].
    pub(super) fn keep_retired(&self) {
        self.retired.lock().expect("retired answers").get_or_insert_with(Vec::new);
    }

    /// Every module answer this run holds or retired.
    pub(super) fn module_answers(&self) -> Vec<(ModuleKey, Cached<Arc<[StableTarget]>>)> {
        let mut answers: Vec<_> = self.retired.lock().expect("retired answers").as_mut().map(std::mem::take).unwrap_or_default();
        answers.extend(self.modules.read().expect("run modules").iter().map(|(key, (_, answer))| (key.clone(), answer.clone())));
        answers
    }

    /// From now on, a module question this run has no answer to yet is
    /// asked of `kept` first.
    pub(super) fn keep_from(&self, kept: Arc<dyn KeptModules>) {
        *self.kept.write().expect("kept answers") = Some(kept);
    }

    /// Lets go of what [`Self::keep_from`] took.
    pub(super) fn drop_kept(&self) {
        *self.kept.write().expect("kept answers") = None;
    }

    /// Whether a saved cache is attached to this run for answering module questions.
    pub(super) fn has_kept(&self) -> bool {
        self.kept.read().expect("kept answers").is_some()
    }

    /// Saved `definition` rule answers for `(rel, name)` on text hashing `content`.
    pub(super) fn nav_defs(&self, linter: &super::Linter, rel: &str, name: &str, content: u64) -> Option<(Vec<super::navigation::Definition>, Arc<Reads>)> {
        let kept = self.kept.read().expect("kept answers").clone()?;
        kept.nav_defs(linter, rel, name, content)
    }

    /// A run at revision `to` starting with this run's answers that still
    /// hold: an editor's next lint after a keystroke redoes only what read
    /// the edited files.
    pub(super) fn carry(self, to: u64, keep: &mut Keep<'_>) -> Snapshot {
        let Snapshot { revision, paths, catalogs, units, nav_parsed, modules, augmentations, prefetched: _, input_sets: _, mentions: _, text_holds: _, listed: _, anchors, listings, links, texts, warmer, warmed: _, pulled, pulled_relative, config_resolves, pulled_packages, ambient, module_decls, unaugmented_exports,
            candidates, surveys, words, configurations, metadata, packages, answers, tested: _, frames, products, modified, editor, lints: _, uses: _, retired: _, kept: _ } = self;
        // A survey holds while its listing does; inputs whose text changed
        // are read again, and what was built from them patched to match.
        let mut patched: FxHashMap<(usize, u64), Vec<usize>> = FxHashMap::default();
        let surveys: FxHashMap<_, _> = surveys.into_inner().expect("run slots").into_iter().filter_map(|(key, slot)| {
            let survey = slot.get()?;
            let listing = Reads { groups: survey.value.reads.groups.clone(), ..Default::default() };
            if !keep(revision, Some(&listing), None) { return None }
            let changed = survey.value.changed(revision, keep);
            if changed.is_empty() { return Some((key, slot)) }
            let now = Cached { value: survey.value.patched(&changed), reads: survey.reads.clone() };
            patched.insert(key, changed);
            Some((key, Arc::new(std::sync::OnceLock::from(now))))
        }).collect();
        let (candidates, words) = patch_surveyed(&surveys, &patched, candidates, words);
        Snapshot {
            revision: to,
            paths: paths.carry(to, keep),
            catalogs: catalogs.carry(to, keep),
            units: carried(units, |path, (at, slot)| {
                let names = slot.loaded.get().and_then(|(_, unit)| unit.as_ref()?.names.get()).map(|names| &*names.reads);
                keep(at, names, Some(std::path::Path::new(&path))).then(|| (path, (to, slot.clone())))
            }),
            nav_parsed: carried(nav_parsed, |path, (at, parsed)| {
                let names = parsed.names.get().map(|n| &*n.reads);
                keep(at, names, Some(std::path::Path::new(&path))).then(|| (path, (to, parsed)))
            }),
            modules: carried_in_place(modules, to, keep),
            augmentations: carried_in_place(augmentations, to, keep),
            prefetched: Default::default(),
            input_sets: Default::default(),
            mentions: Default::default(),
            text_holds: Default::default(),
            listed: Default::default(),
            anchors: carried(anchors, |(at, settings, dir), answer| keep(at, Some(&answer.reads), None).then(|| ((to, settings, dir), answer))),
            listings: carried(listings, |dir, (at, listing)| keep(at, None, Some(std::path::Path::new(&dir))).then_some((dir, (to, listing)))),
            links: carried(links, |dir, (at, target)| keep(at, None, Some(std::path::Path::new(&dir))).then_some((dir, (to, target)))),
            texts: carried(texts, |path, (at, text, hash)| keep(at, None, Some(std::path::Path::new(&path))).then_some((path, (to, text, hash)))),
            warmer,
            warmed: Default::default(),
            pulled: carried(pulled, |settings, inner| {
                let kept: FxHashMap<_, _> = inner.into_iter()
                    .filter(|(path, (at, _))| keep(*at, None, Some(std::path::Path::new(path))))
                    .map(|(path, (_, info))| (path, (to, info)))
                    .collect();
                (!kept.is_empty()).then_some((settings, kept))
            }),
            pulled_relative: carried(pulled_relative, |settings, dirs| {
                let kept_dirs: FxHashMap<_, _> = dirs.into_iter().filter_map(|(dir, specs)| {
                    let kept_specs: FxHashMap<_, _> = specs.into_iter()
                        .filter(|(_, (at, cached))| keep(*at, Some(&cached.reads), None))
                        .map(|(spec, (_, cached))| (spec, (to, cached)))
                        .collect();
                    (!kept_specs.is_empty()).then_some((dir, kept_specs))
                }).collect();
                (!kept_dirs.is_empty()).then_some((settings, kept_dirs))
            }),
            config_resolves: carried(config_resolves, |outer, specs| {
                let kept: FxHashMap<_, _> = specs.into_iter()
                    .filter(|(_, (at, cached))| keep(*at, Some(&cached.reads), None))
                    .map(|(spec, (_, cached))| (spec, (to, cached)))
                    .collect();
                (!kept.is_empty()).then_some((outer, kept))
            }),
            pulled_packages: carried(pulled_packages, |outer, specs| {
                let kept: FxHashMap<_, _> = specs.into_iter()
                    .filter(|(_, (at, cached))| keep(*at, Some(&cached.reads), None))
                    .map(|(spec, (_, cached))| (spec, (to, cached)))
                    .collect();
                (!kept.is_empty()).then_some((outer, kept))
            }),
            ambient: carried(ambient, |settings, inner| {
                let kept: FxHashMap<_, _> = inner.into_iter()
                    .filter(|(path, (at, _))| keep(*at, None, Some(std::path::Path::new(path))))
                    .map(|(path, (_, info))| (path, (to, info)))
                    .collect();
                (!kept.is_empty()).then_some((settings, kept))
            }),
            module_decls: carried(module_decls, |(path, classes), (at, hash, cached)| keep(at, Some(&cached.reads), Some(&path)).then(|| ((path, classes), (to, hash, cached)))),
            unaugmented_exports: carried(unaugmented_exports, |key, (at, entry)| keep(at, Some(&entry.own_reads), Some(&key.2.path)).then(|| (key, (to, entry)))),
            candidates,
            words,
            surveys: Mutex::new(surveys),
            configurations: carried(configurations, |(at, settings, dir), answer| keep(at, Some(&answer.reads), None).then(|| ((to, settings, dir), answer))),
            metadata,
            packages: carried(packages, |(at, settings, root, subpath, conditions), answer|
                keep(at, Some(&answer.reads), None).then(|| ((to, settings, root, subpath, conditions), answer))),
            answers: RwLock::new(answers.into_inner().expect("run answers").into_iter().map(|(program, table)| {
                (program, Arc::new(table.carry(to, keep)))
            }).collect()),
            tested: Default::default(),
            frames,
            products,
            modified,
            editor,
            lints: Default::default(),
            uses: Default::default(),
            retired: Mutex::new(None),
            kept: Default::default(),
        }
    }

    /// Like [`Self::carry`], cloning kept entries from a shared snapshot when
    /// another thread still holds a reference to `self`.
    pub(super) fn carry_ref(&self, to: u64, keep: &mut Keep<'_>) -> Snapshot {
        let units: FxHashMap<_, _> = self.units.read().expect("run units").iter().filter_map(|(path, (at, slot))| {
            let names = slot.loaded.get().and_then(|(_, unit)| unit.as_ref()?.names.get()).map(|names| &*names.reads);
            keep(*at, names, Some(std::path::Path::new(path))).then(|| (path.clone(), (to, slot.clone())))
        }).collect();
        let nav_parsed: FxHashMap<_, _> = self.nav_parsed.read().expect("nav parsed").iter().filter_map(|(path, (at, parsed))| {
            let names = parsed.names.get().map(|n| &*n.reads);
            keep(*at, names, Some(std::path::Path::new(path))).then(|| (path.clone(), (to, parsed.clone())))
        }).collect();
        let modules: FxHashMap<_, _> = self.modules.read().expect("run modules").iter().filter_map(|(k, (at, ans))| {
            keep(*at, Some(&ans.reads), None).then(|| (k.clone(), (to, ans.clone())))
        }).collect();
        let augmentations: FxHashMap<_, _> = self.augmentations.read().expect("run augmentations").iter().filter_map(|(k, (at, ans))| {
            keep(*at, Some(&ans.reads), None).then(|| (k.clone(), (to, ans.clone())))
        }).collect();
        let anchors: FxHashMap<_, _> = self.anchors.read().expect("run anchors").iter().filter_map(|((at, s, d), ans)| {
            keep(*at, Some(&ans.reads), None).then(|| ((to, *s, d.clone()), ans.clone()))
        }).collect();
        let listings: FxHashMap<_, _> = self.listings.read().expect("run listings").iter().filter_map(|(dir, (at, l))| {
            keep(*at, None, Some(std::path::Path::new(dir))).then(|| (dir.clone(), (to, l.clone())))
        }).collect();
        let links: FxHashMap<_, _> = self.links.read().expect("run links").iter().filter_map(|(dir, (at, t))| {
            keep(*at, None, Some(std::path::Path::new(dir))).then(|| (dir.clone(), (to, t.clone())))
        }).collect();
        let texts: FxHashMap<_, _> = self.texts.read().expect("run texts").iter().filter_map(|(path, (at, t, h))| {
            keep(*at, None, Some(std::path::Path::new(path))).then(|| (path.clone(), (to, t.clone(), *h)))
        }).collect();
        let pulled: FxHashMap<_, _> = self.pulled.read().expect("run pulled").iter().filter_map(|(&s, inner)| {
            let kept: FxHashMap<_, _> = inner.iter()
                .filter(|(path, (at, _))| keep(*at, None, Some(std::path::Path::new(path))))
                .map(|(path, (_, info))| (path.clone(), (to, info.clone())))
                .collect();
            (!kept.is_empty()).then_some((s, kept))
        }).collect();
        let pulled_relative: FxHashMap<_, _> = self.pulled_relative.read().expect("run pulled_relative").iter().filter_map(|(&s, dirs)| {
            let kept_dirs: FxHashMap<_, _> = dirs.iter().filter_map(|(dir, specs)| {
                let kept_specs: FxHashMap<_, _> = specs.iter()
                    .filter(|(_, (at, c))| keep(*at, Some(&c.reads), None))
                    .map(|(spec, (_, c))| (spec.clone(), (to, c.clone())))
                    .collect();
                (!kept_specs.is_empty()).then_some((dir.clone(), kept_specs))
            }).collect();
            (!kept_dirs.is_empty()).then_some((s, kept_dirs))
        }).collect();
        let config_resolves: FxHashMap<_, _> = self.config_resolves.read().expect("run config_resolves").iter().filter_map(|(&outer, specs)| {
            let kept: FxHashMap<_, _> = specs.iter()
                .filter(|(_, (at, c))| keep(*at, Some(&c.reads), None))
                .map(|(spec, (_, c))| (spec.clone(), (to, c.clone())))
                .collect();
            (!kept.is_empty()).then_some((outer, kept))
        }).collect();
        let pulled_packages: FxHashMap<_, _> = self.pulled_packages.read().expect("run pulled_packages").iter().filter_map(|(&outer, specs)| {
            let kept: FxHashMap<_, _> = specs.iter()
                .filter(|(_, (at, c))| keep(*at, Some(&c.reads), None))
                .map(|(spec, (_, c))| (spec.clone(), (to, c.clone())))
                .collect();
            (!kept.is_empty()).then_some((outer, kept))
        }).collect();
        let ambient: FxHashMap<_, _> = self.ambient.read().expect("run ambient").iter().filter_map(|(&s, inner)| {
            let kept: FxHashMap<_, _> = inner.iter()
                .filter(|(path, (at, _))| keep(*at, None, Some(std::path::Path::new(path))))
                .map(|(path, (_, info))| (path.clone(), (to, *info)))
                .collect();
            (!kept.is_empty()).then_some((s, kept))
        }).collect();
        let module_decls: FxHashMap<_, _> = self.module_decls.read().expect("run module_decls").iter().filter_map(|((path, classes), (at, hash, c))| {
            keep(*at, Some(&c.reads), Some(path)).then(|| ((path.clone(), *classes), (to, *hash, c.clone())))
        }).collect();
        let unaugmented_exports: FxHashMap<_, _> = self.unaugmented_exports.read().expect("run unaugmented").iter().filter_map(|(k, (at, entry))| {
            keep(*at, Some(&entry.own_reads), Some(&k.2.path)).then(|| (k.clone(), (to, entry.clone())))
        }).collect();
        let configurations: FxHashMap<_, _> = self.configurations.read().expect("run configs").iter().filter_map(|((at, s, d), ans)| {
            keep(*at, Some(&ans.reads), None).then(|| ((to, *s, d.clone()), ans.clone()))
        }).collect();
        let metadata: FxHashMap<_, _> = self.metadata.read().expect("run metadata").clone();
        let packages: FxHashMap<_, _> = self.packages.read().expect("run packages").iter().filter_map(|((at, s, r, sub, cond), ans)| {
            keep(*at, Some(&ans.reads), None).then(|| ((to, *s, r.clone(), sub.clone(), cond.clone()), ans.clone()))
        }).collect();
        let answers: FxHashMap<_, _> = self.answers.read().expect("run answers").iter().map(|(program, table)| {
            (program.clone(), Arc::new(table.carry(to, keep)))
        }).collect();
        let frames = self.frames.read().expect("run frames").clone();
        let products = self.products.read().expect("run products").clone();
        let modified = self.modified.read().expect("run modified").clone();
        Snapshot {
            revision: to,
            paths: self.paths.carry_ref(to, keep),
            catalogs: self.catalogs.carry_ref(to, keep),
            units: RwLock::new(units),
            nav_parsed: RwLock::new(nav_parsed),
            modules: RwLock::new(modules),
            augmentations: RwLock::new(augmentations),
            prefetched: Default::default(),
            input_sets: Default::default(),
            mentions: Default::default(),
            text_holds: Default::default(),
            listed: Default::default(),
            anchors: RwLock::new(anchors),
            listings: RwLock::new(listings),
            links: RwLock::new(links),
            texts: RwLock::new(texts),
            warmer: Default::default(),
            warmed: Default::default(),
            pulled: RwLock::new(pulled),
            pulled_relative: RwLock::new(pulled_relative),
            config_resolves: RwLock::new(config_resolves),
            pulled_packages: RwLock::new(pulled_packages),
            ambient: RwLock::new(ambient),
            module_decls: RwLock::new(module_decls),
            unaugmented_exports: RwLock::new(unaugmented_exports),
            candidates: Default::default(),
            words: Default::default(),
            surveys: Default::default(),
            configurations: RwLock::new(configurations),
            metadata: RwLock::new(metadata),
            packages: RwLock::new(packages),
            answers: RwLock::new(answers),
            tested: Default::default(),
            frames: RwLock::new(frames),
            products: RwLock::new(products),
            modified: RwLock::new(modified),
            editor: None,
            lints: Default::default(),
            uses: Default::default(),
            retired: Mutex::new(None),
            kept: Default::default(),
        }
    }

    /// Returns a cached full parse + line index + resolved names slot for
    /// navigation queries on `path` with text hash `hash` and parse plan `plan`.
    pub(super) fn nav_parsed(
        &self,
        revision: u64,
        path: &std::path::Path,
        hash: u64,
        plan: u64,
        text: &str,
        parse: impl FnOnce() -> Result<super::units::ParsedFile, (u32, String)>,
    ) -> Result<Arc<NavParsed>, (u32, String)> {
        let key = path.as_os_str();
        if let Some(found) = self.nav_parsed.read().expect("nav parsed").get(key)
            .filter(|(at, entry)| *at == revision && entry.hash == hash && entry.plan == plan)
            .map(|(_, entry)| entry.clone())
        {
            return Ok(found);
        }
        let parsed = parse()?;
        let lines = crate::line_index::LineIndex::new(text);
        let entry = Arc::new(NavParsed { hash, plan, parsed, lines, names: std::sync::OnceLock::new() });
        let mut guard = self.nav_parsed.write().expect("nav parsed");
        if let Some((at, existing)) = guard.get(key) {
            if *at == revision && existing.hash == hash && existing.plan == plan {
                return Ok(existing.clone());
            }
        }
        guard.insert(key.to_os_string(), (revision, entry.clone()));
        Ok(entry)
    }

    /// The run's unit for `path` at `revision`, loaded once even when
    /// several lint threads ask at the same time (the others wait).
    pub(super) fn unit(&self, revision: u64, path: &std::path::Path,
        load: impl FnOnce() -> (u64, Option<Arc<super::units::Unit>>)) -> (u64, Option<Arc<super::units::Unit>>) {
        let key = path.as_os_str();
        let known = self.units.read().expect("run units").get(key)
            .filter(|(at, _)| *at == revision).map(|(_, slot)| slot.clone());
        let slot = known.unwrap_or_else(|| {
            let mut units = self.units.write().expect("run units");
            match units.get(key) {
                Some((at, slot)) if *at == revision => slot.clone(),
                _ => {
                    let slot = Arc::new(UnitSlot::default());
                    units.insert(key.to_os_string(), (revision, slot.clone()));
                    slot
                }
            }
        });
        slot.last_asked.store(self.lints.load(std::sync::atomic::Ordering::Relaxed), std::sync::atomic::Ordering::Relaxed);
        slot.loaded.get_or_init(load).clone()
    }

    /// Whether `path` is a file, from its directory's listing; the caller
    /// records the read.
    pub(super) fn is_file(&self, revision: u64, path: &std::path::Path) -> bool {
        // Resolution probes many candidate names per directory: list each
        // directory once instead of asking the file system per name.
        match path.parent().and_then(|dir| self.listing(revision, dir)) {
            Some(listing) => reads::is_file_listed(path, &listing),
            None => reads::is_file_unrecorded(path),
        }
    }

    /// Whether `path` is a directory, from its parent directory's listing;
    /// the caller records the read.
    pub(super) fn is_dir(&self, revision: u64, path: &std::path::Path) -> bool {
        if self.missing_folder(revision, path).is_some() {
            return false;
        }
        match path.parent().and_then(|dir| self.listing(revision, dir)) {
            Some(listing) => reads::is_dir_listed(path, &listing),
            None => reads::is_dir_unrecorded(path),
        }
    }

    /// The missing folder a probe of `path` answers no through, if any
    /// ([`reads::missing_ancestor`]).
    pub(super) fn missing_folder(&self, revision: u64, path: &std::path::Path) -> Option<std::path::PathBuf> {
        reads::missing_ancestor(path, &|dir| self.listing(revision, dir))
    }

    /// Where the directory link at `dir` leads, resolved once per revision.
    pub(super) fn link(&self, revision: u64, dir: &std::path::Path) -> Option<PathBuf> {
        let key = dir.as_os_str();
        if let Some((at, target)) = self.links.read().expect("run links").get(key) {
            if *at == revision { return target.clone() }
        }
        let target = match dir.parent().and_then(|parent| self.listing(revision, parent)) {
            Some(listing) if !reads::may_be_link(dir, &listing) => None,
            _ => reads::resolve_link_unrecorded(dir),
        };
        self.links.write().expect("run links").insert(key.to_os_string(), (revision, target.clone()));
        target
    }

    /// `dir`'s listing, read once per revision ([`reads::list_known`]).
    pub(super) fn listing(&self, revision: u64, dir: &std::path::Path) -> Option<Arc<reads::Listing>> {
        let key = dir.as_os_str();
        if let Some((at, listing)) = self.listings.read().expect("run listings").get(key) {
            if *at == revision { return listing.clone() }
        }
        let listing = reads::list_known(dir, &|parent| self.listing(revision, parent)).map(Arc::new);
        self.listings.write().expect("run listings").insert(key.to_os_string(), (revision, listing.clone()));
        listing
    }

    /// What `path`'s text pulls into programs under settings `settings`
    /// (with its text's hash), worked out once per revision: programs
    /// follow the same files, which need not stay in memory for it.
    pub(super) fn pulled(&self, revision: u64, settings: usize, path: &std::path::Path, compute: impl FnOnce() -> Pulled) -> Arc<Pulled> {
        let key = path.as_os_str();
        if let Some((at, found)) = self.pulled.read().expect("run pulls").get(&settings).and_then(|m| m.get(key)) {
            if *at == revision { return found.clone() }
        }
        let found = Arc::new(compute());
        self.pulled.write().expect("run pulls").entry(settings).or_default().insert(key.to_os_string(), (revision, found.clone()));
        found
    }

    /// Reads `path` ahead of this run's own read of it, once per run.
    pub(super) fn warm(&self, path: &std::path::Path) {
        if self.warmed.lock().expect("run warmed").insert(path.as_os_str().to_os_string()) { self.warmer.warm(path) }
    }

    /// Relative specifier resolution during `pulled_inputs`, shared across
    /// every program in the run while preserving all recorded filesystem reads.
    pub(super) fn pulled_relative(
        &self,
        revision: u64,
        settings: usize,
        dir: &std::path::Path,
        specifier: &str,
        resolve: impl FnOnce() -> Result<Option<PathBuf>, ()>,
    ) -> Result<Option<PathBuf>, ()> {
        let dir_key = dir.as_os_str();
        if let Some((at, found)) = self.pulled_relative.read().expect("run pulled relative")
            .get(&settings)
            .and_then(|by_dir| by_dir.get(dir_key))
            .and_then(|by_spec| by_spec.get(specifier))
        {
            if *at == revision {
                reads::note_group(&found.reads);
                return Ok(found.value.clone());
            }
        }
        let computed = Cached::compute(resolve);
        reads::note_group(&computed.reads);
        let value = computed.value?;
        self.pulled_relative.write().expect("run pulled relative")
            .entry(settings).or_default()
            .entry(dir_key.to_os_string()).or_default()
            .insert(Box::<str>::from(specifier), (revision, Cached { value: value.clone(), reads: computed.reads }));
        Ok(value)
    }

    /// Config `Paths`/`Base` resolution of a bare `specifier` shared across all
    /// sibling programs with the same `(settings, config_key)`, preserving all
    /// recorded filesystem reads.
    pub(super) fn config_resolve(
        &self,
        revision: u64,
        settings: usize,
        config_key: u64,
        specifier: &str,
        resolve: impl FnOnce() -> Result<Option<PathBuf>, ()>,
    ) -> Result<Option<PathBuf>, ()> {
        if let Some((at, found)) = self.config_resolves.read().expect("run config resolves")
            .get(&(settings, config_key))
            .and_then(|by_spec| by_spec.get(specifier))
        {
            if *at == revision {
                reads::note_group(&found.reads);
                return Ok(found.value.clone());
            }
        }
        let computed = Cached::compute(resolve);
        reads::note_group(&computed.reads);
        let value = computed.value?;
        self.config_resolves.write().expect("run config resolves")
            .entry((settings, config_key)).or_default()
            .insert(Box::<str>::from(specifier), (revision, Cached { value: value.clone(), reads: computed.reads }));
        Ok(value)
    }

    /// Package (`node_modules`) resolution of a bare `specifier` shared across
    /// all subdirectories and sibling programs with the same existing ancestor
    /// package directories, preserving all recorded filesystem reads.
    pub(super) fn pulled_package(
        &self,
        revision: u64,
        settings: usize,
        preserves_links: bool,
        pkg_dirs_hash: u64,
        specifier: &str,
        resolve: impl FnOnce() -> Result<PackageProbe, ()>,
    ) -> Result<PackageProbe, ()> {
        if let Some((at, found)) = self.pulled_packages.read().expect("run pulled packages")
            .get(&(settings, preserves_links, pkg_dirs_hash))
            .and_then(|by_spec| by_spec.get(specifier))
        {
            if *at == revision {
                reads::note_group(&found.reads);
                return Ok(found.value.clone());
            }
        }
        let computed = Cached::compute(resolve);
        reads::note_group(&computed.reads);
        let value = computed.value?;
        self.pulled_packages.write().expect("run pulled packages")
            .entry((settings, preserves_links, pkg_dirs_hash)).or_default()
            .insert(Box::<str>::from(specifier), (revision, Cached { value: value.clone(), reads: computed.reads }));
        Ok(value)
    }

    /// Cached ambient module declarations for `(path, classes)` when `path`'s
    /// text still hashes to `hash`.
    pub(super) fn module_decls(&self, revision: u64, path: &reads::DepPath, hash: u64, classes: u64) -> Option<Option<(Arc<[Declaration]>, reads::Dep)>> {
        let guard = self.module_decls.read().expect("run module decls");
        let (at, stored_hash, cached) = guard.get(&(path.clone(), classes))?;
        if *at != revision || *stored_hash != hash { return None }
        Some(cached.value.clone())
    }

    pub(super) fn keep_module_decls(&self, revision: u64, path: reads::DepPath, hash: u64, classes: u64, cached: Cached<Option<(Arc<[Declaration]>, reads::Dep)>>) {
        self.module_decls.write().expect("run module decls").insert((path, classes), (revision, hash, cached));
    }

    pub(super) fn unaugmented_export(&self, revision: u64, key: &UnaugmentedExportKey) -> Option<UnaugmentedExport> {
        let guard = self.unaugmented_exports.read().expect("run unaugmented exports");
        let (at, entry) = guard.get(key)?;
        (*at == revision).then(|| entry.clone())
    }

    pub(super) fn keep_unaugmented_export(&self, revision: u64, key: UnaugmentedExportKey, entry: UnaugmentedExport) {
        self.unaugmented_exports.write().expect("run unaugmented exports").insert(key, (revision, entry));
    }

    /// Whether `path` already has a `Pulled` entry at `revision`.
    pub(super) fn has_pulled(&self, revision: u64, settings: usize, path: &std::path::Path) -> bool {
        self.pulled.read().expect("run pulls")
            .get(&settings)
            .and_then(|m| m.get(path.as_os_str()))
            .is_some_and(|(at, _)| *at == revision)
    }

    /// Records `path`'s `(hash, may_declare_ambient)` result from `pulled_inputs`
    /// so `catalog_declarations` across all programs reuses it without re-reading.
    pub(super) fn note_ambient(&self, revision: u64, settings: usize, path: &std::path::Path, hash: u64, ambient: bool) {
        self.ambient.write().expect("run ambient")
            .entry(settings).or_default()
            .insert(path.as_os_str().to_os_string(), (revision, Some((hash, ambient))));
    }

    /// `path`'s `(hash, may_declare_ambient)` at `revision`, computed once across
    /// all programs in the run (`None` when the file is unreadable).
    pub(super) fn ambient_of(&self, revision: u64, settings: usize, path: &std::path::Path, check: impl FnOnce(&str) -> bool) -> Option<(u64, bool)> {
        let key = path.as_os_str();
        if let Some((at, found)) = self.ambient.read().expect("run ambient").get(&settings).and_then(|m| m.get(key)) {
            if *at == revision { return *found }
        }
        if let Some((at, info)) = self.pulled.read().expect("run pulls").get(&settings).and_then(|m| m.get(key)) {
            if *at == revision && info.hash != reads::MISSING {
                let found = Some((info.hash, info.ambient));
                self.ambient.write().expect("run ambient").entry(settings).or_default().insert(key.to_os_string(), (revision, found));
                return found;
            }
        }
        let (text, hash) = self.text_peek(revision, path);
        let found = text.map(|text| (hash, check(&text)));
        self.ambient.write().expect("run ambient").entry(settings).or_default().insert(key.to_os_string(), (revision, found));
        found
    }

    /// Reads `path`'s text without recording, consulting cached listings first
    /// so probes of nonexistent paths avoid `ZwCreateFile`.
    fn read_if_present(&self, revision: u64, path: &std::path::Path) -> (Option<Arc<str>>, u64) {
        if reads::overlaid(path).is_none()
            && (self.missing_folder(revision, path).is_some()
                || path.parent().and_then(|dir| self.listing(revision, dir)).is_some_and(|listing| !reads::is_file_listed(path, &listing)))
        {
            return (None, reads::MISSING);
        }
        reads::read_unrecorded(path)
    }

    /// `path`'s text and hash, read once per revision; the caller records
    /// the read.
    pub(super) fn text(&self, revision: u64, path: &std::path::Path) -> (Option<Arc<str>>, u64) {
        let key = path.as_os_str();
        if let Some((at, text, hash)) = self.texts.read().expect("run texts").get(key) {
            if *at == revision { return (text.clone(), *hash) }
        }
        if let Some(unit) = self.units.read().expect("run units").get(key)
            .filter(|(at, _)| *at == revision)
            .and_then(|(_, slot)| slot.loaded.get())
            .and_then(|(_, unit)| unit.as_ref()) {
            return (Some(unit.text.clone()), unit.hash);
        }
        let (text, hash) = self.read_if_present(revision, path);
        self.texts.write().expect("run texts").insert(key.to_os_string(), (revision, text.clone(), hash));
        (text, hash)
    }

    /// `path`'s text if already read in this run at `revision`, without touching disk.
    pub(super) fn cached_text(&self, revision: u64, path: &std::path::Path) -> Option<Arc<str>> {
        let key = path.as_os_str();
        if let Some((at, text, _)) = self.texts.read().expect("run texts").get(key) {
            if *at == revision { return text.clone() }
        }
        if let Some(unit) = self.units.read().expect("run units").get(key)
            .filter(|(at, _)| *at == revision)
            .and_then(|(_, slot)| slot.loaded.get())
            .and_then(|(_, unit)| unit.as_ref()) {
            return Some(unit.text.clone());
        }
        None
    }

    /// Reads `path`'s text reusing any already-cached text or unit, without
    /// inserting a new entry into `self.texts` (for whole-program scans that
    /// touch thousands of files only once).
    pub(super) fn text_peek(&self, revision: u64, path: &std::path::Path) -> (Option<Arc<str>>, u64) {
        let key = path.as_os_str();
        if let Some((at, text, hash)) = self.texts.read().expect("run texts").get(key) {
            if *at == revision { return (text.clone(), *hash) }
        }
        if let Some(unit) = self.units.read().expect("run units").get(key)
            .filter(|(at, _)| *at == revision)
            .and_then(|(_, slot)| slot.loaded.get())
            .and_then(|(_, unit)| unit.as_ref()) {
            return (Some(unit.text.clone()), unit.hash);
        }
        self.read_if_present(revision, path)
    }

    /// A program configuration, loaded once per run (`load` records its
    /// reads; failures are not kept).
    pub(super) fn configuration(&self, (revision, settings, dir): (u64, usize, PathBuf),
        load: impl FnOnce() -> Result<Arc<crate::names::modules::resolution::Configuration>, ()>)
        -> Result<Cached<Arc<crate::names::modules::resolution::Configuration>>, ()> {
        let key = (revision, settings, dir.into_os_string());
        if let Some(found) = self.configurations.read().expect("run configurations").get(&key) { return Ok(found.clone()) }
        let answer = Cached::compute(load);
        let Ok(value) = answer.value else { reads::note_group(&answer.reads); return Err(()) };
        let found = Cached { value, reads: answer.reads };
        self.configurations.write().expect("run configurations").insert(key, found.clone());
        Ok(found)
    }

    /// A program's input texts, read once per run; concurrent callers wait
    /// for the one reading.
    pub(super) fn survey(&self, key: (usize, u64), read: impl FnOnce() -> Surveyed) -> Cached<Surveyed> {
        once(&self.surveys, key, read)
    }

    /// A survey's trigram sketches, built once per run.
    pub(super) fn words(&self, key: (usize, u64), build: impl FnOnce() -> Words) -> Cached<Words> {
        once(&self.words, key, build)
    }

    /// The inputs that may publish a global name, computed once per run.
    pub(super) fn candidates(&self, key: (usize, u64, Box<str>), compute: impl FnOnce() -> Arc<[u32]>) -> Cached<Arc<[u32]>> {
        once(&self.candidates, key, compute)
    }

    /// `path`'s metadata parsed from the text with `hash`, parsed once per
    /// text.
    pub(super) fn metadata(&self, path: &std::path::Path, hash: u64, text: &str)
        -> Option<Arc<crate::names::modules::resolution::Json>> {
        let key = path.as_os_str();
        if let Some((at, parsed)) = self.metadata.read().expect("run metadata").get(key) {
            if *at == hash { return parsed.clone() }
        }
        let parsed = crate::names::modules::resolution::parse_metadata(Some(text)).ok().flatten();
        self.metadata.write().expect("run metadata").insert(key.to_os_string(), (hash, parsed.clone()));
        parsed
    }

    /// Runs `load` once per program for this run; concurrent callers wait
    /// for it instead of loading the same files in the same order.
    /// Whether the text hashing to `hash` spells `needle`, searched once.
    /// Whether `path`'s text (hashing `hash`) contains `needle`, sharing one
    /// [`reads::TextMention`] across every caller in this run.
    pub(super) fn text_mentions(&self, path: &reads::DepPath, hash: u64, needle: &str, find: impl FnOnce() -> bool) -> Arc<reads::TextMention> {
        let key = (path.clone(), hash);
        if let Some(needles) = self.mentions.read().expect("run mentions").get(&key) {
            if let Some(known) = needles.iter().find(|known| &*known.needle == needle) { return known.clone() }
        }
        let found = find();
        let mention = Arc::new(reads::TextMention { path: path.clone(), hash, needle: needle.into(), found });
        self.mentions.write().expect("run mentions").entry(key).or_default().push(mention.clone());
        mention
    }

    /// Whether `path` is one of the inputs listed under `key`.
    pub(super) fn is_input(&self, key: (u64, u64), inputs: &[PathBuf], path: &std::path::Path) -> bool {
        let needle = path.as_os_str();
        if let Some(set) = self.input_sets.read().expect("run input sets").get(&key) { return set.contains(needle) }
        let set = Arc::new(inputs.iter().map(|p| p.as_os_str().to_os_string()).collect::<crate::fx_hash::FxHashSet<_>>());
        let holds = set.contains(needle);
        self.input_sets.write().expect("run input sets").insert(key, set);
        holds
    }

    pub(super) fn prefetch(&self, program: u64, load: impl FnOnce()) {
        let slot = self.prefetched.lock().expect("run prefetch").entry(program).or_default().clone();
        slot.get_or_init(load);
    }

    pub(super) fn augmentations(&self, revision: u64, key: &ModuleKey) -> Option<Cached<Arc<Augmentations>>> {
        self.augmentations.read().expect("run augmentations").get(key).filter(|(at, _)| *at == revision).map(|(_, answer)| answer.clone())
    }

    pub(super) fn keep_augmentations(&self, revision: u64, key: ModuleKey, answer: Cached<Arc<Augmentations>>) {
        self.augmentations.write().expect("run augmentations").insert(key, (revision, answer));
    }

    pub(super) fn module_answer(&self, linter: &super::Linter, revision: u64, key: &ModuleKey) -> Option<Cached<Arc<[StableTarget]>>> {
        if let Some((_, answer)) = self.modules.read().expect("run modules").get(key).filter(|(at, _)| *at == revision) { return Some(answer.clone()) }
        let kept = self.kept.read().expect("kept answers").clone()?;
        let answer = kept.module(linter, key)?;
        self.keep_module_answer(revision, key.clone(), answer.clone());
        Some(answer)
    }

    pub(super) fn keep_module_answer(&self, revision: u64, key: ModuleKey, answer: Cached<Arc<[StableTarget]>>) {
        self.modules.write().expect("run modules").insert(key, (revision, answer));
    }

    /// What this program's linted files share.
    pub(super) fn answers(&self, settings: usize, program: u64, outside: &Option<PathBuf>) -> Arc<ProgramAnswers> {
        let key = (settings, program, outside.clone());
        if let Some(found) = self.answers.read().expect("run answers").get(&key) { return found.clone() }
        self.answers.write().expect("run answers").entry(key).or_default().clone()
    }

    pub(super) fn tested_answer(&self, key: &TestedKey) -> Option<Cached<Arc<[TestedRoot]>>> {
        self.tested.read().expect("run tested roots").get(key).cloned()
    }

    pub(super) fn keep_tested(&self, key: TestedKey, answer: Cached<Arc<[TestedRoot]>>) {
        self.tested.write().expect("run tested roots").insert(key, answer);
    }

    ///`binding`'s run-wide frame id.
    pub(super) fn stable_frame(&self, binding: StableBinding) -> StableFrame {
        if let Some(&id) = self.frames.read().expect("run frames").0.get(&binding) { return StableFrame::Bound(id) }
        let mut frames = self.frames.write().expect("run frames");
        let (ids, bindings) = &mut *frames;
        let binding = Arc::new(binding);
        let next = u32::try_from(bindings.len()).expect("run frames fit u32");
        let id = *ids.entry(binding.clone()).or_insert_with(|| { bindings.push(binding); next });
        StableFrame::Bound(id)
    }

    pub(super) fn stable_binding(&self, id: u32) -> Option<Arc<StableBinding>> {
        self.frames.read().expect("run frames").1.get(id as usize).cloned()
    }

    pub(super) fn stable_product(&self, product: StableProduct) -> u32 {
        if let Some(&id) = self.products.read().expect("run products").0.get(&product) { return id }
        let mut products = self.products.write().expect("run products");
        let (ids, list) = &mut *products;
        let product = Arc::new(product);
        let next = u32::try_from(list.len()).expect("run products fit u32");
        *ids.entry(product.clone()).or_insert_with(|| { list.push(product); next })
    }

    pub(super) fn stable_product_def(&self, id: u32) -> Option<Arc<StableProduct>> {
        self.products.read().expect("run products").1.get(id as usize).cloned()
    }

    pub(super) fn stable_modified(&self, modified: StableModified) -> u32 {
        if let Some(&id) = self.modified.read().expect("run modified").0.get(&modified) { return id }
        let mut items = self.modified.write().expect("run modified");
        let (ids, list) = &mut *items;
        let modified = Arc::new(modified);
        let next = u32::try_from(list.len()).expect("run modified fit u32");
        *ids.entry(modified.clone()).or_insert_with(|| { list.push(modified); next })
    }

    pub(super) fn stable_modified_def(&self, id: u32) -> Option<Arc<StableModified>> {
        self.modified.read().expect("run modified").1.get(id as usize).cloned()
    }

    /// `key`'s package probe, run once per run (failures are not kept); the
    /// caller records its reads as one group.
    pub(super) fn package(&self, key: PackageKey, probe: impl FnOnce() -> Result<PackageProbe, ()>) -> Result<PackageProbe, ()> {
        if let Some(found) = self.packages.read().expect("run packages").get(&key) {
            reads::note_group(&found.reads);
            return Ok(found.value.clone());
        }
        let answer = Cached::compute(probe);
        reads::note_group(&answer.reads);
        let value = answer.value?;
        self.packages.write().expect("run packages").insert(key, Cached { value: value.clone(), reads: answer.reads });
        Ok(value)
    }

    pub fn paths(&self, revision: u64, context: Context, build: impl FnOnce() -> Known<Arc<Vec<PathBuf>>>) -> Known<Arc<Vec<PathBuf>>> {
        inputs(self.paths.get((revision, context), None, |_| true, || Known::Yes(build().known())))
    }

    /// A program's input list with its reads split ([`reads::track_listing`]),
    /// by revision and program: every file of the program splits the same.
    pub(super) fn listed_inputs(&self, key: (u64, u64), list: impl FnOnce() -> ListedInputs) -> ListedInputs {
        if let Some((paths, kept, listing)) = self.listed.read().expect("run listed").get(&key) {
            return (Known::Yes(paths.clone()), kept.clone(), listing.clone());
        }
        let (paths, kept, listing) = list();
        if let Known::Yes(paths) = &paths {
            self.listed.write().expect("run listed").insert(key, (paths.clone(), kept.clone(), listing.clone()));
        }
        (paths, kept, listing)
    }

    /// Program anchor for `dir` under `settings` at `revision`, found once
    /// per directory so files in the same folder never repeat ancestor probes.
    pub(super) fn anchor(&self, revision: u64, settings: usize, dir: &std::path::Path, find: impl FnOnce() -> Known<PathBuf>) -> Known<PathBuf> {
        let key = (revision, settings, dir.as_os_str().to_os_string());
        if let Some(found) = self.anchors.read().expect("run anchors").get(&key) {
            reads::note_group(&found.reads);
            return Known::Yes(found.value.clone());
        }
        let answer = Cached::compute(find);
        reads::note_group(&answer.reads);
        let Known::Yes(anchor) = answer.value else { return Known::Unknown };
        self.anchors.write().expect("run anchors").insert(key, Cached { value: anchor.clone(), reads: answer.reads });
        Known::Yes(anchor)
    }

    /// `linted`: the linted file's path and text hash when the catalog lists
    /// it (an input), so a catalog built from another text of it is redone.
    pub fn catalog(&self, revision: u64, key: CatalogKey, linted: Option<(&std::path::Path, u64)>, build: impl FnOnce() -> Known<Arc<Catalog>>) -> Known<Arc<Catalog>> {
        self.catalogs.get((revision, key), None, |answer| linted.is_none_or(|(path, hash)| answer.value.includes_text(path, hash)), build)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::Path;

    use super::*;

    #[test]
    fn ambient_matches_prefer_exact_names_and_respect_classes_and_augmentations() {
        let declaration = |scope, name: &str, classes, source: Option<&str>| Declaration {
            path: reads::dep_path(Path::new("/catalog/library")), scope, node: scope, classes,
            name: name.into(), source: source.map(str::to_owned),
        };
        let catalog = Catalog::new(vec![
            declaration(1, "lib-*", 1, None),
            declaration(2, "lib-one", 2, None),
            declaration(3, "lib-one", 1, Some("./target")),
            declaration(4, "lib-one", 1, None),
        ], Default::default());
        assert_eq!(catalog.ambient("lib-one", 1).map(|declaration| declaration.scope), Some(4));
        assert_eq!(catalog.ambient("lib-other", 1).map(|declaration| declaration.scope), Some(1));
        assert_eq!(catalog.ambient("lib-one", 2).map(|declaration| declaration.scope), Some(2));
        assert_eq!(catalog.ambient("lib-other", 2).map(|declaration| declaration.scope), None);
        assert_eq!(catalog.candidates(Some("lib-one"), 1).map(|declaration| declaration.scope).collect::<Vec<_>>(), [3, 4]);
        assert_eq!(catalog.candidates(None, 1).map(|declaration| declaration.scope).collect::<Vec<_>>(), [3]);
    }

    #[test]
    fn sketches_mark_exactly_the_texts_a_substring_search_finds() {
        let texts = ["declare var Promise: PromiseConstructor;", "", "Map Set WeakMap", "no names here", "promise", "PromiseLike<T>"];
        let mut entries: Vec<(PathBuf, Option<Arc<str>>, Publishes)> = texts.iter().enumerate()
            .map(|(index, text)| (PathBuf::from(format!("/sketch/{index}")), Some(Arc::from(*text)), Publishes::Spelled)).collect();
        entries.push((PathBuf::from("/sketch/unreadable"), None, Publishes::Spelled));
        // Past one word of inputs, so rows span several words.
        entries.extend((0..70).map(|index| (PathBuf::from(format!("/sketch/fill{index}")), Some(Arc::from(format!("filler {index} Set"))), Publishes::Spelled)));
        let survey: Survey = entries.into();
        let sketches = sketch_texts(&survey);
        for name in ["Promise", "Map", "Set", "Pr", "x", "WeakMap", "absent", "filler 69"] {
            let mut holding = vec![false; survey.len()];
            sketches.mark(name, &survey, &mut holding, &TextHolds::default());
            let expected: Vec<bool> = survey.iter().map(|(_, text, _)| text.as_deref().is_some_and(|text| text.contains(name))).collect();
            assert_eq!(holding, expected, "{name}");
        }
    }

    #[test]
    fn a_catalog_over_a_base_answers_like_one_listing_both() {
        let declaration = |scope, name: &str, classes, source: Option<&str>| Declaration {
            path: reads::dep_path(Path::new("/catalog/layers")), scope, node: scope, classes,
            name: name.into(), source: source.map(str::to_owned),
        };
        let base = || vec![declaration(1, "lib-*", 1, None), declaration(2, "lib-one", 1, Some("./a")), declaration(3, "other", 3, None)];
        let own = || vec![declaration(4, "lib-one", 1, None), declaration(5, "lib-one", 1, Some("./b")), declaration(6, "own-*", 2, None)];
        let flat = Catalog::new(base().into_iter().chain(own()).collect(), Default::default());
        let layered = Catalog::over(Arc::new(Catalog::new(base(), Default::default())), own(), Default::default());
        let scopes = |declarations: Vec<&Declaration>| declarations.into_iter().map(|declaration| declaration.scope).collect::<Vec<_>>();
        for classes in [1, 2, 3] {
            for name in ["lib-one", "lib-two", "other", "own-x"] {
                assert_eq!(layered.ambient(name, classes).map(|declaration| declaration.scope), flat.ambient(name, classes).map(|declaration| declaration.scope));
                assert_eq!(scopes(layered.named(name, classes).collect()), scopes(flat.named(name, classes).collect()));
                assert_eq!(scopes(layered.candidates(Some(name), classes).collect()), scopes(flat.candidates(Some(name), classes).collect()));
            }
            assert_eq!(scopes(layered.candidates(None, classes).collect()), scopes(flat.candidates(None, classes).collect()));
        }
    }

    #[test]
    fn completed_answers_replay_reads_and_rebuild_when_inputs_change() {
        let path = Path::new("/program-cache-counted-input");
        reads::set_buffer(path, "first");
        let memo = Memo::<(), String>::default();
        let builds = Cell::new(0);
        let validations = Cell::new(0);
        let load = || memo.get((), None, |answer| !answer.reads.any(&mut |dep| {
            validations.set(validations.get() + 1);
            !dep.holds()
        }), || {
            builds.set(builds.get() + 1);
            Known::Yes(reads::read(path).unwrap().to_string())
        });
        for lookup in 0..20 {
            let (answer, dependencies) = reads::track(load);
            assert_eq!(answer.known().as_deref(), Some("first"));
            assert!(!dependencies.is_empty());
            assert_eq!(validations.get(), lookup, "newly read input needs no second read before publication");
        }
        assert_eq!(builds.get(), 1);
        reads::set_buffer(path, "second");
        assert_eq!(load().known().as_deref(), Some("second"));
        assert_eq!(builds.get(), 2);
        reads::drop_buffer(path);
    }

    #[test]
    fn run_snapshots_share_validation_and_refresh_after_invalidation_or_a_new_run() {
        let main = Path::new("/program-snapshot/main");
        let library = Path::new("/program-snapshot/library");
        reads::set_buffer(main, "main");
        reads::set_buffer(library, "one");
        let programs = Programs::default();
        let profile = crate::engine::new_profile(0, 0);
        let key = CatalogKey { settings: 0, program: 0, classes: 1 };
        let snapshot = Snapshot::default();
        let hash = reads::hash_bytes(b"main");
        let load = |snapshot: &Snapshot, revision| snapshot.catalog(revision, key.clone(), Some((main, hash)), || {
            programs.catalog(key.clone(), revision, Some(&profile), (main, hash), |_, reads| !reads.any(&mut |dep| !dep.holds()), || {
                let text = reads::read(library).unwrap();
                let mut texts = FxHashMap::default();
                texts.insert(reads::dep_path(main), reads::hash_bytes(reads::read(main).unwrap().as_bytes()));
                texts.insert(reads::dep_path(library), reads::hash_bytes(text.as_bytes()));
                Known::Yes(Catalog::new(vec![Declaration {
                    path: reads::dep_path(library), scope: 1, node: 1, classes: 1,
                    name: text.to_string(), source: None,
                }], texts))
            })
        });
        for _ in 0..20 {
            let (answer, dependencies) = reads::track(|| load(&snapshot, 0));
            assert!(answer.known().unwrap().ambient("one", 1).is_some());
            assert!(!dependencies.is_empty());
        }
        assert_eq!(Profile::get(&profile.program_catalogue_builds), 1);
        assert_eq!(Profile::get(&profile.catalogue_read_validations), 0);
        let next = Snapshot::default();
        for _ in 0..20 { assert!(load(&next, 0).known().unwrap().ambient("one", 1).is_some()); }
        assert_eq!(Profile::get(&profile.catalogue_read_validations), 1);
        reads::set_buffer(library, "two");
        assert!(load(&snapshot, 1).known().unwrap().ambient("two", 1).is_some());
        assert_eq!(Profile::get(&profile.program_catalogue_builds), 2);
        reads::set_buffer(library, "three");
        assert!(load(&Snapshot::default(), 1).known().unwrap().ambient("three", 1).is_some());
        assert_eq!(Profile::get(&profile.program_catalogue_builds), 3);
        for path in [main, library] { reads::drop_buffer(path); }
    }

    #[test]
    fn unknown_program_inputs_are_collected_once_until_their_reads_change() {
        let config = Path::new("/program-inputs/tsconfig.json");
        reads::set_buffer(config, "{}");
        let programs = Programs::default();
        let context = Context { anchor: config.to_path_buf(), settings: 0 };
        let (builds, validations) = (Cell::new(0), Cell::new(0));
        let ask = |snapshot: &Snapshot, revision: u64| snapshot.paths(revision, context.clone(), || {
            programs.paths(context.clone(), revision, |_, reads| {
                validations.set(validations.get() + 1);
                !reads.any(&mut |dep| !dep.holds())
            }, || {
                builds.set(builds.get() + 1);
                reads::read(config);
                Known::Unknown
            })
        });
        let run = Snapshot::default();
        for _ in 0..20 { assert_eq!(ask(&run, 0), Known::Unknown) }
        assert_eq!((builds.get(), validations.get()), (1, 0), "one run collects an unknown input list once");
        // Other tests set buffers concurrently: each change may cost one check.
        let overlays = reads::overlays_changed();
        for _ in 0..20 { assert_eq!(ask(&Snapshot::default(), 0), Known::Unknown) }
        assert_eq!(builds.get(), 1);
        assert!(validations.get() as u64 <= reads::overlays_changed() - overlays, "nothing changed before the next revision");
        assert_eq!(ask(&Snapshot::default(), 1), Known::Unknown);
        assert_eq!(builds.get(), 1, "a new revision keeps it while its reads hold");
        assert!(validations.get() >= 1);
        reads::set_buffer(config, "{\"files\":[]}");
        assert_eq!(ask(&Snapshot::default(), 1), Known::Unknown);
        assert_eq!(builds.get(), 2, "a changed buffer is checked within the revision");
        reads::drop_buffer(config);
    }

    #[test]
    fn unknown_and_recursive_builds_do_not_become_completed_answers() {
        let memo = Memo::<(), u32>::default();
        let builds = Cell::new(0);
        let answer = memo.get((), None, |_| true, || {
            builds.set(builds.get() + 1);
            assert_eq!(memo.get((), None, |_| true, || Known::Yes(99)), Known::Unknown);
            Known::Unknown
        });
        assert_eq!(answer, Known::Unknown);
        let answer = memo.get((), None, |_| true, || {
            builds.set(builds.get() + 1);
            Known::Yes(7)
        });
        assert_eq!(answer.known(), Some(7));
        assert_eq!(builds.get(), 2);
    }
}
