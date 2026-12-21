//! The files behind type questions: the one engine owner of trees, texts, names
//! and VM runs that type-layer engines see through [`World`].
//!
//! File 0 is the linted file. Other files load on module lookup, with
//! shared parse data and names, with per-lint facts and VM state.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::expr::{Ctx, Value};
use crate::semantic::queries::Uncertainty;
use crate::names::question::{Budget, Fact, FactKey, FrameId, Known, Leaf, NodeRef, NodeValue, ScopeRef, Target};
use crate::semantic::question::World;
use crate::semantic::semantic::{AttributeKey, Semantic};
use dx_ir::expr::{HandleId, QueryId, QuerySpec};
use dx_ir::ops::Quantifier;
use crate::names::modules::compile::Action;
use crate::semantic::modules::SharedQuestion;
use crate::names::modules::resolution::{parse_metadata, program_anchor, program_inputs, Configuration, Probe, DiscoveryRequest, Host, Json, Resolver, Settings};
use crate::names::question::QueryContext;
use crate::names::{Resolved, ScopeIndex};
use crate::grammar::{Grammar, Tree};
use crate::vm::{Session, VExpr};

#[derive(Default)]
enum Selection<'a> {
    #[default]
    Vacant,
    Busy,
    Ready(super::reads::Cached<Option<&'a Settings>>),
}

enum ModuleAnswer {
    Busy(u64),
    Ready(u64, super::reads::Cached<Option<ScopeRef>>),
}

type ModuleAnswers = crate::fx_hash::FxHashMap<Box<str>, ModuleAnswer>;

/// A program's input paths, the listing reads that chose them (work over
/// every input records those in its [`super::reads::Scan`], so a new file
/// breaks only lookups it could change), and the program's identity: its
/// configuration, which outlives any one list.
type Inputs = (Arc<Vec<PathBuf>>, Arc<super::reads::Reads>, u64);

/// Tracks unaugmented `module_scopes` checks during a `Publication { kind: Exports }`
/// computation so the result can be shared across sibling programs where those
/// scopes are likewise unaugmented.
#[derive(Default)]
struct PubTrack {
    checked_scopes: Vec<(super::program::Layout, u32)>,
    scope_reads: Vec<Arc<super::reads::Reads>>,
}

#[derive(Default)]
struct ProgramMemo<'a> {
    selected: RefCell<Selection<'a>>,
    inputs: RefCell<crate::fx_hash::FxHashMap<*const Settings, super::reads::Cached<Option<Inputs>>>>,
    roots: RefCell<crate::fx_hash::FxHashMap<(*const Settings, Box<str>), super::reads::Cached<Known<Vec<ScopeRef>>>>>,
    /// Per program, each surveyed input's file here plus one (0: not asked).
    survey_files: RefCell<crate::fx_hash::FxHashMap<*const Settings, Vec<u32>>>,
    catalogs: RefCell<crate::fx_hash::FxHashMap<(*const Settings, u64), CatalogAnswer>>,
    modules: RefCell<crate::fx_hash::FxHashMap<(u32, *const Settings), ModuleAnswers>>,
    /// Per program settings, what its linted files share.
    answers: RefCell<crate::fx_hash::FxHashMap<*const Settings, Arc<super::program::ProgramAnswers>>>,
    /// Each file's resolution context under a program.
    contexts: RefCell<crate::fx_hash::FxHashMap<(u32, *const Settings), super::reads::Cached<Value<'static>>>>,
    /// Per program settings, the hash of `config.extensions(selected)` and its reads.
    ext_hash: RefCell<crate::fx_hash::FxHashMap<*const Settings, super::reads::Cached<Option<u64>>>>,
    /// The linted text's hash: a run-shared answer computed from the linted
    /// file's own tree (not a run unit) records it.
    linted_hash: std::cell::OnceCell<u64>,
    /// Reads of the linted file's tree, text, names or index so far.
    linted_reads: Cell<u64>,
    /// Incremented whenever a program-dependent query runs (outside tracked unaugmented `module_scopes`).
    program_reads: Cell<u64>,
    /// Active tracker during a neutral `Publication { kind: Exports }` computation.
    pub_tracking: RefCell<Option<PubTrack>>,
    /// The run's unit for the linted file, when it holds the linted text.
    linted_unit: std::cell::OnceCell<Option<Arc<super::units::Unit>>>,
    /// Whether the linted text is what the run reads for its path, so this
    /// world may use and add run-shared answers.
    shares: std::cell::OnceCell<bool>,
    /// Per program and scope classes, the run's augmentation index (`None`
    /// when this world cannot share it).
    augmentations: RefCell<crate::fx_hash::FxHashMap<(*const Settings, u64), Option<super::reads::Cached<Arc<super::program::Augmentations>>>>>,
    /// Per program settings, the linted file when it is not an input.
    outside: RefCell<crate::fx_hash::FxHashMap<*const Settings, (u64, Option<PathBuf>)>>,
    /// Run-shared module answers this world used, by revision and question.
    shared_local: RefCell<crate::fx_hash::FxHashMap<(u64, super::program::StableQuestion), super::reads::Cached<Vec<Target>>>>,
    /// The global ones among them by (revision, class) and name.
    shared_globals: RefCell<crate::fx_hash::FxHashMap<(u64, u64), crate::fx_hash::FxHashMap<Box<str>, super::reads::Cached<Vec<Target>>>>>,
}

/// One lint's world. Engines hold it as `&dyn World` through [`Files`].
pub struct LintWorld<'a> {
    linter: &'a super::Linter,
    path: &'a Path,
    views: super::arena::Arena<'a>,
    files: RefCell<crate::fx_hash::FxHashMap<std::ffi::OsString, u32>>,
    program: ProgramMemo<'a>,
    /// Working out an answer the run shares ([`LintWorld::in_neutral`]):
    /// the linted file is only its run unit, as every other world sees it.
    neutral: Cell<bool>,
    /// The semantic session and program answers of [`Self::neutral`] work,
    /// apart from this world's own: nothing in them saw the linted file
    /// whole.
    neutral_semantic: crate::semantic::semantic::Session,
    neutral_program: ProgramMemo<'a>,
    snapshot: Option<&'a super::program::Snapshot>,
    /// File 0 outside any rule (no locals, no indents).
    ctx: Ctx<'a>,
    evaluation: Cell<*const ()>,
    semantic: crate::semantic::semantic::Session,
    /// Name-item conditions being decided, by node and condition.
    conditions: RefCell<Vec<(Target, u32)>>,
    /// A whole-file syntax scan is stepping through bodies
    /// ([`World::quiet_entering`]).
    quiet_entering: Cell<bool>,
}

impl<'a> LintWorld<'a> {
    fn revision(&self) -> u64 {
        self.linter.invalidation.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The program answers of the work in progress: this world's own, or
    /// those of [`LintWorld::in_neutral`] work.
    fn program(&self) -> &ProgramMemo<'a> {
        if self.neutral.get() { &self.neutral_program } else { &self.program }
    }

    fn note_linted_read(&self) {
        self.program().linted_reads.set(self.program().linted_reads.get() + 1);
    }

    fn linted_hash(&self) -> u64 {
        *self.program().linted_hash.get_or_init(|| super::reads::hash_bytes(self.ctx.source.as_bytes()))
    }

    /// The run's unit for the linted file when it holds the linted text: its
    /// bodies are the linted file's.
    fn linted_unit(&self) -> Option<&Arc<super::units::Unit>> {
        self.program().linted_unit.get_or_init(|| {
            let (hash, unit) = self.linter.unit_quiet(self.path, Some(self.snapshot?));
            unit.filter(|_| hash == self.linted_hash())
        }).as_ref()
    }

    /// What run-shared work that read the linted file's syntax read of it:
    /// its text outside its bodies, like any other file it reaches.
    fn linted_read(&self) -> super::reads::Dep {
        match self.linted_unit() {
            Some(unit) => self.unit_read(unit),
            None => super::reads::Dep::Text(super::reads::dep_path(self.path), self.linted_hash()),
        }
    }

    /// [`LintWorld::linted_read`] of work that took only the linted file's
    /// module declarations (an ambient catalog): those alone, where its
    /// run unit's parts tell them.
    fn linted_modules_read(&self) -> super::reads::Dep {
        match self.linted_unit() {
            Some(unit) => self.modules_read(unit),
            None => self.linted_read(),
        }
    }

    /// What work that took only `unit`'s module declarations read of it:
    /// those, judged by its parts (scans record it even where part reads
    /// go unrecorded), else its text outside its bodies.
    fn modules_read(&self, unit: &super::units::Unit) -> super::reads::Dep {
        let kept = unit.parsed.tree.owner.as_ref().and_then(|owner| owner.parts());
        match kept.filter(|parts| parts.modules.is_some()).or_else(|| self.linter.parts_now(&unit.path, unit.hash)) {
            Some(parts) if parts.modules.is_some() => super::reads::Dep::Part(parts, Arc::new(crate::parts::PartReads::new([crate::parts::Read::Modules]))),
            _ => self.unit_read(unit),
        }
    }

    /// Runs `ask` where the run's shared answers are made: a session apart
    /// from this world's own, where the linted file is only its run unit
    /// and file 0 is out of reach. Nothing made there saw any linted file
    /// whole, and every fact has its own allowance, so what it shares is
    /// what any world would have: never which world asked first. Answers
    /// `ask` leads to are published as it goes; its own reads are not this
    /// work's (the published answers carry theirs).
    fn in_neutral(&'a self, at: Leaf, ask: impl FnOnce(&Semantic<'_>)) {
        if self.neutral.get() { return }
        let Some(snapshot) = self.snapshot else { return };
        if !Files(self).shares(snapshot) { return }
        struct Leave<'c> { neutral: &'c Cell<bool>, quiet: &'c Cell<bool>, quiet_before: bool, evaluation: &'c Cell<*const ()>, before: *const () }
        impl Drop for Leave<'_> {
            fn drop(&mut self) {
                self.neutral.set(false);
                self.quiet.set(self.quiet_before);
                self.evaluation.set(self.before);
            }
        }
        self.neutral.set(true);
        let _leave = Leave {
            neutral: &self.neutral,
            quiet: &self.quiet_entering, quiet_before: self.quiet_entering.replace(false),
            evaluation: &self.evaluation, before: self.evaluation.replace(std::ptr::null()),
        };
        let files = Files(self);
        let _ = super::reads::track(|| self.neutral_semantic.run(&files, &self.ctx.names, |semantic| {
            self.evaluating(Some(ActiveQuestion { semantic, at }), Uncertainty::Explicit, || { ask(semantic); Known::Yes(()) })
        }));
    }

    pub fn new(linter: &'a super::Linter, path: &'a Path, ctx: Ctx<'a>) -> Self {
        LintWorld {
            linter, path, views: super::arena::Arena::new(linter), files: Default::default(),
            program: Default::default(), neutral: Cell::new(false), neutral_semantic: Default::default(), neutral_program: Default::default(),
            snapshot: None, ctx: Ctx { node: ctx.tree.root, ..ctx },
            evaluation: Cell::new(std::ptr::null()), semantic: Default::default(), conditions: Default::default(), quiet_entering: Cell::new(false),
        }
    }

    pub(super) fn in_run(linter: &'a super::Linter, path: &'a Path, ctx: Ctx<'a>, snapshot: &'a super::program::Snapshot) -> Self {
        Self { snapshot: Some(snapshot), ..Self::new(linter, path, ctx) }
    }

    /// Starts from an earlier lint's answers about this file: its files keep
    /// their numbers (while each still reads the same) and its semantic
    /// answers stay, but those `dirty`'s edit may change. Rechecking the
    /// file's whole-file scans may find more changed: added to `dirty`.
    pub(super) fn carry_in(&'a self, carried: super::editing::WorldCarry, dirty: &mut crate::footprint::Dirty) {
        let super::editing::WorldCarry { units, state, interned, .. } = carried;
        for unit in units {
            let (hash, now) = self.linter.unit_quiet(&unit.path, self.snapshot);
            // A file another edit changed: the answers are of another program.
            let Some(now) = now.filter(|now| hash == unit.hash && now.parsed.tree.nodes.len() == unit.parsed.tree.nodes.len()) else {
                self.views.clear();
                self.files.borrow_mut().clear();
                return;
            };
            let file = self.views.insert(now) + 1;
            self.files.borrow_mut().insert(unit.path.as_os_str().to_os_string(), file);
        }
        let mut state = state;
        let Some(fresh) = std::rc::Rc::get_mut(&mut state) else { return };
        // Answers kept at nodes the edit removed are never asked again.
        let tree = self.ctx.tree;
        let gone = |target: &Target| match *target {
            Target::Node(NodeRef { file: 0, node }) => tree.regions().is_some_and(|regions| regions.chunk(node).is_none()),
            _ => false,
        };
        fresh.forget(dirty, &gone);
        self.semantic.carry_in((state, interned), self.revision());
        if dirty.edit.is_none() { return }
        // The file's whole-file scans and the walled answers the edit
        // reached, again: what read them holds while they answer the same.
        // A changed one may reach more walled answers: until none.
        let files = Files(self);
        let at = Leaf { target: Target::Node(NodeRef { file: 0, node: self.ctx.tree.root }), frame: FrameId::ROOT };
        let mut scans = true;
        loop {
            let rescan = std::mem::take(&mut scans);
            let changed = self.semantic.run(&files, &self.ctx.names, |semantic| {
                self.evaluating(Some(ActiveQuestion { semantic, at }), crate::semantic::queries::Uncertainty::Explicit, || {
                    let mut changed = crate::footprint::Dirty::default();
                    if rescan { semantic.narrowing().recheck(at, &mut changed) }
                    semantic.values().recheck_members(&mut changed);
                    Known::Yes(changed)
                })
            });
            let changed = match changed {
                Known::Yes(changed) => changed.minus(dirty),
                Known::Unknown => crate::footprint::Dirty::all(),
            };
            if !changed.has_atoms() { return }
            self.semantic.forget(&changed, &|_| false);
            dirty.union(&changed);
            if dirty.count() == u32::MAX { return }
        }
    }

    /// What [`LintWorld::carry_in`] starts the next lint from.
    pub(super) fn carry_out(&self) -> super::editing::WorldCarry {
        let (state, interned) = self.semantic.carry_out();
        super::editing::WorldCarry { units: self.views.units(), state, interned, names: None, results: Default::default(), conditions: Default::default(), walls: Vec::new() }
    }

    /// `path`'s file. Reaching a file reads nothing of it yet: work records
    /// the parts it reads ([`crate::parts`]); a file that does not parse is
    /// read whole.
    fn file(&'a self, path: &Path) -> Option<u32> {
        if path == self.path && !self.neutral.get() { return Some(0); }
        let (file, read) = self.load(path);
        if file.is_none() { super::reads::note(read) }
        file
    }

    /// Foreign `file`'s parts: with its names once they are resolved, else
    /// what its tree alone tells.
    fn parts_of(&'a self, file: u32) -> Option<std::sync::Arc<crate::parts::FileParts>> {
        if crate::parts::is_quiet() { return None }
        let unit = &self.views.get(file.checked_sub(1)?)?.unit;
        let owner = unit.parsed.tree.owner.as_ref()?;
        let kept = owner.parts();
        if let Some(kept) = kept.as_ref().filter(|kept| kept.precise) { return Some(kept.clone()) }
        let names = unit.names.get().map(|names| names.value.clone()).filter(|names| names.complete && names.failures.is_empty());
        if let Some(kept) = kept.filter(|_| names.is_none()) { return Some(kept) }
        // Judged in a world over the file alone, like its later versions;
        // nothing it reads is this work's.
        let ((published, modules), _) = super::reads::track(|| self.linter.alone_on(unit, |world, unit| (publications(world, unit), module_declarations_hash(world))));
        Some(owner.offer(self.linter.describe(unit, names.as_deref(), &published, modules).lasting()))
    }

    /// Makes sure foreign `file`'s parts know its names once they are resolved.
    fn settle_parts(&'a self, file: u32) {
        let settled = file.checked_sub(1).and_then(|view| self.views.get(view))
            .and_then(|view| view.unit.parsed.tree.owner.as_ref()).is_some_and(|owner| owner.settled());
        if !settled { self.parts_of(file); }
    }

    /// Records `read` of foreign `file`.
    fn note_part(&'a self, file: u32, read: crate::parts::Read) {
        let Some(unit) = file.checked_sub(1).and_then(|view| self.views.get(view)).map(|view| &view.unit) else { return };
        if let Some(owner) = &unit.parsed.tree.owner { crate::parts::note(owner, read) }
    }

    /// [`LintWorld::file`] unrecorded, for scans (which record a
    /// [`super::reads::Scan`]) and work that records the file itself.
    fn file_quiet(&'a self, path: &Path) -> Option<u32> {
        if path == self.path && !self.neutral.get() { return Some(0); }
        self.load(path).0
    }

    /// `path`'s file, loaded once per world, and its text read.
    fn load(&'a self, path: &Path) -> (Option<u32>, super::reads::Dep) {
        if let Some(&file) = self.files.borrow().get(path.as_os_str()) {
            let unit = &self.views.get(file - 1).expect("loaded view").unit;
            return (Some(file), self.unit_read(unit));
        }
        let load = || self.linter.unit_quiet(path, self.snapshot);
        let (hash, unit) = match &self.linter.profile {
            Some(profile) => profile.time_semantic_query("units.view", load),
            None => load(),
        };
        let Some(unit) = unit else { return (None, super::reads::Dep::Text(super::reads::dep_path(path), hash)) };
        let read = self.unit_read(&unit);
        let canonical = unit.path.as_os_str();
        let existing = self.files.borrow().get(canonical).copied();
        if let Some(file) = existing {
            self.files.borrow_mut().insert(path.as_os_str().to_os_string(), file);
            return (Some(file), read);
        }
        let file = self.views.insert(unit) + 1;
        let mut files = self.files.borrow_mut();
        files.insert(path.as_os_str().to_os_string(), file);
        let canonical = self.views.get(file - 1).expect("loaded view").unit.path.as_os_str();
        if canonical != path.as_os_str() {
            files.insert(canonical.to_os_string(), file);
        }
        (Some(file), read)
    }

    /// What reaching `unit` reads: its text outside its bodies, until work
    /// steps inside one ([`LintWorld::note_entered`]).
    fn unit_read(&self, unit: &super::units::Unit) -> super::reads::Dep {
        match self.linter.bodies(unit) {
            Some(bodies) => super::reads::Dep::Outside(unit.path.clone(), bodies),
            None => super::reads::Dep::Text(unit.path.clone(), unit.hash),
        }
    }

    /// Work steps onto `at`: inside a file's body, it reads that body too.
    /// The linted file counts through the run's unit of the same text, for
    /// run-shared answers that read it.
    fn note_entered(&'a self, at: Leaf, quiet: bool) {
        let file = match at.target {
            Target::Node(node) => node.file,
            Target::Scope(scope) => scope.file,
            _ => return,
        };
        let unit = match file.checked_sub(1) {
            Some(view) => match self.views.get(view) { Some(view) => &view.unit, None => return },
            None => match self.linted_unit() { Some(unit) => unit, None => return },
        };
        let node = match at.target {
            // A scope's names come before any question inside it.
            Target::Scope(scope) if file == 0 => {
                // Never resolves names while they are being resolved.
                let names = self.on(0, self.ctx.tree.root).filter(|ctx| !ctx.names_resolving()).map(|ctx| ctx.names());
                let Some(names) = names else {
                    crate::footprint::enter_all();
                    if !quiet { super::reads::note(super::reads::Dep::Text(unit.path.clone(), unit.hash)) }
                    return;
                };
                let Some(info) = names.scopes.get(scope.scope as usize) else { return };
                info.node
            }
            Target::Scope(scope) => {
                let Some(names) = unit.names.get() else {
                    if !quiet { self.note_part(file, crate::parts::Read::Whole) }
                    return;
                };
                let Some(info) = names.value.scopes.get(scope.scope as usize) else { return };
                info.node
            }
            Target::Node(node) => node.node,
            _ => return,
        };
        let tree = if file == 0 { self.ctx.tree } else { &unit.parsed.tree };
        let Some(syntax) = tree.nodes.get(node as usize) else { return };
        if quiet { return }
        if file != 0 {
            // Another file: the statement stepped onto, and the body. Its
            // root is its module scope: what is looked up there records
            // itself (by name).
            if node == tree.root { return }
            if crate::parts::is_quiet() { return }
            if !self.neutral.get() {
                if let Some(view) = self.views.get(file - 1) {
                    let word = (node as usize) >> 6;
                    let mask = 1u64 << (node & 63);
                    let mut entered = view.entered_nodes.borrow_mut();
                    let frame = super::reads::frame_id();
                    if entered.0 != frame {
                        entered.0 = frame;
                        entered.1.fill(0);
                    }
                    let bits = &mut entered.1;
                    if word < bits.len() && bits[word] & mask != 0 {
                        return;
                    }
                    if bits.len() <= word {
                        bits.resize((tree.nodes.len() + 63) >> 6, 0);
                    }
                    bits[word] |= mask;
                }
            }
            let Some(parts) = self.parts_of(file) else { return self.note_part(file, crate::parts::Read::Whole) };
            // Wrappers of the whole file are its scope too; text no
            // statement holds is read whole.
            // A node inside one member reads that member. Any other reads
            // the statement around its members: members are read by entering
            // them or by listing their scope (a read of the statement).
            match parts.statement_at(syntax.start) {
                Some(index) if syntax.end > parts.statements[index as usize].end => return,
                Some(index) => self.note_part(file, match parts.member_at(index, syntax.start, syntax.end) {
                    Some(member) => crate::parts::Read::Member(index, member),
                    None if parts.statements[index as usize].members.is_empty() => crate::parts::Read::Statement(index),
                    None => crate::parts::Read::Shell(index),
                }),
                None => self.note_part(file, crate::parts::Read::Whole),
            }
            if let Some(body) = self.linter.body_index(unit, syntax.start) { self.note_part(file, crate::parts::Read::Body(body)) }
            return;
        }
        if let Some(entered) = self.linter.entered(unit, syntax.start) {
            super::reads::note(super::reads::Dep::Outside(unit.path.clone(), entered));
        }
    }

    pub(crate) fn name_cache(&'a self, file: u32) -> Option<&'a std::sync::OnceLock<super::reads::Cached<std::sync::Arc<Resolved>>>> {
        Some(&self.views.get(file.checked_sub(1)?)?.unit.names)
    }
    /// File 0's context on `node`, able to reach this world.
    fn on(&'a self, file: u32, node: u32) -> Option<Ctx<'a>> {
        if file == 0 {
            if self.neutral.get() { return None }
            self.ctx.tree.nodes.get(node as usize)?;
            return Some(Ctx { node, world: Some(self), ..self.ctx });
        }
        let view = self.views.with_native(file.checked_sub(1)?)?;
        let unit = &view.unit;
        unit.parsed.tree.nodes.get(node as usize)?;
        let ctx = self.linter.tree_ctx(unit.lang, &unit.parsed.tree, (&unit.text, unit.lines(), &unit.rel), &view.memo, &view.reindented, view.native());
        Some(Ctx { file_id: file, node, world: Some(self), ..ctx })
    }

    /// Runs `f` with `semantic` as the question in progress, so queries
    /// asked from the conditions `f` runs nest in it. The semantic layer
    /// asking gets an unknown back as its answer and carries it in what it
    /// builds, so the evaluation around that semantic work is not told too:
    /// a memoised semantic answer that is reused would not tell it again,
    /// and the reader would know more on a second ask than on the first.
    fn asking<R>(&self, semantic: &Semantic<'_>, at: Leaf, f: impl FnOnce() -> Known<R>) -> Known<R> {
        let Some(_nested) = semantic.question.budget.nest() else { return Known::Unknown };
        self.evaluate(Some(ActiveQuestion { semantic, at }), Uncertainty::Strict, f)
    }

    /// [`Self::evaluate`], telling the evaluation around it when the answer
    /// is unknown: for readers that take the answer as a plain value.
    fn evaluating<R>(&self, question: Option<ActiveQuestion<'_, '_>>, uncertainty: Uncertainty, f: impl FnOnce() -> Known<R>) -> Known<R> {
        let answer = self.evaluate(question, uncertainty, f);
        if matches!(answer, Known::Unknown) { self.mark_unknown() }
        answer
    }

    /// Runs `f` as an evaluation of its own: unknown when it answers so, or
    /// (strict) when anything it read was unknown.
    fn evaluate<R>(&self, question: Option<ActiveQuestion<'_, '_>>, uncertainty: Uncertainty, f: impl FnOnce() -> Known<R>) -> Known<R> {
        let evaluation = ActiveEvaluation { question, unknown: Cell::new(false) };
        let before = self.evaluation.replace((&evaluation as *const ActiveEvaluation<'_, '_>).cast());
        let restore = Restore { slot: &self.evaluation, before };
        let result = f();
        drop(restore);
        if uncertainty == Uncertainty::Strict && evaluation.unknown.get() { Known::Unknown } else { result }
    }

    pub(crate) fn complete_attribute<R>(&self, f: impl FnOnce() -> R) -> Known<R> {
        let revision = self.revision();
        let question = self.question().map(|question| ActiveQuestion { semantic: question.semantic, at: question.at });
        let answer = self.evaluating(question, Uncertainty::Strict, || Known::Yes(f()));
        if self.revision() != revision {
            self.mark_unknown();
            Known::Unknown
        } else { answer }
    }

    pub(crate) fn cache_attribute(&self, memo: &crate::vm::FileVm) -> bool {
        self.question().is_none() && memo.sync_revision(self.revision(), self.active_evaluation().is_none())
    }

    /// The evaluation in progress read something unknown.
    pub(crate) fn mark_unknown(&self) {
        if let Some(evaluation) = self.active_evaluation() { evaluation.unknown.set(true); }
    }

    fn active_evaluation(&self) -> Option<&ActiveEvaluation<'_, '_>> {
        let at = self.evaluation.get();
        // SAFETY: `evaluating` restores the slot before its stack guard or
        // borrowed semantic can go away. Reads stay inside that call.
        (!at.is_null()).then(|| unsafe { &*at.cast::<ActiveEvaluation<'_, '_>>() })
    }

    fn question(&self) -> Option<&ActiveQuestion<'_, '_>> {
        self.active_evaluation()?.question.as_ref()
    }

    /// Where a query about `node` asked inside `question` stands: the
    /// question's frame for nodes of its file, and its scope when that scope
    /// stands for `node`.
    fn asked_at(&'a self, question: &ActiveQuestion<'_, '_>, file: u32, node: u32) -> Leaf {
        let frame = match question.at.target {
            Target::Node(at) if at.file == file => question.at.frame,
            Target::Scope(at) if at.file == file => question.at.frame,
            _ => FrameId::ROOT,
        };
        let target = match question.at.target {
            Target::Scope(scope) if scope.file == file && Files(self).names(file)
                .and_then(|names| names.scopes.get(scope.scope as usize)).is_some_and(|scope| scope.node == node) => question.at.target,
            _ => Target::Node(NodeRef { file, node }),
        };
        Leaf { target, frame }
    }

    /// A semantic attribute read inside a question, memoised per root
    /// session by where its queries stand (see [`Self::asked_at`]); only
    /// complete answers are kept. Outside a question `compute` runs as is.
    pub(crate) fn semantic_attribute(&'a self, file: u32, node: u32, attr: u16, compute: &mut dyn FnMut() -> Option<crate::vm::V>) -> Option<crate::vm::V> {
        let Some(question) = self.question() else { return compute() };
        let semantic = question.semantic;
        // Like `asked_at`, without reading names: a scope target of this
        // file keys the entry as is (names may still be resolving here).
        let (frame, scope) = match question.at.target {
            Target::Scope(scope) if scope.file == file => (question.at.frame, scope.scope),
            Target::Node(at) if at.file == file => (question.at.frame, u32::MAX),
            _ => (FrameId::ROOT, u32::MAX),
        };
        let key = AttributeKey { file, node, frame, scope, attr };
        let root = AttributeKey { frame: FrameId::ROOT, ..key };
        let values = semantic.values();
        // Attribute facts' identity for `Values::fact`: one memo, by key.
        static ATTRIBUTES: u8 = 0;
        let finish_hit = |hit_key: &AttributeKey, value, unknown: bool, free: bool| {
            if unknown { self.mark_unknown() }
            values.read_kept(crate::semantic::values::fact_tag(&ATTRIBUTES, hit_key));
            // What its answer asked is asked again by whoever reads it.
            if !free { values.note_value_read() }
            value
        };
        if frame == FrameId::ROOT {
            if let Some((value, unknown, free)) = semantic.attribute(&key) {
                return Some(finish_hit(&key, value, unknown, free));
            }
        } else {
            // One that asked no value question answers alike in every frame.
            if let Some((value, unknown, true)) = semantic.attribute(&root) {
                return Some(finish_hit(&root, value, unknown, true));
            }
            if let Some((value, unknown, free)) = semantic.attribute(&key) {
                return Some(finish_hit(&key, value, unknown, free));
            }
        }
        #[cfg(feature = "work")]
        let _work = crate::work::enter("attribute", || {
            use std::hash::{Hash, Hasher};
            let (strict, loose, label) = values.census_leaf(Leaf { target: Target::Node(NodeRef { file, node }), frame });
            let name = attr;
            let mixed = |key: u64| { let mut hash = crate::fx_hash::FxHasher::default(); (key, name).hash(&mut hash); hash.finish() };
            (mixed(strict), mixed(loose), format!("{} {label}", self.linter.attrs.name_of(attr)))
        });
        // A fact of its own: what it answers never depends on who asked.
        let reads = values.value_reads();
        let mark = values.cycle_mark();
        let mut value = None;
        let outer = crate::footprint::begin();
        let answer = values.fact(crate::semantic::values::fact_tag(&ATTRIBUTES, &key), Budget::per_question(),
            || self.complete_attribute(|| { value = compute(); value }));
        #[cfg(feature = "work")]
        crate::work::fact_steps("attribute", semantic.question.budget.last_spent(), || {
            format!("{} {}", self.linter.attrs.name_of(attr), values.census_leaf(Leaf { target: Target::Node(NodeRef { file, node }), frame }).2)
        });
        let read = crate::footprint::end(outer);
        let unpaid = answer == Err(crate::names::question::Cut::Unpaid);
        let unknown = !matches!(answer, Ok(Known::Yes(Some(_))));
        if unknown { self.mark_unknown() }
        // Unknown only because something further up is still undecided, or
        // never started: a later ask may know more.
        if let Some(found) = value.filter(|_| !(unknown && (unpaid || values.cycled_since(mark)))) {
            let free = values.value_reads() == reads;
            if free && !unknown {
                semantic.remember_attribute(root, found, false, true, read);
            } else {
                semantic.remember_attribute(key, found, unknown, free && frame == FrameId::ROOT, read);
            }
        }
        value
    }

    /// Something read again while it is still being decided inside a
    /// question (an attribute, a file's names): a cycle, so the question's
    /// unknown answers computed meanwhile are not kept.
    pub(crate) fn note_cycle(&self) {
        if let Some(question) = self.question() { question.semantic.values().note_cycle_read() }
    }

    fn semantic_query<R>(&'a self, file: u32, node: u32, uncertainty: Uncertainty, run: impl FnOnce(&Semantic<'_>, Leaf) -> Known<R>) -> Known<R> {
        let target = Target::Node(NodeRef { file, node });
        if let Some(question) = self.question() {
            let Leaf { target, frame } = self.asked_at(question, file, node);
            let ask = || match question.semantic.leaf(Leaf { target, frame }) {
                Known::Yes(at) => run(question.semantic, at),
                Known::Unknown => Known::Unknown,
            };
            let answer = match uncertainty {
                Uncertainty::Strict => ask(),
                Uncertainty::Explicit => self.evaluating(
                    Some(ActiveQuestion { semantic: question.semantic, at: Leaf { target, frame } }),
                    uncertainty, ask,
                ),
            };
            return match answer {
                Known::Yes(answer) => Known::Yes(answer),
                Known::Unknown => { self.mark_unknown(); Known::Unknown }
            };
        }
        let files = Files(self);
        let at = Leaf { target, frame: FrameId::ROOT };
        let _root = self.ctx.profile.and(World::tree(&files, file))
            .map(|tree| crate::engine::Profile::root_scope(tree.node(node).matcher as usize));
        let answer = self.semantic.run(&files, &self.ctx.names, |semantic| {
            let Known::Yes(at) = semantic.leaf(at) else { return Known::Unknown };
            #[cfg(feature = "work")]
            crate::work::fact_steps_open();
            let answer = match semantic.question.budget.nest() {
                Some(_nested) => self.evaluating(Some(ActiveQuestion { semantic, at }), uncertainty, || run(semantic, at)),
                None => Known::Unknown,
            };
            let budget = &semantic.question.budget;
            #[cfg(feature = "work")]
            {
                crate::work::fact_steps_close();
                crate::work::fact_steps("root", budget.root_spent(), || semantic.values().census_leaf(at).2);
            }
            if let (Some(profile), Some(tree)) = (self.ctx.profile, World::tree(&files, file)) {
                let used = u64::from(crate::names::question::Budget::per_question() - budget.remaining());
                profile.record_root(tree.node(node).matcher as usize, used, budget.limited());
                if let Some(path) = World::path(&files, file) { profile.note_root_outcome(path, node, budget.limited()); }
                if budget.limited() {
                    let syntax = tree.node(node);
                    let text = World::text(&files, file).and_then(|text| text.get(syntax.start as usize..syntax.end as usize));
                    let name = World::path(&files, file).and_then(|path| path.file_name()).map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                    profile.record_cut_root(&name, text.unwrap_or(""));
                }
            }
            answer
        });
        if matches!(answer, Known::Unknown) { self.mark_unknown(); }
        answer
    }

    pub fn query(&'a self, file: u32, node: u32, subject: &crate::names::Value, quantifier: Quantifier, mask: u64) -> bool {
        // could/always quantify over alternatives and answer Unknown themselves
        // unless a known alternative decides, so their known answers stand.
        let query = crate::semantic::queries::query(quantifier);
        let run = || self.semantic_query(file, node, Uncertainty::Explicit, |semantic, at| (query.call)(semantic, at, subject, mask));
        let root = self.question().is_none();
        let started = std::time::Instant::now();
        let answer = match self.ctx.profile {
            Some(profile) => profile.time_semantic_query(query.name, run),
            None => run(),
        };
        // Slots 4/5: known answers (count, ns); 6/7: unknown answers.
        if root { self.census(4, query.name, file, node, answer == Known::Unknown, started) }
        matches!(answer, Known::Yes(true))
    }

    /// [`crate::levers::Lever::Census`]: counts a root question's outcome
    /// and time from `slot`, and prints a root that ended unknown.
    fn census(&'a self, slot: usize, name: &str, file: u32, node: u32, unknown: bool, started: std::time::Instant) {
        if !crate::levers::on(crate::levers::Lever::Census) { return }
        let slot = if unknown { slot + 2 } else { slot };
        let elapsed = started.elapsed().as_nanos() as u64;
        crate::levers::count(slot);
        crate::levers::add(slot + 1, elapsed);
        if !unknown { return }
        let files = Files(self);
        let text = World::tree(&files, file).zip(World::text(&files, file))
            .and_then(|(tree, text)| { let n = tree.node(node); text.get(n.start as usize..n.end as usize) })
            .unwrap_or("").chars().take(90).collect::<String>().replace(['\n', '\r'], " ");
        let path = World::path(&files, file).and_then(|path| path.file_name()).map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        eprintln!("UNK\t{name}\t{}\t{path}\t{text}", elapsed / 1000);
    }

    pub fn query_function(&'a self, file: u32, node: u32, id: QueryId, args: &[Value<'static>]) -> Value<'static> {
        let query = crate::semantic::queries::query_function(id);
        let run = || self.semantic_query(file, node, query.uncertainty(), |semantic, at| (query.call)(semantic, at, args));
        let root = self.question().is_none();
        let started = std::time::Instant::now();
        let answer = match self.ctx.profile {
            Some(profile) => profile.time_semantic_query(query.name, run),
            None => run(),
        };
        // Slots 8/9: known answers (count, ns); 10/11: unknown answers.
        if root { self.census(8, query.name, file, node, matches!(answer, Known::Unknown), started) }
        answer.known().unwrap_or(Value::Null)
    }

    pub fn query_handle(&'a self, file: u32, handle: crate::names::question::Handle, id: HandleId, args: &[Value<'static>]) -> Value<'static> {
        let query = crate::semantic::queries::handle_function(id).expect("registered handle function id");
        let run = || self.semantic_query(file, 0, Uncertainty::Explicit, |semantic, _| match semantic.question.handle_value(handle) {
            Some(value) => (query.call)(semantic, value, args),
            None => Known::Unknown,
        });
        let answer = match self.ctx.profile {
            Some(profile) => profile.time_semantic_query(query.name, run),
            None => run(),
        };
        answer.known().unwrap_or(Value::Null)
    }

    fn here(&'a self, at: Leaf) -> Option<Ctx<'a>> {
        self.note_entered(at, self.quiet_entering.get());
        match at.target {
            Target::Node(node) => self.on(node.file, node.node),
            Target::Scope(scope) => {
                let node = World::names(&Files(self), scope.file)?.scopes.get(scope.scope as usize)?.node;
                self.on(scope.file, node)
            }
            _ => None,
        }
    }

    fn key<'s>(&'a self, file: u32, text: &'s str) -> Cow<'s, str> {
        match self.on(file, 0).and_then(|ctx| ctx.native) {
            Some(native) => native.name_key(text),
            None => Cow::Borrowed(text),
        }
    }
}

struct ActiveQuestion<'s, 'a> {
    semantic: &'s Semantic<'a>,
    at: Leaf,
}

struct ActiveEvaluation<'s, 'a> {
    question: Option<ActiveQuestion<'s, 'a>>,
    unknown: Cell<bool>,
}

struct Restore<'c> {
    slot: &'c Cell<*const ()>,
    before: *const (),
}

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        self.slot.set(self.before);
    }
}

/// The runtime's view of this lint: type questions, attribute caching and
/// name resolution.
impl<'a> crate::expr::TypeWorld<'a> for LintWorld<'a> {
    fn query(&'a self, file: u32, node: u32, subject: &crate::names::Value, quantifier: Quantifier, mask: u64) -> bool {
        LintWorld::query(self, file, node, subject, quantifier, mask)
    }

    fn query_function(&'a self, file: u32, node: u32, query: QueryId, args: &[Value<'static>]) -> Value<'static> {
        LintWorld::query_function(self, file, node, query, args)
    }

    fn query_handle(&'a self, file: u32, handle: crate::names::question::Handle, query: HandleId, args: &[Value<'static>]) -> Value<'static> {
        LintWorld::query_handle(self, file, handle, query, args)
    }

    fn query_spec(&self, query: QueryId) -> Option<&'static QuerySpec> {
        crate::semantic::queries::spec(query)
    }

    fn name_cache(&'a self, file: u32) -> Option<&'a std::sync::OnceLock<super::reads::Cached<Arc<Resolved>>>> {
        LintWorld::name_cache(self, file)
    }

    fn cache_attribute(&'a self, memo: &crate::vm::FileVm) -> bool {
        LintWorld::cache_attribute(self, memo)
    }

    fn note_cycle(&'a self) {
        LintWorld::note_cycle(self)
    }

    fn semantic_attribute(&'a self, file: u32, node: u32, attr: u16, compute: &mut dyn FnMut() -> Option<crate::vm::V>) -> Option<crate::vm::V> {
        LintWorld::semantic_attribute(self, file, node, attr, compute)
    }

    fn mark_unknown(&'a self) {
        LintWorld::mark_unknown(self)
    }

    fn complete_value(&'a self, run: &mut dyn FnMut() -> Option<crate::vm::V>) -> Known<Option<crate::vm::V>> {
        self.complete_attribute(run)
    }

    fn complete_unit(&'a self, run: &mut dyn FnMut()) -> bool {
        matches!(self.complete_attribute(run), Known::Yes(()))
    }

    fn complete_shared_unit(&'a self, run: &mut dyn FnMut()) -> bool {
        let mut complete = None;
        let at = Leaf { target: Target::Traits(0), frame: FrameId::ROOT };
        self.in_neutral(at, |_| complete = Some(self.complete_unit(&mut *run)));
        complete.unwrap_or_else(|| self.complete_unit(run))
    }
}

/// [`World`] over a lint's files, borrowed for the whole lint (conditions
/// rebuild contexts that point back at it).
#[derive(Clone, Copy)]
pub struct Files<'a>(pub &'a LintWorld<'a>);

struct NamedModule {
    scope: ScopeRef,
    name: String,
    source: Option<String>,
    classes: u64,
}

/// A program's catalog as one world asks it ([`Files::catalog`]).
#[derive(Clone)]
struct CatalogAnswer {
    catalog: Arc<super::program::Catalog>,
    reads: Arc<super::program::CatalogReads>,
    /// Everything it read, for a question no narrower read answers.
    whole: Arc<super::reads::Reads>,
}

impl<'a> Files<'a> {
    fn file_leaf(self, file: u32) -> Option<Leaf> {
        let tree = World::tree(&self, file)?;
        // If names are already resolved, take the first scope's node directly.
        if let Some(shared) = self.0.name_cache(file).and_then(std::sync::OnceLock::get) {
            if let Some(scope) = shared.as_ref().scopes.first() {
                return Some(Leaf { target: Target::Node(NodeRef { file, node: scope.node }), frame: FrameId::ROOT });
            }
        }
        // Find the first node opening a scope without resolving every
        // identifier in the file (matches `Names::resolve`'s `tree.order` walk).
        let kinds = &self.0.ctx.names.kinds;
        let first_scope = tree.order.iter().copied().find(|&id| {
            let Some(kind) = kinds.get(tree.node(id).matcher as usize) else { return false };
            kind.scopes.iter().any(|s| match s.when {
                None => true,
                Some(cond) => self.0.ctx.names.conditions.get(cond as usize)
                    .and_then(|c| c.lowered.get())
                    .and_then(|e| {
                        let ctx = self.0.on(file, id)?;
                        let held = Session::new(&ctx, id, &[]).holds_on(id, e);
                        held
                    }) == Some(true),
            })
        });
        let node = first_scope
            .or_else(|| tree.order.iter().copied().find(|&node| {
                kinds.get(tree.node(node).matcher as usize)
                    .is_some_and(|kind| kind.modules.items.iter().any(|item| matches!(item.action, Action::Uses(_))))
            })).unwrap_or(tree.root);
        Some(Leaf { target: Target::Node(NodeRef { file, node }), frame: FrameId::ROOT })
    }

    fn selected(self, at: Leaf, semantic: &Semantic<'_>) -> Known<Option<&'a Settings>> {
        let Some(ctx) = self.0.here(at) else { return Known::Unknown };
        let mut node = Some(ctx.node);
        while let Some(id) = node {
            if !semantic.question.budget.step() { return Known::Unknown; }
            let leaf = Leaf { target: Target::Node(NodeRef { file: ctx.file_id, node: id }), ..at };
            if let Some(kind) = ctx.names.kinds.get(ctx.tree.node(id).matcher as usize) {
                for item in &kind.modules.items {
                    let Action::Uses(name) = &item.action else { continue };
                    match item.when.map_or(Known::Yes(true), |when| self.condition(leaf, when, semantic)) {
                        Known::Yes(false) => continue,
                        Known::Unknown => return Known::Unknown,
                        Known::Yes(true) => {}
                    }
                    let Some(profile) = ctx.names.module_resolutions.iter().find(|profile| profile.name == *name) else { return Known::Unknown };
                    let mut settings = &profile.settings;
                    if !profile.modes.is_empty() {
                        let Known::Yes(base) = (Resolver { host: &self, settings }).context_with(ctx.file_id, false, semantic.question) else { return Known::Unknown };
                        let ctx = Ctx { node: id, ..ctx };
                        let session = Session::new(&ctx, id, &[]);
                        let mut full: Option<Value<'static>> = None;
                        for mode in &profile.modes {
                            if !semantic.question.budget.step() { return Known::Unknown; }
                            let Some(expression) = ctx.names.operands.get(mode.when as usize).and_then(|operand| operand.lowered.get()) else { return Known::Unknown };
                            let answer = if let Some(context) = &full {
                                self.0.asking(semantic, leaf, || session.holds_with(expression, context).map_or(Known::Unknown, Known::Yes))
                            } else {
                                match self.0.asking(semantic, leaf, || match session.holds_with_watch(expression, &base, "package") {
                                    Ok(Some(held)) => Known::Yes(Ok(held)),
                                    Ok(None) => Known::Unknown,
                                    Err(()) => Known::Yes(Err(())),
                                }) {
                                    Known::Yes(Ok(held)) => Known::Yes(held),
                                    Known::Yes(Err(())) => {
                                        let Known::Yes(loaded) = (Resolver { host: &self, settings }).context_with(ctx.file_id, true, semantic.question) else { return Known::Unknown };
                                        let context = full.insert(loaded);
                                        self.0.asking(semantic, leaf, || session.holds_with(expression, context).map_or(Known::Unknown, Known::Yes))
                                    }
                                    Known::Unknown => Known::Unknown,
                                }
                            };
                            match answer {
                                Known::Yes(true) => { settings = &mode.settings; break; }
                                Known::Yes(false) => {}
                                Known::Unknown => return Known::Unknown,
                            }
                        }
                    }
                    return Known::Yes(Some(settings));
                }
            }
            node = ctx.tree.parent(id);
        }
        Known::Yes(None)
    }

    /// The resolution context of the program around `at`: its config
    /// options and directory, without reading package metadata (callers read
    /// only `config` or `directory`).
    fn resolution_context(self, at: Leaf, semantic: &Semantic<'_>) -> Known<Value<'static>> {
        self.note_program_read();
        let Some(ctx) = self.0.here(at) else { return Known::Unknown };
        let Known::Yes(Some(settings)) = self.program_selected() else { return Known::Unknown };
        let key = (ctx.file_id, settings as *const Settings);
        if let Some(found) = self.0.program().contexts.borrow().get(&key) {
            super::reads::note_group(&found.reads);
            return Known::Yes(found.value.clone());
        }
        // A fact about the program, on an allowance of its own: "is strict
        // on" must not read as off because the asking question is nearly spent.
        let answer = super::reads::Cached::compute(|| semantic.question.budget.sized(Budget::DEFAULT, || self.0.asking(semantic, at, || Resolver { host: &self, settings }.context_with(ctx.file_id, false, semantic.question)))
            .unwrap_or(Known::Unknown));
        super::reads::note_group(&answer.reads);
        if let Known::Yes(value) = &answer.value {
            self.0.program().contexts.borrow_mut().insert(key, super::reads::Cached { value: value.clone(), reads: answer.reads.clone() });
        }
        answer.value
    }

    fn program_selected(self) -> Known<Option<&'a Settings>> {
        {
            let mut selected = self.0.program().selected.borrow_mut();
            match &*selected {
                Selection::Ready(cached) => return Known::Yes(cached.get()),
                Selection::Busy => {
                    self.0.note_cycle();
                    return Known::Unknown;
                }
                Selection::Vacant => *selected = Selection::Busy,
            }
        }
        let cached = super::reads::Cached::compute(|| {
            let question = QueryContext::once();
            let semantic = Semantic::new(&self, &self.0.ctx.names, &question);
            let selected = (|| {
                let Known::Yes(program) = Host::program(&self) else { return Known::Unknown };
                let Some(at) = self.file_leaf(program) else { return Known::Unknown };
                self.selected(at, &semantic)
            })();
            if question.budget.limited() {
                if let Some(profile) = self.0.ctx.profile {
                    super::Profile::add(&profile.semantic_budget_limits, 1);
                }
            }
            selected
        });
        let answer = cached.get();
        let next = match &answer {
            Known::Yes(selected) => Selection::Ready(super::reads::Cached { value: *selected, reads: cached.reads }),
            Known::Unknown => Selection::Vacant,
        };
        self.0.program().selected.replace(next);
        answer
    }

    fn input_paths(self, selected: &Settings) -> Known<Inputs> {
        self.note_program_read();
        let key = selected as *const Settings;
        if let Some(cached) = self.0.program().inputs.borrow().get(&key) { return cached.get().map_or(Known::Unknown, Known::Yes) }
        let _timed = super::timing::enter(super::timing::Phase::Program);
        let reentries = super::program::reentries();
        let cached = super::reads::Cached::compute(|| {
            let Known::Yes(anchor) = (match (self.0.snapshot, self.0.path.parent()) {
                (Some(snapshot), Some(dir)) => snapshot.anchor(self.0.revision(), selected as *const Settings as usize, dir, || {
                    program_anchor(selected, &self, &QueryContext::once())
                }),
                _ => program_anchor(selected, &self, &QueryContext::once()),
            }) else { return Known::Unknown };
            let context = super::program::Context { anchor, settings: selected as *const Settings as usize };
            // By the settings' place, not address: answers keyed by it outlive the process ([`super::cache`]).
            let place = self.0.linter.names.settings_place(context.settings);
            let program = std::hash::BuildHasher::hash_one(&crate::fx_hash::FxBuild::default(), (&context.anchor, place));
            let load = || self.0.linter.programs.paths(context.clone(), self.0.revision(), |prev, reads| match prev {
                Some((prev_rev, prev_ov)) => self.0.linter.reads_hold_since(prev_rev, prev_ov, reads),
                None => self.0.linter.reads_hold(reads),
            }, || {
                let question = QueryContext::once();
                let answer = match program_inputs(selected, &self, &question) {
                    Known::Yes(paths) => Known::Yes(self.pulled_inputs(selected, paths, &question)),
                    unknown => unknown,
                };
                if question.budget.limited() {
                    if let Some(profile) = self.0.ctx.profile {
                        super::Profile::add(&profile.semantic_budget_limits, 1);
                    }
                }
                answer
            });
            // Every file of the program splits the same reads: once per run.
            let listed = || super::reads::track_listing(|| match self.0.snapshot {
                Some(snapshot) => snapshot.paths(self.0.revision(), context.clone(), load),
                None => load(),
            });
            let (paths, kept, listing) = match self.0.snapshot {
                Some(snapshot) => snapshot.listed_inputs((self.0.revision(), program), listed),
                None => listed(),
            };
            super::reads::note_group(&kept);
            paths.map(|paths| (paths, listing, program))
        });
        let answer = cached.get();
        // Kept unknown too (see `program::Inputs`), unless only because the
        // list was still being collected.
        if super::program::reentries() != reentries {
            self.0.note_cycle();
        } else {
            self.0.program().inputs.borrow_mut().insert(key, super::reads::Cached { value: answer.clone().known(), reads: cached.reads });
        }
        answer
    }

    /// `paths` and every file their text pulls in that may publish globals,
    /// transitively, in the order found (a type checker's program follows
    /// imports and references; a plain module stays reachable through its
    /// importers). Default libraries pull only libraries, which come as
    /// globals links. Recorded as a scan: an edit that keeps a file's pulls
    /// keeps the list.
    fn pulled_inputs(self, selected: &Settings, mut paths: Vec<PathBuf>, question: &QueryContext) -> Vec<PathBuf> {
        let Some(index) = self.0.linter.names.settings_index(selected).filter(|_| !selected.globals.pulls.is_empty()) else { return paths };
        let resolver = crate::names::modules::resolution::Resolver { host: &self, settings: selected };
        let mut seen: crate::fx_hash::FxHashSet<super::reads::DepPath> = paths.iter().map(|path| super::reads::dep_path(path)).collect();
        let (mut deps, mut found) = (Vec::new(), Vec::new());
        let roots = paths.len();
        let mut walk = paths.clone();
        if let Some(snapshot) = self.0.snapshot {
            let workers = super::nested_workers(self.0.linter.graph_jobs).min(walk.len());
            if workers > 1 && walk.len() >= 16 {
                let rev = self.0.revision();
                let settings_id = selected as *const Settings as usize;
                let next = std::sync::atomic::AtomicUsize::new(0);
                let family = crate::alloc::family();
                std::thread::scope(|s| {
                    for _ in 0..workers {
                        s.spawn(|| {
                            let _worker = super::worker_active();
                            let _pool = crate::alloc::own_pool_in(family);
                            while let Some(path) = walk.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                                if selected.origin(path) == crate::names::modules::resolution::Origin::Library { continue }
                                let _ = snapshot.pulled(rev, settings_id, path, || {
                                    let (text, hash) = snapshot.text_peek(rev, path);
                                    let text = text.as_deref().unwrap_or_default();
                                    let ambient = selected.globals.may_declare_ambient(text);
                                    if hash != super::reads::MISSING {
                                        snapshot.note_ambient(rev, settings_id, path, hash, ambient);
                                    }
                                    super::program::Pulled { hash, specifiers: selected.globals.pulled(text), joins: selected.globals.joins(text), ambient }
                                });
                            }
                        });
                    }
                });
            } else if self.0.linter.graph_jobs > 1 {
                walk.iter().for_each(|path| snapshot.warm(path));
            }
        }
        let mut resolved: crate::fx_hash::FxHashMap<PathBuf, FolderResolutions> = crate::fx_hash::FxHashMap::default();
        let mut program_resolved = FolderResolutions::default();
        let mut parent_of: Vec<Option<(usize, String)>> = vec![None; walk.len()];
        let mut pulled_meta: Vec<(usize, super::reads::DepPath, Arc<super::program::Pulled>, Option<bool>)> = Vec::with_capacity(walk.len());
        let config_for_paths = self.0.snapshot.and_then(|_| {
            let cfg = resolver.configuration_for(question).ok()?;
            let key = cfg.resolution_key(selected);
            let preserves_links = resolver.preserves_links_for(question).ok()?;
            Some((cfg, key, preserves_links))
        });
        let searches_packages = resolver.searches_packages();
        let mut config_misses: crate::fx_hash::FxHashSet<Box<str>> = crate::fx_hash::FxHashSet::default();
        let mut dir_pkg_dirs: crate::fx_hash::FxHashMap<PathBuf, (Vec<PathBuf>, u64)> = crate::fx_hash::FxHashMap::default();
        let mut pkg_resolved: crate::fx_hash::FxHashMap<u64, crate::fx_hash::FxHashMap<Box<str>, Option<PathBuf>>> = crate::fx_hash::FxHashMap::default();
        let mut scanned_up_to = walk.len();
        let mut at = 0;
        while let Some(path) = walk.get(at).cloned() {
            // Pre-scan each newly discovered BFS wave in parallel so the first
            // program reads & extracts specifiers across all cores instead of one.
            if at == scanned_up_to && walk.len() > scanned_up_to {
                if let Some(snapshot) = self.0.snapshot {
                    let wave = &walk[scanned_up_to..];
                    let workers = super::nested_workers(self.0.linter.graph_jobs).min(wave.len());
                    if workers > 1 && wave.len() >= 16 {
                        let rev = self.0.revision();
                        let settings_id = selected as *const Settings as usize;
                        let next = std::sync::atomic::AtomicUsize::new(0);
                        let family = crate::alloc::family();
                        std::thread::scope(|s| {
                            for _ in 0..workers {
                                s.spawn(|| {
                                    let _worker = super::worker_active();
                                    let _pool = crate::alloc::own_pool_in(family);
                                    while let Some(path) = wave.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                                        if selected.origin(path) == crate::names::modules::resolution::Origin::Library { continue }
                                        if snapshot.has_pulled(rev, settings_id, path) { continue }
                                        let _ = snapshot.pulled(rev, settings_id, path, || {
                                            let (text, hash) = snapshot.text_peek(rev, path);
                                            let text = text.as_deref().unwrap_or_default();
                                            let ambient = selected.globals.may_declare_ambient(text);
                                            if hash != super::reads::MISSING {
                                                snapshot.note_ambient(rev, settings_id, path, hash, ambient);
                                            }
                                            super::program::Pulled { hash, specifiers: selected.globals.pulled(text), joins: selected.globals.joins(text), ambient }
                                        });
                                    }
                                });
                            }
                        });
                    }
                }
                scanned_up_to = walk.len();
            }
            let cur = at;
            at += 1;
            if selected.origin(&path) == crate::names::modules::resolution::Origin::Library { continue }
            // The file as every program reads it (not the linted text: the
            // list is shared), summarised once per run.
            let compute = || {
                let (text, hash) = match self.0.snapshot {
                    Some(snapshot) => snapshot.text_peek(self.0.revision(), &path),
                    None => super::reads::read_unrecorded(&path),
                };
                let text = text.as_deref().unwrap_or_default();
                let ambient = selected.globals.may_declare_ambient(text);
                if let Some(snapshot) = self.0.snapshot.filter(|_| hash != super::reads::MISSING) {
                    snapshot.note_ambient(self.0.revision(), selected as *const Settings as usize, &path, hash, ambient);
                }
                super::program::Pulled { hash, specifiers: selected.globals.pulled(text), joins: selected.globals.joins(text), ambient }
            };
            let summary = match self.0.snapshot {
                Some(snapshot) => snapshot.pulled(self.0.revision(), selected as *const Settings as usize, &path, compute),
                None => Arc::new(compute()),
            };
            let (hash, joins) = (summary.hash, summary.joins);
            let pulled_in = cur >= roots;
            if pulled_in && joins { paths.push(path.clone()) }
            let file = super::reads::dep_path(&path);
            deps.push(super::reads::Dep::Text(file.clone(), hash));
            if let Some(dir) = path.parent() {
                for specifier in &summary.specifiers {
                    let target = if program_resolved.contains(specifier) {
                        program_resolved.resolve(specifier, question, || resolver.file_of(dir, specifier, question))
                    } else if let Some(from_dir) = resolved.get_mut(dir).filter(|from_dir| from_dir.contains(specifier)) {
                        from_dir.resolve(specifier, question, || resolver.file_of(dir, specifier, question))
                    } else if selected.resolves_from_directory(specifier) {
                        let before = question.budget.remaining();
                        let found = match self.0.snapshot {
                            Some(snapshot) => snapshot.pulled_relative(self.0.revision(), selected as *const Settings as usize, dir, specifier, || resolver.file_of(dir, specifier, question)),
                            None => resolver.file_of(dir, specifier, question),
                        };
                        let steps = before.saturating_sub(question.budget.remaining());
                        match found {
                            Ok(target) => {
                                resolved.entry(dir.to_path_buf()).or_default().insert_measured(specifier, target.clone(), steps);
                                target
                            }
                            Err(()) => None,
                        }
                    } else if selected.is_config_bare(specifier)
                        && self.0.snapshot.is_some()
                        && config_for_paths.is_some()
                    {
                        let snapshot = self.0.snapshot.expect("checked snapshot");
                        let (cfg, config_key, preserves_links) = config_for_paths.as_ref().expect("checked config");
                        let before = question.budget.remaining();
                        let rev = self.0.revision();
                        let settings_id = selected as *const Settings as usize;
                        let config_res = if config_misses.contains(specifier.as_str()) {
                            Ok(None)
                        } else {
                            let res = snapshot.config_resolve(rev, settings_id, *config_key, specifier, || {
                                resolver.config_file_of(cfg, specifier, question)
                            });
                            if matches!(res, Ok(None)) {
                                config_misses.insert(specifier.as_str().into());
                            }
                            res
                        };
                        match config_res {
                            Ok(Some(target)) => {
                                let steps = before.saturating_sub(question.budget.remaining());
                                program_resolved.insert_measured(specifier, Some(target.clone()), steps);
                                Some(target)
                            }
                            Ok(None) if !searches_packages => {
                                let steps = before.saturating_sub(question.budget.remaining());
                                program_resolved.insert_measured(specifier, None, steps);
                                None
                            }
                            Ok(None) => {
                                let (pkg_dirs, pkg_hash) = match dir_pkg_dirs.get(dir) {
                                    Some(entry) => entry,
                                    None => {
                                        if let Ok(dirs) = resolver.package_dirs(dir, question) {
                                            let hash = std::hash::BuildHasher::hash_one(&crate::fx_hash::FxBuild::default(), &dirs);
                                            dir_pkg_dirs.entry(dir.to_path_buf()).or_insert((dirs, hash))
                                        } else {
                                            continue;
                                        }
                                    }
                                };
                                let pkg_hash = *pkg_hash;
                                let target = if let Some(cached) = pkg_resolved.get(&pkg_hash).and_then(|m| m.get(specifier.as_str())) {
                                    cached.clone()
                                } else {
                                    match snapshot.pulled_package(rev, settings_id, *preserves_links, pkg_hash, specifier, || {
                                        resolver.package_probe_in(pkg_dirs, specifier, question)
                                    }) {
                                        Ok(probe) => {
                                            let target = match probe {
                                                crate::names::modules::resolution::Probe::Found(path) => Some(path),
                                                crate::names::modules::resolution::Probe::Missing
                                                | crate::names::modules::resolution::Probe::Blocked => None,
                                            };
                                            pkg_resolved.entry(pkg_hash).or_default().insert(specifier.as_str().into(), target.clone());
                                            target
                                        }
                                        Err(()) => None,
                                    }
                                };
                                let steps = before.saturating_sub(question.budget.remaining());
                                resolved.entry(dir.to_path_buf()).or_default().insert_measured(specifier, target.clone(), steps);
                                target
                            }
                            Err(()) => None,
                        }
                    } else {
                        let before = question.budget.remaining();
                        match resolver.file_of_tracked(dir, specifier, question) {
                            Ok((target, true)) => {
                                let steps = before.saturating_sub(question.budget.remaining());
                                program_resolved.insert_measured(specifier, target.clone(), steps);
                                target
                            }
                            Ok((target, false)) => {
                                let steps = before.saturating_sub(question.budget.remaining());
                                resolved.entry(dir.to_path_buf()).or_default().insert_measured(specifier, target.clone(), steps);
                                target
                            }
                            Err(()) => None,
                        }
                    };
                    let Some(target) = target else { continue };
                    // Only files a program reads as its own kind (not a module's
                    // JSON or script it imports).
                    let readable = selected.extensions.iter().any(|extension| target.to_string_lossy().ends_with(&**extension));
                    if readable && seen.insert(super::reads::dep_path(&target)) {
                        if self.0.linter.graph_jobs > 1 {
                            if let Some(snapshot) = self.0.snapshot { snapshot.warm(&target) }
                        }
                        walk.push(target);
                        parent_of.push(Some((cur, specifier.clone())));
                    }
                }
            }
            pulled_meta.push((cur, file, summary, pulled_in.then_some(joins)));
        }
        // Order pulled-in global files canonically so BFS discovery order
        // never changes `paths` when an edit adds an import to an already
        // walked file.
        paths[roots..].sort();
        // Only files on a chain leading to a non-root that actually joined the
        // program can remove a program input if their contributing specifiers
        // disappear or they vanish.
        let mut contributes = vec![false; walk.len()];
        let mut required_edges: Vec<Vec<String>> = vec![Vec::new(); walk.len()];
        for &(walk_idx, _, _, joins) in &pulled_meta {
            if joins == Some(true) {
                let mut cur = walk_idx;
                while !contributes[cur] {
                    contributes[cur] = true;
                    let Some((parent, ref spec)) = parent_of[cur] else { break };
                    required_edges[parent].push(spec.clone());
                    cur = parent;
                }
            }
        }
        let mut required: Vec<(super::reads::DepPath, Box<[Box<str>]>)> = Vec::new();
        for (walk_idx, file, summary, joins) in pulled_meta {
            let req = std::mem::take(&mut required_edges[walk_idx]);
            if !req.is_empty() {
                required.push((file.clone(), req.into_iter().map(String::into_boxed_str).collect()));
            }
            found.push((file, super::pulls_hash(&summary.specifiers, joins, contributes[walk_idx])));
        }
        found.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        required.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        let anchor = super::reads::dep_path(self.0.path.parent().unwrap_or(self.0.path));
        super::reads::note_scan(&Arc::new(super::reads::Scan {
            files: Arc::new(super::reads::Reads { deps, ..Default::default() }),
            test: super::reads::ScanTest::Pulls { settings: index, anchor, found: found.into(), required: required.into() },
        }));
        paths
    }

    /// `path`'s text and hash, unrecorded: the linted text for the linted
    /// file. Scans record their reads as a [`super::reads::Scan`].
    fn source_text(self, path: &Path) -> (Option<Arc<str>>, u64) {
        if path == self.0.path { return (Some(self.0.ctx.source.into()), self.linted_hash()) }
        match self.0.snapshot {
            Some(snapshot) => snapshot.text(self.0.revision(), path),
            None => super::reads::read_unrecorded(path),
        }
    }

    /// The program's input paths whose text passes `keep` (all when the
    /// profile gives no hints), read but not parsed, and their text reads
    /// with the `listing` that chose them.
    fn candidate_inputs(self, paths: &[PathBuf], listing: &Arc<super::reads::Reads>, hinted: bool, keep: impl Fn(&str) -> bool) -> (Vec<PathBuf>, Arc<super::reads::Reads>) {
        let mut deps = Vec::with_capacity(paths.len());
        let candidates = paths.iter().filter(|path| {
            let (text, hash) = self.source_text(path);
            deps.push(super::reads::Dep::Text(super::reads::dep_path(path), hash));
            !hinted || text.is_none_or(|text| keep(&text))
        }).cloned().collect();
        (candidates, super::reads::Scan::files(deps, listing))
    }

    fn roots(self, selected: &Settings, name: &str) -> Known<Vec<ScopeRef>> {
        self.note_program_read();
        let hinted = !selected.globals.name_hints.is_empty();
        let key = (selected as *const Settings, if hinted { Box::from(name) } else { Box::from("") });
        if let Some(cached) = self.0.program().roots.borrow().get(&key) { return cached.get() }
        let _timed = super::timing::enter(super::timing::Phase::Program);
        let cached = super::reads::Cached::compute(|| {
            let question = QueryContext::once();
            let roots = (|| {
                let Known::Yes((paths, listing, _)) = self.timed("modules.roots.inputs", || self.input_paths(selected)) else { return Known::Unknown };
                enum Candidates { Surveyed(super::program::Survey, Arc<[u32]>), Listed(Vec<PathBuf>) }
                let (candidates, files): (Candidates, Arc<super::reads::Reads>) = match self.timed("modules.roots.candidates", || match (self.0.snapshot, hinted) {
                    (Some(snapshot), true) if self.shares(snapshot) => {
                        let Known::Yes((program, _)) = self.program_identity(selected) else { return Known::Unknown };
                        let settings = selected as *const Settings as usize;
                        // Hints don't depend on the name: each text is checked
                        // for them once per program, not once per name.
                        let survey = self.timed("modules.roots.survey", || snapshot.survey((settings, program), || {
                            let globals = &selected.globals;
                            let hints: Arc<[Box<str>]> = globals.name_hints.clone().into();
                            let (publishers, modules): (Arc<[Box<str>]>, Arc<[Box<str>]>) = (globals.pulled_publishers.clone().into(), globals.global_modules.clone().into());
                            let mut deps = Vec::with_capacity(paths.len());
                            let workers = super::nested_workers(self.0.linter.graph_jobs).min(paths.len());
                            let scanned: Vec<(Option<Arc<str>>, u64, super::program::Publishes)> = if workers > 1 && paths.len() >= 16 {
                                let rev = self.0.revision();
                                let linted_path = self.0.path;
                                let linted_source = self.0.ctx.source;
                                let linted_hash = self.linted_hash();
                                let hints_ref = &hints;
                                let publishers_ref = &publishers;
                                let modules_ref = &modules;
                                let chunk_size = paths.len().div_ceil(workers);
                                let family = crate::alloc::family();
                                std::thread::scope(|s| {
                                    let handles: Vec<_> = paths.chunks(chunk_size).map(|chunk| {
                                        s.spawn(move || {
                                            let _worker = super::worker_active();
                                            let _pool = crate::alloc::own_pool_in(family);
                                            chunk.iter().map(|path| {
                                                let (text, hash) = if path == linted_path {
                                                    (Some(Arc::from(linted_source)), linted_hash)
                                                } else {
                                                    snapshot.text(rev, path)
                                                };
                                                let published = super::program::publishes(text.as_deref(), hints_ref, publishers_ref, modules_ref);
                                                (text, hash, published)
                                            }).collect::<Vec<_>>()
                                        })
                                    }).collect();
                                    handles.into_iter().flat_map(|h| h.join().expect("survey worker")).collect()
                                })
                            } else {
                                paths.iter().map(|path| {
                                    let (text, hash) = self.source_text(path);
                                    let published = super::program::publishes(text.as_deref(), &hints, &publishers, &modules);
                                    (text, hash, published)
                                }).collect()
                            };
                            let sources = paths.iter().zip(scanned).map(|(path, (text, hash, published))| {
                                deps.push(super::reads::Dep::Text(super::reads::dep_path(path), hash));
                                (path.clone(), text, published)
                            }).collect();
                            super::program::Surveyed { sources, reads: super::reads::Scan::files(deps, &listing), hints, publishers, modules }
                        }));
                        let super::program::Surveyed { sources, reads: files, .. } = survey.get();
                        // Kept as survey positions: a run asks thousands of
                        // names, each with up to every input as a candidate.
                        let shared = snapshot.candidates((settings, program, Box::from(name)), || {
                            // Only texts holding every trigram of the name are
                            // searched for it, not every input per name.
                            let sketches = snapshot.words((settings, program), || super::program::sketch_texts(&sources)).get();
                            let mut holding = vec![false; sources.len()];
                            sketches.mark(name, &sources, &mut holding, &snapshot.text_holds);
                            sources.iter().zip(holding).enumerate()
                                .filter(|(_, ((_, _, published), holds))| published.name(*holds))
                                .map(|(at, _)| u32::try_from(at).expect("inputs fit u32")).collect()
                        });
                        Known::Yes((Candidates::Surveyed(sources, shared.get()), files))
                    }
                    _ => {
                        let (candidates, files) = self.candidate_inputs(&paths, &listing, hinted, |text| selected.globals.may_publish(text, name));
                        Known::Yes((Candidates::Listed(candidates), files))
                    }
                }) {
                    Known::Yes(found) => found,
                    Known::Unknown => return Known::Unknown,
                };
                // Each input was asked only whether it can declare the name
                // (`depends_on_file` records the ones that can).
                let hints = selected.globals.name_hints.clone().into_boxed_slice();
                super::reads::note_scan(&Arc::new(super::reads::Scan { files, test: super::reads::ScanTest::Global { name: name.into(), hints } }));
                self.timed("modules.roots.prefetch", || self.prefetch_inputs(selected, || match &candidates {
                    Candidates::Surveyed(sources, positions) => positions.iter().map(|&at| sources[at as usize].0.clone()).collect(),
                    Candidates::Listed(paths) => paths.clone(),
                }));
                let attached = self.timed("modules.roots.attach", || {
                    let mut roots = Vec::new();
                    let mut seen = crate::fx_hash::FxHashSet::default();
                    match &candidates {
                        Candidates::Surveyed(sources, positions) => {
                            // A survey position's file, once per world: thousands
                            // of names share these candidates.
                            let key = selected as *const Settings;
                            let mut files = self.0.program().survey_files.borrow_mut().remove(&key).unwrap_or_else(|| vec![0; sources.len()]);
                            for &at in positions.iter() {
                                if !question.budget.step() { return None }
                                let slot = &mut files[at as usize];
                                if *slot == 0 { *slot = self.0.file_quiet(&sources[at as usize].0)? + 1 }
                                if seen.insert(*slot - 1) { roots.push(ScopeRef { file: *slot - 1, scope: 0 }); }
                            }
                            self.0.program().survey_files.borrow_mut().insert(key, files);
                        }
                        Candidates::Listed(paths) => for path in paths {
                            if !question.budget.step() { return None }
                            let file = self.0.file_quiet(path)?;
                            if seen.insert(file) { roots.push(ScopeRef { file, scope: 0 }); }
                        },
                    }
                    Some((roots, seen))
                });
                let Some((mut roots, mut seen)) = attached else { return Known::Unknown };
                let Known::Yes(program) = Host::program(&self) else { return Known::Unknown };
                if seen.insert(program) { roots.push(ScopeRef { file: program, scope: 0 }); }
                Known::Yes(roots)
            })();
            if question.budget.limited() {
                if let Some(profile) = self.0.ctx.profile {
                    super::Profile::add(&profile.semantic_budget_limits, 1);
                }
            }
            roots
        });
        let roots = cached.get();
        self.0.program().roots.borrow_mut().insert(key, cached);
        roots
    }

    /// Loads the program's input units once per run on all threads. Lint
    /// threads otherwise wait on one builder parsing them in sequence; its
    /// sequential pass after this records the reads.
    fn prefetch_inputs(self, selected: &Settings, paths: impl FnOnce() -> Vec<PathBuf>) {
        // Alone, there is nothing to load ahead of.
        if self.0.linter.rule_jobs() <= 1 { return }
        let (Some(snapshot), Known::Yes(_)) = (self.0.snapshot, self.program_identity(selected)) else { return };
        let paths = paths();
        let mut hasher = crate::fx_hash::FxHasher::default();
        std::hash::Hash::hash(&paths, &mut hasher);
        let linter = self.0.linter;
        snapshot.prefetch(std::hash::Hasher::finish(&hasher), || linter.prefetch_units(&paths, snapshot, |units| units.for_each(drop)));
    }

    fn timed<T>(self, query: &'static str, run: impl FnOnce() -> T) -> T {
        use crate::alloc::heap;
        let owner = if query.starts_with("modules.roots") { Some(heap::ROOTS) }
            else if query.ends_with(".catalog") { Some(heap::CATALOG) }
            else if query.starts_with("modules.resolve.shared") { Some(heap::SHARED) }
            else { None };
        let _owner = owner.map(heap::Owner::enter);
        match self.0.ctx.profile {
            Some(profile) => profile.time_semantic_query(query, run),
            None => run(),
        }
    }

    /// Every scope merged into module scope `scope` ([`World::module_scopes`]).
    fn merged_scopes(self, scope: ScopeRef, semantic: &Semantic<'_>) -> Known<Vec<ScopeRef>> {
        let Some(names) = World::names(&self, scope.file) else { return Known::Unknown };
        let Some(info) = names.scopes.get(scope.scope as usize) else { return Known::Unknown };
        let selected = match self.program_selected() {
            Known::Yes(Some(selected)) => selected,
            Known::Yes(None) => return Known::Yes(vec![scope]),
            Known::Unknown => return Known::Unknown,
        };
        let classes = selected.ambient_scopes;
        if scope.scope != 0 && info.classes & classes == 0 { return Known::Yes(vec![scope]); }
        let Known::Yes(answer) = self.timed("modules.scopes.catalog", || self.catalog(selected, classes, semantic)) else { return Known::Unknown };
        let catalog = &answer.catalog;
        let Known::Yes(own) = self.timed("modules.scopes.named", || self.named_scope(scope, classes, semantic)) else { return Known::Unknown };
        let name = own.iter().find(|module| module.source.is_none()).map(|module| module.name.as_str());
        let hints = || selected.globals.ambient_hints.clone().into_boxed_slice();
        let mut merged = vec![scope];
        if let Some(name) = name {
            // Only the declarations of this name, and which files have them.
            let test = super::reads::ScanTest::Declares { name: name.into(), classes, hints: hints() };
            self.note_catalog_question(&answer, test, catalog.candidates(Some(name), classes).map(|declaration| &declaration.path));
        } else if scope.file != 0 {
            if !catalog.has_augmentations(classes) {
                if let (Some(layout), Some(settings), Some(anchor)) = (self.shared_layout(scope.file), self.0.linter.names.settings_index(selected), self.program_dir()) {
                    let test = super::reads::ScanTest::Augments { settings, anchor, target: layout.path, classes, hints: hints() };
                    self.note_catalog_question(&answer, test, std::iter::empty());
                    return Known::Yes(merged);
                }
            }
            if let Known::Yes(Some(index)) = self.timed("modules.scopes.augmentations", || self.augmentations(selected, classes, catalog, semantic)) {
                let layout = self.shared_layout(scope.file);
                let found = layout.as_ref().and_then(|layout| index.get(&(layout.clone(), scope.scope)).cloned()).unwrap_or_default();
                let candidates: Option<Vec<ScopeRef>> = found.iter()
                    .map(|(layout, scope)| self.laid_out(layout).map(|file| ScopeRef { file, scope: *scope }))
                    .collect();
                let asked = (layout, self.0.linter.names.settings_index(selected), self.program_dir());
                if let (Some(candidates), (Some(layout), Some(settings), Some(anchor))) = (candidates, asked) {
                    // Only the augmentations of this module, and which files have them.
                    let test = super::reads::ScanTest::Augments { settings, anchor, target: layout.path, classes, hints: hints() };
                    self.note_catalog_question(&answer, test, found.iter().map(|(layout, _)| &layout.path));
                    for candidate in candidates {
                        if !merged.contains(&candidate) { merged.push(candidate); }
                    }
                    return Known::Yes(merged);
                }
            }
        }
        // Augmentations resolved here: any declaration may be one.
        if name.is_none() { super::reads::note_group(&answer.whole) }
        for declaration in catalog.candidates(name, classes) {
            let Known::Yes(candidate) = self.declaration_scope(declaration) else { return Known::Unknown };
            let same = match name {
                Some(_) => true,
                None => {
                    let at = Leaf { target: Target::Node(NodeRef { file: candidate.file, node: declaration.node }), frame: FrameId::ROOT };
                    match World::module(&self, at, declaration.source.as_deref().expect("source declaration"), semantic) {
                        Known::Yes(target) => target == Some(scope),
                        Known::Unknown => return Known::Unknown,
                    }
                }
            };
            if same && !merged.contains(&candidate) { merged.push(candidate); }
        }
        Known::Yes(merged)
    }

    /// The program's augmentation index (module scope -> augmenting scopes,
    /// by path), resolved once per run; `None` when it cannot be shared
    /// (an augmentation in or of the linted file, or no run).
    fn augmentations(self, selected: &Settings, classes: u64, catalog: &super::program::Catalog, semantic: &Semantic<'_>)
        -> Known<Option<Arc<super::program::Augmentations>>> {
        self.note_program_read();
        let key = (selected as *const Settings, classes);
        if let Some(known) = self.0.program().augmentations.borrow().get(&key) {
            return Known::Yes(known.as_ref().map(super::reads::Cached::get));
        }
        let Some(snapshot) = self.0.snapshot else { return Known::Yes(None) };
        let question = super::program::StableQuestion::Augmentations { classes };
        let (true, Some(run_key)) = (self.shares(snapshot), self.module_key(question)) else { return Known::Yes(None) };
        let shared = match snapshot.augmentations(self.0.revision(), &run_key) {
            Some(shared) => Some(shared),
            None => {
                let built = super::reads::Cached::compute(|| {
                    super::reads::note(self.0.linted_modules_read());
                    self.build_augmentations(classes, catalog, semantic)
                });
                match built.value {
                    Known::Unknown => return Known::Unknown,
                    Known::Yes(None) => None,
                    Known::Yes(Some(index)) => {
                        let shared = super::reads::Cached { value: Arc::new(index), reads: built.reads };
                        snapshot.keep_augmentations(self.0.revision(), run_key, shared.clone());
                        Some(shared)
                    }
                }
            }
        };
        self.0.program().augmentations.borrow_mut().insert(key, shared.clone());
        Known::Yes(shared.as_ref().map(super::reads::Cached::get))
    }

    /// Resolves every augmentation once; `None` when one is in or of the
    /// linted file (its scope ids are the lint tree's, not the run unit's).
    fn build_augmentations(self, classes: u64, catalog: &super::program::Catalog, semantic: &Semantic<'_>)
        -> Known<Option<super::program::Augmentations>> {
        let mut index = super::program::Augmentations::default();
        for declaration in catalog.candidates(None, classes) {
            let Known::Yes(candidate) = self.declaration_scope(declaration) else { return Known::Unknown };
            let at = Leaf { target: Target::Node(NodeRef { file: candidate.file, node: declaration.node }), frame: FrameId::ROOT };
            let target = match World::module(&self, at, declaration.source.as_deref().expect("source declaration"), semantic) {
                Known::Yes(Some(target)) => target,
                Known::Yes(None) => continue,
                Known::Unknown => return Known::Unknown,
            };
            let (Some(target_path), Some(candidate_path)) = (self.shared_layout(target.file), self.shared_layout(candidate.file)) else {
                return Known::Yes(None);
            };
            index.entry((target_path, target.scope)).or_default().push((candidate_path, candidate.scope));
        }
        Known::Yes(Some(index))
    }

    /// Whether this world may use and add run-shared answers: its linted
    /// text is what the run reads for its path.
    fn shares(self, snapshot: &super::program::Snapshot) -> bool {
        let linted = self.linted_hash();
        *self.0.program().shares.get_or_init(|| snapshot.text(self.0.revision(), self.0.path).1 == linted)
    }

    fn linted_hash(self) -> u64 {
        self.0.linted_hash()
    }

    /// Whether `path` is a file, recorded; probed once per run.
    fn probe_file(self, path: &Path) -> bool {
        let Some(snapshot) = self.0.snapshot else {
            let found = super::reads::is_file_unrecorded(path);
            super::reads::note(super::reads::Dep::IsFile(super::reads::dep_path(path), found));
            return found;
        };
        let found = snapshot.is_file(self.0.revision(), path);
        // Probes under a missing folder read that folder's absence once.
        let read = match (!found).then(|| snapshot.missing_folder(self.0.revision(), path)).flatten() {
            Some(folder) => super::reads::Dep::IsDir(super::reads::dep_path(&folder), false),
            None => super::reads::Dep::IsFile(super::reads::dep_path(path), found),
        };
        super::reads::note(read);
        found
    }

    /// Whether `path` is a directory, recorded; probed once per run.
    fn probe_dir(self, path: &Path) -> bool {
        let Some(snapshot) = self.0.snapshot else {
            let found = super::reads::is_dir_unrecorded(path);
            super::reads::note(super::reads::Dep::IsDir(super::reads::dep_path(path), found));
            return found;
        };
        let found = snapshot.is_dir(self.0.revision(), path);
        let read = match (!found).then(|| snapshot.missing_folder(self.0.revision(), path)).flatten() {
            Some(folder) => super::reads::Dep::IsDir(super::reads::dep_path(&folder), false),
            None => super::reads::Dep::IsDir(super::reads::dep_path(path), found),
        };
        super::reads::note(read);
        found
    }

    /// A run unit's layout, for questions about it shared across worlds;
    /// `None` for the linted file (see [`World::shared_modules`]).
    fn shared_layout(self, file: u32) -> Option<super::program::Layout> {
        let unit = &self.0.views.get(file.checked_sub(1)?)?.unit;
        Some(super::program::Layout { path: unit.path.clone(), text: unit.hash })
    }

    /// The run unit a kept layout numbers, while its text is still the one
    /// numbered; `None` for the linted file and for a text since edited.
    fn laid_out(self, layout: &super::program::Layout) -> Option<u32> {
        let file = self.0.file(&layout.path).filter(|&file| file != 0)?;
        (self.0.views.get(file - 1)?.unit.hash == layout.text).then_some(file)
    }

    /// The run-shared answer to `question` under this world's program. A
    /// miss is asked again where shared answers are made (`ask`, run by
    /// [`LintWorld::in_neutral`], which publishes it); one the run can't
    /// keep (pointing into the linted file) `compute`s here, for this world
    /// alone ([`World::shared_modules`]).
    fn shared(self, question: super::program::StableQuestion, ask: &dyn Fn(&Semantic<'_>), compute: &mut dyn FnMut() -> Known<Vec<Target>>) -> Known<Vec<Target>> {
        let Some(snapshot) = self.0.snapshot else { return compute() };
        // This world's own copy of every shared answer it used: a repeat
        // (the same global asked a million times a run) skips the program
        // key, the run-wide lookup and the path-to-file mapping.
        let local = (self.0.revision(), question.clone());
        if let Some(found) = self.0.program().shared_local.borrow().get(&local) {
            super::reads::note_group(&found.reads);
            return Known::Yes(found.value.clone());
        }
        // Shared answers see every file as the run reads it; a world whose
        // linted text differs (a fix pass, an unsaved edit) keeps its own.
        let (true, Some(key)) = self.timed("modules.resolve.shared.key", || (self.shares(snapshot), self.module_key(question))) else { return compute() };
        let found = || {
            let shared = self.timed("modules.resolve.shared.lookup", || snapshot.module_answer(self.0.linter, self.0.revision(), &key))?;
            let targets = self.timed("modules.resolve.shared.targets", || self.local_targets(&shared.value))?;
            self.timed("modules.resolve.shared.record", || super::reads::note_group(&shared.reads));
            Some(super::reads::Cached { value: targets, reads: shared.reads })
        };
        if !self.0.neutral.get() {
            let found = found().or_else(|| {
                self.0.in_neutral(Leaf { target: Target::Traits(0), frame: FrameId::ROOT }, ask);
                found()
            });
            if let Some(found) = found {
                self.0.program().shared_local.borrow_mut().insert(local, found.clone());
                return Known::Yes(found.value);
            }
            let answer = super::reads::Cached::compute(|| compute());
            super::reads::note_group(&answer.reads);
            if let Known::Yes(targets) = &answer.value {
                self.0.program().shared_local.borrow_mut().insert(local, super::reads::Cached { value: targets.clone(), reads: answer.reads.clone() });
            }
            return answer.value;
        }
        if let Some(found) = found() {
            self.0.program().shared_local.borrow_mut().insert(local, found.clone());
            return Known::Yes(found.value);
        }
        let mut answer = super::reads::Cached::compute(|| compute());
        answer.reads = super::reads::shared(answer.reads);
        self.timed("modules.resolve.shared.record", || super::reads::note_group(&answer.reads));
        if let Known::Yes(targets) = &answer.value {
            self.timed("modules.resolve.shared.publish", || {
                if let Some(stable) = self.stable_targets(targets) {
                    if let Some(profile) = self.0.ctx.profile {
                        let kind = match &key.question {
                            super::program::StableQuestion::Publication { .. } => 0,
                            super::program::StableQuestion::Global { .. } => 1,
                            super::program::StableQuestion::Scopes { .. } | super::program::StableQuestion::GlobalReach { .. } => 2,
                            super::program::StableQuestion::Resolve { specifier, .. } if specifier.starts_with('.') => 3,
                            super::program::StableQuestion::Resolve { .. } | super::program::StableQuestion::ResolveProgram { .. } => 4,
                            super::program::StableQuestion::Augmentations { .. } => 5,
                        };
                        super::Profile::add(&profile.shared_answers[kind], 1);
                        super::Profile::add(&profile.shared_answer_deps[kind], answer.reads.deps.len() as u64);
                        super::Profile::add(&profile.shared_answer_groups[kind], answer.reads.groups.len() as u64);
                    }
                    snapshot.keep_module_answer(self.0.revision(), key, super::reads::Cached { value: stable, reads: answer.reads.clone() });
                }
            });
            self.0.program().shared_local.borrow_mut().insert(local, super::reads::Cached { value: targets.clone(), reads: answer.reads.clone() });
        }
        answer.value
    }

    /// Like [`Self::shared`] for non-relative module resolution: a resolution
    /// that did not consult the importer's directory (config `paths`/`baseUrl`,
    /// ambient) is published once for the whole program (`ResolveProgram`), so
    /// every directory in the program shares that single entry.
    fn shared_bare_resolve(
        self,
        directory: &Path,
        specifier: &str,
        ask: &dyn Fn(&Semantic<'_>),
        compute: &mut dyn FnMut() -> (Known<Vec<Target>>, bool),
    ) -> Known<Vec<Target>> {
        let Some(snapshot) = self.0.snapshot else { return compute().0 };
        let rev = self.0.revision();
        let program_q = super::program::StableQuestion::ResolveProgram { specifier: specifier.into() };
        let dir_q = super::program::StableQuestion::Resolve { directory: super::reads::dep_path(directory), specifier: specifier.into() };
        {
            let local = self.0.program().shared_local.borrow();
            if let Some(found) = local.get(&(rev, program_q.clone())).or_else(|| local.get(&(rev, dir_q.clone()))) {
                super::reads::note_group(&found.reads);
                return Known::Yes(found.value.clone());
            }
        }
        let (true, Some(program_key)) = self.timed("modules.resolve.shared.key", || (self.shares(snapshot), self.module_key(program_q.clone()))) else {
            return compute().0;
        };
        let dir_key = super::program::ModuleKey { question: dir_q.clone(), ..program_key.clone() };
        let lookup = |key: &super::program::ModuleKey| {
            let shared = self.timed("modules.resolve.shared.lookup", || snapshot.module_answer(self.0.linter, rev, key))?;
            let targets = self.timed("modules.resolve.shared.targets", || self.local_targets(&shared.value))?;
            self.timed("modules.resolve.shared.record", || super::reads::note_group(&shared.reads));
            Some(super::reads::Cached { value: targets, reads: shared.reads })
        };
        let found = || {
            if let Some(cached) = lookup(&program_key) {
                Some((program_q.clone(), cached))
            } else {
                lookup(&dir_key).map(|cached| (dir_q.clone(), cached))
            }
        };
        if !self.0.neutral.get() {
            let hit = found().or_else(|| {
                self.0.in_neutral(Leaf { target: Target::Traits(0), frame: FrameId::ROOT }, ask);
                found()
            });
            if let Some((q, cached)) = hit {
                self.0.program().shared_local.borrow_mut().insert((rev, q), cached.clone());
                return Known::Yes(cached.value);
            }
            let answer = super::reads::Cached::compute(|| compute().0);
            super::reads::note_group(&answer.reads);
            if let Known::Yes(targets) = &answer.value {
                self.0.program().shared_local.borrow_mut().insert((rev, dir_q), super::reads::Cached { value: targets.clone(), reads: answer.reads.clone() });
            }
            return answer.value;
        }
        if let Some((q, cached)) = found() {
            self.0.program().shared_local.borrow_mut().insert((rev, q), cached.clone());
            return Known::Yes(cached.value);
        }
        let mut dir_independent = false;
        let mut answer = super::reads::Cached::compute(|| {
            let (value, indep) = compute();
            dir_independent = indep;
            value
        });
        answer.reads = super::reads::shared(answer.reads);
        self.timed("modules.resolve.shared.record", || super::reads::note_group(&answer.reads));
        if let Known::Yes(targets) = &answer.value {
            let (pub_key, pub_q) = if dir_independent { (program_key, program_q) } else { (dir_key, dir_q) };
            self.timed("modules.resolve.shared.publish", || {
                if let Some(stable) = self.stable_targets(targets) {
                    if let Some(profile) = self.0.ctx.profile {
                        super::Profile::add(&profile.shared_answers[4], 1);
                        super::Profile::add(&profile.shared_answer_deps[4], answer.reads.deps.len() as u64);
                        super::Profile::add(&profile.shared_answer_groups[4], answer.reads.groups.len() as u64);
                    }
                    snapshot.keep_module_answer(rev, pub_key, super::reads::Cached { value: stable, reads: answer.reads.clone() });
                }
            });
            self.0.program().shared_local.borrow_mut().insert((rev, pub_q), super::reads::Cached { value: targets.clone(), reads: answer.reads.clone() });
        }
        answer.value
    }

    /// Notes that the current evaluation consulted program-specific state.
    #[inline]
    fn note_program_read(self) {
        let reads = &self.0.program().program_reads;
        reads.set(reads.get().wrapping_add(1));
    }

    /// Hash of `config.extensions(selected)` for this program, cached once per
    /// world so unaugmented exports only share across programs with identical
    /// configured extensions.
    fn config_ext_hash(self, selected: &Settings) -> Option<(u64, Option<Arc<super::reads::Reads>>)> {
        if selected.config.extensions.is_empty() { return Some((0, None)) }
        let key = selected as *const Settings;
        if let Some(cached) = self.0.program().ext_hash.borrow().get(&key) {
            return cached.value.map(|h| (h, Some(cached.reads.clone())));
        }
        let pr_before = self.0.program().program_reads.get();
        let computed = super::reads::Cached::compute(|| {
            let resolver = Resolver { host: &self, settings: selected };
            let cfg = resolver.configuration_for(&QueryContext::once()).ok()?;
            let exts = cfg.extensions(selected);
            Some(std::hash::BuildHasher::hash_one(&crate::fx_hash::FxBuild::default(), &*exts))
        });
        let computed = super::reads::Cached {
            value: computed.value,
            reads: super::reads::shared(computed.reads),
        };
        self.0.program().program_reads.set(pr_before);
        let value = computed.value;
        let reads = computed.reads.clone();
        self.0.program().ext_hash.borrow_mut().insert(key, computed);
        value.map(|h| (h, Some(reads)))
    }

    /// Like [`Self::shared`] for `Publication { kind: Exports }`: answers that
    /// touched no program-specific query (aside from empty `module_scopes` checks
    /// on `checked_scopes`) are shared across all sibling programs whose
    /// `checked_scopes` are likewise unaugmented.
    fn shared_publication(
        self,
        path: super::program::Layout,
        scope: u32,
        name: &str,
        class: u64,
        ask: &dyn Fn(&Semantic<'_>),
        compute: &mut dyn FnMut() -> Known<Vec<Target>>,
    ) -> Known<Vec<Target>> {
        let Some(snapshot) = self.0.snapshot else { return compute() };
        let rev = self.0.revision();
        let question = super::program::StableQuestion::Publication {
            kind: crate::names::modules::index::PublicationKind::Exports,
            path: path.clone(),
            scope,
            name: name.into(),
            class,
        };
        let local = (rev, question.clone());
        if let Some(found) = self.0.program().shared_local.borrow().get(&local) {
            if self.0.program().pub_tracking.borrow().is_some() {
                self.note_program_read();
            }
            super::reads::note_group(&found.reads);
            return Known::Yes(found.value.clone());
        }
        if !self.shares(snapshot) { return compute() }
        let Known::Yes(Some(selected)) = self.timed("modules.resolve.shared.select", || self.program_selected()) else { return compute() };
        let settings_id = selected as *const Settings as usize;
        let ext_info = self.config_ext_hash(selected);
        let unaug_key = ext_info.as_ref().map(|(ext_hash, _)| {
            (settings_id, *ext_hash, path.clone(), scope, Box::<str>::from(name), class)
        });
        let try_unaug = || -> Option<Vec<Target>> {
            let key = unaug_key.as_ref()?;
            let entry = snapshot.unaugmented_export(rev, key)?;
            let outer_tracking = self.0.program().pub_tracking.borrow_mut().take();
            let pr_before = self.0.program().program_reads.get();
            let tracked_scopes = if entry.checked_scopes.is_empty() {
                super::reads::Cached { value: Some(true), reads: Arc::default() }
            } else {
                super::reads::Cached::compute(|| -> Option<bool> {
                    let q = QueryContext::once();
                    let sem = Semantic::new(&self, &self.0.ctx.names, &q);
                    for (s_layout, s_scope) in &entry.checked_scopes {
                        let file = self.laid_out(s_layout)?;
                        let s_ref = ScopeRef { file, scope: *s_scope };
                        let Known::Yes(scopes) = self.module_scopes_inner(s_ref, &sem) else { return None };
                        if scopes.len() != 1 || scopes[0] != s_ref { return Some(false) }
                    }
                    Some(true)
                })
            };
            *self.0.program().pub_tracking.borrow_mut() = outer_tracking;
            if tracked_scopes.value != Some(true) { return None }
            let targets = self.local_targets(&entry.targets)?;
            if let Some((_, Some(ext_reads))) = &ext_info {
                super::reads::note_group(ext_reads);
            }
            super::reads::note_group(&entry.own_reads);
            let mut groups = vec![entry.own_reads.clone()];
            if let Some((_, Some(ext_reads))) = &ext_info {
                if !ext_reads.is_empty() { groups.push(ext_reads.clone()); }
            }
            if !tracked_scopes.reads.is_empty() {
                groups.push(tracked_scopes.reads.clone());
            }
            let combined = if groups.len() == 1 {
                entry.own_reads.clone()
            } else {
                Arc::new(super::reads::Reads { groups, ..Default::default() })
            };
            let mut tracking = self.0.program().pub_tracking.borrow_mut();
            if let Some(outer) = tracking.as_mut() {
                self.0.program().program_reads.set(pr_before);
                outer.checked_scopes.extend(entry.checked_scopes.iter().cloned());
                if !tracked_scopes.reads.is_empty() {
                    outer.scope_reads.push(tracked_scopes.reads.clone());
                }
            } else if !tracked_scopes.reads.is_empty() {
                super::reads::note_group(&tracked_scopes.reads);
            }
            drop(tracking);
            self.0.program().shared_local.borrow_mut().insert(local.clone(), super::reads::Cached { value: targets.clone(), reads: combined.clone() });
            if self.0.program().outside.borrow().contains_key(&(selected as *const Settings)) {
                if let Some(program_key) = self.module_key(question.clone()) {
                    let kept_reads = super::reads::shared(combined);
                    snapshot.keep_module_answer(rev, program_key, super::reads::Cached { value: entry.targets, reads: kept_reads });
                }
            }
            Some(targets)
        };
        if let Some(targets) = try_unaug() {
            return Known::Yes(targets);
        }
        if !self.0.neutral.get() {
            // Try computing in neutral first so pure non-merging exports publish
            // into `unaugmented_exports` without forcing `program_identity` (`input_paths`).
            self.0.in_neutral(Leaf { target: Target::Traits(0), frame: FrameId::ROOT }, ask);
            if let Some(targets) = try_unaug() {
                return Known::Yes(targets);
            }
            return self.shared(question, ask, compute);
        }
        let mut program_key = if self.0.program().outside.borrow().contains_key(&(selected as *const Settings)) || snapshot.has_kept() {
            self.timed("modules.resolve.shared.key", || self.module_key(question.clone()))
        } else {
            None
        };
        if let Some(ref pk) = program_key {
            if let Some(shared) = self.timed("modules.resolve.shared.lookup", || snapshot.module_answer(self.0.linter, rev, pk)) {
                if let Some(targets) = self.timed("modules.resolve.shared.targets", || self.local_targets(&shared.value)) {
                    if self.0.program().pub_tracking.borrow().is_some() {
                        self.note_program_read();
                    }
                    self.timed("modules.resolve.shared.record", || super::reads::note_group(&shared.reads));
                    self.0.program().shared_local.borrow_mut().insert(local, super::reads::Cached { value: targets.clone(), reads: shared.reads });
                    return Known::Yes(targets);
                }
            }
        }
        let outer_tracking = self.0.program().pub_tracking.borrow_mut().replace(PubTrack::default());
        let pr_before = self.0.program().program_reads.get();
        let own = super::reads::Cached::compute(|| compute());
        let track = self.0.program().pub_tracking.borrow_mut().take().unwrap_or_default();
        *self.0.program().pub_tracking.borrow_mut() = outer_tracking;
        let pr_after = self.0.program().program_reads.get();
        let own_reads = super::reads::shared(own.reads);
        let combined = if track.scope_reads.is_empty() {
            own_reads.clone()
        } else {
            let mut groups = Vec::with_capacity(1 + track.scope_reads.len());
            groups.push(own_reads.clone());
            groups.extend(track.scope_reads.iter().cloned());
            super::reads::shared(Arc::new(super::reads::Reads { groups, ..Default::default() }))
        };
        let is_unaugmented = pr_after == pr_before;
        {
            let mut tracking = self.0.program().pub_tracking.borrow_mut();
            if let Some(outer) = tracking.as_mut() {
                if is_unaugmented && matches!(own.value, Known::Yes(_)) {
                    super::reads::note_group(&own_reads);
                    outer.checked_scopes.extend(track.checked_scopes.iter().cloned());
                    outer.scope_reads.extend(track.scope_reads.iter().cloned());
                } else {
                    self.note_program_read();
                    super::reads::note_group(&combined);
                }
            } else {
                super::reads::note_group(&combined);
            }
        }
        if let Known::Yes(targets) = &own.value {
            if let Some(stable) = self.stable_targets(targets) {
                let mut published_unaug = false;
                if is_unaugmented {
                    if let Some(key) = unaug_key {
                        let mut checked = track.checked_scopes;
                        checked.sort_unstable_by(|a, b| a.0.path.cmp(&b.0.path).then(a.1.cmp(&b.1)));
                        checked.dedup();
                        snapshot.keep_unaugmented_export(rev, key, super::program::UnaugmentedExport {
                            targets: stable.clone(),
                            own_reads,
                            checked_scopes: checked.into_boxed_slice(),
                        });
                        published_unaug = true;
                    }
                }
                if program_key.is_none() && (!published_unaug || self.0.program().outside.borrow().contains_key(&(selected as *const Settings))) {
                    program_key = self.timed("modules.resolve.shared.key", || self.module_key(question));
                }
                if let Some(pk) = program_key {
                    if let Some(profile) = self.0.ctx.profile {
                        super::Profile::add(&profile.shared_answers[0], 1);
                        super::Profile::add(&profile.shared_answer_deps[0], combined.deps.len() as u64);
                        super::Profile::add(&profile.shared_answer_groups[0], combined.groups.len() as u64);
                    }
                    snapshot.keep_module_answer(rev, pk, super::reads::Cached { value: stable, reads: combined.clone() });
                }
            }
            self.0.program().shared_local.borrow_mut().insert(local, super::reads::Cached { value: targets.clone(), reads: combined });
        }
        own.value
    }

    /// `question` under this world's program; `None` while the program is
    /// not settled.
    fn module_key(self, question: super::program::StableQuestion) -> Option<super::program::ModuleKey> {
        let Known::Yes(Some(selected)) = self.timed("modules.resolve.shared.select", || self.program_selected()) else { return None };
        match &question {
            super::program::StableQuestion::Resolve { specifier, .. } if selected.resolves_from_directory(specifier) => {
                return Some(super::program::ModuleKey { settings: selected as *const Settings as usize, program: 0, outside: None, question });
            }
            // Default library global links and global publications are identical
            // across every program sharing the same settings profile.
            super::program::StableQuestion::GlobalReach { path, .. }
            | super::program::StableQuestion::Publication { kind: crate::names::modules::index::PublicationKind::Globals, path, .. }
                if selected.origin(&path.path) == crate::names::modules::resolution::Origin::Library =>
            {
                return Some(super::program::ModuleKey { settings: selected as *const Settings as usize, program: 0, outside: None, question });
            }
            // Bare module resolution only depends on `outside` if the linted
            // file itself may declare an ambient module; otherwise the program
            // anchor hash suffices without walking `input_paths`.
            super::program::StableQuestion::Resolve { .. } | super::program::StableQuestion::ResolveProgram { .. }
                if !selected.globals.may_declare_ambient(self.0.ctx.source) =>
            {
                let Known::Yes(program) = self.timed("modules.resolve.shared.identity", || self.program_anchor_id(selected)) else { return None };
                return Some(super::program::ModuleKey { settings: selected as *const Settings as usize, program, outside: None, question });
            }
            _ => {}
        }
        let Known::Yes((program, outside)) = self.timed("modules.resolve.shared.identity", || self.program_identity(selected)) else { return None };
        Some(super::program::ModuleKey {
            settings: selected as *const Settings as usize,
            program,
            outside,
            question,
        })
    }

    /// This program's configuration hash (`(anchor, settings_place)`), without
    /// collecting `input_paths`. Matches the `u64` returned by [`Self::program_identity`].
    fn program_anchor_id(self, selected: &Settings) -> Known<u64> {
        self.note_program_read();
        if let Some((program, _)) = self.0.program().outside.borrow().get(&(selected as *const Settings)) {
            return Known::Yes(*program);
        }
        let settings = selected as *const Settings as usize;
        let Known::Yes(anchor) = (match (self.0.snapshot, self.0.path.parent()) {
            (Some(snapshot), Some(dir)) => snapshot.anchor(self.0.revision(), settings, dir, || {
                program_anchor(selected, &self, &QueryContext::once())
            }),
            _ => program_anchor(selected, &self, &QueryContext::once()),
        }) else { return Known::Unknown };
        let place = self.0.linter.names.settings_place(settings);
        let program = std::hash::BuildHasher::hash_one(&crate::fx_hash::FxBuild::default(), (&anchor, place));
        if let Some(snapshot) = self.0.snapshot { snapshot.using_program(settings, program) }
        Known::Yes(program)
    }

    /// The program under `selected` as run-shared caches know it: its
    /// configuration (worlds of one program share; other programs with the
    /// same settings profile do not), and the linted file when it is not an
    /// input. Answers over the input list record its listing themselves, so
    /// the identity outlives files coming and going, and so do the answers
    /// they leave standing.
    fn program_identity(self, selected: &Settings) -> Known<(u64, Option<PathBuf>)> {
        self.note_program_read();
        if let Some(known) = self.0.program().outside.borrow().get(&(selected as *const Settings)) {
            return Known::Yes(known.clone());
        }
        let Known::Yes((paths, _, program)) = self.timed("modules.identity.inputs", || self.input_paths(selected)) else { return Known::Unknown };
        let input = self.timed("modules.identity.scan", || match self.0.snapshot {
            Some(snapshot) => snapshot.is_input((self.0.revision(), program), &paths, self.0.path),
            None => paths.iter().any(|path| path == self.0.path),
        });
        let outside = (!input).then(|| self.0.path.to_owned());
        if let Some(snapshot) = self.0.snapshot { snapshot.using_program(selected as *const Settings as usize, program) }
        self.0.program().outside.borrow_mut().insert(selected as *const Settings, (program, outside.clone()));
        Known::Yes((program, outside))
    }

    fn stable_targets(self, targets: &[Target]) -> Option<Arc<[super::program::StableTarget]>> {
        targets.iter().map(|target| match *target {
            Target::Node(node) => Some(super::program::StableTarget::Node(self.shared_layout(node.file)?, node.node)),
            Target::Scope(scope) => Some(super::program::StableTarget::Scope(self.shared_layout(scope.file)?, scope.scope)),
            _ => None,
        }).collect()
    }

    /// Shared targets in this world's file ids; `None` when one is in the
    /// linted file (see [`World::shared_modules`]) or in a text since edited.
    fn local_targets(self, targets: &[super::program::StableTarget]) -> Option<Vec<Target>> {
        targets.iter().map(|target| {
            let (layout, index) = match target {
                super::program::StableTarget::Node(layout, index) | super::program::StableTarget::Scope(layout, index) => (layout, *index),
            };
            let file = self.laid_out(layout)?;
            Some(match target {
                super::program::StableTarget::Node(..) => Target::Node(NodeRef { file, node: index }),
                super::program::StableTarget::Scope(..) => Target::Scope(ScopeRef { file, scope: index }),
            })
        }).collect()
    }

    /// Where the run keeps `leaf`'s value, when every linted file of this
    /// program would compute the same one.
    fn value_key(self, leaf: Leaf, semantic: &Semantic<'_>) -> Option<(Arc<super::program::ProgramAnswers>, super::program::ValueKey)> {
        let snapshot = self.0.snapshot.filter(|&snapshot| self.shares(snapshot))?;
        let stable = self.stable_leaf(leaf, semantic)?;
        Some((self.program_answers(snapshot)?, (self.0.revision(), stable)))
    }

    /// What this world's program shares between its linted files.
    fn program_answers(self, snapshot: &super::program::Snapshot) -> Option<Arc<super::program::ProgramAnswers>> {
        let Known::Yes(Some(selected)) = self.program_selected() else { return None };
        let key = selected as *const Settings;
        if let Some(found) = self.0.program().answers.borrow().get(&key) { return Some(found.clone()) }
        let Known::Yes((program, outside)) = self.program_identity(selected) else { return None };
        let answers = snapshot.answers(key as usize, program, &outside);
        self.0.program().answers.borrow_mut().insert(key, answers.clone());
        Some(answers)
    }

    fn taken_value(self, answers: &super::program::ProgramAnswers, key: &super::program::ValueKey, semantic: &Semantic<'_>) -> Option<NodeValue> {
        let found = answers.value_answer(key)?;
        let value = match &found.value {
            Some(value) => self.local_value(value, semantic)?,
            None => NodeValue::Unknown,
        };
        if let Some(profile) = self.0.ctx.profile { super::Profile::add(&profile.shared_value_hits, 1) }
        super::reads::note_group(&found.reads);
        Some(value)
    }

    /// `leaf` by path, when every world builds its frame alike (none, or a
    /// declaration's shared frame) and it isn't in the linted file.
    fn stable_leaf(self, leaf: Leaf, semantic: &Semantic<'_>) -> Option<super::program::StableLeaf> {
        use super::program::StableLeaf;
        let frame = self.stable_frame(leaf.frame, semantic)?;
        match leaf.target {
            Target::Node(node) => Some(StableLeaf::Node(self.shared_layout(node.file)?, node.node, frame)),
            Target::Scope(scope) => Some(StableLeaf::Scope(self.shared_layout(scope.file)?, scope.scope, frame)),
            Target::Traits(bits) => Some(StableLeaf::Traits(bits, frame)),
            Target::Key(id) => Some(StableLeaf::Key(self.stable_key(&semantic.question.key(id)?)?, frame)),
            Target::Product(id) => Some(StableLeaf::Product(self.stable_product_id(id, semantic)?, frame)),
            Target::Modified(id) => Some(StableLeaf::Modified(self.stable_modified_id(id, semantic)?, frame)),
            Target::Globals(g) => Some(StableLeaf::Globals(self.shared_layout(g.file)?, g.classes, frame)),
        }
    }

    fn stable_modified_id(self, id: crate::names::question::ModifiedId, semantic: &Semantic<'_>) -> Option<u32> {
        let snapshot = self.0.snapshot?;
        semantic.question.world_modified(id, || {
            let modified = semantic.question.modified(id)?;
            let stable = super::program::StableModified {
                source: self.stable_leaf(modified.source, semantic)?,
                required: modified.required,
                flags: modified.flags,
            };
            Some(snapshot.stable_modified(stable))
        })
    }

    fn local_modified_id(self, id: u32, semantic: &Semantic<'_>) -> Option<crate::names::question::ModifiedId> {
        let snapshot = self.0.snapshot?;
        semantic.question.modified_for_world(id, || {
            let modified = snapshot.stable_modified_def(id)?;
            let local = crate::names::question::Modified {
                source: self.local_leaf(&modified.source, semantic)?,
                required: modified.required,
                flags: modified.flags.clone(),
            };
            Some(semantic.question.intern_modified(local))
        })
    }

    fn stable_product_id(self, id: crate::names::question::ProductId, semantic: &Semantic<'_>) -> Option<u32> {
        let snapshot = self.0.snapshot?;
        semantic.question.world_product(id, || {
            let product = semantic.question.product(id)?;
            let source = self.stable_leaf(product.source, semantic)?;
            let elements = product.elements.iter().map(|el| {
                let value = match &el.value {
                    NodeValue::Unknown => None,
                    other => Some(self.stable_value(other, semantic)?),
                };
                Some(super::program::StableProductElement {
                    site: self.stable_leaf(el.site, semantic)?,
                    value,
                    optional: el.optional,
                    repeated: el.repeated,
                    values: el.values,
                })
            }).collect::<Option<Box<[_]>>>()?;
            let stable = super::program::StableProduct {
                shape: product.shape,
                source,
                array: product.array,
                elements,
                readonly: product.readonly,
            };
            Some(snapshot.stable_product(stable))
        })
    }

    fn local_product_id(self, id: u32, semantic: &Semantic<'_>) -> Option<crate::names::question::ProductId> {
        let snapshot = self.0.snapshot?;
        semantic.question.product_for_world(id, || {
            let product = snapshot.stable_product_def(id)?;
            let source = self.local_leaf(&product.source, semantic)?;
            let elements = product.elements.iter().map(|el| {
                let value = match &el.value {
                    None => NodeValue::Unknown,
                    Some(v) => self.local_value(v, semantic)?,
                };
                Some(crate::names::question::ProductElement {
                    site: self.local_leaf(&el.site, semantic)?,
                    value,
                    optional: el.optional,
                    repeated: el.repeated,
                    values: el.values,
                })
            }).collect::<Option<Vec<_>>>()?;
            let local = crate::names::question::Product {
                shape: product.shape,
                source,
                array: product.array,
                elements,
                readonly: product.readonly,
            };
            Some(semantic.question.intern_product(local))
        })
    }

    fn stable_frame(self, frame: FrameId, semantic: &Semantic<'_>) -> Option<super::program::StableFrame> {
        use super::program::{StableBinding, StableFrame};
        if frame == FrameId::ROOT { return Some(StableFrame::Root) }
        let snapshot = self.0.snapshot?;
        let id = semantic.question.world_frame(frame, || {
            let binding = semantic.question.get(frame)?;
            let owner_path = self.shared_layout(binding.owner.file)?;
            let through = match binding.through {
                Some(leaf) => Some(self.stable_leaf(leaf, semantic)?),
                None => None,
            };
            let args = match binding.args {
                Some(id) => {
                    let (overlay, slots) = semantic.question.arguments(id)?;
                    let slots = slots.iter().map(|slot| match slot {
                        Some(value) => self.stable_value(value, semantic).map(Some),
                        None => Some(None),
                    }).collect::<Option<Box<[_]>>>()?;
                    Some((overlay, slots))
                }
                None => None,
            };
            let StableFrame::Bound(id) = snapshot.stable_frame(StableBinding {
                parent: self.stable_frame(binding.parent, semantic)?,
                owner: (owner_path, binding.owner.node),
                through,
                args,
                classes: binding.classes,
            }) else { return None };
            Some(u64::from(id))
        })?;
        Some(StableFrame::Bound(u32::try_from(id).ok()?))
    }

    fn local_frame(self, frame: super::program::StableFrame, semantic: &Semantic<'_>) -> Option<FrameId> {
        let super::program::StableFrame::Bound(id) = frame else { return Some(FrameId::ROOT) };
        let snapshot = self.0.snapshot?;
        semantic.question.frame_for_world(u64::from(id), || {
            let binding = snapshot.stable_binding(id)?;
            let parent = self.local_frame(binding.parent, semantic)?;
            let owner = NodeRef { file: self.laid_out(&binding.owner.0)?, node: binding.owner.1 };
            let through = match &binding.through {
                Some(leaf) => Some(self.local_leaf(leaf, semantic)?),
                None => None,
            };
            let question = &semantic.question;
            Some(match &binding.args {
                None => question.bind_definition(parent, owner, through, None, binding.classes),
                Some((overlay, slots)) => {
                    let slots = slots.iter().map(|slot| match slot {
                        Some(value) => self.local_value(value, semantic).map(Some),
                        None => Some(None),
                    }).collect::<Option<Vec<_>>>()?;
                    if *overlay { question.bind_overlay(parent, owner, slots, binding.classes) }
                    else { question.bind_slots(parent, owner, through, slots, binding.classes) }
                }
            })
        })
    }

    fn stable_value(self, value: &NodeValue, semantic: &Semantic<'_>) -> Option<super::program::StableValue> {
        let NodeValue::Alternatives(rows) = value else { return None };
        let out: Arc<[Box<[super::program::StableLeaf]>]> = rows.iter()
            .map(|row| row.iter().map(|&leaf| self.stable_leaf(leaf, semantic)).collect::<Option<Box<[_]>>>())
            .collect::<Option<Vec<_>>>()?.into();
        Some((out, rows.normal()))
    }

    fn local_leaf(self, leaf: &super::program::StableLeaf, semantic: &Semantic<'_>) -> Option<Leaf> {
        use super::program::StableLeaf;
        let (target, frame) = match leaf {
            StableLeaf::Node(layout, node, frame) => (Target::Node(NodeRef { file: self.laid_out(layout)?, node: *node }), frame),
            StableLeaf::Scope(layout, scope, frame) => (Target::Scope(ScopeRef { file: self.laid_out(layout)?, scope: *scope }), frame),
            StableLeaf::Traits(bits, frame) => (Target::Traits(*bits), frame),
            StableLeaf::Key(key, frame) => (Target::Key(semantic.question.intern_key(self.local_key(key)?)), frame),
            StableLeaf::Product(id, frame) => (Target::Product(self.local_product_id(*id, semantic)?), frame),
            StableLeaf::Modified(id, frame) => (Target::Modified(self.local_modified_id(*id, semantic)?), frame),
            StableLeaf::Globals(layout, classes, frame) => (Target::Globals(crate::names::question::GlobalsRef { file: self.laid_out(layout)?, classes: *classes }), frame),
        };
        Some(Leaf { target, frame: self.local_frame(*frame, semantic)? })
    }

    fn local_value(self, value: &super::program::StableValue, semantic: &Semantic<'_>) -> Option<NodeValue> {
        let (rows, normal) = value;
        let rows = rows.iter().map(|row| row.iter().map(|leaf| self.local_leaf(leaf, semantic)).collect::<Option<Vec<_>>>())
            .collect::<Option<Vec<_>>>()?;
        Some(NodeValue::Alternatives(crate::names::question::Rows::normalized(rows, *normal)))
    }

    /// Where the run keeps fact `key`, when every linted file of this
    /// program would derive the same one. Not in an editor's run, whose
    /// lints record finer reads than a shared answer carries.
    fn run_fact_key(self, key: &FactKey, semantic: &Semantic<'_>) -> Option<(Arc<super::program::ProgramAnswers>, super::program::RunFactKey)> {
        use super::program::StableFactKey as Stable;
        let snapshot = self.0.snapshot.filter(|&snapshot| snapshot.editor.is_none() && self.shares(snapshot))?;
        let share_leaf = |leaf: Leaf| !matches!(leaf.target, Target::Product(_) | Target::Modified(_) | Target::Globals(_));
        let share_value = |value: &NodeValue| match value {
            NodeValue::Alternatives(rows) => rows.iter().flat_map(|r| r.iter()).all(|&l| share_leaf(l)),
            NodeValue::Unknown => false,
        };
        let stable = match key {
            FactKey::Trait(leaf, id) if share_leaf(*leaf) => Stable::Trait(self.stable_leaf(*leaf, semantic)?, *id),
            FactKey::Optional(leaf) if share_leaf(*leaf) => Stable::Optional(self.stable_leaf(*leaf, semantic)?),
            FactKey::Closed(leaf) if share_leaf(*leaf) => Stable::Closed(self.stable_leaf(*leaf, semantic)?),
            FactKey::MemberKey(leaf, member) if share_leaf(*leaf) => Stable::MemberKey(self.stable_leaf(*leaf, semantic)?, self.stable_key(member)?),
            FactKey::Members(leaf) if share_leaf(*leaf) => Stable::Members(self.stable_leaf(*leaf, semantic)?),
            FactKey::Accepts(expected, actual) if share_value(expected) && share_value(actual) =>
                Stable::Accepts(self.stable_value(expected, semantic)?, self.stable_value(actual, semantic)?),
            _ => return None,
        };
        Some((self.program_answers(snapshot)?, (self.0.revision(), stable)))
    }

    fn stable_key(self, key: &crate::names::values::Key) -> Option<super::program::StableKey> {
        use crate::names::values::Key;
        use super::program::StableKey as Stable;
        Some(match key {
            Key::Text(text) => Stable::Text(text.clone()),
            Key::Ordinal(at) => Stable::Ordinal(*at),
            Key::Symbol(node) => Stable::Symbol(self.shared_layout(node.file)?, node.node),
            Key::Domain(domain) => Stable::Domain(domain.clone()),
        })
    }

    fn local_key(self, key: &super::program::StableKey) -> Option<crate::names::values::Key> {
        use crate::names::values::Key;
        use super::program::StableKey as Stable;
        Some(match key {
            Stable::Text(text) => Key::Text(text.clone()),
            Stable::Ordinal(at) => Key::Ordinal(*at),
            Stable::Symbol(layout, node) => Key::Symbol(NodeRef { file: self.laid_out(layout)?, node: *node }),
            Stable::Domain(domain) => Key::Domain(domain.clone()),
        })
    }

    fn stable_member(self, member: &crate::names::values::Member, semantic: &Semantic<'_>) -> Option<super::program::StableMember> {
        let sources = member.sources.iter().map(|source| {
            let edits = match source.edits {
                Some(id) => Some(self.stable_modified_id(id, semantic)?),
                None => None,
            };
            Some(super::program::StableSource { site: self.stable_leaf(source.site, semantic)?, value: source.value.clone(), origin: source.origin, edits })
        }).collect::<Option<Box<[_]>>>()?;
        Some(super::program::StableMember { key: self.stable_key(&member.key)?, sources, required: member.required })
    }

    fn local_member(self, member: &super::program::StableMember, semantic: &Semantic<'_>) -> Option<crate::names::values::Member> {
        use crate::names::values::{Member, MemberSource};
        let sources = member.sources.iter().map(|source| {
            let edits = match source.edits {
                Some(id) => Some(self.local_modified_id(id, semantic)?),
                None => None,
            };
            Some(MemberSource { site: self.local_leaf(&source.site, semantic)?, value: source.value.clone(), origin: source.origin, edits })
        }).collect::<Option<Vec<_>>>()?;
        Some(Member { key: self.local_key(&member.key)?, sources, required: member.required })
    }

    fn stable_fact(self, fact: &Fact, semantic: &Semantic<'_>) -> Option<super::program::StableFact> {
        use super::program::StableFact as Stable;
        Some(match fact {
            Fact::Flag(flag) => Stable::Flag(*flag),
            Fact::Member(None) => Stable::Member(None),
            Fact::Member(Some(member)) => Stable::Member(Some(self.stable_member(member, semantic)?)),
            Fact::Members(members) => Stable::Members(members.iter().map(|member| self.stable_member(member, semantic)).collect::<Option<_>>()?),
        })
    }

    /// `compute`s the value kept at `key`, in a session where shared
    /// answers are made, and publishes it when every world would have it;
    /// with that answer, or why it isn't one (a `shared_value_skips` index).
    fn make_shared_value(self, answers: &super::program::ProgramAnswers, key: super::program::ValueKey, semantic: &Semantic<'_>, compute: &mut dyn FnMut() -> NodeValue)
        -> (NodeValue, Result<super::reads::Cached<Option<super::program::StableValue>>, usize>) {
        let profile = self.0.ctx.profile;
        let started = profile.map(|_| super::Profile::thread_steps());
        let values = semantic.values();
        let mark = values.cycle_mark();
        let steps_before = semantic.question.budget.steps_taken();
        let answer = super::reads::Cached::compute(|| compute());
        let spent = semantic.question.budget.steps_taken().saturating_sub(steps_before);
        super::reads::note_group(&answer.reads);
        // An unknown value is every world's too, unless it rests on
        // something still undecided (as in
        // [`crate::names::values::Values::memoized`]).
        let stable = if semantic.question.budget.limited() { Err(4) }
            else if answer.value == NodeValue::Unknown { if values.cycled_since(mark) { Err(2) } else { Ok(None) } }
            else { self.stable_value(&answer.value, semantic).map(Some).ok_or(5) };
        let kept = match stable {
            Ok(stable) => {
                if let Some(profile) = profile { super::Profile::add(&profile.shared_value_publishes, 1) }
                let kept = super::reads::Cached { value: stable, reads: super::reads::shared(answer.reads.clone()) };
                answers.keep_value(key, kept.clone(), spent >= super::program::KEEP_FIRST_STEPS);
                Ok(kept)
            }
            Err(reason) => {
                if let (Some(profile), Some(started)) = (profile, started) {
                    super::Profile::add(&profile.shared_value_skips[reason], super::Profile::thread_steps() - started);
                }
                #[cfg(feature = "work")]
                if reason == 5 && crate::semantic::values::trace_match().is_some() {
                    self.trace_share("value part", &self.unstable_part(&answer.value, semantic), Some(answers), || {
                        let super::program::StableLeaf::Node(layout, node, _) = &key.1 else { return String::new() };
                        self.laid_out(layout).map(|file| semantic.values().census_leaf(Leaf { target: Target::Node(NodeRef { file, node: *node }), frame: FrameId::ROOT }).2).unwrap_or_default()
                    });
                }
                Err(reason)
            }
        };
        (answer.value, kept)
    }

    /// The first leaf of `value` no run-wide key names, and why.
    #[cfg(feature = "work")]
    fn unstable_part(self, value: &NodeValue, semantic: &Semantic<'_>) -> String {
        let NodeValue::Alternatives(rows) = value else { return "not alternatives".into() };
        for leaf in rows.iter().flat_map(|row| row.iter()) {
            if self.stable_leaf(*leaf, semantic).is_some() { continue }
            let kind = match leaf.target {
                Target::Node(node) if node.file == 0 => "linted-file node",
                Target::Scope(scope) if scope.file == 0 => "linted-file scope",
                Target::Node(_) | Target::Scope(_) | Target::Traits(_) => "unstable frame",
                Target::Product(_) => "product",
                Target::Modified(_) => "modified",
                Target::Key(_) => "key",
                Target::Globals(_) => "globals",
            };
            return format!("not run-wide: {kind} {}", semantic.values().census_leaf(*leaf).2);
        }
        "not run-wide: no unstable leaf".into()
    }

    /// `compute`s fact `key` in a session where shared answers are made,
    /// and publishes it when every world would derive it; with that
    /// answer, or why it isn't one.
    fn make_shared_fact(self, answers: &super::program::ProgramAnswers, key: super::program::RunFactKey, semantic: &Semantic<'_>, compute: &mut dyn FnMut() -> Option<Fact>)
        -> (Option<Fact>, Result<super::reads::Cached<super::program::StableFact>, &'static str>) {
        let values = semantic.values();
        let mark = values.cycle_mark();
        let steps_before = semantic.question.budget.steps_taken();
        let answer = super::reads::Cached::compute(|| compute());
        let spent = semantic.question.budget.steps_taken().saturating_sub(steps_before);
        super::reads::note_group(&answer.reads);
        let kept = if semantic.question.budget.limited() { Err("budget cut") }
            else if values.cycled_since(mark) { Err("cycled") }
            else {
                match answer.value.as_ref().map(|fact| self.stable_fact(fact, semantic)) {
                    None => Err("unknown"),
                    Some(None) => Err("not run-wide"),
                    Some(Some(fact)) => {
                        let fact = super::reads::Cached { value: fact, reads: super::reads::shared(answer.reads.clone()) };
                        answers.keep_fact(key, fact.clone(), spent >= super::program::KEEP_FIRST_STEPS);
                        Ok(fact)
                    }
                }
            };
        (answer.value, kept)
    }

    /// `DXLINT_TRACE_MATCH=<text>` (work builds): how the run's shared
    /// store met a value or fact whose label holds `<text>`, and in which
    /// program's store.
    #[cfg(feature = "work")]
    fn trace_share(self, kind: &str, outcome: &str, answers: Option<&super::program::ProgramAnswers>, label: impl FnOnce() -> String) {
        let Some(needle) = crate::semantic::values::trace_match() else { return };
        let label = label();
        if !label.contains(needle) { return }
        let store = answers.map_or(0, |answers| answers as *const super::program::ProgramAnswers as usize);
        eprintln!("SHARE {kind} {outcome} store {store:x} {}", label.replace(['\n', '\r', '\t'], ""));
    }

    /// Why `leaf` has no run-wide key.
    #[cfg(feature = "work")]
    fn unshared_because(self, leaf: Leaf, semantic: &Semantic<'_>) -> &'static str {
        let file = match leaf.target {
            Target::Node(node) => Some(node.file),
            Target::Scope(scope) => Some(scope.file),
            _ => None,
        };
        if file == Some(0) { "no key: in the linted file" }
        else if self.stable_frame(leaf.frame, semantic).is_none() { "no key: frame from the linted file" }
        else { "no key: no shared store" }
    }

    fn local_fact_key(self, key: &super::program::StableFactKey, semantic: &Semantic<'_>) -> Option<FactKey> {
        use super::program::StableFactKey as Stable;
        Some(match key {
            Stable::Trait(leaf, id) => FactKey::Trait(self.local_leaf(leaf, semantic)?, *id),
            Stable::Optional(leaf) => FactKey::Optional(self.local_leaf(leaf, semantic)?),
            Stable::Closed(leaf) => FactKey::Closed(self.local_leaf(leaf, semantic)?),
            Stable::MemberKey(leaf, member) => FactKey::MemberKey(self.local_leaf(leaf, semantic)?, self.local_key(member)?),
            Stable::Members(leaf) => FactKey::Members(self.local_leaf(leaf, semantic)?),
            Stable::Accepts(expected, actual) => FactKey::Accepts(self.local_value(expected, semantic)?, self.local_value(actual, semantic)?),
        })
    }

    fn local_fact(self, fact: &super::program::StableFact, semantic: &Semantic<'_>) -> Option<Fact> {
        use super::program::StableFact as Stable;
        Some(match fact {
            Stable::Flag(flag) => Fact::Flag(*flag),
            Stable::Member(None) => Fact::Member(None),
            Stable::Member(Some(member)) => Fact::Member(Some(self.local_member(member, semantic)?)),
            Stable::Members(members) => Fact::Members(members.iter().map(|member| self.local_member(member, semantic)).collect::<Option<_>>()?),
        })
    }

    /// The program's catalog of `classes`, its reads split: this records
    /// only what every asker reads ([`super::program::CatalogReads::base`]); each question
    /// records its own part ([`Files::note_catalog_question`]).
    fn catalog(self, selected: &Settings, classes: u64, semantic: &Semantic<'_>) -> Known<CatalogAnswer> {
        self.note_program_read();
        let key = (selected as *const Settings, classes);
        if let Some(answer) = self.0.program().catalogs.borrow().get(&key) {
            super::reads::note_group(&answer.reads.base);
            return Known::Yes(answer.clone());
        }
        let reentries = super::program::reentries();
        let cached = super::reads::Cached::compute(|| {
            let Known::Yes((program, outside)) = self.program_identity(selected) else { return Known::Unknown };
            // The program's catalog is shared by every linted file, inside
            // its inputs or not: a file outside adds its own declarations on
            // top, instead of a whole catalog of its own.
            let key = super::program::CatalogKey { settings: selected as *const Settings as usize, program, classes };
            let current_hash = super::reads::hash_bytes(self.0.ctx.source.as_bytes());
            // A catalog read another text of the linted file than this lint's.
            let linted_differs = |dep: &super::reads::Dep| match dep {
                super::reads::Dep::Text(path, hash) => **path == *self.0.path && *hash != current_hash,
                super::reads::Dep::Part(parts, _) => *parts.path == *self.0.path && parts.hash != current_hash,
                super::reads::Dep::Outside(path, bodies) => **path == *self.0.path && bodies.hash != current_hash,
                _ => false,
            };
            let load = || self.0.linter.programs.catalog(key.clone(), self.0.revision(), self.0.ctx.profile, (self.0.path, current_hash), |prev, reads| {
                if let Some((prev_rev, prev_ov)) = prev {
                    if self.0.linter.reads_hold_since(prev_rev, prev_ov, reads) {
                        return true;
                    }
                }
                reads.holds(
                    &mut |dep| !linted_differs(dep) && dep.holds(),
                    &mut |scan| !scan.files.any(&mut |dep| linted_differs(dep)) && self.0.linter.scan_holds(scan),
                )
            }, || match self.0.complete_attribute(|| {
                let Known::Yes((paths, listing, _)) = self.input_paths(selected) else { return Known::Unknown };
                let Known::Yes((declarations, texts)) = self.catalog_declarations(selected, classes, &paths, &listing, semantic) else { return Known::Unknown };
                Known::Yes(super::program::Catalog::new(declarations, texts))
            }) {
                Known::Yes(answer) => answer,
                Known::Unknown => Known::Unknown,
            });
            let Known::Yes(base) = (match self.0.snapshot {
                // The linted file's own text is checked only where the
                // catalog lists it: as an input.
                Some(snapshot) => snapshot.catalog(self.0.revision(), key.clone(), outside.is_none().then_some((self.0.path, current_hash)), load),
                None => load(),
            }) else { return Known::Unknown };
            let Some(outside) = outside else { return Known::Yes(base) };
            let Known::Yes(Known::Yes((declarations, texts))) = self.0.complete_attribute(|| self.catalog_declarations(selected, classes, std::slice::from_ref(&outside), &Arc::default(), semantic))
                else { return Known::Unknown };
            Known::Yes(Arc::new(super::program::Catalog::over(base, declarations, texts)))
        });
        let answer = match cached.value {
            Known::Yes(catalog) => {
                let reads = super::program::CatalogReads::split(&cached.reads, &mut |group| catalog.split(group));
                let answer = CatalogAnswer { catalog, reads: Arc::new(reads), whole: cached.reads };
                super::reads::note_group(&answer.reads.base);
                self.0.program().catalogs.borrow_mut().insert(key, answer.clone());
                Known::Yes(answer)
            }
            Known::Unknown => {
                super::reads::note_group(&cached.reads);
                Known::Unknown
            }
        };
        // Unknown because the catalog was still being built: a cycle.
        if super::program::reentries() != reentries { self.0.note_cycle() }
        answer
    }

    /// The program's folder: where its module resolution starts.
    fn program_dir(self) -> Option<super::reads::DepPath> {
        let Known::Yes(program) = Host::program(&self) else { return None };
        let Known::Yes(path) = Host::path(&self, program) else { return None };
        Some(super::reads::dep_path(path.parent()?))
    }

    /// Records that `answer`'s catalog was asked only which files declare
    /// what `test` asks: a scan of its files breaking once another file
    /// starts to, and the module declarations of the `found` files.
    fn note_catalog_question<'p>(self, answer: &CatalogAnswer, test: super::reads::ScanTest, found: impl IntoIterator<Item = &'p super::reads::DepPath>) {
        for files in &answer.reads.files {
            super::reads::note_scan(&Arc::new(super::reads::Scan { files: files.clone(), test: test.clone() }));
        }
        for path in found {
            if let Some(dep) = answer.reads.declared.get(path) { super::reads::note(dep.clone()) }
        }
    }

    /// The ambient declarations of these classes in `paths` (chosen by
    /// `listing`), with each path's text hash.
    fn catalog_declarations(self, selected: &Settings, classes: u64, paths: &[PathBuf], listing: &Arc<super::reads::Reads>, semantic: &Semantic<'_>)
        -> Known<(Vec<super::program::Declaration>, crate::fx_hash::FxHashMap<super::reads::DepPath, u64>)> {
        let mut declarations = Vec::new();
        let mut texts = crate::fx_hash::FxHashMap::default();
        // Files whose text cannot declare an ambient scope are read but
        // never parsed: they stay out of it while their text still cannot.
        let mut candidates = Vec::new();
        let mut candidate_at = Vec::new();
        let mut scanned = Vec::with_capacity(paths.len());
        let workers = super::nested_workers(self.0.linter.graph_jobs).min(paths.len());
        if let Some(snapshot) = self.0.snapshot.filter(|_| workers > 1 && paths.len() >= 16) {
            let rev = self.0.revision();
            let settings_id = selected as *const Settings as usize;
            let linted_path = self.0.path;
            let linted_source = self.0.ctx.source;
            let linted_hash = self.linted_hash();
            let globals = &selected.globals;
            let chunk_size = paths.len().div_ceil(workers);
            let family = crate::alloc::family();
            let results: Vec<Option<(super::reads::DepPath, u64, bool)>> = std::thread::scope(|s| {
                let handles: Vec<_> = paths.chunks(chunk_size).map(|chunk| {
                    s.spawn(move || {
                        let _worker = super::worker_active();
                        let _pool = crate::alloc::own_pool_in(family);
                        chunk.iter().map(|path| {
                            let (hash, ambient) = if path == linted_path {
                                (linted_hash, globals.may_declare_ambient(linted_source))
                            } else {
                                snapshot.ambient_of(rev, settings_id, path, |text| globals.may_declare_ambient(text))?
                            };
                            Some((super::reads::dep_path(path), hash, ambient))
                        }).collect::<Vec<_>>()
                    })
                }).collect();
                handles.into_iter().flat_map(|h| h.join().expect("catalog scan worker")).collect()
            });
            for (path, item) in paths.iter().zip(results) {
                let Some((path_read, hash, ambient)) = item else { return Known::Unknown };
                texts.insert(path_read.clone(), hash);
                if ambient {
                    candidate_at.push(scanned.len());
                    candidates.push(path.clone());
                }
                scanned.push(super::reads::Dep::Text(path_read, hash));
            }
        } else {
            let settings_id = selected as *const Settings as usize;
            for path in paths {
                let Some((hash, ambient)) = (if path == self.0.path {
                    Some((self.linted_hash(), selected.globals.may_declare_ambient(self.0.ctx.source)))
                } else if let Some(snapshot) = self.0.snapshot {
                    snapshot.ambient_of(self.0.revision(), settings_id, path, |text| selected.globals.may_declare_ambient(text))
                } else {
                    let (text, hash) = super::reads::read_unrecorded(path);
                    text.map(|text| (hash, selected.globals.may_declare_ambient(&text)))
                }) else { return Known::Unknown };
                let path_read = super::reads::dep_path(path);
                texts.insert(path_read.clone(), hash);
                if ambient {
                    candidate_at.push(scanned.len());
                    candidates.push(path.clone());
                }
                scanned.push(super::reads::Dep::Text(path_read, hash));
            }
        }
        let rev = self.0.revision();
        self.prefetch_inputs(selected, || {
            candidates.iter().filter(|path| {
                if *path == self.0.path { return true }
                let shared_path = super::reads::dep_path(path);
                let hash = texts.get(&shared_path).copied().unwrap_or(super::reads::MISSING);
                self.0.snapshot.and_then(|s| s.module_decls(rev, &shared_path, hash, classes)).is_none()
            }).cloned().collect()
        });
        // Only files that open a module scope of these classes contribute;
        // the scan stands for the others while they still open none.
        let mut opener_reads: Vec<(usize, super::reads::Dep)> = Vec::new();
        let collected = crate::parts::quiet(|| {
            for (&at, path) in candidate_at.iter().zip(&candidates) {
                let shared_path = super::reads::dep_path(path);
                let hash = texts.get(&shared_path).copied().unwrap_or(super::reads::MISSING);
                if path != self.0.path {
                    if let Some(cached) = self.0.snapshot.and_then(|s| s.module_decls(rev, &shared_path, hash, classes)) {
                        let Some((decls, read)) = cached else { continue };
                        opener_reads.push((at, read));
                        declarations.extend(decls.iter().cloned());
                        continue;
                    }
                }
                let Some(file) = self.0.file_quiet(path) else { return None };
                let (declared, reads) = super::reads::track(|| self.module_declarations(file, classes, semantic));
                let reads = Arc::new(reads);
                let Known::Yes(declared) = declared else { return None };
                let Some(declared) = declared else {
                    if path != self.0.path {
                        if let Some(snapshot) = self.0.snapshot {
                            snapshot.keep_module_decls(rev, shared_path, hash, classes, super::reads::Cached { value: None, reads });
                        }
                    }
                    continue;
                };
                let read = match file.checked_sub(1) {
                    None => Some(self.0.linted_modules_read()),
                    Some(view) => self.0.views.get(view).map(|view| self.0.modules_read(&view.unit)),
                };
                let built: Arc<[super::program::Declaration]> = declared.into_iter().map(|(node, item)| super::program::Declaration {
                    path: shared_path.clone(), scope: item.scope.scope, node,
                    name: item.name, source: item.source, classes: item.classes,
                }).collect();
                declarations.extend(built.iter().cloned());
                if let Some(read) = read {
                    opener_reads.push((at, read.clone()));
                    if path != self.0.path {
                        if let Some(snapshot) = self.0.snapshot {
                            snapshot.keep_module_decls(rev, shared_path, hash, classes, super::reads::Cached { value: Some((built, read)), reads });
                        }
                    }
                }
            }
            Some(())
        });
        // An opener is read for its module declarations only: what the
        // catalog took from it. Read beside the scan too, which passes a
        // file that stopped opening scopes.
        for (at, read) in opener_reads {
            super::reads::note(read.clone());
            scanned[at] = read;
        }
        let hints = selected.globals.ambient_hints.clone().into_boxed_slice();
        super::reads::note_scan(&Arc::new(super::reads::Scan {
            files: super::reads::Scan::files(scanned, listing),
            test: super::reads::ScanTest::Ambient { hints, classes },
        }));
        if collected.is_none() { return Known::Unknown }
        Known::Yes((declarations, texts))
    }

    /// What `file` declares in module scopes of `classes`, each with its
    /// scope's node; `None` when it opens none.
    fn module_declarations(self, file: u32, classes: u64, semantic: &Semantic<'_>) -> Known<Option<Vec<(u32, NamedModule)>>> {
        if !self.opens_scopes(file, classes, semantic) { return Known::Yes(None) }
        let Some(names) = World::names(&self, file) else { return Known::Unknown };
        let mut declared = Vec::new();
        for (scope, info) in names.scopes.iter().enumerate() {
            if classes & info.classes == 0 { continue }
            let Known::Yes(items) = self.named_scope(ScopeRef { file, scope: scope as u32 }, classes, semantic) else { return Known::Unknown };
            declared.extend(items.into_iter().map(|item| (info.node, item)));
        }
        Known::Yes(Some(declared))
    }

    /// Whether `file` has a node opening a module scope of `classes`; one
    /// whose condition cannot be decided counts.
    fn opens_scopes(self, file: u32, classes: u64, semantic: &Semantic<'_>) -> bool {
        let Some(tree) = World::tree(&self, file) else { return true };
        let kinds = &self.0.ctx.names.kinds;
        tree.order.iter().any(|&node| {
            let Some(kind) = kinds.get(tree.node(node).matcher as usize) else { return false };
            let at = Leaf { target: Target::Node(NodeRef { file, node }), frame: FrameId::ROOT };
            kind.modules.items.iter()
                .filter(|item| matches!(item.action, Action::Scope { classes: opened, .. } if opened & classes != 0))
                .any(|item| item.when.is_none_or(|when| World::condition(&self, at, when, semantic) != Known::Yes(false)))
        })
    }

    fn declaration_scope(self, declaration: &super::program::Declaration) -> Known<ScopeRef> {
        match self.0.file(&declaration.path) {
            Some(file) => Known::Yes(ScopeRef { file, scope: declaration.scope }),
            None => Known::Unknown,
        }
    }

    fn named_scope(self, scope: ScopeRef, classes: u64, semantic: &Semantic<'_>) -> Known<Vec<NamedModule>> {
        let Some(names) = World::names(&self, scope.file) else { return Known::Unknown };
        let Some(info) = names.scopes.get(scope.scope as usize) else { return Known::Unknown };
        if info.classes & classes == 0 { return Known::Yes(Vec::new()) }
        let Some(tree) = World::tree(&self, scope.file) else { return Known::Unknown };
        let at = Leaf { target: Target::Node(NodeRef { file: scope.file, node: info.node }), frame: FrameId::ROOT };
        let Some(kind) = self.0.ctx.names.kinds.get(tree.node(info.node).matcher as usize) else { return Known::Yes(Vec::new()) };
        let mut modules = Vec::new();
        for item in &kind.modules.items {
            let Action::Scope { classes: opened, name, module } = item.action else { continue };
            if opened & classes == 0 { continue }
            if !semantic.question.budget.step() { return Known::Unknown }
            match item.when.map_or(Known::Yes(true), |when| self.condition(at, when, semantic)) {
                Known::Yes(false) => continue,
                Known::Unknown => return Known::Unknown,
                Known::Yes(true) => {}
            }
            let Known::Yes(name) = self.operand(at, name, semantic) else { return Known::Unknown };
            let name = match name {
                Value::Str(name) => name.to_string(),
                Value::Node(node, name) => {
                    crate::footprint::value_text(node, &name);
                    self.name_key(scope.file, &name).into_owned()
                }
                _ => return Known::Unknown,
            };
            let source = match module {
                Some(operand) => match self.operand(at, operand, semantic) {
                    Known::Yes(Value::Str(source)) => Some(source.to_string()),
                    _ => return Known::Unknown,
                },
                None => None,
            };
            modules.push(NamedModule { scope, name, source, classes: opened });
        }
        Known::Yes(modules)
    }

    fn ambient_with(self, name: &str, classes: u64, semantic: &Semantic<'_>) -> Known<Option<ScopeRef>> {
        let Known::Yes(Some(selected)) = self.program_selected() else { return Known::Unknown };
        let Known::Yes(answer) = self.timed("modules.resolve.catalog", || self.catalog(selected, classes, semantic)) else { return Known::Unknown };
        let catalog = &answer.catalog;
        let found = catalog.ambient(name, classes);
        // Only the declarations answering for this name, and which files have them.
        let test = super::reads::ScanTest::Declares { name: name.into(), classes, hints: selected.globals.ambient_hints.clone().into_boxed_slice() };
        self.note_catalog_question(&answer, test, catalog.named(name, classes).chain(found).map(|declaration| &declaration.path));
        match found {
            Some(declaration) => match self.declaration_scope(declaration) {
                Known::Yes(scope) => Known::Yes(Some(scope)),
                Known::Unknown => Known::Unknown,
            },
            None => Known::Yes(None),
        }
    }
}

impl World for Files<'_> {
    fn revision(&self) -> u64 {
        self.0.revision()
    }

    fn unknown_read(&self) -> Option<bool> {
        self.0.active_evaluation().map(|evaluation| evaluation.unknown.get())
    }

    fn forget_unknown_reads(&self, read: bool) {
        if let Some(evaluation) = self.0.active_evaluation() { evaluation.unknown.set(read) }
    }
    fn grammar(&self) -> &Grammar {
        self.0.ctx.grammar
    }

    fn profile(&self) -> Option<&crate::engine::Profile> { self.0.ctx.profile }

    fn command_output(&self, name: &str, args: &[String]) -> Known<crate::expr::Value<'static>> {
        use super::commands::Answer;
        let (state, output, message) = match self.0.linter.commands.answer(name, args) {
            Answer::Ready(output) => ("ready", Some(output), None),
            Answer::Failed(message) => ("failed", None, Some(message)),
            Answer::Pending => ("pending", None, None),
            Answer::Disabled => ("disabled", None, None),
            Answer::Unknown => return Known::Unknown,
        };
        let text = |text: Option<Arc<str>>| text.map_or(crate::expr::Value::Null, |text| crate::expr::Value::text_copy(&text));
        Known::Yes(crate::expr::Value::record(vec![
            ("state".into(), crate::expr::Value::from(state)),
            ("output".into(), text(output)),
            ("message".into(), text(message)),
        ]))
    }

    fn path(&self, file: u32) -> Option<&Path> {
        if file == 0 { return (!self.0.neutral.get()).then_some(self.0.path); }
        Some(&self.0.views.get(file.checked_sub(1)?)?.unit.path)
    }

    fn tree(&self, file: u32) -> Option<&Tree> {
        if file == 0 {
            if self.0.neutral.get() { return None }
            self.0.note_linted_read();
            return Some(self.0.ctx.tree);
        }
        Some(&self.0.views.get(file.checked_sub(1)?)?.unit.parsed.tree)
    }

    fn text(&self, file: u32) -> Option<&str> {
        if file == 0 {
            if self.0.neutral.get() { return None }
            self.0.note_linted_read();
            return Some(self.0.ctx.source);
        }
        Some(&self.0.views.get(file.checked_sub(1)?)?.unit.text)
    }

    fn text_mentions(&self, file: u32, needle: &str) -> Option<bool> {
        let find = |text: &str| memchr::memmem::find(text.as_bytes(), needle.as_bytes()).is_some();
        // Every importer asks of a popular file: once per text and needle.
        match (self.0.snapshot, file.checked_sub(1).and_then(|view| self.0.views.get(view))) {
            (Some(snapshot), Some(view)) => {
                let mention = snapshot.text_mentions(&view.unit.path, view.unit.hash, needle, || find(&view.unit.text));
                let found = mention.found;
                super::reads::note(super::reads::Dep::Mentions(mention));
                Some(found)
            }
            (None, Some(view)) => {
                let found = find(&view.unit.text);
                super::reads::note(super::reads::Dep::Mentions(Arc::new(super::reads::TextMention {
                    path: view.unit.path.clone(),
                    hash: view.unit.hash,
                    needle: needle.into(),
                    found,
                })));
                Some(found)
            }
            _ => World::text(self, file).map(find),
        }
    }

    fn names(&self, file: u32) -> Option<&Resolved> {
        if file == 0 { self.0.note_linted_read() }
        // A run unit's names resolved by any world are complete and shared:
        // read them without building this world's expression context.
        if let Some(shared) = self.0.name_cache(file).and_then(std::sync::OnceLock::get) {
            self.0.settle_parts(file);
            return Some(&**shared.as_ref());
        }
        let ctx = self.0.on(file, self.tree(file)?.root)?;
        // A question asked by the file's own name conditions cannot see its
        // names: unknown, and a cycle so nothing computed from it is kept.
        if ctx.names_resolving() {
            self.0.note_cycle();
            self.0.mark_unknown();
            return None;
        }
        let names = {
            let _owner = crate::alloc::heap::Owner::enter(crate::alloc::heap::NAMES);
            ctx.names()
        };
        if file != 0 { self.0.settle_parts(file); }
        if names.complete { Some(names) } else {
            self.0.mark_unknown();
            None
        }
    }

    fn linted_reads(&self) -> u64 {
        self.0.program().linted_reads.get()
    }

    fn note_entered(&self, at: Leaf) {
        self.0.note_entered(at, self.0.quiet_entering.get())
    }

    fn quiet_entering(&self, quiet: bool) -> bool {
        self.0.quiet_entering.replace(quiet)
    }

    fn note_linted_read(&self) {
        self.0.note_linted_read()
    }

    fn index(&self, file: u32) -> Option<&ScopeIndex> {
        if file == 0 { self.0.note_linted_read() }
        let ctx = self.0.on(file, self.tree(file)?.root)?;
        let names = ctx.names();
        if file != 0 { self.0.settle_parts(file); }
        Some(names.index(ctx.tree, ctx.source, &|text| self.0.key(file, text)))
    }

    fn module_index(&self, file: u32, tables: &crate::names::Names) -> Option<&crate::names::modules::index::Index> {
        if file != 0 { self.0.settle_parts(file); }
        Some(crate::names::modules::index::module_index(World::tree(self, file)?, tables, World::text(self, file)?, &|text| self.name_key(file, text), self.profile()))
    }

    fn name_key<'s>(&self, file: u32, text: &'s str) -> Cow<'s, str> {
        self.0.key(file, text)
    }

    fn note_part(&self, file: u32, read: crate::parts::Read) {
        if file != 0 { self.0.note_part(file, read) }
    }

    fn note_raw_text(&self, file: u32, node: u32) {
        if file == 0 { return }
        let Some(view) = file.checked_sub(1).and_then(|i| self.0.views.get(i)) else { return };
        let tree = &view.unit.parsed.tree;
        let Some(syntax) = tree.nodes.get(node as usize) else { return };
        let Some(parts) = self.0.parts_of(file) else { return self.0.note_part(file, crate::parts::Read::Whole) };
        if node == tree.root {
            if !parts.statements.is_empty() {
                self.0.note_part(file, crate::parts::Read::RawStatement(0));
            }
            return;
        }
        match parts.statement_at(syntax.start) {
            Some(index) if syntax.end > parts.statements[index as usize].end => {
                self.0.note_part(file, crate::parts::Read::Whole);
            }
            Some(index) => self.0.note_part(file, match parts.member_at(index, syntax.start, syntax.end) {
                Some(member) => crate::parts::Read::RawMember(index, member),
                None => crate::parts::Read::RawStatement(index),
            }),
            None => self.0.note_part(file, crate::parts::Read::Whole),
        }
    }

    fn depends_on_file(&self, file: u32) {
        let read = match file.checked_sub(1) {
            None => self.0.linted_read(),
            // What a file declares for everyone lies outside its bodies.
            Some(view) => {
                let Some(view) = self.0.views.get(view) else { return };
                self.0.unit_read(&view.unit)
            }
        };
        super::reads::note(read);
    }

    fn module(&self, at: Leaf, specifier: &str, semantic: &Semantic<'_>) -> Known<Option<ScopeRef>> {
        let Some(ctx) = self.0.here(at) else { return Known::Unknown };
        let Known::Yes(Some(selected)) = self.program_selected() else { return Known::Unknown };
        if !selected.resolves_from_directory(specifier) {
            self.note_program_read();
        }
        let key = (ctx.file_id, selected as *const Settings);
        let revision = self.0.revision();
        {
            let modules = self.0.program().modules.borrow();
            match modules.get(&key).and_then(|answers| answers.get(specifier)) {
                Some(ModuleAnswer::Ready(version, answer)) if *version == revision => return Known::Yes(answer.get()),
                Some(ModuleAnswer::Busy(version)) if *version == revision => {
                    self.0.note_cycle();
                    return Known::Unknown;
                }
                _ => {}
            }
        }
        self.0.program().modules.borrow_mut().entry(key).or_default().insert(specifier.into(), ModuleAnswer::Busy(revision));
        // Resolution depends only on the importer's directory (not its tree
        // or name), so imports are shared by directory, the linted file's too.
        let resolve_tracked = || self.timed("modules.resolve.search", || semantic.question.budget.sized(crate::names::question::Budget::DEFAULT,
            || self.0.asking(semantic, at, || {
                let resolver = Resolver { host: self, settings: selected };
                if selected.is_config_bare(specifier) && selected.config_before_rest() {
                    if let Some(snapshot) = self.0.snapshot.filter(|&snapshot| self.shares(snapshot)) {
                        if let (Some(dir), Ok(cfg)) = (World::path(self, ctx.file_id).and_then(Path::parent), resolver.configuration_for(semantic.question)) {
                            let settings_id = selected as *const Settings as usize;
                            let rev = self.0.revision();
                            let mut config_checked = false;
                            let mut dir_used = false;
                            let mut fast_done = true;
                            for search in &selected.search {
                                if !semantic.question.budget.step() { return Known::Unknown }
                                match search {
                                    crate::names::modules::resolution::Search::Relative => {}
                                    crate::names::modules::resolution::Search::Paths
                                    | crate::names::modules::resolution::Search::Base => {
                                        if config_checked { continue }
                                        config_checked = true;
                                        let config_key = cfg.resolution_key(selected);
                                        match snapshot.config_resolve(rev, settings_id, config_key, specifier, || {
                                            resolver.config_file_of(&cfg, specifier, semantic.question)
                                        }) {
                                            Ok(Some(path)) => match Host::scope(self, &path, semantic.question) {
                                                Known::Yes(Some(scope)) => return Known::Yes((Some(scope), !dir_used)),
                                                Known::Unknown => return Known::Unknown,
                                                Known::Yes(None) => { fast_done = false; break; }
                                            },
                                            Ok(None) => {}
                                            Err(()) => return Known::Unknown,
                                        }
                                    }
                                    crate::names::modules::resolution::Search::Ambient => {
                                        match Host::ambient(self, ctx.file_id, specifier, selected.ambient_scopes, semantic.question) {
                                            Known::Yes(Some(scope)) => return Known::Yes((Some(scope), !dir_used)),
                                            Known::Yes(None) => {}
                                            Known::Unknown => return Known::Unknown,
                                        }
                                    }
                                    crate::names::modules::resolution::Search::Packages => {
                                        dir_used = true;
                                        let Ok(preserves_links) = resolver.preserves_links_for(semantic.question) else { return Known::Unknown };
                                        let Ok(pkg_dirs) = resolver.package_dirs(dir, semantic.question) else { return Known::Unknown };
                                        let pkg_hash = std::hash::BuildHasher::hash_one(&crate::fx_hash::FxBuild::default(), &pkg_dirs);
                                        match snapshot.pulled_package(rev, settings_id, preserves_links, pkg_hash, specifier, || {
                                            resolver.package_probe_in(&pkg_dirs, specifier, semantic.question)
                                        }) {
                                            Ok(crate::names::modules::resolution::Probe::Found(path)) => match Host::scope(self, &path, semantic.question) {
                                                Known::Yes(Some(scope)) => return Known::Yes((Some(scope), false)),
                                                Known::Unknown => return Known::Unknown,
                                                Known::Yes(None) => { fast_done = false; break; }
                                            },
                                            Ok(crate::names::modules::resolution::Probe::Blocked) => return Known::Yes((None, false)),
                                            Ok(crate::names::modules::resolution::Probe::Missing) => {}
                                            Err(()) => return Known::Unknown,
                                        }
                                    }
                                }
                            }
                            if fast_done {
                                return Known::Yes((None, !dir_used));
                            }
                        }
                    }
                }
                let (scope, indep) = resolver.resolve_tracked(ctx.file_id, specifier, &[], semantic.question);
                scope.map(|scope| (scope, indep))
            }))
            .unwrap_or(Known::Unknown));
        let answer = super::reads::Cached::compute(|| match World::path(self, ctx.file_id).and_then(Path::parent) {
            Some(directory) => {
                // Asked again from the importer's run unit (the linted file's too).
                let importer = ctx.file_id;
                let ask = |neutral: &Semantic<'_>| {
                    let file = if importer == 0 { self.0.file(self.0.path) } else { Some(importer) };
                    let Some(root) = file.and_then(|file| Some((file, World::tree(self, file)?.root))) else { return };
                    let _ = World::module(self, Leaf { target: Target::Node(NodeRef { file: root.0, node: root.1 }), frame: FrameId::ROOT }, specifier, neutral);
                };
                let shared = self.timed("modules.resolve.shared", || {
                    if selected.resolves_from_directory(specifier) {
                        let question = super::program::StableQuestion::Resolve { directory: super::reads::dep_path(directory), specifier: specifier.into() };
                        self.shared(question, &ask, &mut || match resolve_tracked() {
                            Known::Yes((scope, _)) => Known::Yes(scope.into_iter().map(Target::Scope).collect()),
                            Known::Unknown => Known::Unknown,
                        })
                    } else {
                        self.shared_bare_resolve(directory, specifier, &ask, &mut || match resolve_tracked() {
                            Known::Yes((scope, indep)) => (Known::Yes(scope.into_iter().map(Target::Scope).collect()), indep),
                            Known::Unknown => (Known::Unknown, false),
                        })
                    }
                });
                match shared {
                    Known::Yes(targets) => match targets.as_slice() {
                        [] => Known::Yes(None),
                        [Target::Scope(scope)] => Known::Yes(Some(*scope)),
                        _ => Known::Unknown,
                    },
                    Known::Unknown => Known::Unknown,
                }
            }
            None => resolve_tracked().map(|(scope, _)| scope),
        });
        let result = answer.get();
        let mut modules = self.0.program().modules.borrow_mut();
        let answers = modules.entry(key).or_default();
        match result {
            Known::Yes(value) => {
                answers.insert(specifier.into(), ModuleAnswer::Ready(revision, super::reads::Cached { value, reads: answer.reads }));
            }
            Known::Unknown => { answers.remove(specifier); }
        }
        result
    }

    fn program_option(&self, at: Leaf, name: &str, semantic: &Semantic<'_>) -> Known<Value<'static>> {
        match self.resolution_context(at, semantic) {
            Known::Yes(context) => Known::Yes(context.key("config").key(name)),
            Known::Unknown => Known::Unknown,
        }
    }

    fn program_directory(&self, at: Leaf, semantic: &Semantic<'_>) -> Known<Value<'static>> {
        match self.resolution_context(at, semantic) {
            Known::Yes(context) => Known::Yes(context.key("directory")),
            Known::Unknown => Known::Unknown,
        }
    }

    fn module_importers(&self, at: Leaf, module: ScopeRef, stop: Box<[Box<str>]>, ignore: Box<[Box<str>]>, _: &Semantic<'_>) -> Known<Value<'static>> {
        let Some(answer) = self.module_answer(at, module, stop, ignore, false) else { return Known::Unknown };
        Known::Yes(answer.map_or(Value::Null, |answer| Value::record(vec![
            ("importers".into(), text_list(&answer.importers)),
            ("is_stop".into(), Value::Bool(answer.is_stop)),
            ("reaches_stop".into(), Value::Bool(answer.reaches_stop)),
            ("reaches_entry".into(), Value::Bool(answer.reaches_entry)),
        ])))
    }

    fn module_export_users(&self, at: Leaf, module: ScopeRef, stop: Box<[Box<str>]>, ignore: Box<[Box<str>]>, _: &Semantic<'_>) -> Known<Value<'static>> {
        let Some(answer) = self.module_answer(at, module, stop, ignore, true) else { return Known::Unknown };
        Known::Yes(answer.map_or(Value::Null, |answer| {
            let exports = answer.exports.iter().map(|export| Value::record(vec![
                ("name".into(), Value::text_copy(&export.name)),
                ("importers".into(), text_list(&export.importers)),
                ("reaches_stop".into(), Value::Bool(export.reaches_stop)),
                ("reaches_entry".into(), Value::Bool(export.reaches_entry)),
            ])).collect();
            Value::record(vec![
                ("is_stop".into(), Value::Bool(answer.is_stop)),
                ("is_entry".into(), Value::Bool(answer.is_entry)),
                ("is_ignored".into(), Value::Bool(answer.is_ignored)),
                ("exports".into(), Value::list(exports)),
            ])
        }))
    }

    fn origin(&self, file: u32) -> Known<crate::names::modules::resolution::Origin> {
        let Known::Yes(Some(selected)) = self.program_selected() else { return Known::Unknown };
        World::path(self, file).map_or(Known::Unknown, |path| Known::Yes(selected.origin(path)))
    }

    fn global_scopes(&self, _importer: u32, name: &str, _semantic: &Semantic<'_>) -> Known<Vec<ScopeRef>> {
        let Known::Yes(Some(selected)) = self.program_selected() else { return Known::Unknown };
        self.roots(selected, name)
    }

    /// Shares answers across the run's worlds by file path. Answers about
    /// or pointing into the linted file stay in this world: its tree is
    /// parsed for linting, so its node ids are not the run unit's.
    fn shared_modules(&self, question: SharedQuestion<'_>, compute: &mut dyn FnMut() -> Known<Vec<Target>>) -> Known<Vec<Target>> {
        // Other files keep their ids where shared answers are made.
        let ask = |neutral: &Semantic<'_>| neutral.modules().ask_shared(question);
        let question = match question {
            SharedQuestion::Publication { kind: crate::names::modules::index::PublicationKind::Exports, scope, name, class } => {
                let Some(path) = self.shared_layout(scope.file) else { return compute() };
                return self.shared_publication(path, scope.scope, name, class, &ask, compute);
            }
            SharedQuestion::Publication { kind, scope, name, class } => {
                let Some(path) = self.shared_layout(scope.file) else { return compute() };
                super::program::StableQuestion::Publication { kind, path, scope: scope.scope, name: name.into(), class }
            }
            SharedQuestion::GlobalReach { scope, class } => {
                let Some(path) = self.shared_layout(scope.file) else { return compute() };
                super::program::StableQuestion::GlobalReach { path, scope: scope.scope, class }
            }
            SharedQuestion::Global { name, class } => {
                self.note_program_read();
                // The hottest module question (a million a run): repeats are
                // found by the borrowed name, building no key.
                let revision = self.0.revision();
                if let Some(found) = self.0.program().shared_globals.borrow().get(&(revision, class)).and_then(|names| names.get(name)) {
                    super::reads::note_group(&found.reads);
                    return Known::Yes(found.value.clone());
                }
                let question = super::program::StableQuestion::Global { name: name.into(), class };
                let answer = self.shared(question.clone(), &ask, compute);
                if let Some(found) = self.0.program().shared_local.borrow().get(&(revision, question)) {
                    self.0.program().shared_globals.borrow_mut().entry((revision, class)).or_default().insert(name.into(), found.clone());
                }
                return answer;
            }
        };
        self.shared(question, &ask, compute)
    }

    fn module_scopes(&self, scope: ScopeRef, semantic: &Semantic<'_>) -> Known<Vec<ScopeRef>> {
        if self.0.program().pub_tracking.borrow().is_some() {
            let outer = self.0.program().pub_tracking.borrow_mut().take();
            let pr_before = self.0.program().program_reads.get();
            let tracked = super::reads::Cached::compute(|| self.module_scopes_inner(scope, semantic));
            *self.0.program().pub_tracking.borrow_mut() = outer;
            if let Known::Yes(ref scopes) = tracked.value {
                if scopes.len() == 1 && scopes[0] == scope {
                    if let Some(layout) = self.shared_layout(scope.file) {
                        self.0.program().program_reads.set(pr_before);
                        if let Some(track) = self.0.program().pub_tracking.borrow_mut().as_mut() {
                            track.checked_scopes.push((layout, scope.scope));
                            if !tracked.reads.is_empty() {
                                track.scope_reads.push(tracked.reads.clone());
                            }
                        }
                        return tracked.value;
                    }
                }
            }
            self.note_program_read();
            super::reads::note_group(&tracked.reads);
            return tracked.value;
        }
        self.module_scopes_inner(scope, semantic)
    }

    fn shared_value_kept(&self, leaf: Leaf, semantic: &Semantic<'_>) -> Option<NodeValue> {
        let (answers, key) = self.value_key(leaf, semantic)?;
        self.taken_value(&answers, &key, semantic)
    }

    fn shared_value(&self, leaf: Leaf, semantic: &Semantic<'_>, compute: &mut dyn FnMut() -> NodeValue) -> NodeValue {
        let profile = self.0.ctx.profile;
        let started = profile.map(|_| super::Profile::thread_steps());
        let skip = |reason: usize| if let (Some(profile), Some(started)) = (profile, started) {
            super::Profile::add(&profile.shared_value_skips[reason], super::Profile::thread_steps() - started);
        };
        #[cfg(feature = "work")]
        let trace = |outcome: &str, answers: Option<&super::program::ProgramAnswers>| self.trace_share("value", outcome, answers, || semantic.values().census_leaf(leaf).2);
        let Some((answers, key)) = self.value_key(leaf, semantic) else {
            #[cfg(feature = "work")]
            trace(self.unshared_because(leaf, semantic), None);
            let value = compute();
            skip(if self.stable_frame(leaf.frame, semantic).is_none() { 0 } else { 1 });
            return value;
        };
        if let Some(value) = self.taken_value(&answers, &key, semantic) {
            #[cfg(feature = "work")]
            trace("taken", Some(&answers));
            return value;
        }
        if self.0.neutral.get() {
            let (value, _kept) = self.make_shared_value(&answers, key, semantic, compute);
            #[cfg(feature = "work")]
            trace(_kept.as_ref().map_or_else(|&reason| super::profile::SHARED_VALUE_SKIPS[reason], |_| "made, kept"), Some(&answers));
            return value;
        }
        // Made where every world would make it, under this very key; one
        // the run can't keep is this world's own.
        let mut made = Err(1);
        self.0.in_neutral(Leaf { target: Target::Traits(0), frame: FrameId::ROOT }, |neutral| {
            let Some(leaf) = self.local_leaf(&key.1, neutral) else { return };
            made = self.make_shared_value(&answers, key.clone(), neutral, &mut || neutral.values().evaluate_unshared(leaf)).1;
        });
        if let Some(value) = self.taken_value(&answers, &key, semantic) {
            #[cfg(feature = "work")]
            trace("made, then taken", Some(&answers));
            return value;
        }
        // The run keeps an answer from its second asking on: the first
        // asker takes it as made.
        #[cfg(feature = "work")]
        if let Err(reason) = &made { trace(super::profile::SHARED_VALUE_SKIPS[*reason], Some(&answers)) }
        if let Ok(made) = made {
            let value = match &made.value {
                Some(value) => self.local_value(value, semantic),
                None => Some(NodeValue::Unknown),
            };
            if let Some(value) = value {
                #[cfg(feature = "work")]
                trace("made, first asker", Some(&answers));
                super::reads::note_group(&made.reads);
                return value;
            }
        }
        #[cfg(feature = "work")]
        trace("own", Some(&answers));
        let value = compute();
        skip(3);
        value
    }

    fn shared_tested_roots(&self, file: u32, semantic: &Semantic<'_>, compute: &mut dyn FnMut() -> Option<Vec<(NodeRef, Vec<u32>)>>) -> Option<Vec<(NodeRef, Vec<u32>)>> {
        let Some(path) = self.shared_layout(file) else { return compute() };
        let Some(snapshot) = self.0.snapshot.filter(|&snapshot| snapshot.editor.is_none() && self.shares(snapshot)) else { return compute() };
        let Known::Yes(Some(selected)) = self.program_selected() else { return compute() };
        // A file's own syntax and names: no program changes them.
        let key = (self.0.revision(), selected as *const Settings as usize, path);
        // A root in this world's linted file has other ids here: scan.
        let taken = || {
            let found = snapshot.tested_answer(&key)?;
            let local: Vec<_> = found.value.iter().map(|(layout, node, owners)| {
                let file = self.laid_out(layout)?;
                Some((NodeRef { file, node: *node }, owners.clone()))
            }).collect::<Option<_>>()?;
            super::reads::note_group(&found.reads);
            Some(local)
        };
        if let Some(local) = taken() { return Some(local) }
        if !self.0.neutral.get() {
            // Made where every world would make it; one the run can't keep
            // is this world's own.
            if snapshot.tested_answer(&key).is_none() {
                self.0.in_neutral(Leaf { target: Target::Traits(0), frame: FrameId::ROOT }, |neutral| neutral.narrowing().ask_tested_roots(file));
                if let Some(local) = taken() { return Some(local) }
            }
            return compute();
        }
        let values = semantic.values();
        let mark = values.cycle_mark();
        let answer = super::reads::Cached::compute(|| compute());
        super::reads::note_group(&answer.reads);
        if !semantic.question.budget.limited() && !values.cycled_since(mark) {
            let stable: Option<Vec<_>> = answer.value.as_ref().and_then(|roots| roots.iter()
                .map(|(root, owners)| Some((self.shared_layout(root.file)?, root.node, owners.clone()))).collect());
            if let Some(stable) = stable {
                snapshot.keep_tested(key, super::reads::Cached { value: stable.into(), reads: super::reads::shared(answer.reads.clone()) });
            }
        }
        answer.value
    }

    fn shared_fact(&self, key: &FactKey, semantic: &Semantic<'_>, compute: &mut dyn FnMut() -> Option<Fact>) -> Option<Fact> {
        #[cfg(feature = "work")]
        let trace = |outcome: &str, answers: Option<&super::program::ProgramAnswers>| self.trace_share("fact", outcome, answers, || fact_label(key, semantic));
        let Some((answers, stable)) = self.run_fact_key(key, semantic) else {
            #[cfg(feature = "work")]
            trace(self.unshared_because(fact_leaf(key).unwrap_or(Leaf { target: Target::Traits(0), frame: FrameId::ROOT }), semantic), None);
            return compute();
        };
        let found = || {
            let found = answers.fact_answer(&stable)?;
            let fact = self.local_fact(&found.value, semantic)?;
            super::reads::note_group(&found.reads);
            Some(fact)
        };
        if let Some(fact) = found() {
            #[cfg(feature = "work")]
            trace("taken", Some(&answers));
            return Some(fact);
        }
        if self.0.neutral.get() {
            let (fact, _kept) = self.make_shared_fact(&answers, stable, semantic, compute);
            #[cfg(feature = "work")]
            trace(_kept.as_ref().map_or_else(|&reason| reason, |_| "made, kept"), Some(&answers));
            return fact;
        }
        // Made where every world would make it, under this very key; one
        // the run can't keep is this world's own.
        if answers.fact_answer(&stable).is_none() {
            let mut made = Err("no local key");
            self.0.in_neutral(Leaf { target: Target::Traits(0), frame: FrameId::ROOT }, |neutral| {
                let Some(key) = self.local_fact_key(&stable.1, neutral) else { return };
                made = self.make_shared_fact(&answers, stable.clone(), neutral, &mut || neutral.values().derive_fact(&key)).1;
            });
            if let Some(fact) = found() {
                #[cfg(feature = "work")]
                trace("made, then taken", Some(&answers));
                return Some(fact);
            }
            #[cfg(feature = "work")]
            if let Err(reason) = &made { trace(reason, Some(&answers)) }
            // Kept from its second asking on: the first asker takes it as made.
            if let Some(fact) = made.ok().and_then(|made| {
                let fact = self.local_fact(&made.value, semantic)?;
                super::reads::note_group(&made.reads);
                Some(fact)
            }) {
                #[cfg(feature = "work")]
                trace("made, first asker", Some(&answers));
                return Some(fact);
            }
        }
        #[cfg(feature = "work")]
        trace("own", Some(&answers));
        compute()
    }

    fn module_star_excludes(&self, scope: ScopeRef, name: &str, _semantic: &Semantic<'_>) -> Known<bool> {
        let Some(names) = self.names(scope.file) else { return Known::Unknown };
        if names.scopes.get(scope.scope as usize).is_none() { return Known::Unknown }
        match self.program_selected() {
            Known::Yes(Some(selected)) => Known::Yes(selected.star_excludes.iter().any(|excluded| &**excluded == name)),
            Known::Yes(None) => Known::Yes(false),
            Known::Unknown => Known::Unknown,
        }
    }

    fn refuted_by_syntax(&self, at: Leaf, condition: u32) -> bool {
        let world = self.0;
        let Some(item) = world.ctx.names.conditions.get(condition as usize) else { return false };
        let Some(lowered) = item.lowered.get() else { return false };
        let Some(guard) = item.guard.get_or_init(|| lowered.syntax_guard()) else { return false };
        let Some(ctx) = world.here(at) else { return false };
        let held = crate::vm::holds_fast(&ctx, ctx.node, guard)
            .unwrap_or_else(|| Session::new(&ctx, ctx.node, &[]).holds_on(ctx.node, guard));
        held == Some(false)
    }

    fn condition(&self, at: Leaf, condition: u32, semantic: &Semantic<'_>) -> Known<bool> {
        let world = self.0;
        let lowered = world.ctx.names.conditions.get(condition as usize).and_then(|c| c.lowered.get());
        let (Some(ctx), Some(e)) = (world.here(at), lowered) else { return Known::Unknown };
        // A condition asked again while it is being decided on the same
        // node (in any frame: each round can bind a new one) is a cycle.
        let key = (at.target, condition);
        if world.conditions.borrow().contains(&key) {
            semantic.values().note_cycle_read();
            world.mark_unknown();
            return Known::Unknown;
        }
        world.conditions.borrow_mut().push(key);
        let answer = world.asking(semantic, at, || {
            let held = crate::vm::holds_fast(&ctx, ctx.node, e)
                .unwrap_or_else(|| Session::new(&ctx, ctx.node, &[]).holds_on(ctx.node, e));
            held.map_or(Known::Unknown, Known::Yes)
        });
        world.conditions.borrow_mut().pop();
        answer
    }

    fn operand(&self, at: Leaf, operand: u32, semantic: &Semantic<'_>) -> Known<Value<'static>> {
        let world = self.0;
        let lowered = world.ctx.names.operands.get(operand as usize).and_then(|o| o.lowered.get());
        let (Some(ctx), Some(e)) = (world.here(at), lowered) else { return Known::Unknown };
        world.asking(semantic, at, || {
            let session = Session::new(&ctx, ctx.node, &[]);
            session.value(e, None).map(Value::into_static).map_or(Known::Unknown, Known::Yes)
        })
    }

    fn attribute(&self, at: Leaf, attr: u16, semantic: &Semantic<'_>) -> Known<Value<'static>> {
        let world = self.0;
        let Some(ctx) = world.here(at) else { return Known::Unknown };
        world.asking(semantic, at, || run(&ctx, &VExpr::Attr(attr)))
    }
}

impl Host for Files<'_> {
    fn program(&self) -> Known<u32> {
        // Where shared answers are made, the linted file is its run unit.
        if !self.0.neutral.get() { return Known::Yes(0) }
        self.0.file(self.0.path).map_or(Known::Unknown, Known::Yes)
    }

    fn path(&self, file: u32) -> Known<PathBuf> {
        if file == 0 { return Known::Yes(self.0.path.to_owned()); }
        self.0.views.get(file.saturating_sub(1)).map_or(Known::Unknown, |view| Known::Yes(view.unit.path.to_path_buf()))
    }

    fn text(&self, path: &Path, _: &QueryContext) -> Known<Option<String>> {
        if path == self.0.path { return Known::Yes(Some(self.0.ctx.source.to_owned())); }
        let (text, hash) = match self.0.snapshot {
            Some(snapshot) => snapshot.text(self.0.revision(), path),
            None => super::reads::read_unrecorded(path),
        };
        super::reads::note(super::reads::Dep::Text(super::reads::dep_path(path), hash));
        Known::Yes(text.map(|text| text.to_string()))
    }

    fn is_file(&self, path: &Path, _: &QueryContext) -> Known<bool> {
        Known::Yes(path == self.0.path || self.probe_file(path))
    }

    fn is_dir(&self, path: &Path, _: &QueryContext) -> Known<bool> {
        Known::Yes(self.probe_dir(path))
    }

    fn configuration(&self, settings: &Settings, directory: &Path, load: &mut dyn FnMut() -> Result<Arc<Configuration>, ()>) -> Result<Arc<Configuration>, ()> {
        self.note_program_read();
        match self.0.snapshot {
            Some(snapshot) if self.shares(snapshot) => {
                let key = (self.0.revision(), settings as *const Settings as usize, directory.to_owned());
                Ok(snapshot.configuration(key, load)?.get())
            }
            _ => load(),
        }
    }

    fn package(&self, settings: &Settings, root: &Path, subpath: &str, conditions: &[&str],
        probe: &mut dyn FnMut() -> Result<Probe<PathBuf>, ()>) -> Result<Probe<PathBuf>, ()> {
        match self.0.snapshot {
            Some(snapshot) if self.shares(snapshot) => {
                let key = (self.0.revision(), settings as *const Settings as usize, root.to_owned(), subpath.into(),
                    conditions.iter().map(|&condition| Box::from(condition)).collect());
                snapshot.package(key, probe)
            }
            _ => probe(),
        }
    }

    fn link(&self, dir: &Path, _: &QueryContext) -> Known<Option<PathBuf>> {
        let target = match self.0.snapshot {
            Some(snapshot) => {
                let target = snapshot.link(self.0.revision(), dir);
                super::reads::note_link(dir, target.as_deref());
                target
            }
            None => super::reads::link_target(dir),
        };
        Known::Yes(target)
    }

    fn metadata(&self, path: &Path, question: &QueryContext) -> Result<Option<Arc<Json>>, ()> {
        let Some(snapshot) = self.0.snapshot.filter(|_| path != self.0.path) else {
            return parse_metadata(Host::text(self, path, question).known().ok_or(())?.as_deref());
        };
        let (text, hash) = snapshot.text(self.0.revision(), path);
        super::reads::note(super::reads::Dep::Text(super::reads::dep_path(path), hash));
        match text {
            Some(text) => snapshot.metadata(path, hash, &text).map(Some).ok_or(()),
            None => Ok(None),
        }
    }

    fn scope(&self, path: &Path, _: &QueryContext) -> Known<Option<ScopeRef>> {
        if path != self.0.path && !self.probe_file(path) { return Known::Yes(None); }
        self.0.file(path).map_or(Known::Unknown, |file| Known::Yes(Some(ScopeRef { file, scope: 0 })))
    }

    fn ambient(&self, _importer: u32, name: &str, classes: u64, question: &QueryContext) -> Known<Option<ScopeRef>> {
        self.note_program_read();
        if let Some(active) = self.0.question() { return self.ambient_with(name, classes, active.semantic); }
        let semantic = Semantic::new(self, &self.0.ctx.names, question);
        self.ambient_with(name, classes, &semantic)
    }

    fn discover(&self, request: &DiscoveryRequest, _: &QueryContext) -> Known<Vec<PathBuf>> {
        self.note_program_read();
        self.0.linter.discovered_with(request, self.0.snapshot)
    }
}

/// Whether `world`'s linted file opens a module scope of `classes` (see
/// [`Files::opens_scopes`]).
pub(super) fn opens_scopes<'a>(world: &'a LintWorld<'a>, classes: u64) -> bool {
    let files = Files(world);
    let question = QueryContext::once();
    let semantic = Semantic::new(&files, &world.ctx.names, &question);
    files.opens_scopes(0, classes, &semantic)
}

/// `unit`'s parts in a world over it alone, with its names: an older
/// version described with names is judged by them, and a later one
/// described from its words alone would count every word of each changed
/// statement as declared there.
pub(super) fn describe_alone<'a>(world: &'a LintWorld<'a>, unit: &super::units::Unit) -> crate::parts::FileParts {
    let names = world.on(0, world.ctx.tree.root).filter(|ctx| !ctx.names_resolving()).map(|ctx| ctx.names())
        .filter(|names| names.complete && names.failures.is_empty());
    world.linter.describe(unit, names, &publications(world, unit), module_declarations_hash(world))
}

/// What the world's file declares in its module scopes of `classes`: each
/// one's module name, source and classes. `None` when that cannot be told.
pub(super) fn module_declarations_alone<'a>(world: &'a LintWorld<'a>, classes: u64) -> Option<Vec<(String, Option<String>, u64)>> {
    let files = Files(world);
    let question = QueryContext::once();
    let semantic = Semantic::new(&files, &world.ctx.names, &question);
    let Known::Yes(declared) = files.module_declarations(0, classes, &semantic) else { return None };
    Some(declared.unwrap_or_default().into_iter().map(|(_, module)| (module.name, module.source, module.classes)).collect())
}

/// What the world's file declares in its module scopes, hashed: what an
/// ambient catalog takes from it. `None` when that cannot be told.
pub(super) fn module_declarations_hash<'a>(world: &'a LintWorld<'a>) -> Option<u64> {
    // Every catalog asks a profile's ambient scope classes.
    let classes = world.ctx.names.module_resolutions.iter()
        .flat_map(|profile| std::iter::once(&profile.settings).chain(profile.modes.iter().map(|mode| &mode.settings)))
        .fold(0, |classes, settings| classes | settings.ambient_scopes);
    let mut seen = module_declarations_alone(world, classes)?;
    seen.sort_unstable();
    let text: String = seen.iter().map(|(name, source, classes)| format!("{name}\0{}\0{classes}\n", source.as_deref().unwrap_or("\u{1}"))).collect();
    Some(super::reads::hash_bytes(text.as_bytes()))
}

/// What the world's file (`unit`) publishes, by name (`None`: names nobody
/// can list), with the publishing node. A publication counts only where its
/// condition may hold: every `export` statement carries the conditional
/// `export *` and `export default` ones, and a statement publishing names
/// it never exports would break every reader of them when it changes.
pub(super) fn publications<'a>(world: &'a LintWorld<'a>, unit: &super::units::Unit) -> Vec<(Option<String>, u32)> {
    let files = Files(world);
    let Some(index) = World::module_index(&files, 0, &world.ctx.names) else { return Vec::new() };
    index.published(unit.parsed.tree.root).into_iter()
        .filter(|(_, plan)| any_holds(world, &[(plan.node, plan.item.when)]))
        .map(|(name, plan)| (name.map(str::to_owned), plan.node)).collect()
}

fn text_list(texts: &[Box<str>]) -> Value<'static> {
    Value::list(texts.iter().map(|text| Value::text_copy(text)).collect())
}

impl Files<'_> {
    fn module_scopes_inner(self, scope: ScopeRef, semantic: &Semantic<'_>) -> Known<Vec<ScopeRef>> {
        let Some(path) = self.shared_layout(scope.file) else { return self.merged_scopes(scope, semantic) };
        let question = super::program::StableQuestion::Scopes { path, scope: scope.scope };
        let ask = |neutral: &Semantic<'_>| { let _ = self.module_scopes_inner(scope, neutral); };
        let shared = self.shared(question, &ask, &mut || match self.merged_scopes(scope, semantic) {
            Known::Yes(scopes) => Known::Yes(scopes.into_iter().map(Target::Scope).collect()),
            Known::Unknown => Known::Unknown,
        });
        let Known::Yes(targets) = shared else { return Known::Unknown };
        let scopes: Option<Vec<ScopeRef>> = targets.into_iter().map(|target| match target {
            Target::Scope(scope) => Some(scope),
            _ => None,
        }).collect();
        scopes.map_or(Known::Unknown, Known::Yes)
    }

    /// What the import graph of `at`'s project answers for file module
    /// `module`, the read recorded; `None` when the program is unknown,
    /// `Some(None)` when it does not hold the file.
    fn module_answer(&self, at: Leaf, module: ScopeRef, stop: Box<[Box<str>]>, ignore: Box<[Box<str>]>, exports: bool) -> Option<Option<Arc<super::module_graph::ModuleAnswer>>> {
        (*self).note_program_read();
        self.0.here(at)?;
        let Known::Yes(Some(selected)) = self.program_selected() else { return None };
        let path = World::path(self, module.file)?;
        let linter = self.0.linter;
        let settings = linter.names.settings_index(selected)?;
        let relative = linter.relative(path).to_string_lossy().replace('\\', "/").into();
        let ask = super::reads::ModuleAsk { root: super::reads::dep_path(&linter.root), settings, module: relative, stop, ignore, exports };
        let answer = linter.module_answer(&ask);
        super::reads::note(super::reads::Dep::Module(Arc::new(ask), super::module_graph::ModuleAnswer::hash(answer.as_deref())));
        Some(answer)
    }
}

/// One folder's specifiers as a closure walk resolved them: files of a
/// folder import the same modules, and each resolves twice per walk. The
/// first resolution fills the resolver's own memos; the second shows what
/// every later repeat spends of the budget, which they then spend without
/// resolving, so the walk stops where it would have. Their reads are
/// already the walk's.
#[derive(Default)]
struct FolderResolutions(crate::fx_hash::FxHashMap<Box<str>, (Option<PathBuf>, Option<u32>)>);

impl FolderResolutions {
    fn contains(&self, specifier: &str) -> bool {
        self.0.contains_key(specifier)
    }

    fn insert_measured(&mut self, specifier: &str, target: Option<PathBuf>, steps: u32) {
        self.0.insert(specifier.into(), (target, Some(steps)));
    }

    fn resolve(&mut self, specifier: &str, question: &QueryContext, mut resolve: impl FnMut() -> Result<Option<PathBuf>, ()>) -> Option<PathBuf> {
        let budget = &question.budget;
        match self.0.get_mut(specifier) {
            Some((target, Some(steps))) => {
                if budget.remaining() < *steps {
                    budget.exhaust();
                    return None;
                }
                for _ in 0..*steps { budget.step(); }
                target.clone()
            }
            Some((_, repeat @ None)) => {
                let before = budget.remaining();
                let target = resolve().ok()?;
                *repeat = Some(before - budget.remaining());
                target
            }
            // Only answers repeat: an unknown one (the budget, a question
            // still being answered) may come out otherwise when asked again.
            None => {
                let target = resolve().ok()?;
                self.0.insert(specifier.into(), (target.clone(), None));
                target
            }
        }
    }
}

/// What the world's file (`unit`) says of modules' names, from its module
/// items: syntax alone, no name resolves. Undecided conditions count as
/// holding, so an unknown use silences rather than reports.
pub(super) fn module_links<'a>(world: &'a LintWorld<'a>, unit: &'a super::units::Unit) -> super::module_graph::Links {
    let files = Files(world);
    let question = QueryContext::once();
    let tables = &world.ctx.names;
    let semantic = Semantic::new(&files, tables, &question);
    let tree = &unit.parsed.tree;
    let at = |node: u32| Leaf { target: Target::Node(NodeRef { file: 0, node }), frame: FrameId::ROOT };
    let holds = |node: u32, when: Option<u32>| when.is_none_or(|when| World::condition(&files, at(node), when, &semantic) != Known::Yes(false));
    let operand = |node: u32, operand: u32| match World::operand(&files, at(node), operand, &semantic) {
        Known::Yes(value) => value,
        Known::Unknown => Value::Null,
    };
    let name = |node: u32, id: u32| -> Option<Box<str>> {
        match operand(node, id) {
            Value::Str(text) => Some((&*text).into()),
            Value::Node(_, text) => Some((&*text).into()),
            _ => None,
        }
    };
    let opens_scope = |node: u32| tables.kinds.get(tree.node(node).matcher as usize)
        .is_some_and(|kind| kind.modules.items.iter().any(|item| matches!(item.action, Action::Scope { .. })));
    let top_level = |node: u32| {
        let mut owner = tree.parent(node);
        while let Some(at) = owner {
            if opens_scope(at) { return false }
            owner = tree.parent(at);
        }
        true
    };
    let mut links = super::module_graph::Links::default();
    for &node in &tree.order {
        let Some(kind) = tables.kinds.get(tree.node(node).matcher as usize) else { continue };
        if kind.modules.items.is_empty() { continue }
        // `export { a } from "x"` also binds `a`: a forward only reads it if
        // its own name is read.
        let forwards = kind.modules.items.iter().any(|item| matches!(item.action, Action::Exports { module: Some(_), .. }) && holds(node, item.when));
        for item in &kind.modules.items {
            match item.action {
                Action::Resolves { binding, module, imported, .. } if !forwards && holds(node, item.when) => {
                    if matches!(operand(node, binding), Value::Null) { continue }
                    let Some(source) = name(node, module) else { continue };
                    // Several names: the first is the one used; the rest read a
                    // module that lacks it (one assigning a whole value, read whole).
                    let used = match imported.map(|imported| operand(node, imported)) {
                        Some(Value::List(items)) => match items.first() {
                            Some(Value::Str(text)) => Some((&**text).into()),
                            Some(Value::Node(_, text)) => Some((&**text).into()),
                            _ => None,
                        },
                        Some(_) => imported.and_then(|imported| name(node, imported)),
                        None => None,
                    };
                    match used {
                        Some(imported) => links.uses.push((source, imported)),
                        None => links.whole.push(source),
                    }
                }
                Action::Scope { module: Some(module), .. } if holds(node, item.when) => links.whole.extend(name(node, module)),
                _ => {}
            }
        }
    }
    if let Some(index) = World::module_index(&files, 0, tables) {
        for (known, plan) in index.published(tree.root) {
            let Action::Exports { target, module, alias, .. } = plan.item.action else { continue };
            let node = plan.node;
            if !top_level(node) || !holds(node, plan.item.when) { continue }
            let published = || known.map(Box::<str>::from).or_else(|| alias.and_then(|alias| name(node, alias)));
            match (module, target) {
                (Some(module), None) => links.stars.extend(name(node, module)),
                (Some(module), Some(target)) => {
                    let (Some(source), Some(forwarded)) = (name(node, module), name(node, target)) else { continue };
                    links.forwards.extend(published().or_else(|| Some(forwarded.clone())).map(|name| (name, source, forwarded)));
                }
                (None, _) => links.published.extend(published()),
            }
        }
    }
    links.uses.sort_unstable();
    links.uses.dedup();
    links.published.sort_unstable();
    links.published.dedup();
    links.forwards.sort_unstable();
    links.forwards.dedup();
    links.stars.sort_unstable();
    links.stars.dedup();
    links
}

/// Whether some of `items` (a node of the world's file, and the condition
/// on it) holds there or cannot be decided.
pub(super) fn any_holds<'a>(world: &'a LintWorld<'a>, items: &[(u32, Option<u32>)]) -> bool {
    let files = Files(world);
    let question = QueryContext::once();
    let semantic = Semantic::new(&files, &world.ctx.names, &question);
    items.iter().any(|&(node, when)| {
        let at = Leaf { target: Target::Node(NodeRef { file: 0, node }), frame: FrameId::ROOT };
        when.is_none_or(|when| World::condition(&files, at, when, &semantic) != Known::Yes(false))
    })
}

/// `e`'s value on the context's node; unknown when the VM gives up.
fn run(ctx: &Ctx<'_>, e: &VExpr) -> Known<Value<'static>> {
    let session = Session::new(ctx, ctx.node, &[]);
    let value = session.value(e, None).map(Value::into_static);
    value.map_or(Known::Unknown, Known::Yes)
}

/// The leaf fact `key` is about, for traces.
#[cfg(feature = "work")]
fn fact_leaf(key: &FactKey) -> Option<Leaf> {
    match key {
        FactKey::Trait(leaf, _) | FactKey::Optional(leaf) | FactKey::Closed(leaf) | FactKey::MemberKey(leaf, _) | FactKey::Members(leaf) => Some(*leaf),
        FactKey::Accepts(..) => None,
    }
}

/// Fact `key` in words, for `DXLINT_TRACE_MATCH`.
#[cfg(feature = "work")]
fn fact_label(key: &FactKey, semantic: &Semantic<'_>) -> String {
    let at = |leaf: Leaf| semantic.values().census_leaf(leaf).2;
    match key {
        FactKey::Trait(leaf, id) => format!("trait {id} of {}", at(*leaf)),
        FactKey::Optional(leaf) => format!("optional {}", at(*leaf)),
        FactKey::Closed(leaf) => format!("closed {}", at(*leaf)),
        FactKey::MemberKey(leaf, member) => format!("{member:?} of {}", at(*leaf)),
        FactKey::Members(leaf) => format!("members of {}", at(*leaf)),
        FactKey::Accepts(..) => "accepts".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::question::{FrameId, NodeRef, QueryContext, ScopeRef};
    use crate::engine::{reads, tests::linter};

    fn with_world<T>(linter: &super::super::Linter, f: impl FnOnce(Files<'_>) -> T) -> T {
        with_source_world(linter, Path::new("/root/main.t"), "()", f)
    }

    fn with_source_world<T>(linter: &super::super::Linter, path: &Path, source: &str, f: impl FnOnce(Files<'_>) -> T) -> T {
        with_snapshot_world(linter, path, source, None, f)
    }

    fn with_snapshot_world<T>(linter: &super::super::Linter, path: &Path, source: &str, snapshot: Option<&super::super::program::Snapshot>, f: impl FnOnce(Files<'_>) -> T) -> T {
        let tree = linter.grammar.parse_tree_with(0, source, None, None);
        let lines = crate::line_index::LineIndex::new(source);
        let memo = Default::default();
        let reindented = Default::default();
        let rel = linter.relative(path);
        let file = rel.to_string_lossy();
        let ctx = linter.tree_ctx(0, &tree, (source, &lines, &file), &memo, &reindented, None);
        let world = match snapshot {
            Some(snapshot) => LintWorld::in_run(linter, path, ctx, snapshot),
            None => LintWorld::new(linter, path, ctx),
        };
        f(Files(&world))
    }

    #[test]
    fn program_catalog_reuses_declarations_across_questions_and_worlds_then_invalidates() {
        let mut linter = linter(r#"
            module_resolution program {
                config {
                    files ["catalog.json"]
                    format jsonc
                    source_files "files"
                }
                extensions [".t"]
                ambient_scopes [ambient]
                search [ambient]
            }
            in paren {
                scope module
                uses module_resolution program
                when text == "(library)" { scope ambient named "shared" }
                when text == "(unsaved)" { scope ambient named "local" }
            }
        "#);
        linter.enable_profile();
        let profile = linter.profile.as_ref().unwrap();
        let root = Path::new("/root/catalog-reuse");
        let main = root.join("main.t");
        let next = root.join("next.t");
        let library = root.join("library.t");
        let config = root.join("catalog.json");
        reads::set_buffer(&main, "()");
        reads::set_buffer(&next, "()");
        reads::set_buffer(&library, "(library)");
        let inputs = r#"{"files":["library.t","main.t","next.t"]}"#;
        reads::set_buffer(&config, inputs);
        let classes = linter.names.vocabulary.scope_class("ambient");
        with_source_world(&linter, &main, "()", |files| {
            let question = QueryContext::default();
            let semantic = Semantic::new(&files, &linter.names, &question);
            let Known::Yes(Some(scope)) = files.ambient_with("shared", classes, &semantic) else { panic!("ambient declaration exists") };
            assert_eq!(World::text(&files, scope.file), Some("(library)"));
            let remaining = question.budget.remaining();
            for _ in 0..20 {
                assert_eq!(files.ambient_with("shared", classes, &semantic), Known::Yes(Some(scope)));
            }
            assert_eq!(question.budget.remaining(), remaining, "completed catalog is not repeated question work");
            assert_eq!(super::super::Profile::get(&profile.program_catalogue_builds), 1);
            assert_eq!(super::super::Profile::get(&profile.catalogue_read_validations), 0, "freshly built catalog needs no reread");
        });
        with_source_world(&linter, &next, "()", |files| {
            files.0.file(&main).unwrap();
            let mut question = QueryContext::default();
            question.budget = crate::names::question::Budget::new(0);
            let semantic = Semantic::new(&files, &linter.names, &question);
            let Known::Yes(Some(scope)) = files.ambient_with("shared", classes, &semantic) else { panic!("shared catalog is available without rebuilding") };
            assert_eq!(World::text(&files, scope.file), Some("(library)"), "shared descriptors must not retain another world's file ids");
            for _ in 0..20 {
                assert_eq!(files.ambient_with("shared", classes, &semantic), Known::Yes(Some(scope)));
            }
            assert_eq!(super::super::Profile::get(&profile.program_catalogue_builds), 1);
            assert_eq!(super::super::Profile::get(&profile.catalogue_read_validations), 1, "a shared catalog is validated once for this world");
        });
        let snapshot = super::super::program::Snapshot::default();
        for path in [&main, &next].into_iter().cycle().take(20) {
            let (_, dependencies) = reads::track(|| with_snapshot_world(&linter, path, "()", Some(&snapshot), |files| {
                let mut question = QueryContext::default();
                question.budget = crate::names::question::Budget::new(0);
                let semantic = Semantic::new(&files, &linter.names, &question);
                let Known::Yes(Some(scope)) = files.ambient_with("shared", classes, &semantic) else { panic!("run snapshot crosses files without rebuilding") };
                assert_eq!(World::text(&files, scope.file), Some("(library)"));
            }));
            assert!(!dependencies.is_empty());
        }
        assert_eq!(super::super::Profile::get(&profile.program_catalogue_builds), 1);
        assert_eq!(super::super::Profile::get(&profile.catalogue_read_validations), 2, "twenty new worlds in one run share one validation");
        for (source, present) in [("(unsaved)", true), ("()", false)] {
            with_snapshot_world(&linter, &main, source, Some(&snapshot), |files| {
                let question = QueryContext::default();
                let semantic = Semantic::new(&files, &linter.names, &question);
                let Known::Yes(answer) = files.ambient_with("local", classes, &semantic) else { panic!("provided file text is known") };
                assert_eq!(answer.is_some(), present, "the caller's text must not be replaced by a shared disk snapshot");
            });
        }
        for (metadata, present) in [(r#"{"files":["main.t","next.t"]}"#, false), (inputs, true)] {
            reads::set_buffer(&config, metadata);
            with_source_world(&linter, &main, "()", |files| {
                let question = QueryContext::default();
                let semantic = Semantic::new(&files, &linter.names, &question);
                let Known::Yes(answer) = files.ambient_with("shared", classes, &semantic) else { panic!("changed project inputs are known") };
                assert_eq!(answer.is_some(), present);
            });
        }
        reads::set_buffer(&library, "(changed)");
        linter.invalidate(std::slice::from_ref(&library));
        with_snapshot_world(&linter, &main, "()", Some(&snapshot), |files| {
            let question = QueryContext::default();
            let semantic = Semantic::new(&files, &linter.names, &question);
            assert_eq!(files.ambient_with("shared", classes, &semantic), Known::Yes(None));
        });
        reads::set_buffer(&library, "(library)");
        with_source_world(&linter, &main, "()", |files| {
            let mut bounded = QueryContext::default();
            bounded.budget = crate::names::question::Budget::new(0);
            let semantic = Semantic::new(&files, &linter.names, &bounded);
            assert_eq!(files.ambient_with("shared", classes, &semantic), Known::Unknown);
            let question = QueryContext::default();
            let semantic = Semantic::new(&files, &linter.names, &question);
            let Known::Yes(Some(scope)) = files.ambient_with("shared", classes, &semantic) else { panic!("unknown catalog is retried") };
            assert_eq!(World::text(&files, scope.file), Some("(library)"));
        });
        for path in [&main, &next, &library, &config] { reads::drop_buffer(path); }
    }

    #[test]
    fn unknown_scope_conditions_cannot_publish_partial_names_or_catalogs() {
        thread_local! { static CALLS: Cell<u32> = const { Cell::new(0) }; }
        static QUERY: crate::semantic::queries::QueryFunction = crate::semantic::queries::QueryFunction {
            name: "unresolved_scope",
            arity: 1,
            call: |_, _, _| {
                CALLS.with(|calls| calls.set(calls.get() + 1));
                Known::Unknown
            },
        };
        CALLS.with(|calls| calls.set(0));
        let mut linter = linter(r#"
            module_resolution program {
                config {
                    files ["catalog.json"]
                    format jsonc
                    source_files "files"
                }
                extensions [".t"]
                ambient_scopes [ambient]
            }
            in paren {
                scope module
                uses module_resolution program
                when text == "(library)" { scope ambient named "shared" }
            }
        "#);
        for condition in &mut linter.compiled_mut().names.conditions {
            let original = condition.lowered.take().unwrap();
            condition.lowered.set(VExpr::Binary(crate::config::ast::BinOp::And,
                Box::new(original), Box::new(VExpr::QueryCall(crate::semantic::queries::test_query_id(&QUERY), None,
                    Box::new([VExpr::Builtin(crate::expr::Builtin::Node)]))))).unwrap();
        }
        let root = Path::new("/root/catalog-unknown");
        let main = root.join("main.t");
        let library = root.join("library.t");
        let config = root.join("catalog.json");
        reads::set_buffer(&main, "()");
        reads::set_buffer(&library, "(library)");
        reads::set_buffer(&config, r#"{"files":["library.t","main.t"]}"#);
        let classes = linter.names.vocabulary.scope_class("ambient");
        let mut previous = 0;
        for _ in 0..2 {
            with_source_world(&linter, &main, "()", |files| {
                let question = QueryContext::default();
                let semantic = Semantic::new(&files, &linter.names, &question);
                assert_eq!(files.ambient_with("shared", classes, &semantic), Known::Unknown);
                let calls = CALLS.with(Cell::get);
                assert!(calls > previous, "a new world must retry incomplete names");
                assert_eq!(files.ambient_with("shared", classes, &semantic), Known::Unknown);
                previous = calls;
            });
        }
        for path in [&main, &library, &config] { reads::drop_buffer(path); }
    }

    #[test]
    fn reentrant_queries_in_fresh_frames_share_the_question_depth_bound() {
        fn reenter<'a>(world: &'a LintWorld<'a>, semantic: &Semantic<'_>, at: Leaf, remaining: u32) -> Known<bool> {
            world.asking(semantic, at, || world.semantic_query(0, 0, Uncertainty::Strict, |semantic, at| {
                if remaining == 0 { return Known::Yes(true) }
                let frame = semantic.question.bind(at.frame, NodeRef::here(0), None, None);
                reenter(world, semantic, Leaf { frame, ..at }, remaining - 1)
            }))
        }
        let linter = linter("");
        with_world(&linter, |files| {
            let question = QueryContext::default();
            let semantic = Semantic::new(&files, &linter.names, &question);
            let at = Leaf { target: Target::Node(NodeRef::here(0)), frame: FrameId::ROOT };
            assert_eq!(reenter(files.0, &semantic, at, 2), Known::Yes(true));
            assert_eq!(reenter(files.0, &semantic, at, crate::names::question::Budget::DEPTH + 1), Known::Unknown);
            assert!(files.0.question().is_none());
        });
    }

    #[test]
    fn unknowns_the_semantic_layer_is_answered_leave_the_strict_evaluation_around_it_known() {
        let linter = linter("");
        with_world(&linter, |files| {
            let question = QueryContext::default();
            let semantic = Semantic::new(&files, &linter.names, &question);
            let at = Leaf { target: Target::Node(NodeRef::here(0)), frame: FrameId::ROOT };
            // A strict query runs its semantic work inside the reader's
            // evaluation; that work hears the unknown condition as its answer.
            let reader = files.0.asking(&semantic, at, || {
                assert_eq!(files.0.asking(&semantic, at, || Known::<bool>::Unknown), Known::Unknown);
                Known::Yes(true)
            });
            assert_eq!(reader, Known::Yes(true));
            // A plain read of something unknown still makes it unknown.
            let reader = files.0.asking(&semantic, at, || { files.0.mark_unknown(); Known::Yes(true) });
            assert_eq!(reader, Known::Unknown);
        });
    }

    #[test]
    fn unknown_trait_answers_keep_name_conditions_unknown() {
        let linter = linter(r#"
            in str fits good
            in paren {
                unwraps it
                fits conditional when node could good
            }
        "#);
        with_world(&linter, |files| {
            let tree = files.tree(0).unwrap();
            let matcher = linter.grammar.matcher("paren").unwrap();
            let node = tree.order.iter().copied().find(|&node| tree.node(node).matcher == matcher).unwrap();
            let at = Leaf { target: Target::Node(NodeRef::here(node)), frame: FrameId::ROOT };
            let question = QueryContext::default();
            let semantic = Semantic::new(&files, &linter.names, &question);
            let trait_id = linter.names.vocabulary.traits.iter().position(|name| name == "conditional").unwrap() as u16;
            assert_eq!(semantic.values().fits(at, trait_id), Known::Unknown);
        });
    }

    #[test]
    fn complete_root_semantic_attributes_reuse_query_answers() {
        for shaped in [false, true] {
            let mut linter = linter("");
            let matcher = linter.grammar.matcher("paren").unwrap();
            let query = crate::semantic::queries::lookup_function("name_role_classes").unwrap();
            let attr = 1;
            linter.compiled_mut().attrs = crate::expr::Attributes::new(vec![
                crate::expr::Attr {
                    name: "classes".into(),
                    defs: vec![(matcher, crate::expr::CExpr::QueryCall(query, None, vec![
                        crate::expr::CExpr::Builtin(crate::expr::Builtin::Node), crate::expr::CExpr::Const(Value::from("declaration")),
                    ]).into(), 1)],
                },
                crate::expr::Attr { name: "alias".into(), defs: vec![(matcher, crate::expr::CExpr::Attr(0).into(), 2)] },
            ], &[], &linter.grammar);
            linter.profile = Some(super::super::new_profile(linter.grammar.matchers.len(), linter.rules.len()));
            let expression = crate::expr::CExpr::Attr(attr);
            if shaped {
                let compiled = linter.compiled_mut();
                compiled.attrs.shape_records(&compiled.grammar, vec![(crate::vm::KindSet::all(compiled.grammar.matchers.len()), &expression)]);
            }
            with_world(&linter, |files| {
                let tree = files.tree(0).unwrap();
                let matcher = linter.grammar.matcher("paren").unwrap();
                let node = tree.order.iter().copied().find(|&node| tree.node(node).matcher == matcher).unwrap();
                let ctx = files.0.on(0, node).unwrap();
                let read = || Session::new(&ctx, node, &[]).value(&VExpr::Attr(attr), None).map(Value::into_static);
                assert_eq!(read(), Some(Value::Null));
                let calls = &linter.profile.as_ref().unwrap().semantic_queries["name_role_classes"].calls;
                assert_eq!(super::super::Profile::get(calls), 1);
                assert_eq!(read(), Some(Value::Null));
                assert_eq!(super::super::Profile::get(calls), 1, "shaped={shaped}");
            });
        }
    }

    #[test]
    fn incomplete_root_attributes_are_computed_once() {
        thread_local! { static ATTEMPTS: Cell<u32> = const { Cell::new(0) }; }
        static QUERY: crate::semantic::queries::QueryFunction = crate::semantic::queries::QueryFunction {
            name: "unknowable",
            arity: 1,
            call: |_, _, _| ATTEMPTS.with(|attempts| {
                attempts.set(attempts.get() + 1);
                Known::Unknown
            }),
        };
        for shaped in [false, true] {
            ATTEMPTS.with(|attempts| attempts.set(0));
            let mut linter = linter("");
            let matcher = linter.grammar.matcher("paren").unwrap();
            linter.compiled_mut().attrs = crate::expr::Attributes::new(vec![crate::expr::Attr {
                name: "answer".into(),
                defs: vec![(matcher, crate::expr::CExpr::Nullish(
                    Box::new(crate::expr::CExpr::QueryCall(crate::semantic::queries::test_query_id(&QUERY), None, vec![crate::expr::CExpr::Builtin(crate::expr::Builtin::Node)])),
                    Box::new(crate::expr::CExpr::Const(Value::Bool(true))),
                ).into(), 1)],
            }], &[], &linter.grammar);
            if shaped {
                let compiled = linter.compiled_mut();
                compiled.attrs.shape_records(&compiled.grammar, vec![(crate::vm::KindSet::all(compiled.grammar.matchers.len()), &crate::expr::CExpr::Attr(0))]);
            }
            with_world(&linter, |files| {
                let tree = files.tree(0).unwrap();
                let node = tree.order.iter().copied().find(|&node| tree.node(node).matcher == matcher).unwrap();
                let ctx = files.0.on(0, node).unwrap();
                let read = || Session::new(&ctx, node, &[]).value(&VExpr::Attr(0), None).map(Value::into_static);
                for _ in 0..3 { assert_eq!(read(), Some(Value::Bool(true))) }
                assert_eq!(ATTEMPTS.with(Cell::get), 1, "shaped={shaped}");
            });
        }
    }

    #[test]
    fn trait_attributes_do_not_reuse_root_answers_inside_conditions() {
        let linter = linter(r#"
            in str fits good
            in paren {
                unwraps it
                let answer node could good
                let alias answer
                fits conditional when alias
            }
        "#);
        with_world(&linter, |files| {
            let tree = files.tree(0).unwrap();
            let matcher = linter.grammar.matcher("paren").unwrap();
            let node = tree.order.iter().copied().find(|&node| tree.node(node).matcher == matcher).unwrap();
            let at = Leaf { target: Target::Node(NodeRef::here(node)), frame: FrameId::ROOT };
            let ctx = files.0.here(at).unwrap();
            let condition = linter.names.conditions[0].lowered.get().unwrap();
            assert_eq!(Session::new(&ctx, node, &[]).holds_on(node, condition), Some(false));
            let question = QueryContext::default();
            let semantic = Semantic::new(&files, &linter.names, &question);
            let trait_id = linter.names.vocabulary.traits.iter().position(|name| name == "conditional").unwrap() as u16;
            assert_eq!(semantic.values().fits(at, trait_id), Known::Unknown);
        });
    }

    #[test]
    fn unit_vm_uses_the_target_file_and_keeps_stable_file_ids() {
        let linter = linter(r#"
            in paren {
                let identity text
                fits marked when text == "(leaf)"
                fits viewed in module when text == "(leaf)"
                scope module named text
            }
        "#);
        let path = Path::new("/root/unit-vm.t");
        reads::set_buffer(path, "(leaf)");
        with_world(&linter, |files| {
            let file = files.0.file(path).expect("unit loads");
            assert_ne!(file, 0);
            assert_eq!(files.0.file(path), Some(file));
            let tree = files.tree(file).expect("unit tree");
            let node = tree.order.iter().copied().find(|&node| tree.node(node).matcher == linter.grammar.matcher("paren").unwrap()).unwrap();
            let at = Leaf { target: Target::Node(NodeRef { file, node }), frame: FrameId::ROOT };
            let q = QueryContext::default();
            let semantic = Semantic::new(&files, &linter.names, &q);
            let scope = files.names(file).unwrap().scopes.iter().position(|scope| scope.node == node).unwrap() as u32;
            let frame = q.bind(FrameId::ROOT, NodeRef { file, node }, None, Some(vec![]));
            let scoped = Leaf { target: Target::Scope(ScopeRef { file, scope }), frame };
            let trait_id = linter.names.vocabulary.traits.iter().position(|name| name == "marked").unwrap() as u16;
            for subject in [at, scoped] {
                assert_eq!(semantic.values().fits(subject, trait_id), Known::Yes(true));
                assert_eq!(files.condition(subject, 0, &semantic), Known::Yes(true));
                let Known::Yes(operand) = files.operand(subject, 0, &semantic) else { panic!("operand answers") };
                assert_eq!(operand.text(), "(leaf)");
                let Known::Yes(value) = files.attribute(subject, 0, &semantic) else { panic!("attribute answers") };
                assert_eq!(value.text(), "(leaf)");
            }
            let viewed = linter.names.vocabulary.trait_bit("viewed");
            assert!(!files.0.query(file, node, &crate::names::Value::Path(vec![]), crate::config::ast::Quantifier::Could, viewed));
            assert_eq!(files.0.asking(&semantic, scoped, || Known::Yes(files.0.query(file, node, &crate::names::Value::Path(vec![]), crate::config::ast::Quantifier::Could, viewed))), Known::Yes(true));
            assert_eq!(files.0.asking(&semantic, scoped, || files.0.semantic_query(file, node, Uncertainty::Strict, |_, nested| Known::Yes(nested))), Known::Yes(scoped));
            let other = tree.root;
            assert_eq!(files.0.asking(&semantic, scoped, || files.0.semantic_query(file, other, Uncertainty::Strict, |_, nested| Known::Yes(nested))), Known::Yes(Leaf { target: Target::Node(NodeRef { file, node: other }), frame }));
            assert_eq!(files.0.asking(&semantic, scoped, || files.0.semantic_query(0, 0, Uncertainty::Strict, |_, nested| Known::Yes(nested.frame))), Known::Yes(FrameId::ROOT));
            let nodeless = Leaf { target: Target::Traits(0), frame };
            assert_eq!(files.condition(nodeless, 0, &semantic), Known::Unknown);
            assert_eq!(files.0.asking(&semantic, nodeless, || files.0.semantic_query(file, node, Uncertainty::Strict, |_, nested| Known::Yes(nested.frame))), Known::Yes(FrameId::ROOT));
            assert_eq!(World::text(&files, 0), Some("()"));
        });
        reads::drop_buffer(path);
    }

    #[test]
    fn loaded_units_share_names_and_replace_them_with_changed_text() {
        let linter = linter("in paren scope module");
        let path = Path::new("/root/shared-unit-names.t");
        reads::set_buffer(path, "(first)");
        with_world(&linter, |first| {
            let file = first.0.file(path).unwrap();
            let names = first.names(file).unwrap();
            assert_eq!(names.scopes.len(), 1);
            with_world(&linter, |second| {
                let file = second.0.file(path).unwrap();
                assert!(std::ptr::eq(names, second.names(file).unwrap()));
            });
            reads::set_buffer(path, "(second) (third)");
            with_world(&linter, |changed| {
                let file = changed.0.file(path).unwrap();
                let replacement = changed.names(file).unwrap();
                assert!(!std::ptr::eq(names, replacement));
                assert_eq!(replacement.scopes.len(), 2);
            });
        });
        reads::drop_buffer(path);
    }

    #[test]
    fn work_depends_on_the_statements_it_stepped_into_not_on_reaching_the_file() {
        let linter = linter("in paren fits marked");
        let path = Path::new("/root/unit-parts.t");
        reads::set_buffer(path, "(first) (second)");
        let deps = with_world(&linter, |files| {
            let (_, reached) = reads::track(|| files.0.file(path).expect("unit loads"));
            assert!(reached.is_empty());
            let file = files.0.file(path).unwrap();
            files.names(file).expect("names resolve");
            let tree = files.tree(file).unwrap();
            let first = tree.order.iter().copied().find(|&node| tree.node(node).matcher == linter.grammar.matcher("paren").unwrap()).unwrap();
            let at = Leaf { target: Target::Node(NodeRef { file, node: first }), frame: FrameId::ROOT };
            reads::track(|| files.note_entered(at)).1
        });
        assert!(deps.any(&mut |dep| matches!(dep, reads::Dep::Part(parts, _) if *parts.path == *path)));
        // A statement added elsewhere leaves the read standing...
        reads::set_buffer(path, "(first) (second) (third)");
        assert!(!linter.is_stale(&linter.invalidate(&[path.to_owned()]), &deps));
        // ...a change to the statement read does not.
        reads::set_buffer(path, "(changed) (second)");
        assert!(linter.is_stale(&linter.invalidate(&[path.to_owned()]), &deps));
        reads::drop_buffer(path);
    }

    #[test]
    fn changed_units_are_replaced() {
        let linter = linter("in paren fits marked");
        let path = Path::new("/root/unit-cache.t");
        reads::set_buffer(path, "(before)");
        let first = linter.unit(path, None).unwrap();
        let second = linter.unit(path, None).unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        reads::set_buffer(path, "(after)");
        linter.invalidate(&[path.to_owned()]);
        with_world(&linter, |files| {
            let file = files.0.file(path).expect("unit reloads");
            assert_eq!(World::text(&files, file), Some("(after)"));
        });
        reads::drop_buffer(path);
    }

    #[test]
    fn stale_scans_judge_only_the_changed_files() {
        let linter = linter("in paren fits marked");
        let (declares, other, pattern) = (
            Path::new("/root/scan-declares.unknown"),
            Path::new("/root/scan-other.t"),
            Path::new("/root/scan-pattern.t"),
        );
        reads::set_buffer(declares, "()");
        reads::set_buffer(other, "()");
        reads::set_buffer(pattern, "()");
        let text = |path: &Path| reads::Dep::Text(reads::dep_path(path), reads::read_unrecorded(path).1);
        let scan = reads::Scan {
            files: std::sync::Arc::new(reads::Reads { deps: vec![text(declares), text(other), text(pattern)], ..Default::default() }),
            test: reads::ScanTest::Global { name: "G".into(), hints: Box::new([]) },
        };
        let deps = reads::Reads { scans: vec![std::sync::Arc::new(scan)], ..Default::default() };
        // `declares` now spells G (and cannot be shown not to declare it),
        // but only `other` is reported changed.
        reads::set_buffer(declares, "(G)");
        reads::set_buffer(other, "( )");
        reads::set_buffer(pattern, "(G)");
        assert!(!linter.is_stale(&linter.invalidate(&[other.to_owned()]), &deps));
        // A pattern-layer file whose language declares no globals cannot publish G.
        assert!(!linter.is_stale(&linter.invalidate(&[pattern.to_owned()]), &deps));
        assert!(linter.is_stale(&linter.invalidate(&[declares.to_owned()]), &deps));
        for path in [declares, other, pattern] { reads::drop_buffer(path) }
    }

    #[test]
    fn quantified_trait_answers_survive_unrelated_unknown_alternatives_on_a_cold_ask() {
        let linter = linter(r#"
            in .t match incomplete /u/ {
                fits good when node always mystery
                fits mystery when node always mystery
            }
            in .t match complete /a/ { fits good }
            in .t match known left:incomplete "|" right:complete {
                unwraps left | right
                rule proven { when node could good; warn "proven" }
            }
            in .t match unknown left:incomplete "&" right:incomplete {
                unwraps left | right
                rule unproven { when node could good; warn "unknown proven" }
            }
        "#);
        let messages = |text| crate::engine::tests::lint(&linter, text).into_iter().map(|d| d.message).collect::<Vec<_>>();
        assert_eq!(messages("u|a"), ["proven"], "a known good alternative decides `could` on the first ask");
        assert!(messages("u&u").is_empty(), "only unknown alternatives prove nothing");
    }

    #[test]
    fn a_run_reads_each_unit_once_and_replays_its_text_read() {
        let linter = linter("in paren fits marked");
        let path = Path::new("/root/run-unit.t");
        reads::set_buffer(path, "(before)");
        let run = super::super::program::Snapshot::default();
        let first = linter.unit(path, Some(&run)).unwrap();
        reads::set_buffer(path, "(after)");
        let (again, deps) = reads::track(|| linter.unit(path, Some(&run)).unwrap());
        assert!(std::sync::Arc::ptr_eq(&first, &again), "a run keeps the unit it validated");
        let first_hash = reads::hash_bytes(first.text.as_bytes());
        assert!(deps.any(&mut |dep| matches!(dep, reads::Dep::Text(p, hash) if **p == *path && *hash == first_hash)));
        assert!(deps.any(&mut |dep| !linter.holds(dep)), "the replayed read still detects the edit for caching");
        let fresh = linter.unit(path, Some(&super::super::program::Snapshot::default())).unwrap();
        assert_eq!(&*fresh.text, "(after)");
        linter.invalidate(&[path.to_owned()]);
        assert_eq!(&*linter.unit(path, Some(&run)).unwrap().text, "(after)", "invalidation ends the run's snapshot");
        reads::drop_buffer(path);
    }

    #[test]
    fn a_carried_run_rereads_only_what_invalidations_since_changed() {
        let linter = linter("in paren fits marked");
        let (kept, edited) = (Path::new("/root/carry-kept.t"), Path::new("/root/carry-edited.t"));
        reads::set_buffer(kept, "(kept)");
        reads::set_buffer(edited, "(edited)");
        let run = linter.run();
        for path in [kept, edited] { linter.unit(path, Some(&run.programs)).unwrap(); }
        // Only invalidated files count as changed: the carried run keeps
        // its read of the other one.
        reads::set_buffer(kept, "(kept, unannounced)");
        reads::set_buffer(edited, "(edited again)");
        linter.invalidate(&[edited.to_owned()]);
        let next = linter.run_after(Some(run.carried()));
        assert_eq!(&*linter.unit(kept, Some(&next.programs)).unwrap().text, "(kept)");
        assert_eq!(&*linter.unit(edited, Some(&next.programs)).unwrap().text, "(edited again)");
        // A run older than the invalidations still kept carries nothing.
        let stale = next.carried();
        for _ in 0..=super::super::INVALIDATIONS_KEPT { linter.invalidate(&[]); }
        let fresh = linter.run_after(Some(stale));
        assert_eq!(&*linter.unit(kept, Some(&fresh.programs)).unwrap().text, "(kept, unannounced)");
        reads::drop_buffer(kept);
        reads::drop_buffer(edited);
    }

    #[test]
    fn program_profile_selection_is_a_recorded_world_snapshot() {
        let linter = linter(r#"
            module_resolution program {
                config {
                    files ["world-selection.json"]
                    format jsonc
                    options "compilerOptions"
                }
                when resolution.config.variant == "chosen" {
                    star_excludes ["chosen"]
                }
            }
            in paren {
                scope module
                uses module_resolution program
            }
        "#);
        let config = Path::new("/root/world-selection.json");
        reads::set_buffer(config, r#"{"compilerOptions":{"variant":"chosen"}}"#);
        with_world(&linter, |files| {
            let mut question = QueryContext::default();
            question.budget = crate::names::question::Budget::new(0);
            let semantic = Semantic::new(&files, &linter.names, &question);
            assert_eq!(files.global_scopes(0, "x", &semantic), Known::Yes(vec![ScopeRef { file: 0, scope: 0 }]));
            let Known::Yes(Some(selected)) = files.program_selected() else { panic!("root selection is not question work") };
            assert_eq!(selected.star_excludes, [Box::<str>::from("chosen")]);
            reads::set_buffer(config, r#"{"compilerOptions":{"variant":"other"}}"#);
            let (answer, dependencies) = reads::track(|| files.program_selected());
            let Known::Yes(Some(repeated)) = answer else { panic!("completed root selection remains available") };
            assert!(std::ptr::eq(selected, repeated));
            assert!(dependencies.any(&mut |dep| !linter.holds(dep)));
        });
        with_world(&linter, |files| {
            let Known::Yes(Some(selected)) = files.program_selected() else { panic!("next world selects its own mode") };
            assert!(selected.star_excludes.is_empty());
        });
        reads::drop_buffer(config);
    }

    #[test]
    fn program_inputs_are_a_recorded_world_snapshot_not_question_work() {
        let linter = linter(r#"
            module_resolution program {
                config {
                    files ["world-inputs.json"]
                    format jsonc
                    source_files "files"
                }
                extensions [".t"]
            }
            in paren {
                scope module
                uses module_resolution program
            }
        "#);
        let config = Path::new("/root/world-inputs.json");
        let library = Path::new("/root/world-inputs-library.t");
        reads::set_buffer(config, r#"{"files":["world-inputs-library.t"]}"#);
        reads::set_buffer(library, "(library)");
        with_world(&linter, |files| {
            let file = files.0.file(library).unwrap();
            let question = QueryContext::default();
            let semantic = Semantic::new(&files, &linter.names, &question);
            let Known::Yes(Some(selected)) = files.selected(files.file_leaf(0).unwrap(), &semantic) else { panic!("program settings exist") };
            let mut bounded = QueryContext::default();
            bounded.budget = crate::names::question::Budget::new(0);
            let semantic = Semantic::new(&files, &linter.names, &bounded);
            let expected = Known::Yes(vec![ScopeRef { file, scope: 0 }, ScopeRef { file: 0, scope: 0 }]);
            let at = files.file_leaf(0).unwrap();
            assert_eq!(files.0.asking(&semantic, at, || files.roots(selected, "x")), expected);
            reads::set_buffer(config, r#"{"files":[]}"#);
            let (answer, dependencies) = reads::track(|| files.0.asking(&semantic, at, || files.roots(selected, "x")));
            assert_eq!(answer, expected);
            assert!(dependencies.any(&mut |dep| !linter.holds(dep)));
        });
        with_world(&linter, |files| {
            let question = QueryContext::default();
            let semantic = Semantic::new(&files, &linter.names, &question);
            assert_eq!(files.global_scopes(0, "x", &semantic), Known::Yes(vec![ScopeRef { file: 0, scope: 0 }]));
        });
        for path in [config, library] { reads::drop_buffer(path); }
    }

    #[test]
    fn foreign_queries_keep_program_settings_and_their_relative_importer() {
        let linter = linter(r#"
            module_resolution program {
                config {
                    files ["world-program.json"]
                    format jsonc
                    source_files "files"
                }
                extensions [".t"]
                candidates ["{{dir}}/{{name}}{{ext}}"]
                ambient_scopes [ambient]
                star_excludes ["program-only"]
                search [relative, ambient]
            }
            module_resolution foreign { search [] }
            in paren {
                scope module
                when text == "()" { uses module_resolution program }
                when text != "()" { uses module_resolution foreign }
                when text == "(library)" || text == "(foreign)" { scope ambient named "shared" }
            }
        "#);
        let config = Path::new("/root/world-program.json");
        let library = Path::new("/root/world-program-library.t");
        let foreign = Path::new("/root/world-program-foreign/importer.t");
        let target = Path::new("/root/world-program-foreign/target.t");
        reads::set_buffer(config, r#"{"files":["world-program-library.t"]}"#);
        reads::set_buffer(library, "(library)");
        reads::set_buffer(foreign, "(foreign)");
        reads::set_buffer(target, "(target)");
        with_world(&linter, |files| {
            let file = files.0.file(foreign).unwrap();
            let library_file = files.0.file(library).unwrap();
            let tree = files.tree(file).unwrap();
            let node = tree.order.iter().copied().find(|&node| tree.node(node).matcher == linter.grammar.matcher("paren").unwrap()).unwrap();
            let at = Leaf { target: Target::Node(NodeRef { file, node }), frame: FrameId::ROOT };
            let question = QueryContext::default();
            let semantic = Semantic::new(&files, &linter.names, &question);
            assert_eq!(files.global_scopes(file, "x", &semantic), Known::Yes(vec![ScopeRef { file: library_file, scope: 0 }, ScopeRef { file: 0, scope: 0 }]));
            assert_eq!(files.module_star_excludes(ScopeRef { file, scope: 0 }, "program-only", &semantic), Known::Yes(true));
            assert_eq!(files.module(files.file_leaf(0).unwrap(), "./target", &semantic), Known::Yes(None));
            let Known::Yes(Some(relative)) = files.module(at, "./target", &semantic) else { panic!("relative importer is preserved") };
            assert_eq!(World::text(&files, relative.file), Some("(target)"));
            let classes = linter.names.vocabulary.scope_class("ambient");
            let expected = ScopeRef { file: library_file, scope: 1 };
            assert_eq!(files.ambient_with("shared", classes, &semantic), Known::Yes(Some(expected)));
            let own = ScopeRef { file, scope: 1 };
            assert_eq!(files.module_scopes(own, &semantic), Known::Yes(vec![own, expected]));
        });
        for path in [config, library, foreign, target] { reads::drop_buffer(path); }
    }

    #[test]
    fn module_lookup_loads_a_unit_and_missing_candidates_invalidate_on_creation() {
        use crate::names::modules::compile::{Conditional, Profile};
        use crate::names::modules::resolution::{Search, Settings};
        static CREATED: crate::semantic::queries::QueryFunction = crate::semantic::queries::QueryFunction {
            name: "created",
            arity: 1,
            call: |semantic, at, _| match semantic.world.module(at, "./created-unit", semantic) {
                Known::Yes(scope) => Known::Yes(Value::Bool(scope.is_some())),
                Known::Unknown => Known::Unknown,
            },
        };
        let mut linter = linter("in paren fits marked");
        let matcher = linter.grammar.matcher("paren").unwrap();
        let compiled = linter.compiled_mut();
        compiled.names.kinds[matcher as usize].modules.items.push(Conditional { action: Action::Uses("unit-test".into()), when: None });
        compiled.names.module_resolutions.push(Profile { name: "unit-test".into(), modes: Vec::new(), settings: Settings {
            search: vec![Search::Relative], extensions: vec![".t".into()], candidates: vec!["{dir}/{name}{ext}".into()], ..Settings::default()
        } });
        compiled.attrs = crate::expr::Attributes::new(vec![
            crate::expr::Attr { name: "created".into(), defs: vec![(matcher, crate::expr::CExpr::QueryCall(
                crate::semantic::queries::test_query_id(&CREATED), None, vec![crate::expr::CExpr::Builtin(crate::expr::Builtin::Node)],
            ).into(), 1)] },
            crate::expr::Attr { name: "alias".into(), defs: vec![(matcher, crate::expr::CExpr::Attr(0).into(), 2)] },
        ], &[], &compiled.grammar);
        compiled.attrs.shape_records(&compiled.grammar, vec![(crate::vm::KindSet::all(compiled.grammar.matchers.len()), &crate::expr::CExpr::Attr(0))]);
        let path = Path::new("/root/module-unit.t");
        reads::set_buffer(path, "(remote)");
        with_world(&linter, |files| {
            let tree = files.tree(0).unwrap();
            let node = tree.order.iter().copied().find(|&node| tree.node(node).matcher == matcher).unwrap();
            let at = Leaf { target: Target::Node(NodeRef::here(node)), frame: FrameId::ROOT };
            let q = QueryContext::default();
            let semantic = Semantic::new(&files, &linter.names, &q);
            let Known::Yes(Some(scope)) = files.module(at, "./module-unit", &semantic) else { panic!("module reaches unit") };
            assert_ne!(scope.file, 0);
            assert_eq!(World::text(&files, scope.file), Some("(remote)"));
            let mut bounded = QueryContext::default();
            bounded.budget = crate::names::question::Budget::new(0);
            let repeated = Semantic::new(&files, &linter.names, &bounded);
            let (answer, dependencies) = reads::track(|| files.module(at, "./module-unit", &repeated));
            assert_eq!(answer, Known::Yes(Some(scope)));
            // Which module a specifier names does not depend on its text.
            reads::set_buffer(path, "(updated)");
            assert!(!dependencies.any(&mut |dep| !linter.holds(dep)));
            let (answer, deps) = reads::track(|| files.module(at, "./created-unit", &semantic));
            assert_eq!(answer, Known::Yes(None));
            assert_eq!(files.module(at, "./created-unit", &repeated), Known::Yes(None));
            let ctx = files.0.here(at).unwrap();
            for attr in [0, 1] {
                assert_eq!(Session::new(&ctx, node, &[]).value(&VExpr::Attr(attr), None), Some(Value::Bool(false)));
            }
            let created = Path::new("/root/created-unit.t");
            reads::set_buffer(created, "()");
            assert!(deps.any(&mut |dep| !linter.holds(dep)));
            assert!(linter.is_stale(&linter.invalidate(&[created.to_owned()]), &deps));
            for attr in [0, 1] {
                assert_eq!(Session::new(&ctx, node, &[]).value(&VExpr::Attr(attr), None), Some(Value::Bool(true)));
            }
            let Known::Yes(Some(created)) = files.module(at, "./created-unit", &semantic) else { panic!("created module reaches unit") };
            assert_eq!(World::text(&files, created.file), Some("()"));
            reads::drop_buffer(Path::new("/root/created-unit.t"));
        });
        reads::drop_buffer(path);
    }

    #[test]
    fn native_unit_names_use_the_remote_frontend_after_more_units_arrive() {
        let linter = crate::engine::tests::native_linter("");
        let path = Path::new("/root/native-unit.ts");
        let text = r"const \u0061 = 1; a;";
        reads::set_buffer(path, text);
        with_world(&linter, |files| {
            let file = files.0.file(path).unwrap();
            let tree = files.tree(file).unwrap();
            let names = files.names(file).unwrap();
            assert_eq!(files.name_key(file, r"\u0061"), "a");
            let reference = tree.order.iter().copied().find(|&node| {
                let n = tree.node(node);
                &text[n.start as usize..n.end as usize] == "a"
            }).unwrap();
            let declared = names.declaration[&reference];
            let n = tree.node(declared);
            assert_eq!(&text[n.start as usize..n.end as usize], r"\u0061");
            let other = Path::new("/root/native-other-unit.ts");
            reads::set_buffer(other, "const other = 2;");
            let second = files.0.file(other).unwrap();
            assert_ne!(file, second);
            assert_eq!(files.names(file).unwrap().declaration[&reference], declared);
            assert!(files.index(file).unwrap().names(0).any(|(name, _)| name == "a"));
            reads::drop_buffer(other);
        });
        reads::drop_buffer(path);
    }
}
