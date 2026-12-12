use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::grammar::Tree;

use super::{reads, Linter, Profile};

pub(super) struct ParsedFile {
    pub tree: Tree,
    pub front: Option<usize>,
    pub state: Option<Arc<dyn Any + Send + Sync>>,
    /// What a recovering parse ([`ParsePlan::recover`]) could not read.
    pub broken: Vec<crate::grammar::frontend::Broken>,
}

pub(super) struct ParsePlan<'a> {
    pub lang: usize,
    pub front: Option<usize>,
    pub layers: bool,
    pub overlays: &'a [bool],
    /// Child layers are built only under nodes where `overlays` wants one.
    pub child_layers: bool,
    pub tokens: &'a [bool],
    /// Read a file that does not parse as far as its grammar recovers: only
    /// a file's own lint does; other files' views of it stay unparsed.
    pub recover: bool,
    /// Seed `Linter::units` from the native parse before attaching rule-only
    /// tokens/layers, so later unit loads reuse the parse without re-parsing.
    pub seed_unit: bool,
    /// Active run snapshot for sharing full native parses between unit loads
    /// and subsequent lints of the same file.
    pub run: Option<&'a super::program::Snapshot>,
}

pub(super) struct Unit {
    pub path: reads::DepPath,
    pub rel: String,
    pub lang: usize,
    pub text: Arc<str>,
    /// `text`'s hash, as its [`reads::Dep::Text`] records it.
    pub hash: u64,
    pub parsed: ParsedFile,
    pub names: OnceLock<reads::Cached<Arc<crate::names::Resolved>>>,
    /// Invalidation revision at which `names` was created or last verified to
    /// hold, so loads within the same revision skip re-checking `names.reads`.
    names_revision: std::sync::atomic::AtomicU64,
    lines: OnceLock<crate::line_index::LineIndex>,
    /// The bodies other files read only by entering them.
    bodies: OnceLock<Option<Arc<reads::Bodies>>>,
    /// Per body of `bodies`: the read of work that entered it.
    entered: OnceLock<Box<[OnceLock<Arc<reads::Bodies>>]>>,
}

impl Unit {
    /// Line starts, built once on first use and shared by every world.
    pub fn lines(&self) -> &crate::line_index::LineIndex {
        self.lines.get_or_init(|| crate::line_index::LineIndex::new(&self.text))
    }
}

impl Linter {
    /// A unit over an already parsed file, kept by nobody.
    pub(super) fn bare_unit(&self, path: &Path, lang: usize, text: Arc<str>, hash: u64, parsed: ParsedFile) -> Unit {
        let rel = self.relative(path).to_string_lossy().replace('\\', "/");
        let revision = self.invalidation.load(std::sync::atomic::Ordering::Acquire);
        Unit { path: reads::dep_path(path), rel, lang, text, hash, parsed, names: OnceLock::new(), names_revision: std::sync::atomic::AtomicU64::new(revision), lines: OnceLock::new(), bodies: OnceLock::new(), entered: OnceLock::new() }
    }

    /// `text` parsed as a unit is: the layers and tokens other files read.
    pub(super) fn unit_tree(&self, path: &Path, lang: usize, text: &str) -> Option<ParsedFile> {
        self.unit_tree_in(path, lang, text, None)
    }

    fn unit_tree_in(&self, path: &Path, lang: usize, text: &str, run: Option<&super::program::Snapshot>) -> Option<ParsedFile> {
        let front = self.grammar.native_for(lang);
        let tokens = front.and_then(|index| self.unit_token_kinds.get(index)).map_or(&[][..], Vec::as_slice);
        let plan = ParsePlan { lang, front, layers: true, overlays: &self.unit_overlays, child_layers: self.unit_child_layers, tokens, recover: false, seed_unit: false, run };
        self.parse(path, text, plan).ok()
    }

    /// `unit` (over a [`Linter::unit_tree`]) as other files read it: owned
    /// by its text's read, without what is inside its opaque bodies, and
    /// with nothing answered over the whole tree.
    fn kept_unit(&self, unit: Unit) -> Arc<Unit> {
        let Unit { path, rel, lang, text, hash, mut parsed, .. } = unit;
        let revision = self.invalidation.load(std::sync::atomic::Ordering::Acquire);
        parsed.tree.owner = Some(Arc::new(crate::parts::Owner::new(path.clone(), hash)));
        let mut unit = Unit { path, rel, lang, text, hash, parsed, names: OnceLock::new(), names_revision: std::sync::atomic::AtomicU64::new(revision), lines: OnceLock::new(), bodies: OnceLock::new(), entered: OnceLock::new() };
        self.without_bodies(&mut unit);
        Arc::new(unit)
    }

    /// Keeps `unit`, whose whole tree was read for something else, for later
    /// unit loads of its text; a unit already kept for the path stays.
    pub(super) fn keep_unit(&self, unit: Unit) {
        let path = unit.path.to_path_buf();
        if self.units.lock().expect("unit cache").contains_key(&path) { return }
        let _owner = crate::alloc::heap::Owner::enter(crate::alloc::heap::UNITS);
        let unit = self.kept_unit(unit);
        self.units.lock().expect("unit cache").entry(path).or_insert(unit);
    }

    /// `unit`'s opaque bodies ([`Linter::opaque_ranges`]), found once.
    pub(super) fn bodies(&self, unit: &Unit) -> Option<Arc<reads::Bodies>> {
        unit.bodies.get_or_init(|| {
            let ranges = self.opaque_ranges(unit);
            (!ranges.is_empty()).then(|| Arc::new(reads::Bodies::new(&unit.text, ranges)))
        }).clone()
    }

    /// Drops what is inside `unit`'s opaque bodies from its tree: other files
    /// read a unit, and they never step inside those.
    fn without_bodies(&self, unit: &mut Unit) {
        let insides = self.opaque_body_nodes(unit);
        let ranges: Vec<(u32, u32)> = insides.iter().map(|&body| &unit.parsed.tree.nodes[body as usize]).map(|body| (body.start, body.end)).collect();
        let bodies = (!ranges.is_empty()).then(|| Arc::new(reads::Bodies::new(&unit.text, ranges)));
        if bodies.is_some() {
            unit.parsed.tree = unit.parsed.tree.without_insides(&insides);
        }
        let _ = unit.bodies.set(bodies);
    }

    /// What work entering the body at `offset` read of `unit`: its text
    /// outside the other bodies. `None` when no body holds `offset`.
    pub(super) fn entered(&self, unit: &Unit, offset: u32) -> Option<Arc<reads::Bodies>> {
        let bodies = self.bodies(unit)?;
        let index = bodies.body_at(offset)?;
        let slots = unit.entered.get_or_init(|| (0..bodies.len()).map(|_| OnceLock::new()).collect());
        Some(slots.get(index)?.get_or_init(|| Arc::new(bodies.exposing(index))).clone())
    }

    pub(super) fn parse(&self, path: &Path, text: &str, plan: ParsePlan<'_>) -> Result<ParsedFile, (u32, String)> {
        let _timed = super::timing::enter(super::timing::Phase::Parse);
        #[cfg(feature = "work")]
        let _work = crate::work::enter("parse", || {
            use std::hash::{Hash, Hasher};
            let mut hash = crate::fx_hash::FxHasher::default();
            path.hash(&mut hash);
            let key = hash.finish();
            (key, key, path.display().to_string())
        });
        let started = std::time::Instant::now();
        let (tree, state, broken, native_done, tokens_done) = match plan.front {
            Some(index) => {
                let front = &self.grammar.natives[index];
                let rel = self.relative(path);
                let options: Vec<_> = self.language_options.values(plan.lang, &rel).collect();
                let reused = if plan.seed_unit {
                    plan.run.and_then(|r| r.take_pending_parse(path, reads::hash_bytes(text.as_bytes())))
                } else {
                    None
                };
                let was_reused = reused.is_some();
                let mut parsed = match reused {
                    Some(parsed) => parsed,
                    None => front.frontend.parse(text, &rel, &options, plan.recover)?,
                };
                let native_done = std::time::Instant::now();
                if !plan.seed_unit && parsed.broken.is_empty() {
                    if let Some(run) = plan.run.filter(|r| r.wants_pending_parse(path)) {
                        run.store_pending_parse(path, reads::hash_bytes(text.as_bytes()), crate::grammar::frontend::Parsed {
                            nodes: parsed.nodes.clone(),
                            root: parsed.root,
                            state: parsed.state.clone(),
                            broken: Vec::new(),
                        });
                    }
                }
                if plan.seed_unit && !was_reused && parsed.broken.is_empty() && !self.units.lock().expect("unit cache").contains_key(path) {
                    let mut unit_parsed = crate::grammar::frontend::Parsed {
                        nodes: parsed.nodes.clone(),
                        root: parsed.root,
                        state: parsed.state.clone(),
                        broken: Vec::new(),
                    };
                    let unit_tokens = self.unit_token_kinds.get(index).map_or(&[][..], Vec::as_slice);
                    if unit_tokens.iter().any(|&wanted| wanted) {
                        front.frontend.attach_tokens(text, &mut unit_parsed, unit_tokens);
                    }
                    let unit_nodes = front.remap(unit_parsed.nodes);
                    let unit_tree = self.grammar.graft_tree(plan.lang, text, unit_nodes, unit_parsed.root, Some(&self.unit_overlays), self.unit_child_layers, None);
                    let unit_file = ParsedFile { tree: unit_tree, front: Some(index), state: unit_parsed.state, broken: Vec::new() };
                    let unit = self.bare_unit(path, plan.lang, Arc::from(text), reads::hash_bytes(text.as_bytes()), unit_file);
                    self.keep_unit(unit);
                }
                if plan.tokens.iter().any(|&wanted| wanted) {
                    front.frontend.attach_tokens(text, &mut parsed, plan.tokens);
                }
                let tokens_done = std::time::Instant::now();
                let nodes = front.remap(parsed.nodes);
                let tree = if plan.layers {
                    self.grammar.graft_tree(plan.lang, text, nodes, parsed.root, Some(plan.overlays), plan.child_layers, self.profile.as_ref())
                } else {
                    Tree::from_native(nodes, parsed.root)
                };
                (tree, parsed.state, parsed.broken, native_done, tokens_done)
            }
            None => {
                let tree = self.grammar.parse_tree_with(plan.lang, text, Some(plan.overlays), self.profile.as_ref());
                (tree, None, Vec::new(), started, started)
            }
        };
        let done = std::time::Instant::now();
        if let Some(profile) = &self.profile {
            Profile::add_time(&profile.parse_nanos, done - started);
            Profile::add_time(&profile.native_nanos, native_done - started);
            Profile::add_time(&profile.token_nanos, tokens_done - native_done);
            Profile::add_time(&profile.layer_nanos, done - tokens_done);
        }
        Ok(ParsedFile { tree, front: plan.front, state, broken })
    }

    /// Drops the units kept between runs; later lints load what they reach.
    /// For long-lived hosts, so memory follows the files still in use.
    pub fn forget_units(&self) {
        self.units.lock().expect("unit cache").clear();
    }

    /// The parsed unit for `path`, its text read recorded. Inside a run, a
    /// unit is read and validated once; later lookups replay its text read
    /// without touching the disk.
    pub(super) fn unit(&self, path: &Path, run: Option<&super::program::Snapshot>) -> Option<Arc<Unit>> {
        let (hash, unit) = self.unit_quiet(path, run);
        let recorded = unit.as_ref().map_or_else(|| reads::dep_path(path), |unit| unit.path.clone());
        reads::note(reads::Dep::Text(recorded, hash));
        unit
    }

    /// [`Linter::unit`] with its text hash, unrecorded: for scans, which
    /// record a [`reads::Scan`] instead.
    pub(super) fn unit_quiet(&self, path: &Path, run: Option<&super::program::Snapshot>) -> (u64, Option<Arc<Unit>>) {
        let revision = self.invalidation.load(std::sync::atomic::Ordering::Acquire);
        // Inside a run the text comes from the run's read of it, which name
        // candidate scans may already have made.
        match run {
            Some(run) => run.unit(revision, path, || self.load_unit(revision, path, run.text(revision, path), Some(run))),
            None => self.load_unit(revision, path, reads::read_unrecorded(path), None),
        }
    }

    /// Loads the run's units for `paths` on several threads, so a following
    /// sequential pass (which records the reads) finds them ready. Each
    /// worker drains its share of the loaded units through `worker`.
    pub(super) fn prefetch_units(&self, paths: &[PathBuf], run: &super::program::Snapshot,
        worker: impl Fn(&mut dyn Iterator<Item = Arc<Unit>>) + Sync) {
        let workers = self.graph_jobs.max(self.rule_jobs()).min(paths.len());
        if workers <= 1 { return }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let family = crate::alloc::family();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    let _pool = crate::alloc::own_pool_in(family);
                    worker(&mut std::iter::from_fn(|| loop {
                        let path = paths.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))?;
                        if let Some(unit) = self.unit(path, Some(run)) { return Some(unit) }
                    }))
                });
            }
        });
    }

    /// `path`'s unit from its read `(text, hash)` ([`reads::MISSING`] when
    /// unreadable), reusing the previous run's unit while it still holds.
    fn load_unit(&self, revision: u64, path: &Path, (text, hash): (Option<Arc<str>>, u64), run: Option<&super::program::Snapshot>) -> (u64, Option<Arc<Unit>>) {
        let Some(text) = text else { return (hash, None) };
        let cached = self.units.lock().expect("unit cache").get(path).cloned();
        if let Some(unit) = cached.filter(|unit| unit.hash == hash && unit.text == text
            && unit.names.get().is_none_or(|names| {
                if unit.names_revision.load(std::sync::atomic::Ordering::Acquire) == revision {
                    return true;
                }
                let ok = self.reads_hold(&names.reads);
                if ok { unit.names_revision.store(revision, std::sync::atomic::Ordering::Release); }
                ok
            })) {
            return (hash, Some(unit));
        }
        let parse = || -> Option<Arc<Unit>> {
            let _owner = crate::alloc::heap::Owner::enter(crate::alloc::heap::UNITS);
            let lang = self.grammar.lang_for(&self.relative(path))?;
            let parsed = self.unit_tree_in(path, lang, &text, run)?;
            let unit = self.kept_unit(self.bare_unit(path, lang, text, hash, parsed));
            self.units.lock().expect("unit cache").insert(path.to_owned(), unit.clone());
            Some(unit)
        };
        let unit = match &self.profile {
            Some(profile) => profile.time_unit_parse(parse),
            None => parse(),
        };
        (hash, unit)
    }
}
