//! Which of a program's own files import which: built whole on the first
//! question (a module's importers can be any file), then kept in step with
//! edits. A lint reads only its answer ([`Dep::Module`]), so an edit breaks
//! only the files whose answer it changed.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use crate::fx_hash::{FxHashMap, FxHashSet};
use crate::names::modules::resolution::{parse_metadata, program_sources, Configuration, DiscoveryRequest, Host, Json, Origin, Probe, Resolver, Settings};
use crate::names::question::{Known, QueryContext, ScopeRef};
use crate::path_globs::PathGlobs;

use super::reads::{self, Dep, DepPath, ModuleAsk, Reads};
use super::Linter;

type Specifiers = Arc<[Box<str>]>;

/// The graphs of a linter's programs, and what each file's text says.
#[derive(Default)]
pub(super) struct ModuleGraphs {
    graphs: RwLock<FxHashMap<(DepPath, u32), Arc<RwLock<Option<Graph>>>>>,
    /// What each program's graph depends on, as of its last build or
    /// update: asked without waiting for a graph being built.
    reach: RwLock<FxHashMap<(DepPath, u32), Reach>>,
    summaries: RwLock<FxHashMap<DepPath, Summary>>,
}

pub(super) type SavedSummary = (DepPath, u64, Specifiers, Option<Arc<Links>>);

/// What a program's built module graph saves to `.dxcache` so a warm session
/// can restore it without re-walking or re-resolving every import.
#[derive(Clone)]
pub(super) struct SavedGraph {
    pub root: DepPath,
    pub settings: u32,
    pub listing: Arc<Reads>,
    pub resolving: Arc<Reads>,
    pub paths: Vec<DepPath>,
    pub hashes: Vec<u64>,
    pub specifier_targets: Vec<Vec<Option<u32>>>,
}

impl ModuleGraphs {
    pub(super) fn preload_summaries(&self, entries: impl IntoIterator<Item = SavedSummary>) {
        let mut summaries = self.summaries.write().expect("module summaries");
        for (path, hash, specifiers, links) in entries {
            summaries.entry(path).or_insert(Summary { hash, specifiers, links });
        }
    }

    pub(super) fn export_summaries(&self) -> Vec<SavedSummary> {
        self.summaries.read().expect("module summaries").iter()
            .map(|(path, summary)| (path.clone(), summary.hash, summary.specifiers.clone(), summary.links.clone()))
            .collect()
    }

    pub(super) fn export_graphs(&self) -> Vec<SavedGraph> {
        let slots: Vec<((DepPath, u32), Arc<RwLock<Option<Graph>>>)> = self.graphs.read().expect("module graphs")
            .iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let mut out = Vec::new();
        for ((root, settings), slot) in slots {
            let guard = slot.read().expect("module graph");
            if let Some(graph) = guard.as_ref() {
                if graph.hashes.len() == graph.paths.len() && graph.specifier_targets.len() == graph.paths.len() {
                    out.push(SavedGraph {
                        root,
                        settings,
                        listing: graph.listing.clone(),
                        resolving: graph.resolving.clone(),
                        paths: graph.paths.clone(),
                        hashes: graph.hashes.clone(),
                        specifier_targets: graph.specifier_targets.clone(),
                    });
                }
            }
        }
        out
    }

    pub(super) fn has_summaries(&self) -> bool {
        !self.summaries.read().expect("module summaries").is_empty()
    }
}

/// What a program's graph depends on ([`Linter::module_sees`]).
#[derive(Clone)]
enum Reach {
    /// Its files, what chose them and what resolving their imports read.
    Graph { files: Arc<FxHashMap<DepPath, u32>>, listing: Arc<Reads>, resolving: Arc<Reads> },
    /// Its files could not be listed: what trying read.
    Unlisted(Arc<Reads>),
}

/// What a version of a file says of other files; `links` only once asked.
#[derive(Clone)]
struct Summary {
    hash: u64,
    specifiers: Specifiers,
    links: Option<Arc<Links>>,
}

/// What a file says of modules' names, with specifiers as written.
#[derive(Clone, Default, PartialEq)]
pub(super) struct Links {
    /// Specifier and the name read from it.
    pub uses: Vec<(Box<str>, Box<str>)>,
    /// Specifiers whose every name may be read.
    pub whole: Vec<Box<str>>,
    pub published: Vec<Box<str>>,
    /// Published name, specifier, and the name it forwards from there.
    pub forwards: Vec<(Box<str>, Box<str>, Box<str>)>,
    /// Specifiers whose every name it publishes too.
    pub stars: Vec<Box<str>>,
}

/// The name standing for all of a module's names.
const ALL_NAMES: &str = "*";

/// Who reads which of each file's names, derived from [`Links`].
struct NameUses {
    direct: Vec<FxHashMap<Box<str>, Vec<u32>>>,
    whole: Vec<Vec<u32>>,
    /// By forwarded file: the forwarding file, its name, the name forwarded.
    forwards: Vec<Vec<(u32, Box<str>, Box<str>)>>,
    /// By forwarded file: the files publishing all its names, and back.
    starred_by: Vec<Vec<u32>>,
    stars: Vec<Vec<u32>>,
    published: Vec<FxHashSet<Box<str>>>,
    star_excludes: Vec<Box<str>>,
}

impl NameUses {
    fn forwards_star(&self, name: &str) -> bool {
        !self.star_excludes.iter().any(|excluded| &**excluded == name)
    }

    /// Whether `file` has `name` to read, itself or through `export *`.
    fn provides(&self, file: u32, name: &str, seen: &mut Vec<u32>) -> bool {
        if seen.contains(&file) { return false }
        seen.push(file);
        self.published[file as usize].contains(name)
            || self.forwards_star(name) && self.stars[file as usize].iter().any(|&source| self.provides(source, name, seen))
    }

    /// The files reading `file`'s `name`, through whatever forwards it. A
    /// forwarding file nothing imports publishes it to the outside: it counts.
    fn users(&self, importers: &[Vec<u32>], file: u32, name: &str, seen: &mut Vec<(u32, Box<str>)>, users: &mut Vec<u32>) {
        if seen.iter().any(|(at, seen)| *at == file && &**seen == name) { return }
        seen.push((file, name.into()));
        let at = file as usize;
        users.extend_from_slice(&self.whole[at]);
        if let Some(direct) = self.direct[at].get(name) { users.extend_from_slice(direct) }
        let through = |forwarder: u32, published: &str, seen: &mut Vec<(u32, Box<str>)>, users: &mut Vec<u32>| {
            if importers[forwarder as usize].is_empty() { users.push(forwarder) }
            else { self.users(importers, forwarder, published, seen, users) }
        };
        for (forwarder, published, forwarded) in &self.forwards[at] {
            if &**forwarded == name || &**forwarded == ALL_NAMES { through(*forwarder, published, seen, users) }
        }
        if self.forwards_star(name) {
            for &forwarder in &self.starred_by[at] {
                if !self.published[forwarder as usize].contains(name) { through(forwarder, name, seen, users) }
            }
        }
    }
}

struct Graph {
    /// The linter's invalidation this graph is up to date with.
    revision: u64,
    /// What chose the files, and what resolving their specifiers read.
    listing: Arc<Reads>,
    resolving: Arc<Reads>,
    paths: Vec<DepPath>,
    hashes: Vec<u64>,
    modules: Vec<Box<str>>,
    by_path: Arc<FxHashMap<DepPath, u32>>,
    by_module: FxHashMap<Box<str>, u32>,
    specifiers: Vec<Specifiers>,
    /// Parallel to `specifiers[file]`: resolved target file index per specifier.
    specifier_targets: Vec<Vec<Option<u32>>>,
    /// Every file's, once a question about exports asked.
    links: Option<Vec<Arc<Links>>>,
    name_uses: Option<NameUses>,
    /// Answers about exports so far: a rule asks once per export site.
    answers: FxHashMap<ModuleAsk, Arc<ModuleAnswer>>,
    /// By importer's directory and specifier.
    targets: FxHashMap<(PathBuf, Box<str>), Option<u32>>,
    /// Directory-independent (bare / tsconfig-paths) specifier -> target file id,
    /// keyed by `Configuration::resolution_key` -> `specifier` (zero-alloc on hit)
    /// so sibling configs with distinct `paths` mappings never cross-contaminate.
    bare_targets: FxHashMap<u64, FxHashMap<Box<str>, Option<u32>>>,
    imports: Vec<Vec<u32>>,
    importers: Vec<Vec<u32>>,
    reaches: FxHashMap<(Box<[Box<str>]>, Box<[Box<str>]>), Reaches>,
}

/// Per file, walking its importers upwards without passing `stop` files.
struct Reaches {
    ignored: Vec<bool>,
    stops: Vec<bool>,
    stop: Vec<bool>,
    entry: Vec<bool>,
}

/// What a graph answers for one module.
pub(super) struct ModuleAnswer {
    pub importers: Vec<Box<str>>,
    /// The module is a `stop` file itself.
    pub is_stop: bool,
    /// Nothing imports the module at all, not even `ignore` files.
    pub is_entry: bool,
    /// The module is an `ignore` file itself.
    pub is_ignored: bool,
    pub reaches_stop: bool,
    pub reaches_entry: bool,
    /// By name; only when asked ([`ModuleAsk::exports`]).
    pub exports: Vec<ExportAnswer>,
}

/// What a graph answers for one name a module publishes: `importers` read
/// it, and the walks up from them reach `stop` files or entries.
pub(super) struct ExportAnswer {
    pub name: Box<str>,
    pub importers: Vec<Box<str>>,
    pub reaches_stop: bool,
    pub reaches_entry: bool,
}

impl ModuleAnswer {
    /// The answer's hash, as [`Dep::Module`] records it.
    pub fn hash(answer: Option<&ModuleAnswer>) -> u64 {
        let Some(answer) = answer else { return reads::MISSING };
        let mut bytes = vec![u8::from(answer.is_stop), u8::from(answer.is_entry), u8::from(answer.is_ignored), u8::from(answer.reaches_stop), u8::from(answer.reaches_entry)];
        let strings = |list: &[Box<str>], bytes: &mut Vec<u8>| for text in list {
            bytes.extend_from_slice(text.as_bytes());
            bytes.push(0);
        };
        strings(&answer.importers, &mut bytes);
        for export in &answer.exports {
            bytes.push(1 + u8::from(export.reaches_stop) + 2 * u8::from(export.reaches_entry));
            bytes.extend_from_slice(export.name.as_bytes());
            bytes.push(0);
            strings(&export.importers, &mut bytes);
        }
        reads::hash_bytes(&bytes)
    }
}

impl Graph {
    /// The rows of `module`'s published names, under the walks of `reaches`.
    fn export_answers(&self, module: usize, reaches: &Reaches) -> Vec<ExportAnswer> {
        let Some(uses) = &self.name_uses else { return Vec::new() };
        let mut names: Vec<&Box<str>> = uses.published[module].iter().collect();
        names.sort_unstable();
        names.into_iter().map(|name| {
            let mut users = Vec::new();
            uses.users(&self.importers, module as u32, name, &mut Vec::new(), &mut users);
            users.sort_unstable();
            users.dedup();
            users.retain(|&user| user as usize != module && !reaches.ignored[user as usize]);
            let answered = |test: &dyn Fn(usize) -> bool| users.iter().any(|&user| test(user as usize));
            ExportAnswer {
                name: name.clone(),
                reaches_stop: answered(&|user| reaches.stops[user] || reaches.stop[user]),
                reaches_entry: answered(&|user| !reaches.stops[user] && reaches.entry[user]),
                importers: { let mut importers: Vec<Box<str>> = users.iter().map(|&user| self.modules[user as usize].clone()).collect(); importers.sort_unstable(); importers },
            }
        }).collect()
    }

    /// Answers `ask` under a shared read lock when already cached or its
    /// reachability table is ready; `None` means a write lock is needed.
    fn answer_read(&self, ask: &ModuleAsk) -> Option<Option<Arc<ModuleAnswer>>> {
        if let Some(found) = self.answers.get(ask) { return Some(Some(found.clone())) }
        let Some(&module) = self.by_module.get(&ask.module) else { return Some(None) };
        if ask.exports { return None }
        let module = module as usize;
        let key = (ask.stop.clone(), ask.ignore.clone());
        let reaches = self.reaches.get(&key)?;
        let mut importers: Vec<Box<str>> = self.importers[module].iter().map(|&at| at as usize)
            .filter(|&at| !reaches.ignored[at]).map(|at| self.modules[at].clone()).collect();
        importers.sort_unstable();
        Some(Some(Arc::new(ModuleAnswer {
            importers,
            is_stop: reaches.stops[module],
            is_entry: self.importers[module].is_empty(),
            is_ignored: reaches.ignored[module],
            reaches_stop: reaches.stop[module],
            reaches_entry: reaches.entry[module],
            exports: Vec::new(),
        })))
    }

    fn answer(&mut self, ask: &ModuleAsk) -> Option<Arc<ModuleAnswer>> {
        if let Some(found) = self.answers.get(ask) { return Some(found.clone()) }
        let module = *self.by_module.get(&ask.module)? as usize;
        let key = (ask.stop.clone(), ask.ignore.clone());
        if !self.reaches.contains_key(&key) {
            let reaches = self.reach(&ask.stop, &ask.ignore)?;
            self.reaches.insert(key.clone(), reaches);
        }
        let reaches = self.reaches.get(&key)?;
        let mut importers: Vec<Box<str>> = self.importers[module].iter().map(|&at| at as usize)
            .filter(|&at| !reaches.ignored[at]).map(|at| self.modules[at].clone()).collect();
        importers.sort_unstable();
        let exports = if ask.exports { self.export_answers(module, reaches) } else { Vec::new() };
        let answer = Arc::new(ModuleAnswer { importers, is_stop: reaches.stops[module], is_entry: self.importers[module].is_empty(), is_ignored: reaches.ignored[module], reaches_stop: reaches.stop[module], reaches_entry: reaches.entry[module], exports });
        if ask.exports { self.answers.insert(ask.clone(), answer.clone()); }
        Some(answer)
    }

    /// An importer's walk upwards, run downwards from where walks end: from
    /// every `stop` file, and every entry (a file nothing imports).
    fn reach(&self, stop: &[Box<str>], ignore: &[Box<str>]) -> Option<Reaches> {
        let globs = |list: &[Box<str>]| PathGlobs::new(list.iter().map(|glob| &**glob)).ok();
        let (stop, ignore) = (globs(stop)?, globs(ignore)?);
        let matching = |globs: &PathGlobs| -> Vec<bool> { self.modules.iter().map(|module| globs.matches(Path::new(&**module))).collect() };
        let (stops, ignored) = (matching(&stop), matching(&ignore));
        let spread = |starts: Vec<u32>| {
            let mut reached = vec![false; self.modules.len()];
            let mut pending = starts;
            while let Some(at) = pending.pop() {
                for &target in &self.imports[at as usize] {
                    let index = target as usize;
                    if !std::mem::replace(&mut reached[index], true) && !stops[index] && !ignored[index] { pending.push(target) }
                }
            }
            reached
        };
        let all = || 0..self.modules.len() as u32;
        let stop = spread(all().filter(|&at| stops[at as usize] && !ignored[at as usize]).collect());
        let entries: Vec<u32> = all().filter(|&at| {
            let at = at as usize;
            !stops[at] && !ignored[at] && self.importers[at].iter().all(|&importer| ignored[importer as usize])
        }).collect();
        let mut entry = spread(entries.clone());
        for at in entries { entry[at as usize] = true }
        Some(Reaches { ignored, stops, stop, entry })
    }

    fn link(&mut self) {
        self.importers = vec![Vec::new(); self.modules.len()];
        for (importer, targets) in self.imports.iter().enumerate() {
            for &target in targets { self.importers[target as usize].push(importer as u32) }
        }
        self.reaches.clear();
        self.forget_names();
    }

    fn forget_names(&mut self) {
        self.name_uses = None;
        self.answers.clear();
    }

    /// `specifier`'s target from `file`, resolving what no file asked yet.
    fn target_of(&mut self, resolver: &Resolver<'_, GraphHost<'_>>, file: usize, specifier: &str) -> Option<u32> {
        let dir_dependent = resolver.settings.resolves_from_directory(specifier);
        *resolver.host.program.borrow_mut() = self.paths[file].to_path_buf();
        let config_key = if !dir_dependent {
            resolver.configuration_for(&QueryContext::once()).ok().map(|c| c.resolution_key(resolver.settings))
        } else {
            None
        };
        if let Some(ck) = config_key {
            if let Some(&target) = self.bare_targets.get(&ck).and_then(|m| m.get(specifier)) {
                return target;
            }
        }
        let directory = self.paths[file].parent()?.to_path_buf();
        let key = (directory, Box::<str>::from(specifier));
        if let Some(&target) = self.targets.get(&key) { return target }
        let (found, dir_independent) = if dir_dependent {
            (resolver.resolve_path(&key.0, specifier, &QueryContext::once()).ok().flatten(), false)
        } else {
            resolver.file_of_tracked(&key.0, specifier, &QueryContext::once()).unwrap_or((None, false))
        };
        let target = found.and_then(|path| self.by_path.get(&reads::dep_path(&path)).copied());
        if dir_independent && !dir_dependent {
            if let Some(ck) = config_key {
                self.bare_targets.entry(ck).or_default().insert(key.1, target);
            } else {
                self.targets.insert(key, target);
            }
        } else {
            self.targets.insert(key, target);
        }
        target
    }

    /// `specifiers`' targets from `file`, returning both the deduped imports
    /// and the per-specifier resolved target indices.
    fn targets_of(&mut self, resolver: &Resolver<'_, GraphHost<'_>>, file: usize, specifiers: &[Box<str>]) -> (Vec<u32>, Vec<Option<u32>>) {
        let mut per_spec = Vec::with_capacity(specifiers.len());
        let mut targets = Vec::new();
        for specifier in specifiers {
            let target = self.target_of(resolver, file, specifier);
            per_spec.push(target);
            if let Some(target) = target {
                if target as usize != file {
                    targets.push(target);
                }
            }
        }
        targets.sort_unstable();
        targets.dedup();
        (targets, per_spec)
    }

    /// Resolved target for `specifier` from `file`, reusing the already-built
    /// `specifier_targets` table before touching `resolver`.
    fn resolved_target(&mut self, resolver: &Resolver<'_, GraphHost<'_>>, file: usize, specifier: &str) -> Option<u32> {
        if let Ok(pos) = self.specifiers[file].binary_search_by(|s| s.as_ref().cmp(specifier)) {
            if let Some(&target) = self.specifier_targets.get(file).and_then(|v| v.get(pos)) {
                return target;
            }
        }
        self.target_of(resolver, file, specifier)
    }

    /// Who reads which name, from every file's [`Links`]. A name the target
    /// doesn't have (`import x = require()` of named exports) reads all of it.
    fn index_names(&mut self, resolver: &Resolver<'_, GraphHost<'_>>) {
        let Some(all) = self.links.clone() else { return };
        let count = all.len();
        let mut uses = NameUses {
            direct: vec![FxHashMap::default(); count],
            whole: vec![Vec::new(); count],
            forwards: vec![Vec::new(); count],
            starred_by: vec![Vec::new(); count],
            stars: vec![Vec::new(); count],
            published: vec![FxHashSet::default(); count],
            star_excludes: resolver.settings.star_excludes.clone(),
        };
        let mut named = Vec::new();
        for (file, links) in all.iter().enumerate() {
            let at = file as u32;
            uses.published[file] = links.published.iter().cloned().chain(links.forwards.iter().map(|(name, ..)| name.clone())).collect();
            for specifier in &links.whole {
                if let Some(target) = self.resolved_target(resolver, file, specifier).filter(|&target| target != at) { uses.whole[target as usize].push(at) }
            }
            for (name, specifier, forwarded) in &links.forwards {
                if let Some(target) = self.resolved_target(resolver, file, specifier).filter(|&target| target != at) {
                    uses.forwards[target as usize].push((at, name.clone(), forwarded.clone()));
                }
            }
            for specifier in &links.stars {
                if let Some(target) = self.resolved_target(resolver, file, specifier).filter(|&target| target != at) {
                    uses.starred_by[target as usize].push(at);
                    uses.stars[file].push(target);
                }
            }
            for (specifier, name) in &links.uses {
                if let Some(target) = self.resolved_target(resolver, file, specifier).filter(|&target| target != at) { named.push((at, target, name)) }
            }
        }
        for (at, target, name) in named {
            if &**name != ALL_NAMES && uses.provides(target, name, &mut Vec::new()) {
                uses.direct[target as usize].entry(name.clone()).or_default().push(at);
            } else {
                uses.whole[target as usize].push(at);
            }
        }
        self.name_uses = Some(uses);
    }
}

/// A program's files as [`Resolver`] needs them, read straight through
/// [`reads`] (a graph outlives any run).
struct GraphHost<'l> {
    linter: &'l Linter,
    /// A file in the directory whose configuration applies: the root's while
    /// listing the files, each importer's while resolving (its `paths`).
    program: RefCell<PathBuf>,
    configurations: RefCell<FxHashMap<PathBuf, Arc<Configuration>>>,
    metadata: RefCell<FxHashMap<PathBuf, Option<Arc<Json>>>>,
    /// Module resolution probes many candidates per directory.
    listings: RefCell<FxHashMap<PathBuf, Option<Arc<reads::Listing>>>>,
    /// Directory link targets resolved once per graph build.
    links: RefCell<FxHashMap<PathBuf, Option<PathBuf>>>,
    /// Package probes memoised per `(root, subpath, conditions)` for this build.
    packages: RefCell<FxHashMap<(PathBuf, Box<str>, Box<[Box<str>]>), Probe<PathBuf>>>,
}

impl<'l> GraphHost<'l> {
    fn new(linter: &'l Linter, root: &Path) -> Self {
        GraphHost {
            linter,
            program: RefCell::new(root.join("_")),
            configurations: RefCell::default(),
            metadata: RefCell::default(),
            listings: RefCell::default(),
            links: RefCell::default(),
            packages: RefCell::default(),
        }
    }

    /// `directory`'s listing, read once ([`reads::list_known`]).
    fn listing(&self, directory: &Path) -> Option<Arc<reads::Listing>> {
        if let Some(listing) = self.listings.borrow().get(directory) { return listing.clone() }
        let listing = reads::list_known(directory, &|parent| self.listing(parent)).map(Arc::new);
        self.listings.borrow_mut().insert(directory.to_path_buf(), listing.clone());
        listing
    }
}

impl Host for GraphHost<'_> {
    fn program(&self) -> Known<u32> { Known::Yes(0) }

    fn path(&self, _: u32) -> Known<PathBuf> { Known::Yes(self.program.borrow().clone()) }

    fn text(&self, path: &Path, _: &QueryContext) -> Known<Option<String>> {
        if reads::overlaid(path).is_none() {
            if let Some(missing) = reads::missing_ancestor(path, &|parent| self.listing(parent)) {
                reads::note(Dep::IsDir(reads::dep_path(&missing), false));
                return Known::Yes(None);
            }
            if let Some(listing) = path.parent().and_then(|dir| self.listing(dir)) {
                if !reads::is_file_listed(path, &listing) {
                    reads::note(Dep::Text(reads::dep_path(path), reads::MISSING));
                    return Known::Yes(None);
                }
            }
        }
        Known::Yes(reads::read(path).map(|text| text.to_string()))
    }

    fn is_file(&self, path: &Path, _: &QueryContext) -> Known<bool> {
        let found = match path.parent().and_then(|directory| self.listing(directory)) {
            Some(listing) => reads::is_file_listed(path, &listing),
            None => reads::is_file_unrecorded(path),
        };
        let read = if !found && reads::overlaid(path).is_none() {
            match reads::missing_ancestor(path, &|parent| self.listing(parent)) {
                Some(folder) => Dep::IsDir(reads::dep_path(&folder), false),
                None => Dep::IsFile(reads::dep_path(path), false),
            }
        } else {
            Dep::IsFile(reads::dep_path(path), found)
        };
        reads::note(read);
        Known::Yes(found)
    }

    fn is_dir(&self, path: &Path, _: &QueryContext) -> Known<bool> {
        let missing = reads::missing_ancestor(path, &|parent| self.listing(parent));
        if let Some(folder) = missing {
            reads::note(Dep::IsDir(reads::dep_path(&folder), false));
            return Known::Yes(false);
        }
        let found = match path.parent().and_then(|directory| self.listing(directory)) {
            Some(listing) => reads::is_dir_listed(path, &listing),
            None => reads::is_dir_unrecorded(path),
        };
        reads::note(Dep::IsDir(reads::dep_path(path), found));
        Known::Yes(found)
    }

    fn package(&self, _: &Settings, root: &Path, subpath: &str, conditions: &[&str],
        probe: &mut dyn FnMut() -> Result<Probe<PathBuf>, ()>) -> Result<Probe<PathBuf>, ()> {
        if let Some(missing) = reads::missing_ancestor(root, &|parent| self.listing(parent)) {
            reads::note(Dep::IsDir(reads::dep_path(&missing), false));
            return Ok(Probe::Missing);
        }
        let key = (
            root.to_path_buf(),
            Box::<str>::from(subpath),
            conditions.iter().map(|&c| Box::<str>::from(c)).collect::<Box<_>>(),
        );
        if let Some(found) = self.packages.borrow().get(&key) {
            return Ok(found.clone());
        }
        let result = probe()?;
        self.packages.borrow_mut().insert(key, result.clone());
        Ok(result)
    }

    fn scope(&self, _: &Path, _: &QueryContext) -> Known<Option<ScopeRef>> { Known::Unknown }

    fn ambient(&self, _: u32, _: &str, _: u64, _: &QueryContext) -> Known<Option<ScopeRef>> { Known::Unknown }

    fn discover(&self, request: &DiscoveryRequest, _: &QueryContext) -> Known<Vec<PathBuf>> {
        self.linter.discovered(request)
    }

    fn link(&self, dir: &Path, _: &QueryContext) -> Known<Option<PathBuf>> {
        if let Some(found) = self.links.borrow().get(dir) {
            reads::note_link(dir, found.as_deref());
            return Known::Yes(found.clone());
        }
        let target = match dir.parent().and_then(|parent| self.listing(parent)) {
            Some(listing) if !reads::may_be_link(dir, &listing) => None,
            _ => reads::resolve_link_unrecorded(dir),
        };
        reads::note_link(dir, target.as_deref());
        self.links.borrow_mut().insert(dir.to_path_buf(), target.clone());
        Known::Yes(target)
    }

    fn metadata(&self, path: &Path, question: &QueryContext) -> Result<Option<Arc<Json>>, ()> {
        if let Some(found) = self.metadata.borrow().get(path) { return Ok(found.clone()) }
        let parsed = parse_metadata(self.text(path, question).known().ok_or(())?.as_deref())?;
        self.metadata.borrow_mut().insert(path.to_path_buf(), parsed.clone());
        Ok(parsed)
    }

    fn configuration(&self, _: &Settings, directory: &Path, load: &mut dyn FnMut() -> Result<Arc<Configuration>, ()>) -> Result<Arc<Configuration>, ()> {
        if let Some(found) = self.configurations.borrow().get(directory) { return Ok(found.clone()) }
        let loaded = load()?;
        self.configurations.borrow_mut().insert(directory.to_path_buf(), loaded.clone());
        Ok(loaded)
    }
}

impl Linter {
    /// Pre-warms every module resolution profile's root graph (with export links
    /// and `name_uses` indexed) so the first navigation request never pays a
    /// cold workspace graph build. Returns true if any graph was newly built or
    /// indexed.
    pub fn warm_module_graphs(&self) -> bool {
        let root = reads::dep_path(&self.root);
        let revision = self.invalidation.load(std::sync::atomic::Ordering::Acquire);
        let mut warmed = false;
        let mut idx = 0u32;
        while let Some(settings) = self.names.settings_at(idx) {
            if !settings.config.files.is_empty() {
                let key = (root.clone(), idx);
                let slot = {
                    let existing = self.module_graphs.graphs.read().expect("module graphs").get(&key).cloned();
                    match existing {
                        Some(slot) => slot,
                        None => self.module_graphs.graphs.write().expect("module graphs")
                            .entry(key.clone()).or_insert_with(|| Arc::new(RwLock::new(None))).clone(),
                    }
                };
                let ready = slot.read().expect("module graph").as_ref()
                    .is_some_and(|g| g.revision == revision && g.name_uses.is_some());
                if !ready {
                    let mut guard = slot.write().expect("module graph");
                    let need_build = guard.as_ref().is_none_or(|g| g.revision != revision);
                    if need_build {
                        let old = guard.take();
                        if let Ok(mut next) = self.fresh_graph(old, settings, &root, revision, true) {
                            self.know_names(&mut next, settings, &root);
                            let reach = Reach::Graph { files: next.by_path.clone(), listing: next.listing.clone(), resolving: next.resolving.clone() };
                            self.module_graphs.reach.write().expect("program reach").insert(key, reach);
                            *guard = Some(next);
                            warmed = true;
                        }
                    } else if let Some(graph) = guard.as_mut() {
                        if graph.name_uses.is_none() {
                            self.know_names(graph, settings, &root);
                            let reach = Reach::Graph { files: graph.by_path.clone(), listing: graph.listing.clone(), resolving: graph.resolving.clone() };
                            self.module_graphs.reach.write().expect("program reach").insert(key, reach);
                            warmed = true;
                        }
                    }
                }
                // Only warm the primary profile (`idx == 0`) — secondary profiles
                // (`ts_require`, `ts_augmentation`) are rarely queried by nav.
                break;
            }
            idx += 1;
        }
        warmed
    }

    /// Whether `changed` files could change `ask`'s answer: they are files
    /// of its program, or what chose or resolved them (or failed to list
    /// them) `sees` them. Without a graph to ask, they could.
    pub(super) fn module_sees(&self, ask: &ModuleAsk, changed: &[PathBuf], sees: impl Fn(&Reads) -> bool) -> bool {
        let reach = self.module_graphs.reach.read().expect("program reach").get(&(ask.root.clone(), ask.settings)).cloned();
        match reach {
            Some(Reach::Graph { files, listing, resolving }) => changed.iter().any(|path| files.contains_key(&reads::dep_path(path))) || sees(&listing) || sees(&resolving),
            Some(Reach::Unlisted(listing)) => sees(&listing),
            None => true,
        }
    }

    /// What `ask`'s program's graph answers now; `None` when the module is
    /// not one of its files or the program cannot be read.
    pub(super) fn module_answer(&self, ask: &ModuleAsk) -> Option<Arc<ModuleAnswer>> {
        let settings = self.names.settings_at(ask.settings)?;
        let revision = self.invalidation.load(std::sync::atomic::Ordering::Acquire);
        let key = (ask.root.clone(), ask.settings);
        let slot = {
            let existing = self.module_graphs.graphs.read().expect("module graphs").get(&key).cloned();
            match existing {
                Some(slot) => slot,
                None => self.module_graphs.graphs.write().expect("module graphs")
                    .entry(key.clone()).or_insert_with(|| Arc::new(RwLock::new(None))).clone(),
            }
        };
        {
            let guard = slot.read().expect("module graph");
            if let Some(graph) = guard.as_ref() {
                if graph.revision == revision && (!ask.exports || graph.name_uses.is_some()) {
                    if let Some(answer) = graph.answer_read(ask) {
                        return answer;
                    }
                }
            }
        }
        let publish = |reach: Reach| { self.module_graphs.reach.write().expect("program reach").insert(key.clone(), reach); };
        let mut guard = slot.write().expect("module graph");
        if let Some(graph) = guard.as_mut() {
            if graph.revision == revision {
                let resolved = Arc::as_ptr(&graph.resolving);
                if ask.exports { self.know_names(graph, settings, &ask.root) }
                if Arc::as_ptr(&graph.resolving) != resolved {
                    publish(Reach::Graph { files: graph.by_path.clone(), listing: graph.listing.clone(), resolving: graph.resolving.clone() });
                }
                return graph.answer(ask);
            }
        }
        let old = guard.take();
        match self.fresh_graph(old, settings, &ask.root, revision, ask.exports) {
            Ok(mut next) => {
                if ask.exports { self.know_names(&mut next, settings, &ask.root) }
                publish(Reach::Graph { files: next.by_path.clone(), listing: next.listing.clone(), resolving: next.resolving.clone() });
                let answer = next.answer(ask);
                *guard = Some(next);
                answer
            }
            Err(listing) => {
                publish(Reach::Unlisted(Arc::new(listing)));
                None
            }
        }
    }

    /// Brings `graph` to where it answers who reads which name.
    fn know_names(&self, graph: &mut Graph, settings: &Settings, root: &Path) {
        if graph.links.is_none() {
            let (_, _, links) = self.summaries_of_all(settings, &graph.paths, true);
            graph.links = Some(links);
        }
        if graph.name_uses.is_some() { return }
        let host = GraphHost::new(self, root);
        let resolver = Resolver { host: &host, settings };
        let ((), resolved) = reads::track(|| graph.index_names(&resolver));
        graph.resolving = Arc::new(Reads { groups: vec![graph.resolving.clone(), Arc::new(resolved)], ..Default::default() });
    }

    /// The graph at `revision`: `old` brought up to date when the edits
    /// since keep its files and resolutions, else built again.
    fn fresh_graph(&self, old: Option<Graph>, settings: &Settings, root: &Path, revision: u64, links: bool) -> Result<Graph, Reads> {
        if let Some(mut graph) = old {
            if let Some((changed, stayed)) = self.invalidated_since(graph.revision) {
                let stale = super::Stale::new(&changed, &stayed);
                if !self.is_stale(&stale, &graph.listing) && !self.is_stale(&stale, &graph.resolving) {
                    self.apply_edits(&mut graph, settings, root, &changed);
                    graph.revision = revision;
                    return Ok(graph);
                }
            }
        }
        self.build_graph(settings, root, revision, links)
    }

    /// The files invalidated after `revision` and whether each stayed;
    /// `None` when the log no longer reaches back that far.
    fn invalidated_since(&self, revision: u64) -> Option<(Vec<PathBuf>, Vec<bool>)> {
        let invalidated = self.invalidated.lock().expect("invalidations");
        let (mut changed, mut stayed) = (Vec::new(), Vec::new());
        let newer: Vec<_> = invalidated.iter().filter(|(at, ..)| *at > revision).collect();
        if newer.first().is_some_and(|(at, ..)| *at != revision + 1) { return None }
        for (_, files, kept) in newer {
            changed.extend(files.iter().cloned());
            stayed.extend(kept.iter().copied());
        }
        Some((changed, stayed))
    }

    /// Restores a validated [`SavedGraph`] from `.dxcache` into
    /// `self.module_graphs`, applying any `changed` files incrementally so
    /// warm sessions answer `module_*` queries in milliseconds.
    pub(super) fn restore_graph(&self, saved: SavedGraph, changed: &[PathBuf]) -> bool {
        let Some(settings) = self.names.settings_at(saved.settings) else { return false };
        let count = saved.paths.len();
        if saved.hashes.len() != count || saved.specifier_targets.len() != count {
            return false;
        }
        let summaries = self.module_graphs.summaries.read().expect("module summaries");
        let mut specifiers = Vec::with_capacity(count);
        let mut all_links = Vec::with_capacity(count);
        let mut has_all_links = true;
        for (at, path) in saved.paths.iter().enumerate() {
            let Some(summary) = summaries.get(path) else { return false };
            if summary.hash != saved.hashes[at] || summary.specifiers.len() != saved.specifier_targets[at].len() {
                return false;
            }
            specifiers.push(summary.specifiers.clone());
            if let Some(links) = &summary.links {
                all_links.push(links.clone());
            } else {
                has_all_links = false;
            }
        }
        drop(summaries);

        let index = |at: usize| u32::try_from(at).expect("files fit u32");
        let modules: Vec<Box<str>> = saved.paths.iter().map(|path| self.relative(path).to_string_lossy().replace('\\', "/").into()).collect();
        let imports: Vec<Vec<u32>> = saved.specifier_targets.iter().enumerate().map(|(file, targets)| {
            let mut list: Vec<u32> = targets.iter().flatten().copied().filter(|&t| t as usize != file && (t as usize) < count).collect();
            list.sort_unstable();
            list.dedup();
            list
        }).collect();
        let revision = self.invalidation.load(std::sync::atomic::Ordering::Acquire);
        let mut graph = Graph {
            revision,
            listing: saved.listing,
            resolving: saved.resolving,
            by_path: Arc::new(saved.paths.iter().enumerate().map(|(at, path)| (path.clone(), index(at))).collect()),
            by_module: modules.iter().enumerate().map(|(at, module)| (module.clone(), index(at))).collect(),
            imports,
            importers: Vec::new(),
            targets: FxHashMap::default(),
            bare_targets: FxHashMap::default(),
            reaches: FxHashMap::default(),
            specifiers,
            specifier_targets: saved.specifier_targets,
            links: has_all_links.then_some(all_links),
            name_uses: None,
            answers: FxHashMap::default(),
            paths: saved.paths,
            hashes: saved.hashes,
            modules,
        };
        graph.link();
        if !changed.is_empty() {
            self.apply_edits(&mut graph, settings, &saved.root, changed);
        }
        let key = (saved.root, saved.settings);
        let reach = Reach::Graph { files: graph.by_path.clone(), listing: graph.listing.clone(), resolving: graph.resolving.clone() };
        let slot = {
            let existing = self.module_graphs.graphs.read().expect("module graphs").get(&key).cloned();
            match existing {
                Some(slot) => slot,
                None => self.module_graphs.graphs.write().expect("module graphs")
                    .entry(key.clone()).or_insert_with(|| Arc::new(RwLock::new(None))).clone(),
            }
        };
        let mut guard = slot.write().expect("module graph");
        if guard.is_none() {
            *guard = Some(graph);
            self.module_graphs.reach.write().expect("program reach").insert(key, reach);
        }
        true
    }

    fn apply_edits(&self, graph: &mut Graph, settings: &Settings, root: &Path, changed: &[PathBuf]) {
        let knows_links = graph.links.is_some();
        let mut edited: Vec<(usize, Specifiers)> = Vec::new();
        for path in changed.iter().collect::<FxHashSet<_>>() {
            let Some(&file) = graph.by_path.get(&reads::dep_path(path)) else { continue };
            let file = file as usize;
            let (hash, specifiers, links) = self.summary_of(settings, &graph.paths[file], knows_links);
            graph.hashes[file] = hash;
            if specifiers != graph.specifiers[file] { edited.push((file, specifiers)) }
            if let (Some(all), Some(links)) = (&mut graph.links, links) {
                if all[file] != links {
                    all[file] = links;
                    graph.forget_names();
                }
            }
        }
        if edited.is_empty() { return }
        let host = GraphHost::new(self, root);
        let resolver = Resolver { host: &host, settings };
        let ((), resolved) = reads::track(|| for (file, specifiers) in &edited {
            let (imports, per_spec) = graph.targets_of(&resolver, *file, specifiers);
            graph.imports[*file] = imports;
            graph.specifier_targets[*file] = per_spec;
            graph.specifiers[*file] = specifiers.clone();
        });
        graph.resolving = Arc::new(Reads { groups: vec![graph.resolving.clone(), Arc::new(resolved)], ..Default::default() });
        graph.link();
    }

    /// The graph, or what trying to list its files read when they can't be.
    fn build_graph(&self, settings: &Settings, root: &Path, revision: u64, links: bool) -> Result<Graph, Reads> {
        let host = GraphHost::new(self, root);
        let question = QueryContext::once();
        let (inputs, listing) = reads::track(|| program_sources(settings, &host, &question));
        let Known::Yes(inputs) = inputs else { return Err(listing) };
        let paths: Vec<DepPath> = inputs.iter()
            .filter(|path| settings.origin(path) == Origin::Project && self.grammar.lang_for(&self.relative(path)).is_some())
            .map(|path| reads::dep_path(path)).collect();
        let modules: Vec<Box<str>> = paths.iter().map(|path| self.relative(path).to_string_lossy().replace('\\', "/").into()).collect();
        let (hashes, specifiers, all_links) = self.summaries_of_all(settings, &paths, links);
        let index = |at: usize| u32::try_from(at).expect("files fit u32");
        let mut graph = Graph {
            revision,
            listing: Arc::new(listing),
            resolving: Arc::default(),
            by_path: Arc::new(paths.iter().enumerate().map(|(at, path)| (path.clone(), index(at))).collect()),
            by_module: modules.iter().enumerate().map(|(at, module)| (module.clone(), index(at))).collect(),
            imports: vec![Vec::new(); paths.len()],
            importers: Vec::new(),
            targets: FxHashMap::default(),
            bare_targets: FxHashMap::default(),
            reaches: FxHashMap::default(),
            specifiers,
            specifier_targets: vec![Vec::new(); paths.len()],
            links: links.then_some(all_links),
            name_uses: None,
            answers: FxHashMap::default(),
            paths,
            hashes,
            modules,
        };
        let resolver = Resolver { host: &host, settings };
        let ((), resolving) = reads::track(|| for file in 0..graph.paths.len() {
            let specifiers = graph.specifiers[file].clone();
            let (imports, per_spec) = graph.targets_of(&resolver, file, &specifiers);
            graph.imports[file] = imports;
            graph.specifier_targets[file] = per_spec;
        });
        graph.resolving = Arc::new(resolving);
        graph.link();
        Ok(graph)
    }

    /// Every file's hash, specifiers and, if asked, links, parsing on several
    /// threads what changed. Links lists are empty when not asked.
    fn summaries_of_all(&self, settings: &Settings, paths: &[DepPath], links: bool) -> (Vec<u64>, Vec<Specifiers>, Vec<Arc<Links>>) {
        type Found = (u64, Specifiers, Option<Arc<Links>>);
        let workers = self.graph_jobs.clamp(1, paths.len().max(1));
        let mut all: Vec<Found> = vec![(0, Arc::from([]), None); paths.len()];
        if workers == 1 {
            for (at, path) in paths.iter().enumerate() { all[at] = self.summary_of(settings, path, links) }
        } else {
            let next = std::sync::atomic::AtomicUsize::new(0);
            let family = crate::alloc::family();
            let found: Vec<Vec<(usize, Found)>> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..workers).map(|_| std::thread::Builder::new().stack_size(super::WORKER_STACK).spawn_scoped(scope, || {
                    let _pool = crate::alloc::own_pool_in(family);
                    let mut found = Vec::new();
                    loop {
                        let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(path) = paths.get(at) else { return found };
                        found.push((at, self.summary_of(settings, path, links)));
                    }
                }).expect("graph worker")).collect();
                handles.into_iter().map(|handle| handle.join().unwrap_or_default()).collect()
            });
            for (at, summary) in found.into_iter().flatten() { all[at] = summary }
        }
        let mut hashes = Vec::with_capacity(all.len());
        let mut specifiers = Vec::with_capacity(all.len());
        let mut known = Vec::with_capacity(if links { all.len() } else { 0 });
        for (hash, found, links_found) in all {
            hashes.push(hash);
            specifiers.push(found);
            if links { known.push(links_found.unwrap_or_default()) }
        }
        (hashes, specifiers, known)
    }

    /// What `path` says now, parsed only when its text changed or when
    /// `links` are newly asked. `Some` links exactly when asked.
    fn summary_of(&self, settings: &Settings, path: &DepPath, links: bool) -> (u64, Specifiers, Option<Arc<Links>>) {
        let (text, hash) = reads::read_unrecorded(path);
        if let Some(found) = self.module_graphs.summaries.read().expect("module summaries").get(path) {
            if found.hash == hash && (!links || found.links.is_some()) {
                return (hash, found.specifiers.clone(), found.links.clone().filter(|_| links));
            }
        }
        let (specifiers, found) = text.map_or_else(|| (Arc::from([]), links.then(Arc::default)), |text| self.parse_summary(settings, path, text, hash, links));
        self.module_graphs.summaries.write().expect("module summaries")
            .insert(path.clone(), Summary { hash, specifiers: specifiers.clone(), links: found.clone() });
        (hash, specifiers, found)
    }

    /// `text` parsed as its unit, read whole for structure (imports inside
    /// opaque bodies count), then kept as the unit later loads reuse. A
    /// reference from a kind declaring no names reads the whole module.
    fn parse_summary(&self, settings: &Settings, path: &Path, text: Arc<str>, hash: u64, links: bool) -> (Specifiers, Option<Arc<Links>>) {
        let nothing = || (Arc::from([]), links.then(Arc::default));
        let Some(lang) = self.grammar.lang_for(&self.relative(path)) else { return nothing() };
        let Some(parsed) = self.unit_tree(path, lang, &text) else { return nothing() };
        let tree = &parsed.tree;
        let kinds: Vec<(u32, Vec<Vec<u16>>)> = settings.references.iter().filter_map(|(kind, fields)| {
            let paths = fields.iter().map(|field| field.split('.').map(|label| self.grammar.labels.get(label)).collect::<Option<Vec<u16>>>()).collect::<Option<Vec<_>>>()?;
            Some((self.grammar.matcher(kind)?, paths))
        }).collect();
        let mut found: Vec<Box<str>> = Vec::new();
        let mut whole: Vec<Box<str>> = Vec::new();
        for (id, node) in tree.nodes.iter().enumerate() {
            let Some((_, paths)) = kinds.iter().find(|(kind, _)| *kind == node.matcher) else { continue };
            let nameless = self.names.kinds.get(node.matcher as usize).is_none_or(|kind| kind.modules.items.is_empty());
            for labels in paths {
                let mut at = Some(id as u32);
                for &label in labels { at = at.and_then(|at| tree.fields(at, label).first().copied()) }
                let Some(end) = at.map(|at| &tree.nodes[at as usize]) else { continue };
                if let Some(specifier) = text.get(end.start as usize..end.end as usize).and_then(quoted) {
                    found.push(specifier.into());
                    if nameless { whole.push(specifier.into()) }
                }
            }
        }
        found.sort_unstable();
        found.dedup();
        let unit = self.bare_unit(path, lang, text, hash, parsed);
        let said = links.then(|| {
            let (mut said, _) = reads::track(|| self.alone_on(&unit, super::world::module_links));
            said.whole.extend(whole);
            said.whole.sort_unstable();
            said.whole.dedup();
            Arc::new(said)
        });
        self.keep_unit(unit);
        (found.into(), said)
    }
}

/// What a quoted literal holds.
fn quoted(text: &str) -> Option<&str> {
    let text = text.trim();
    let quote = text.chars().next().filter(|first| matches!(first, '"' | '\''))?;
    text.strip_prefix(quote)?.strip_suffix(quote).filter(|inner| !inner.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(modules: &[&str], imports: &[&[u32]]) -> Graph {
        let mut graph = Graph {
            revision: 0,
            listing: Arc::default(),
            resolving: Arc::default(),
            paths: modules.iter().map(|module| reads::dep_path(Path::new(module))).collect(),
            hashes: Vec::new(),
            modules: modules.iter().map(|&module| module.into()).collect(),
            by_path: Arc::default(),
            by_module: modules.iter().enumerate().map(|(at, &module)| (module.into(), at as u32)).collect(),
            specifiers: Vec::new(),
            specifier_targets: Vec::new(),
            links: None,
            name_uses: None,
            answers: FxHashMap::default(),
            targets: FxHashMap::default(),
            bare_targets: FxHashMap::default(),
            imports: imports.iter().map(|targets| targets.to_vec()).collect(),
            importers: Vec::new(),
            reaches: FxHashMap::default(),
        };
        graph.link();
        graph
    }

    fn ask(graph: &mut Graph, module: &str) -> (bool, bool) {
        let ask = ModuleAsk {
            root: reads::dep_path(Path::new("/p")), settings: 0, module: module.into(),
            stop: vec!["old/**".into()].into(), ignore: vec!["test/**".into()].into(), exports: false,
        };
        let answer = graph.answer(&ask).expect("a module of the graph");
        (answer.reaches_stop, answer.reaches_entry)
    }

    #[test]
    fn walks_stop_at_stop_files_and_end_at_entries() {
        let mut graph = graph(
            &["main.ts", "live.ts", "both.ts", "old/up.ts", "chain.ts", "deep.ts", "a.ts", "b.ts", "test/t.ts", "tested.ts", "old/next.ts"],
            &[&[1, 2], &[], &[], &[2, 4, 10], &[5], &[], &[7], &[6], &[9, 4], &[], &[]],
        );
        // An entry, and what only it reaches.
        assert_eq!(ask(&mut graph, "main.ts"), (false, true));
        assert_eq!(ask(&mut graph, "live.ts"), (false, true));
        // Live code and upgrade code both use it.
        assert_eq!(ask(&mut graph, "both.ts"), (true, true));
        // Only upgrade code, directly and through a file only it uses.
        assert_eq!(ask(&mut graph, "chain.ts"), (true, false));
        assert_eq!(ask(&mut graph, "deep.ts"), (true, false));
        // A cycle nothing else imports reaches no entry, and no stop file.
        assert_eq!(ask(&mut graph, "a.ts"), (false, false));
        // Ignored importers don't count: a file only they import is an entry.
        assert_eq!(ask(&mut graph, "tested.ts"), (false, true));
        // A stop file nothing else imports is not an entry.
        assert_eq!(ask(&mut graph, "old/up.ts"), (false, false));
    }

    #[test]
    fn specifiers_are_quoted_literals() {
        assert_eq!(quoted("\"./a\""), Some("./a"));
        assert_eq!(quoted(" './a' "), Some("./a"));
        assert_eq!(quoted("name"), None);
        assert_eq!(quoted("`./a`"), None);
    }
}
