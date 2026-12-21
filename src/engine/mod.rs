//! The linter: a compiled grammar plus rules, run over files.

mod build;
mod arena;
pub mod commands;
mod editing;
mod file_parts;
mod units;
pub mod cache;
pub mod diagnostic;
mod fix;
pub mod fronts;
pub mod kept_build;
pub mod kept_index;
mod map_keys;
pub use dx_grammar::frontend;
mod inspect;
pub(crate) use dx_runtime::language_options;
pub mod transform;
pub mod highlight;
mod hover;
pub use hover::Shown;
pub mod navigation;
pub mod search;
pub mod index_answers;
pub use search::{Filed, Linted};
mod message;
mod module_graph;
pub(crate) mod profile;
mod program;
mod prune;
pub use dx_core::reads;
pub mod scopes;
mod suppress;
pub mod symbols;
pub mod timing;
pub mod world;
#[cfg(test)]
pub(crate) mod tests;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub use build::{build, build_for, build_for_lint, Built, Purpose};
pub use map_keys::{MapKeys, TransformState};
pub use diagnostic::{Diagnostic, Edit, Fix, Suggestion, ENGINE_RULE};
pub use fix::{apply_fixes, placeholder, Fixed, Moves, Pass};
use fix::{FixPlan, Region};
pub use profile::{EffectBuild, Profile, Query, StepSite};
pub(crate) use profile::new_profile;

use crate::config::ast::{FixTarget, Report, Severity};
use crate::config::source::{FileId, SourceMap, Span};
use crate::expr::{Attributes, AttrMemo, CExpr, Ctx, Value};
use crate::grammar::{Grammar, Tree, ROOT, TEXT};
use crate::line_index::LineIndex;
use crate::path_globs::PathGlobs;
use dx_core::reads::{Dep, Reads};
use frontend::{FileInput, Native};
use suppress::Suppressions;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct OptionSlot {
    pub name: String,
    pub description: Option<String>,
    pub schema: crate::config::schema::Schema,
    pub default: Value<'static>,
    pub value: Value<'static>,
    /// `default option`: what `rule name set <value>` sets.
    pub primary: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Target {
    Matcher(u32),
    Field(u32, u16),
    Nodes(u32, NodeSelection),
    /// `None` = every language (`in .*`).
    Lang(Option<usize>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum NodeSelection {
    Attribute(u16),
}

/// Which `index` rules a rule reads through `indexed(...)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum IndexesRead {
    #[default]
    None,
    /// Reads only these specific `index` rule names.
    Named(Vec<String>),
    /// Reads `indexed(...)` with a non-literal index name (may read any index).
    All,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Rule {
    /// A `transform` runs only when a file is mapped ([`transform`]), a
    /// `highlight` only when an editor asks ([`highlight`]).
    pub kind: crate::config::ast::RuleKind,
    pub name: String,
    pub span: Span,
    pub targets: Vec<Target>,
    pub target_text: String,
    /// `Off` when the rule is defined but not turned on.
    pub severity: Severity,
    /// The severity `rule name` (without one) turns it on at.
    pub default_severity: Severity,
    /// On for some file (outside or inside a `files` block): lowered and
    /// dispatched.
    pub(crate) live: bool,
    /// Whether it, or a helper or `let` it reaches, reads `indexed()`.
    pub(crate) reads_index: bool,
    /// Which `index` names this rule reads through `indexed(...)`.
    pub(crate) indexes_read: IndexesRead,
    /// A `files` block copy whose options are read at runtime instead of
    /// folded in ([`scopes`]).
    pub(crate) unfolded: bool,
    /// The `fn`s its option specialisation folded into constants, by id:
    /// what those constants came from.
    pub(crate) folded: Vec<u32>,
    options: Vec<OptionSlot>,
    files: PathGlobs,
    ignore: PathGlobs,
    /// `requires`: what the file's text must all match for the rule to run.
    requires: Vec<dx_ir::re::Pattern>,
    /// `defer to`: rule names or globs ([`Linter::defer`]).
    defers: Vec<String>,
    /// With `each`: the `when`s not reading the item, checked once per node
    /// before the list is built.
    node_when: Vec<CExpr>,
    when: Vec<CExpr>,
    /// The rule's expressions lowered to the VM ([`Linter::lower_conditions`]):
    /// `when`s and clauses read the `each` item from frame slot 0.
    node_when_vm: Vec<crate::vm::VExpr>,
    when_vm: Vec<crate::vm::VExpr>,
    each_vm: Option<crate::vm::VExpr>,
    report_at_vm: Option<crate::vm::VExpr>,
    /// `let` values, by slot.
    locals: Vec<CExpr>,
    /// `locals` lowered to the VM, read from a [`crate::vm::Session`].
    locals_vm: Vec<crate::vm::VExpr>,
    message: Option<CExpr>,
    /// Explicit message source, or the rule name's source for its fallback.
    pub(crate) message_file: FileId,
    message_plan: Option<message::Plan>,
    /// The message lowered to the VM as `[index, text]`.
    message_vm: Option<crate::vm::VExpr>,
    /// What the selected fix regions should look like (`fix ... as expr`).
    fix: Option<FixPlan>,
    /// `suggest "title" ...`: fixes offered as choices.
    suggestions: Vec<FixPlan>,
    /// `indent [in] X by n` lines.
    indents: crate::expr::IndentPlan,
    indent_reset: Option<CExpr>,
    /// Layers it reads by name (`opener.x`, `descendants(x)`): their nodes
    /// must be built.
    layer_reads: Vec<u32>,
    /// Its targets or expressions require a successfully parsed native tree.
    requires_native: bool,
    /// Its expressions or consumed helpers need unfiltered token neighbours.
    all_tokens: bool,
    /// It targets or indents nodes' own tokens (`ts_member.token`): every
    /// token must be attached.
    token_fields: bool,
    /// The layers it targets when all its targets are layers (else empty):
    /// where its `let`s can be read from another node (`previous.rank`).
    target_layers: Vec<u32>,
    report: Report,
    /// `report at <offset>`
    report_at: Option<CExpr>,
    /// `each x in list`: the list; the other clauses see each item as `x`.
    each: Option<CExpr>,
}

impl Rule {
    /// A rule proper: linting runs it (transforms, highlights and hovers it
    /// never does).
    pub fn checks(&self) -> bool {
        matches!(self.kind, crate::config::ast::RuleKind::Check)
    }

    /// Whether a lint runs it: rules proper, and `index` rules, whose
    /// filings a lint's result keeps beside its problems ([`Linted`]).
    pub fn lints(&self) -> bool {
        matches!(self.kind, crate::config::ast::RuleKind::Check | crate::config::ast::RuleKind::Index)
    }

    /// Whether it is an `index` rule: its findings are filings.
    pub fn files(&self) -> bool {
        matches!(self.kind, crate::config::ast::RuleKind::Index)
    }

    /// The error this rule failing at `start..end` reports. An `index`
    /// rule's own findings are filings, never shown: its failure is the
    /// engine's problem, or it would vanish with the filing it cost.
    fn failure(&self, error: String, start: usize, end: usize) -> Diagnostic {
        let (rule, what) = if self.files() { (ENGINE_RULE.to_owned(), "index") } else { (self.name.clone(), "rule") };
        Diagnostic::new(rule, Severity::Error, format!("{what} `{}` failed here: {error}", self.name), None, start, end)
    }

    /// The final configuration used to specialise this rule's expressions.
    pub fn options(&self) -> &[OptionSlot] {
        &self.options
    }

    /// Every compiled expression of the rule's checks, message and fix.
    pub fn expressions(&self) -> impl Iterator<Item = &CExpr> {
        self.locals.iter().chain(&self.node_when).chain(&self.when).chain(
            [&self.message, &self.report_at, &self.each, &self.indent_reset].into_iter().flatten())
            .chain(self.fixes().flat_map(FixPlan::clauses).map(|clause| &clause.expr))
    }

    /// The rule's fix and its suggestions.
    fn fixes(&self) -> impl Iterator<Item = &FixPlan> {
        self.fix.iter().chain(&self.suggestions)
    }

    /// The layers the rule targets or reads by name.
    pub fn layers(&self) -> impl Iterator<Item = u32> + '_ {
        self.targets.iter().filter_map(|target| match *target {
            Target::Matcher(m) | Target::Field(m, _) | Target::Nodes(m, _) => Some(m),
            Target::Lang(_) => None,
        }).chain(self.layer_reads.iter().copied())
    }

    fn option_values(&self) -> Vec<Value<'static>> {
        self.options.iter().map(|o| o.value.clone()).collect()
    }

    fn specialise_options(&mut self, functions: &[crate::grammar::UserFn]) {
        // No values: option reads stay runtime reads.
        let options = if self.unfolded { Vec::new() } else { self.option_values() };
        let mut folded = Vec::new();
        let mut fold = |expr: &mut CExpr| crate::expr::fold::specialise(expr, &options, functions, &mut folded);
        self.locals.iter_mut().chain(&mut self.node_when).chain(&mut self.when).for_each(&mut fold);
        for expr in [&mut self.report_at, &mut self.each, &mut self.indent_reset].into_iter().flatten() {
            fold(expr);
        }
        for clause in self.fix.iter_mut().chain(&mut self.suggestions).flat_map(FixPlan::clauses_mut) {
            fold(&mut clause.expr);
        }
        self.indents.specialise(&options, functions, &mut folded);
        self.message_plan = self.message.as_mut().map(|expr| message::Plan::new(expr, &options, functions, &mut folded));
        folded.sort_unstable();
        folded.dedup();
        self.folded = folded;
    }

    /// The message with current option values filled in; holes that need a
    /// node (`{text}`) stay as written.
    pub fn message_template(&self) -> Option<String> {
        Some(Ctx::display(self.message.as_ref()?, &self.option_values()))
    }

    pub fn has_fix(&self) -> bool {
        self.fix.is_some()
    }

    pub fn suggestion_count(&self) -> usize {
        self.suggestions.len()
    }

    /// A condition folded to a false constant by the configured options
    /// (`when len(paths) > 0` with no paths): the rule can never report, so
    /// it is left out of dispatch.
    pub(crate) fn never_reports(&self) -> bool {
        self.node_when.iter().chain(&self.when).any(|e| matches!(e, CExpr::Const(v) if !v.truthy()))
    }

    /// Whether the rule runs on `rel` at `severity` (its own, or the file's
    /// `files` block one).
    fn applies_to(&self, rel: &Path, lang: usize, occurs: &[bool], severity: Severity) -> bool {
        if severity == Severity::Off {
            return false;
        }
        if self.other_languages(lang, occurs) {
            return false;
        }
        (self.files.is_empty() || self.files.matches(rel)) && !self.ignore.matches(rel)
    }

    /// Whether the rule is only on other languages' files: none of its
    /// targets can appear in `lang`'s (`occurs`: [`Grammar::occurs`] for
    /// it), so it has nothing to do here, whatever else it says.
    fn other_languages(&self, lang: usize, occurs: &[bool]) -> bool {
        self.targets.iter().all(|t| match *t {
            Target::Lang(l) => l.is_some_and(|l| l != lang),
            Target::Matcher(m) | Target::Field(m, _) | Target::Nodes(m, _) => !occurs[m as usize],
        })
    }
}

/// A rule that is off and reads library layers nothing else needs: listed,
/// and turned on like any other, but not compiled while off.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct InertRule {
    pub name: String,
    pub span: Span,
    pub target_text: String,
    pub default_severity: Severity,
}

/// Stack for threads that run rules: rule programs nest sequence consumers
/// inside their producers and semantic questions recurse through types,
/// deeper than the default 2 MiB thread stack on large typed projects.
pub const WORKER_STACK: usize = 64 << 20;

/// What a config compiles to: rules, grammar, attributes and dispatch, a
/// function of the config's sources alone. Projects with equal configs
/// share one ([`build::build_for_lint`]); a [`Linter`] reads it through
/// `Deref`.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Compiled {
    /// `files` blocks: per-file severities and option copies.
    pub scopes: scopes::Scopes,
    unit_overlays: Vec<bool>,
    /// Per front end, by native kind: the tokens semantic-only units attach.
    unit_token_kinds: Vec<Vec<bool>>,
    /// Whether units build child layers only where the semantic reads need
    /// one (unless some semantic read sees raw children).
    unit_child_layers: bool,
    /// The layers semantic tables read (name items, recipes, their helpers).
    semantic_layers: Vec<u32>,
    /// What asks units for tokens: helpers, layers or name items.
    unit_token_reasons: Vec<String>,
    pub grammar: Grammar,
    pub names: crate::names::Names,
    pub(crate) language_options: language_options::LanguageOptions,
    pub rules: Vec<Rule>,
    pub inert: Vec<InertRule>,
    ignores: PathGlobs,
    /// `server` items: language servers editors run from the root's folder.
    pub servers: Vec<crate::config::ast::ServerDef>,
    /// `search` items: what `dxlint search` and editors' searches look through.
    pub searches: Vec<crate::config::ast::SearchDef>,
    /// See [`Grammar::reach`].
    reach: Vec<Vec<bool>>,
    /// See [`Grammar::occurs`]: per language.
    occurs: Vec<Vec<bool>>,
    by_matcher: Vec<Vec<usize>>,
    by_field: crate::fx_hash::FxHashMap<(u32, u16), Vec<usize>>,
    by_selection: crate::fx_hash::FxHashMap<u32, Vec<(NodeSelection, Vec<usize>)>>,
    /// Whole-file rules and the language they want (`None`: any).
    by_lang: Vec<(usize, Option<usize>)>,
    /// `let` attributes, by id.
    pub(crate) attrs: Attributes,
    /// Identifies these rules: the tokens parsed (imports and macros
    /// expanded). Not where the project lies: cached results keep paths
    /// relative to the root, so a cache moves with its checkout.
    pub fingerprint: u64,
    /// Everything parsed, what the fingerprint leaves out included
    /// ([`crate::config::Loaded::identity`]).
    pub identity: u64,
    /// The `extend parser` blocks only the files they match depend on, which
    /// the fingerprint leaves out.
    pub fronts: fronts::Fronts,
    /// The items the fingerprint counts, each with its share of it.
    pub(crate) shared_items: std::sync::Arc<[crate::config::ast::SharedItem]>,
    /// Whether a lint's rules may read `indexed`: then a run indexes the
    /// whole project first ([`Linter::set_index`]).
    pub reads_index: bool,
    /// Per rule of `rules`: a hash of the config items that touch it, which
    /// the fingerprint leaves out.
    pub(crate) rule_states: Vec<u64>,
}

/// A project's linter: its [`Compiled`] config, where it lies, and what
/// linting it learned (units, programs, reads).
pub struct Linter {
    compiled: std::sync::Arc<Compiled>,
    invalidation: std::sync::atomic::AtomicU64,
    /// The recent invalidations, oldest first: (revision after it, files,
    /// and per file whether it existed before as it does now).
    invalidated: std::sync::Mutex<std::collections::VecDeque<(u64, Vec<PathBuf>, Vec<bool>)>>,
    /// Whether each invalidated file existed when it was last invalidated:
    /// an edit of a file that stays changes no directory listing.
    existed: std::sync::Mutex<crate::fx_hash::FxHashMap<PathBuf, bool>>,
    units: std::sync::Mutex<crate::fx_hash::FxHashMap<PathBuf, std::sync::Arc<units::Unit>>>,
    discoveries: std::sync::RwLock<crate::fx_hash::FxHashMap<crate::names::modules::resolution::DiscoveryRequest, std::sync::Arc<std::sync::OnceLock<reads::Cached<Option<Vec<PathBuf>>>>>>>,
    programs: program::Programs,
    module_graphs: std::sync::Arc<module_graph::ModuleGraphs>,
    /// Per-(file, name) `definition` rule answers kept across navigation asks
    /// and persisted in `.dxcache`.
    pub(super) nav_cache: std::sync::Arc<navigation::NavCache>,
    /// Part reads judged against files as they read now ([`Linter::holds`]).
    parts: file_parts::Judged,
    pub sources: std::sync::Arc<SourceMap>,
    /// Paths are matched relative to this (the config file's directory).
    pub root: PathBuf,
    /// Programs the root config declares, which rules may run.
    pub commands: std::sync::Arc<commands::Commands>,
    /// What the searches' `with` expressions last gave.
    pub(crate) search_data: search::SearchData,
    /// The project's whole index, as lints read it ([`Linter::set_index`]).
    pub(crate) index: index_answers::Current,
    /// Set by [`Linter::enable_profile`].
    pub profile: Option<Profile>,
    /// Files at least this big run their rules in groups on several threads.
    pub(crate) split_at: usize,
    rule_jobs: std::sync::atomic::AtomicUsize,
    /// Parallelism for whole-project graph/summary work when worker threads wait on it.
    graph_jobs: usize,
    /// Freshly compiled config waiting to be saved into `.dxcache`'s kept build.
    pending_build: std::sync::Mutex<Option<kept_build::Pending>>,
}

impl std::ops::Deref for Linter {
    type Target = Compiled;

    fn deref(&self) -> &Compiled {
        &self.compiled
    }
}

#[cfg(test)]
impl Linter {
    /// The compiled config of a linter built alone, for tests reshaping it.
    pub(crate) fn compiled_mut(&mut self) -> &mut Compiled {
        std::sync::Arc::get_mut(&mut self.compiled).expect("a test linter owns its config")
    }
}

static NO_INDENTS: crate::expr::IndentPlan = crate::expr::IndentPlan::EMPTY;

/// The files a [`Linter::invalidate`] forgot, for [`Linter::is_stale`],
/// with what checking against them found so far: many lints share each
/// shared answer's reads, and each scan's file list and test.
pub struct Stale {
    changed: Vec<PathBuf>,
    /// The changed files that appeared or disappeared (or may have): only
    /// they change existence checks and directory listings.
    listed: Vec<PathBuf>,
    /// The changed files and every directory holding a listed one: a build
    /// or a checkout changes thousands of files at once.
    files: crate::fx_hash::FxHashSet<PathBuf>,
    holding: crate::fx_hash::FxHashSet<PathBuf>,
    /// The changed and listed files' names, as [`reads::Names`] blooms.
    changed_names: u64,
    listed_names: u64,
    /// Per group of reads (kept, so its address stays its key): whether it
    /// holds.
    groups: RefCell<crate::fx_hash::FxHashMap<*const Reads, (std::sync::Arc<Reads>, bool)>>,
    /// Per scanned file list (kept likewise): its reads of changed files,
    /// its listing's included.
    touched: RefCell<crate::fx_hash::FxHashMap<*const Reads, (std::sync::Arc<Reads>, std::sync::Arc<[Dep]>)>>,
    verdicts: RefCell<crate::fx_hash::FxHashMap<(*const Reads, reads::ScanTest), bool>>,
    /// Per changed file and scan test: whether the file passes.
    passed: RefCell<crate::fx_hash::FxHashMap<(PathBuf, reads::ScanTest), bool>>,
    /// Per touched dep: whether it holds.
    deps: RefCell<crate::fx_hash::FxHashMap<Dep, bool>>,
    /// For answers holding node ids of the changed files (an editor's
    /// carried answers): their places must stay too.
    strict: bool,
}

impl Stale {
    /// `stayed[i]`: `changed[i]` existed before as it does now.
    fn new(changed: &[PathBuf], stayed: &[bool]) -> Self {
        Stale::judging(changed, stayed, false)
    }

    fn judging(changed: &[PathBuf], stayed: &[bool], strict: bool) -> Self {
        let listed: Vec<PathBuf> = changed.iter().zip(stayed.iter().chain(std::iter::repeat(&false)))
            .filter(|(_, &stayed)| !stayed).map(|(path, _)| path.clone()).collect();
        let names = |paths: &[PathBuf]| paths.iter().fold(0, |bloom, path| bloom | reads::Names::bit(path));
        Stale {
            changed: changed.to_vec(),
            files: changed.iter().cloned().collect(),
            holding: listed.iter().flat_map(|path| path.ancestors()).map(Path::to_path_buf).collect(),
            changed_names: names(changed),
            listed_names: names(&listed),
            listed,
            groups: Default::default(),
            touched: Default::default(),
            verdicts: Default::default(),
            passed: Default::default(),
            deps: Default::default(),
            strict,
        }
    }

    /// [`Dep::touches`] for any changed file.
    fn touches(&self, dep: &Dep) -> bool {
        let path = dep.path();
        // An editor's few changed files: the file name rules out nearly
        // every other path before whole paths are compared or hashed.
        if self.changed.len() <= 4 {
            let name = path.file_name();
            return match dep {
                Dep::Module(..) | Dep::Indexed(..) => true,
                Dep::Env(..) => false,
                Dep::Text(..) | Dep::Outside(..) | Dep::Part(..) | Dep::Mentions(..) => self.changed.iter().any(|changed| changed.file_name() == name && changed == path),
                Dep::IsFile(..) => self.listed.iter().any(|changed| changed.file_name() == name && changed == path),
                _ => self.listed.iter().any(|changed| changed.starts_with(path)),
            };
        }
        match dep {
            Dep::Module(..) | Dep::Indexed(..) => true,
            Dep::Env(..) => false,
            Dep::Text(..) | Dep::Outside(..) | Dep::Part(..) | Dep::Mentions(..) => self.files.contains(path),
            Dep::IsFile(..) => self.listed.iter().any(|changed| changed == path),
            _ => self.holding.contains(path),
        }
    }

    /// Whether `reads` may have read a changed file at all (a bloom: false
    /// means surely not).
    pub fn may_touch(&self, reads: &Reads) -> bool {
        let names = reads.names();
        names.modules || names.texts & self.changed_names != 0 || names.files & self.listed_names != 0 || (names.dirs && !self.listed.is_empty())
    }

    /// Whether everything `reads` read still holds, judging only the
    /// changed files with `held`; `passes` answers a scan's test for one
    /// of them.
    fn holds(&self, reads: &Reads, held: &impl Fn(&Dep) -> bool, passes: &impl Fn(&Path, &reads::ScanTest) -> bool) -> bool {
        if !self.may_touch(reads) { return true }
        reads.deps.iter().all(|dep| !self.touches(dep) || self.dep_holds(dep, held))
            && reads.scans.iter().all(|scan| self.scan_holds(scan, held, passes))
            && reads.groups.iter().all(|group| {
                let key = std::sync::Arc::as_ptr(group);
                if let Some(&(_, holds)) = self.groups.borrow().get(&key) { return holds }
                let holds = self.holds(group, held, passes);
                self.groups.borrow_mut().insert(key, (group.clone(), holds));
                holds
            })
    }

    /// `held(dep)`, once per distinct dep: many lints read the same files.
    fn dep_holds(&self, dep: &Dep, held: &impl Fn(&Dep) -> bool) -> bool {
        if let Some(&holds) = self.deps.borrow().get(dep) { return holds }
        let holds = held(dep);
        self.deps.borrow_mut().insert(dep.clone(), holds);
        holds
    }

    /// Whether `scan` holds, asking `passes` only about its changed files.
    fn scan_holds(&self, scan: &reads::Scan, held: &impl Fn(&Dep) -> bool, passes: &impl Fn(&Path, &reads::ScanTest) -> bool) -> bool {
        let files = std::sync::Arc::as_ptr(&scan.files);
        let key = (files, scan.test.clone());
        if let Some(&holds) = self.verdicts.borrow().get(&key) { return holds }
        let touched = self.touched.borrow_mut().entry(files).or_insert_with(|| {
            let mut touched = Vec::new();
            scan.files.any(&mut |dep| {
                if self.touches(dep) { touched.push(dep.clone()) }
                false
            });
            (scan.files.clone(), touched.into())
        }).1.clone();
        // A listing holds when the files it gained or lost pass too (lost
        // ones read as absent, and pass).
        let passes = |path: &Path| {
            let key = (path.to_path_buf(), scan.test.clone());
            if let Some(&passed) = self.passed.borrow().get(&key) { return passed }
            let passed = passes(path, &scan.test);
            self.passed.borrow_mut().insert(key, passed);
            passed
        };
        let holds = touched.iter().all(|dep| {
            self.dep_holds(dep, held) || if dep.reads_text() { passes(dep.path()) } else {
                self.listed.iter().filter(|path| dep.touches(path) && dep.admits(path)).all(|path| passes(path))
            }
        });
        self.verdicts.borrow_mut().insert(key, holds);
        holds
    }
}

/// One read snapshot shared by files in a batch. Start another run after editing inputs.
pub struct LintRun<'a> {
    linter: &'a Linter,
    programs: std::sync::Arc<program::Snapshot>,
    /// Threads one big file's rule groups may use.
    rule_jobs: std::sync::atomic::AtomicUsize,
}

impl<'a> LintRun<'a> {
    pub fn linter(&self) -> &'a Linter {
        self.linter
    }
}

impl LintRun<'_> {
    /// `path`'s text if this run has already read it at the current revision.
    pub fn cached_text(&self, path: &Path) -> Option<std::sync::Arc<str>> {
        self.programs.cached_text(self.linter.revision(), path)
    }

    /// For a run whose files come grouped by program: answers of a program
    /// and units no lint has used for a while are dropped, not kept to its end.
    pub fn retiring(self) -> Self {
        self.programs.retire_idle();
        self
    }

    /// Retains module answers of retired programs so [`Self::keep_answers_in`]
    /// can persist them into `.dxcache` at the end of a background run.
    pub fn keeping_answers(self) -> Self {
        self.programs.keep_retired();
        self
    }

    /// A run whose shared answers outlive it in `cache`: a module answer a
    /// saved run kept is taken when asked and its reads still hold, saved
    /// input lists and catalogs that hold start the run, and this run's,
    /// those of programs it retired too, are kept for the next
    /// ([`Self::keep_answers_in`]).
    pub fn answering_from(self, cache: Option<&std::sync::Arc<cache::Cache>>) -> Self {
        let Some(cache) = cache else { return self };
        self.programs.keep_retired();
        self.programs.keep_from(cache.clone());
        self.linter.programs.preload(cache.saved_programs(self.linter), self.linter.revision());
        self
    }

    /// Hands `cache` this run's module answers, input lists and catalogs
    /// ([`Self::answering_from`]), and lets go of it.
    pub fn keep_answers_in(&self, cache: &cache::Cache) {
        self.programs.drop_kept();
        cache.keep_answers(self.linter, self.programs.module_answers());
        cache.keep_programs(self.linter, &self.linter.programs.kept());
    }

    /// Each file on one thread: for background work, where splitting a big
    /// file only duplicates its facts in memory.
    pub fn serial(self) -> Self {
        self.rule_jobs.store(1, std::sync::atomic::Ordering::Relaxed);
        self
    }

    /// Updates how many threads one file's rule groups may use in this run.
    pub fn set_rule_jobs(&self, jobs: usize) {
        self.rule_jobs.store(jobs.max(1), std::sync::atomic::Ordering::Relaxed);
    }

    /// The problems `text` of `path` has.
    pub fn lint(&self, path: &Path, text: &str) -> Vec<Diagnostic> {
        self.linted(path, text).diags
    }

    /// Its problems and what its `index` rules filed.
    pub fn linted(&self, path: &Path, text: &str) -> Linted {
        let jobs = self.rule_jobs.load(std::sync::atomic::Ordering::Relaxed);
        let found = crate::parts::linting(path, || self.linter.lint_in(&self.programs, jobs, path, text));
        self.linter.split(found)
    }

    pub fn lint_tracked(&self, path: &Path, text: &str) -> (Linted, Reads) {
        reads::track(|| self.linted(path, text))
    }

    /// [`Self::lint`] with only the rules `only` marks.
    pub(crate) fn lint_only(&self, path: &Path, text: &str, only: &[bool]) -> Vec<Diagnostic> {
        let jobs = self.rule_jobs.load(std::sync::atomic::Ordering::Relaxed);
        let found = crate::parts::linting(path, || self.linter.lint_rules_at(&self.programs, jobs, path, text, Some(only), None, None, &[]));
        self.programs.lint_ended(&self.linter.units);
        found
    }

    /// [`Self::lint_only`], evaluating only nodes whose span covers at least
    /// one byte offset in sorted `offsets` (plus any `seeds` fields).
    pub(crate) fn lint_only_at_with_seeds(&self, path: &Path, text: &str, only: &[bool], offsets: &[usize], seeds: &[navigation::Seed]) -> Vec<Diagnostic> {
        if offsets.is_empty() && seeds.is_empty() { return Vec::new() }
        let jobs = self.rule_jobs.load(std::sync::atomic::Ordering::Relaxed);
        let found = crate::parts::linting(path, || self.linter.lint_rules_at(&self.programs, jobs, path, text, Some(only), None, Some(offsets), seeds));
        self.programs.lint_ended(&self.linter.units);
        found
    }

    /// [`Self::lint_only`], marking in `met` each rule that met a node of
    /// the file: one that met none had nothing to say about it.
    pub(crate) fn lint_meeting(&self, path: &Path, text: &str, only: &[bool], meeting: &Meeting) -> Vec<Diagnostic> {
        let jobs = self.rule_jobs.load(std::sync::atomic::Ordering::Relaxed);
        crate::parts::linting(path, || self.linter.lint_rules(&self.programs, jobs, path, text, Some(only), Some(meeting)))
    }

    /// [`Self::lint_tracked`] with only the rules `only` marks.
    pub(crate) fn lint_rules_tracked(&self, path: &Path, text: &str, only: &[bool]) -> (Vec<Diagnostic>, Reads) {
        let jobs = self.rule_jobs.load(std::sync::atomic::Ordering::Relaxed);
        reads::track(|| crate::parts::linting(path, || self.linter.lint_rules(&self.programs, jobs, path, text, Some(only), None)))
    }

    /// The run's answers, for [`Linter::run_after`].
    pub fn carried(self) -> Carried {
        Carried(self.programs)
    }
}

/// A finished run's answers, which a later run of the same linter starts
/// from ([`Linter::run_after`]) or shares ([`Linter::run_shared`]).
#[derive(Clone)]
pub struct Carried(std::sync::Arc<program::Snapshot>);

/// Invalidations kept for [`Linter::run_after`] and incremental module graph
/// updates: large enough that heavy edit/agent bursts don't drop out of the
/// window and trigger full rebuilds.
const INVALIDATIONS_KEPT: usize = 1024;

impl Linter {
    pub fn run(&self) -> LintRun<'_> {
        let revision = self.invalidation.load(std::sync::atomic::Ordering::Acquire);
        LintRun { linter: self, programs: std::sync::Arc::new(program::Snapshot::new(revision)), rule_jobs: std::sync::atomic::AtomicUsize::new(self.rule_jobs()) }
    }

    /// A run sharing `carried`'s snapshot (same revision, concurrent readers).
    pub fn run_shared(&self, carried: &Carried) -> LintRun<'_> {
        LintRun { linter: self, programs: carried.0.clone(), rule_jobs: std::sync::atomic::AtomicUsize::new(self.rule_jobs()) }
    }

    /// A run starting from `previous`'s answers that no invalidation since
    /// broke, with editor per-file memory enabled.
    pub fn run_after(&self, previous: Option<Carried>) -> LintRun<'_> {
        self.carry_run(previous, true)
    }

    /// Like [`Self::run_after`], without editor per-file node memories (for
    /// cursor navigation and partial-node queries).
    pub fn run_carrying(&self, previous: Option<Carried>) -> LintRun<'_> {
        self.carry_run(previous, false)
    }

    fn carry_run(&self, previous: Option<Carried>, editor: bool) -> LintRun<'_> {
        let revision = self.invalidation.load(std::sync::atomic::Ordering::Acquire);
        let Some(Carried(arc)) = previous else {
            let mut programs = program::Snapshot::new(revision);
            if editor { programs.editor = Some(Default::default()); }
            return LintRun { linter: self, programs: std::sync::Arc::new(programs), rule_jobs: std::sync::atomic::AtomicUsize::new(self.rule_jobs()) };
        };
        let mut stale: crate::fx_hash::FxHashMap<u64, Option<Stale>> = Default::default();
        let mut keep = |at: u64, reads: Option<&Reads>, path: Option<&Path>| {
            let Some(stale) = stale.entry(at).or_insert_with(|| self.changed_since(at).map(|changed| {
                let (paths, stayed): (Vec<_>, Vec<_>) = changed.into_iter().unzip();
                // Carried answers hold the changed files' node ids.
                Stale::judging(&paths, &stayed, true)
            })) else { return false };
            path.is_none_or(|path| !stale.files.contains(path) && !stale.holding.contains(path)) && reads.is_none_or(|reads| !self.is_stale(stale, reads))
        };
        let mut programs = match std::sync::Arc::try_unwrap(arc) {
            Ok(previous) => previous.carry(revision, &mut keep),
            Err(shared) => shared.carry_ref(revision, &mut keep),
        };
        if editor { programs.editor.get_or_insert_with(Default::default); } else { programs.editor = None; }
        LintRun { linter: self, programs: std::sync::Arc::new(programs), rule_jobs: std::sync::atomic::AtomicUsize::new(self.rule_jobs()) }
    }

    /// The editor's memory of `path`, when nothing but edits of `path`
    /// came since its last lint, and its tree's ids are still mostly in use.
    fn editor_memory(&self, programs: &program::Snapshot, path: &Path) -> Option<editing::FileMemory> {
        let memory = programs.editor.as_ref()?.take(path)?;
        let changed = self.changed_since(memory.revision)?;
        if changed.iter().any(|(changed, _)| changed != path) || editing::sparse(&memory.tree) { return None }
        Some(memory)
    }

    /// Every file invalidated after `revision`, unless some of those
    /// invalidations are no longer kept.
    /// Each with whether it existed throughout (its edits changed no
    /// directory listing).
    fn changed_since(&self, revision: u64) -> Option<Vec<(PathBuf, bool)>> {
        let invalidated = self.invalidated.lock().expect("invalidations");
        let now = self.invalidation.load(std::sync::atomic::Ordering::Acquire);
        let newer: Vec<_> = invalidated.iter().filter(|(after, ..)| *after > revision).collect();
        if newer.len() as u64 != now.saturating_sub(revision) { return None }
        let mut changed: Vec<(PathBuf, bool)> = Vec::new();
        for (_, paths, stayed) in newer {
            for (path, &stayed) in paths.iter().zip(stayed) {
                match changed.iter_mut().find(|(seen, _)| seen == path) {
                    Some((_, all)) => *all &= stayed,
                    None => changed.push((path.clone(), stayed)),
                }
            }
        }
        Some(changed)
    }

    pub(crate) fn reset_runtime(&mut self) {
        self.units.get_mut().expect("unit cache").clear();
        self.discoveries.get_mut().expect("unit discoveries").clear();
        self.programs.clear();
        self.profile = None;
        *self.invalidation.get_mut() = 0;
        self.invalidated.get_mut().expect("invalidations").clear();
        self.attrs.values.clear_runtime();
    }

}

impl Compiled {
    /// Whether `name` names a rule (or a family of `name:variant` rules)
    /// this config defines, on or off, or the engine's own reports.
    pub fn names_rule(&self, name: &str) -> bool {
        let names = |rule: &str| rule == name || rule.strip_prefix(name).is_some_and(|rest| rest.starts_with(':'));
        name == ENGINE_RULE || self.rules.iter().any(|rule| names(&rule.name)) || self.inert.iter().any(|rule| names(&rule.name))
    }

    /// A warning on each name `suppressions` give that is no rule of this
    /// config. Only a whole lint judges them: a run of some rules (a
    /// mapping's transforms, say) often has another config's rule set.
    fn ignore_name_warnings<'s>(&'s self, suppressions: &'s Suppressions) -> impl Iterator<Item = Diagnostic> + 's {
        suppressions.unknown(|name| self.names_rule(name))
            .map(|(at, rule)| engine_warning(at, format!("`{rule}` is no rule, so this `dxlint-ignore` silences nothing for it; a reason goes after `--`")))
    }

    /// `found`, kept from a lint of `text` under another rule set, with its
    /// `dxlint-ignore` names judged again by this config's rules.
    pub(crate) fn rejudge_ignore_names(&self, found: &mut Vec<Diagnostic>, text: &str) {
        let lines = LineIndex::new(text);
        let suppressions = Suppressions::parse(text, &lines);
        found.retain(|d| !(d.rule == ENGINE_RULE && d.start == d.end && suppressions.names_at(d.start)));
        found.extend(self.ignore_name_warnings(&suppressions).filter(|d| suppressions.allows(d, &lines)));
    }

    /// Lowers every enabled rule's expressions and reports config errors.
    pub(crate) fn lower_conditions(&mut self, config: &crate::config::ast::Config) -> Vec<crate::config::error::ConfigError> {
        use crate::config::error::ConfigError;
        let mut errors: Vec<_> = std::mem::take(&mut self.attrs.lowering_errors).into_iter().map(|(name, error)| {
            let span = config.attrs.iter().find(|attr| attr.name.text == name).expect("compiled attribute").name.span;
            ConfigError::new(span, error)
        }).collect();
        let functions = &self.grammar.functions;
        let values = &mut self.attrs.values;
        for rule in self.rules.iter_mut().filter(|rule| rule.live) {
            let item = rule.each.is_some();
            // Indent lines are read on other nodes: no locals, no item.
            rule.indents.lower(rule.indent_reset.as_ref(), functions, values);
            let locals = &rule.locals;
            let mut lower =|e: &CExpr, item: bool| crate::vm::lower_condition(e, functions, locals, values, item);
            rule.locals_vm = rule.locals.iter().map(|e| crate::vm::hoist(e, lower(e, false), functions)).collect();
            // Guards run before the items, with the item slot null.
            rule.node_when_vm = crate::vm::cheap_conditions_first(rule.node_when.iter().map(|e| lower(e, item)).collect(), &rule.locals_vm);
            rule.when_vm = crate::vm::cheap_conditions_first(rule.when.iter().map(|e| lower(e, item)).collect(), &rule.locals_vm);
            rule.each_vm = rule.each.as_ref().map(|e| lower(e, false));
            for clause in rule.fix.iter_mut().chain(&mut rule.suggestions).flat_map(FixPlan::clauses_mut) {
                clause.vm = Some(lower(&clause.expr, item));
            }
            rule.report_at_vm = rule.report_at.as_ref().map(|e| lower(e, item));
            rule.message_vm = rule.message_plan.as_ref().zip(rule.message.as_ref())
                .map(|(plan, message)| lower(&plan.indexed(message, u16::from(item)), item));
            let failed = values.take_lowering_errors(&format!("rule `{}`", rule.name));
            if !failed.is_empty() {
                rule.severity = Severity::Off;
                rule.live = false;
            }
            errors.extend(failed.into_iter().map(|error| ConfigError::new(rule.span, error)));
        }
        for condition in &self.names.conditions {
            if let Some(e) = condition.expr.get() {
                let body = crate::vm::lower(e, functions, values);
                let failed = values.take_lowering_errors("name condition");
                if failed.is_empty() { let _ = condition.lowered.set(body); }
                let span = config.names[condition.item].when.as_ref().expect("compiled name condition").span;
                errors.extend(failed.into_iter().map(|error| ConfigError::new(span, error)));
            }
        }
        for operand in &self.names.operands {
            if let Some(e) = operand.expr.get() {
                let item = config.operand_parameter(operand.of).is_some();
                let body = crate::vm::lower_condition(e, functions, &[], values, item);
                let failed = values.take_lowering_errors("item expression");
                if failed.is_empty() { let _ = operand.lowered.set(body); }
                let span = config.operand(operand.of, operand.part).expect("compiled item expression").span;
                errors.extend(failed.into_iter().map(|error| ConfigError::new(span, error)));
            }
        }
        errors
    }

    /// Sizes each node kind's VM record from what the enabled rules read on
    /// the kinds they target (after [`Compiled::lower_conditions`]).
    pub(crate) fn shape_records(&mut self) {
        let fields = self.record_fields();
        if self.attrs.vm_stats {
            eprintln!("dxlint vm: {fields} record fields");
        }
    }

    /// [`Compiled::shape_records`]; the number of record fields.
    fn record_fields(&mut self) -> usize {
        use crate::vm::KindSet;
        let g = &self.grammar;
        let n = g.matchers.len();
        let specialisations = |base: u32| {
            let mut set = KindSet::empty(n);
            for &k in g.specialisations(base) {
                set.insert(k);
            }
            set
        };
        let mut roots = Vec::new();
        for rule in self.rules.iter().filter(|rule| rule.live) {
            let mut kinds = KindSet::empty(n);
            for target in &rule.targets {
                match *target {
                    Target::Matcher(m) => kinds.extend(&specialisations(m)),
                    Target::Field(m, label) => {
                        for owner in specialisations(m).iter() {
                            let targets = g.field_targets(owner, label);
                            if targets.any {
                                kinds = KindSet::all(n);
                            }
                            for &k in &targets.kinds {
                                kinds.insert(k);
                            }
                        }
                    }
                    Target::Nodes(..) => kinds = KindSet::all(n),
                    Target::Lang(_) => {}
                }
            }
            // Whole-file rules still read other nodes (`descendants(x).y`).
            let exprs = rule.node_when.iter().chain(&rule.when).chain(&rule.locals)
                .chain([&rule.message, &rule.indent_reset, &rule.report_at, &rule.each].into_iter().flatten())
                .chain(rule.fixes().flat_map(FixPlan::clauses).map(|clause| &clause.expr));
            roots.extend(exprs.map(|e| (kinds.clone(), e)));
        }
        let compiled_rules = &self.rules;
        let selection_reads: Vec<_> = self.by_selection.iter().flat_map(|(&matcher, selections)| {
            selections.iter().filter_map(move |(selection, rules)| match selection {
                NodeSelection::Attribute(attr) if rules.iter().any(|&rule| compiled_rules[rule].live) => {
                    let mut kinds = KindSet::empty(n);
                    kinds.insert(matcher);
                    Some((kinds, CExpr::Attr(*attr)))
                },
                _ => None,
            })
        }).collect();
        roots.extend(selection_reads.iter().map(|(kinds, expr)| (kinds.clone(), expr)));
        self.attrs.shape_records(g, roots)
    }
}

impl Linter {
    /// A project at `root` linting with `compiled`, knowing nothing yet.
    pub(crate) fn new(compiled: std::sync::Arc<Compiled>, sources: std::sync::Arc<SourceMap>, root: PathBuf, commands: std::sync::Arc<commands::Commands>) -> Linter {
        Linter {
            compiled,
            invalidation: Default::default(),
            invalidated: Default::default(),
            existed: Default::default(),
            units: Default::default(),
            discoveries: Default::default(),
            programs: Default::default(),
            module_graphs: Default::default(),
            nav_cache: Default::default(),
            parts: Default::default(),
            sources,
            root,
            commands,
            search_data: Default::default(),
            index: Default::default(),
            profile: None,
            split_at: 32 * 1024,
            rule_jobs: std::sync::atomic::AtomicUsize::new(std::thread::available_parallelism().map_or(1, |n| n.get())),
            graph_jobs: std::thread::available_parallelism().map_or(1, |n| n.get()),
            pending_build: std::sync::Mutex::new(None),
        }
    }

    /// Attaches a pending [`kept_build::Pending`] to be persisted on the next cache save.
    pub fn set_pending_build(&self, pending: kept_build::Pending) {
        *self.pending_build.lock().expect("pending build") = Some(pending);
    }

    /// Encodes and takes any pending [`kept_build::Pending`] for saving into `.dxcache`.
    pub fn take_kept_build(&self) -> Option<Vec<u8>> {
        let pending = self.pending_build.lock().expect("pending build").take()?;
        pending.encode(self, &crate::config::source::Disk)
    }

    /// Whether a rule's `i`th condition holds.
    fn condition_holds(
        &self,
        session: &crate::vm::Session<'_, Ctx>,
        item: Option<crate::vm::V>,
        vm: &[crate::vm::VExpr],
        i: usize,
    ) -> Result<bool, String> {
        vm.get(i).and_then(|lowered| session.holds(lowered, item)).ok_or_else(|| session.error())
    }
    /// A rule clause's VM value.
    fn clause(&self, session: &crate::vm::Session<'_, Ctx>, item: Option<crate::vm::V>, vm: Option<&crate::vm::VExpr>) -> Result<Value<'static>, String> {
        vm.and_then(|vm| session.value(vm, item)).map(Value::into_static).ok_or_else(|| session.error())
    }


    /// Limit parallel rule groups per file; zero selects serial evaluation.
    pub fn set_rule_jobs(&mut self, jobs: usize) {
        self.rule_jobs.store(jobs.max(1), std::sync::atomic::Ordering::Relaxed);
    }

    /// Updates [`Linter::set_rule_jobs`] through a shared reference (e.g. after
    /// cache filtering discovers how many files actually need linting).
    pub fn set_rule_jobs_live(&self, jobs: usize) {
        self.rule_jobs.store(jobs.max(1), std::sync::atomic::Ordering::Relaxed);
    }

    pub(super) fn rule_jobs(&self) -> usize {
        self.rule_jobs.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Parallelism for whole-project module graph summary builds.
    pub fn set_graph_jobs(&mut self, jobs: usize) {
        self.graph_jobs = jobs.max(1);
    }

    /// Collect `--profile` counters from now on.
    pub fn enable_profile(&mut self) {
        self.profile = Some(new_profile(self.grammar.matchers.len(), self.rules.len())
            .with_attributes(self.attrs.count()).with_functions(self.grammar.functions.len()));
    }

    pub fn relative<'p>(&self, path: &'p Path) -> std::borrow::Cow<'p, Path> {
        match path.strip_prefix(&self.root) {
            Ok(rel) => rel.into(),
            Err(_) => path.into(),
        }
    }

    /// Is this file linted at all (not ignored, owned by some language)?
    pub fn wants(&self, path: &Path) -> bool {
        let rel = self.relative(path);
        !self.ignores.matches(&rel) && self.grammar.lang_for(&rel).is_some()
    }

    pub fn is_ignored(&self, path: &Path) -> bool {
        self.ignores.matches(&self.relative(path))
    }

    /// [`Linter::lint`], plus what the lint read besides `text` (other
    /// files' texts, module resolution, tsconfigs): the result stays
    /// right while every dep holds ([`Linter::holds`]).
    pub fn lint_tracked(&self, path: &Path, text: &str) -> (Linted, Reads) {
        self.run().lint_tracked(path, text)
    }

    /// Whether `dep` still holds; a file read outside its bodies is checked
    /// against a parse of its text now.
    pub fn holds(&self, dep: &Dep) -> bool {
        self.holds_judging(dep, false)
    }

    /// [`Linter::holds`]; `strict` for answers holding node ids (part
    /// reads then hold only for edits inside bodies nobody stepped into).
    fn holds_judging(&self, dep: &Dep, strict: bool) -> bool {
        match dep {
            Dep::Outside(path, bodies) => self.outside_holds(path, bodies),
            Dep::Part(parts, read) => self.part_holds(&parts.path, parts, read, strict),
            Dep::Module(ask, hash) => module_graph::ModuleAnswer::hash(self.module_answer(ask).as_deref()) == *hash,
            Dep::Indexed(read) => self.index.holds(read),
            Dep::Requested(request, hash) => {
                if let Some(cached) = self.discoveries.read().expect("unit discoveries").get(&**request).and_then(|slot| slot.get()) {
                    if let Some(Dep::Requested(_, current)) = cached.reads.deps.iter().find(|d| matches!(d, Dep::Requested(r, _) if r == request)) {
                        return *current == *hash;
                    }
                }
                dep.holds()
            }
            dep => dep.holds(),
        }
    }

    /// The files `request` finds, recorded; walked once until one of them
    /// comes or goes.
    fn discovered(&self, request: &crate::names::modules::resolution::DiscoveryRequest) -> crate::names::question::Known<Vec<PathBuf>> {
        self.discovered_with(request, None)
    }

    fn discovered_with(
        &self,
        request: &crate::names::modules::resolution::DiscoveryRequest,
        run: Option<&program::Snapshot>,
    ) -> crate::names::question::Known<Vec<PathBuf>> {
        use crate::names::question::Known;
        let existing = self.discoveries.read().expect("unit discoveries").get(request).cloned();
        let slot = match existing {
            Some(slot) => slot,
            None => self.discoveries.write().expect("unit discoveries").entry(request.clone()).or_default().clone(),
        };
        let revision = self.revision();
        let cached = slot.get_or_init(|| reads::Cached::compute(|| match run {
            Some(snapshot) => reads::requested_listed(request, &|dir| snapshot.listing(revision, dir)),
            None => reads::requested(request),
        }));
        cached.get().map_or(Known::Unknown, Known::Yes)
    }

    /// Whether everything `reads` read still holds, scans included.
    pub fn reads_hold(&self, reads: &Reads) -> bool {
        reads.holds(&mut |dep| self.holds(dep), &mut |scan| self.scan_holds(scan))
    }

    /// Incremental [`Self::reads_hold`] given a previously verified
    /// `(prev_rev, prev_ov)` state: checks only files changed since then when
    /// both invalidation and overlay logs reach back far enough, else falls
    /// back to [`Self::reads_hold`].
    pub(super) fn reads_hold_since(&self, prev_rev: u64, prev_ov: u64, reads: &Reads) -> bool {
        let cur_rev = self.revision();
        let cur_ov = reads::overlays_changed();
        if prev_rev == cur_rev && prev_ov == cur_ov {
            return true;
        }
        if let (Some(rev_changed), Some(ov_changed)) = (self.changed_since(prev_rev), reads::overlays_changed_since(prev_ov)) {
            let mut paths: Vec<PathBuf> = Vec::with_capacity(rev_changed.len() + ov_changed.len());
            let mut stayed: Vec<bool> = Vec::with_capacity(rev_changed.len() + ov_changed.len());
            for (path, s) in rev_changed.into_iter().chain(ov_changed) {
                match paths.iter().position(|p| p == &path) {
                    Some(i) => stayed[i] &= s,
                    None => {
                        paths.push(path);
                        stayed.push(s);
                    }
                }
            }
            if paths.is_empty() {
                return true;
            }
            return !self.is_stale(&Stale::new(&paths, &stayed), reads);
        }
        self.reads_hold(reads)
    }

    pub fn scan_holds(&self, scan: &reads::Scan) -> bool {
        scan.holds(|path| self.passes(path, reads::read_unrecorded(path).0.as_deref(), &scan.test))
    }

    /// Whether `path`, reading `text` now (`None`: no such file), passes a
    /// scan's test.
    pub fn passes(&self, path: &Path, text: Option<&str>, test: &reads::ScanTest) -> bool {
        let holding = |needles: &[Box<str>]| text.is_some_and(|text| needles.iter().any(|needle| text.contains(&**needle)));
        match (test, text) {
            (reads::ScanTest::Pulls { settings, anchor, found, required }, text) => self.names.settings_at(*settings).is_some_and(|settings| {
                let Some(was) = found.binary_search_by(|(at, _)| Path::cmp(at, path)).ok().map(|at| found[at].1) else {
                    return false;
                };
                let contributes = (was & 1) != 0;
                let pulled_in = (was & 2) != 0;
                let was_joins = (was & 4) != 0;
                let Some(text) = text else {
                    // A deleted/renamed file that neither joined as a non-root
                    // nor sat on a BFS chain to a joined non-root cannot drop
                    // any program input.
                    return !contributes;
                };
                let pulled = settings.globals.pulled(text);
                let joins = pulled_in.then(|| settings.globals.joins(text));
                if was == pulls_hash(&pulled, joins, contributes) {
                    return true;
                }
                if pulled_in && joins != Some(was_joins) {
                    return false;
                }
                // Every specifier that pulled a contributing child must still
                // be present so every previously joined non-root stays reachable.
                if let Ok(at) = required.binary_search_by(|(at, _)| Path::cmp(at, path)) {
                    if !required[at].1.iter().all(|req| pulled.iter().any(|s| s.as_str() == req.as_ref())) {
                        return false;
                    }
                }
                // Adding or removing imports of files already walked in `found`
                // (or library / unresolved / non-readable imports) changes no pulled input.
                let Some(dir) = path.parent() else { return pulled.is_empty() };
                let host = PullsCheckHost::new(anchor);
                let resolver = crate::names::modules::resolution::Resolver { host: &host, settings };
                let mut checked = crate::fx_hash::FxHashSet::default();
                pulled.iter().all(|specifier| {
                    if !checked.insert(specifier.as_str()) { return true }
                    // Each specifier gets a graph-sized allowance like `pulled_inputs`
                    // so hub files with many imports never exhaust a shared question budget.
                    let question = crate::names::question::QueryContext::once();
                    match resolver.file_of(dir, specifier, &question) {
                        Err(()) => false,
                        Ok(None) => true,
                        Ok(Some(target)) => {
                            if settings.origin(&target) == crate::names::modules::resolution::Origin::Library {
                                return true;
                            }
                            let readable = settings.extensions.iter().any(|ext| target.to_string_lossy().ends_with(&**ext));
                            if !readable { return true }
                            let target = reads::dep_path(&target);
                            found.binary_search_by(|(at, _)| Path::cmp(at, &target)).is_ok()
                        }
                    }
                })
            }),
            (_, None) => true,
            (reads::ScanTest::Ambient { hints, classes }, Some(_)) => !hints.is_empty() && !holding(hints) || !self.opens_scopes(path, *classes),
            (reads::ScanTest::Declares { name, classes, hints }, Some(_)) => !hints.is_empty() && !holding(hints)
                || self.declared_modules(path, *classes).is_some_and(|declared| !declared.iter().any(|(declared, source)| program::Catalog::matches(declared, source.as_deref(), name))),
            (reads::ScanTest::Augments { settings, anchor, target, classes, hints }, Some(_)) => !hints.is_empty() && !holding(hints)
                || self.names.settings_at(*settings).is_some_and(|settings| !self.augments(path, settings, anchor, target, *classes)),
            (reads::ScanTest::Global { name, hints }, Some(text)) => !holding(hints) && (!text.contains(&**name) || !self.mentions_global(path, name)),
        }
    }

    /// Whether `path` opens a module scope of `classes`, as a world over it
    /// alone decides; true when it does not parse.
    fn opens_scopes(&self, path: &Path, classes: u64) -> bool {
        self.alone(path, |world| world::opens_scopes(world, classes)).unwrap_or(true)
    }

    /// The module scopes of `classes` `path` declares (name, source), as a
    /// world over it alone tells; `None` when that cannot be told.
    fn declared_modules(&self, path: &Path, classes: u64) -> Option<Vec<(String, Option<String>)>> {
        self.alone(path, |world| world::module_declarations_alone(world, classes)).flatten()
            .map(|declared| declared.into_iter().map(|(name, source, _)| (name, source)).collect())
    }

    /// Whether `path` may augment `target`: one of its module scopes of
    /// `classes` has a source `settings` resolves (in the program at
    /// `anchor`) to `target`, or cannot tell.
    fn augments(&self, path: &Path, settings: &crate::names::modules::resolution::Settings, anchor: &Path, target: &Path, classes: u64) -> bool {
        let (Some(declared), Some(dir)) = (self.declared_modules(path, classes), path.parent()) else { return true };
        let host = PullsCheckHost::new(anchor);
        let resolver = crate::names::modules::resolution::Resolver { host: &host, settings };
        declared.iter().filter_map(|(_, source)| source.as_deref()).any(|source| {
            match resolver.file_of(dir, source, &crate::names::question::QueryContext::once()) {
                Err(()) => true,
                Ok(found) => found.is_some_and(|found| *reads::dep_path(&found) == *target),
            }
        })
    }

    /// `ask` on a world over `path` alone; `None` when it does not parse.
    fn alone<T>(&self, path: &Path, ask: impl for<'w> FnOnce(&'w world::LintWorld<'w>) -> T) -> Option<T> {
        self.alone_unit(path, |world, _| ask(world))
    }

    /// [`Linter::alone`], with the file's unit.
    fn alone_unit<T>(&self, path: &Path, ask: impl for<'w> FnOnce(&'w world::LintWorld<'w>, &'w units::Unit) -> T) -> Option<T> {
        let unit = self.unit_quiet(path, None).1?;
        Some(self.alone_on(&unit, ask))
    }

    /// `ask` on a world over `unit` alone.
    fn alone_on<T>(&self, unit: &units::Unit, ask: impl for<'w> FnOnce(&'w world::LintWorld<'w>, &'w units::Unit) -> T) -> T {
        let run = Run { path: &unit.path, lang: unit.lang, text: &unit.text, lines: unit.lines(), file: &unit.rel, active: &[], settings: None, met: None, offsets: None, nav_names: None };
        let native = unit.parsed.front.map(|front| self.native_facts(front, &unit.parsed.tree, &run, (&*unit.path, Path::new(&unit.rel)), unit.parsed.state.clone()));
        let memo = AttrMemo::default();
        let reindented = RefCell::default();
        let ctx = self.tree_ctx(unit.lang, &unit.parsed.tree, (&unit.text, unit.lines(), &unit.rel), &memo, &reindented, native.as_deref());
        let world = world::LintWorld::new(self, &unit.path, ctx);
        ask(&world, unit)
    }

    /// The byte ranges of `unit`'s opaque bodies (`opaque` name items whose
    /// syntax condition holds).
    fn opaque_ranges(&self, unit: &units::Unit) -> Vec<(u32, u32)> {
        let tree = &unit.parsed.tree;
        self.opaque_body_nodes(unit).iter().filter_map(|&body| tree.nodes.get(body as usize)).map(|body| (body.start, body.end)).collect()
    }

    /// `unit`'s opaque body nodes.
    fn opaque_body_nodes(&self, unit: &units::Unit) -> Vec<u32> {
        let names = &self.names;
        let tree = &unit.parsed.tree;
        if !tree.nodes.iter().any(|node| names.kinds.get(node.matcher as usize).is_some_and(|kind| !kind.opaque.is_empty())) { return Vec::new() }
        let run = Run { path: &unit.path, lang: unit.lang, text: &unit.text, lines: unit.lines(), file: &unit.rel, active: &[], settings: None, met: None, offsets: None, nav_names: None };
        let native = unit.parsed.front.map(|front| self.native_facts(front, tree, &run, (&*unit.path, Path::new(&unit.rel)), unit.parsed.state.clone()));
        let memo = AttrMemo::default();
        let reindented = RefCell::default();
        let ctx = self.tree_ctx(unit.lang, tree, (&unit.text, unit.lines(), &unit.rel), &memo, &reindented, native.as_deref());
        let mut bodies = Vec::new();
        for (id, node) in tree.nodes.iter().enumerate() {
            let Some(kind) = names.kinds.get(node.matcher as usize) else { continue };
            for (path, when) in &kind.opaque {
                let id = id as u32;
                let holds = when.is_none_or(|condition| {
                    let lowered = names.conditions.get(condition as usize).and_then(|condition| condition.lowered.get());
                    lowered.is_some_and(|lowered| crate::vm::Session::new(&Ctx { node: id, ..ctx }, id, &[]).holds_on(id, lowered) == Some(true))
                });
                if !holds { continue }
                let mut reached = vec![id];
                for &label in path {
                    reached = reached.iter().flat_map(|&at| tree.fields(at, label)).collect();
                }
                bodies.extend(reached);
            }
        }
        bodies
    }

    /// Whether `bodies` (a file's text outside its opaque bodies) still
    /// holds: the text is the same, or differs inside one body that the new
    /// text still parses as a body spanning exactly the edit.
    fn outside_holds(&self, path: &Path, bodies: &reads::Bodies) -> bool {
        let (text, hash) = reads::read_unrecorded(path);
        if hash == bodies.hash { return true }
        match bodies.edit(text.as_ref()) {
            Some(None) => true,
            Some(Some(edited)) => self.unit_quiet(path, None).1.is_some_and(|unit| text.as_deref() == Some(&*unit.text)
                && self.bodies(&unit).is_some_and(|now| now.spans().any(|span| span == edited))),
            None => false,
        }
    }

    /// Whether `path` could publish global `name`: a global publication of
    /// it whose condition holds there (a module's own declarations publish
    /// none). True when it does not parse.
    fn mentions_global(&self, path: &Path, name: &str) -> bool {
        use crate::names::modules::index::PublicationKind;
        let Some(unit) = self.unit_quiet(path, None).1 else { return true };
        let run = Run { path: &unit.path, lang: unit.lang, text: &unit.text, lines: unit.lines(), file: &unit.rel, active: &[], settings: None, met: None, offsets: None, nav_names: None };
        let native = unit.parsed.front.map(|front| {
            self.native_facts(front, &unit.parsed.tree, &run, (&*unit.path, Path::new(&unit.rel)), unit.parsed.state.clone())
        });
        let index = crate::names::modules::index::module_index(&unit.parsed.tree, &self.names, &unit.text, &|text| match &native {
            Some(native) => native.name_key(text),
            None => std::borrow::Cow::Borrowed(text),
        }, None);
        let links = index.links(unit.parsed.tree.root);
        if links.is_empty() && !index.mentions(name, u64::MAX, PublicationKind::Globals) { return false }
        let plans: Vec<_> = index.plans(unit.parsed.tree.root, Some((name, u64::MAX)), PublicationKind::Globals)
            .into_iter().chain(links).map(|plan| (plan.node, plan.item.when)).collect();
        !plans.is_empty() && self.alone(path, |world| world::any_holds(world, &plans)).unwrap_or(true)
    }

    /// Moves whenever [`Linter::invalidate`] runs: answers about files from
    /// an earlier revision may no longer be true.
    pub fn revision(&self) -> u64 {
        self.invalidation.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Forgets what the `changed` files said; [`Linter::is_stale`] then
    /// tells which recorded deps they broke.
    pub fn invalidate(&self, changed: &[PathBuf]) -> Stale {
        let stayed: Vec<bool> = {
            let mut existed = self.existed.lock().expect("existence");
            changed.iter().map(|path| {
                let exists = reads::exists_unrecorded(path);
                existed.insert(path.clone(), exists) == Some(exists)
            }).collect()
        };
        self.units.lock().expect("unit cache").retain(|path, _| !changed.contains(path));
        self.discoveries.write().expect("unit discoveries")
            .retain(|request, _| !changed.iter().zip(&stayed).any(|(path, &stayed)| !stayed && path.starts_with(&request.root)));
        {
            let mut invalidated = self.invalidated.lock().expect("invalidations");
            let revision = self.invalidation.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
            invalidated.push_back((revision, changed.to_vec(), stayed.clone()));
            if invalidated.len() > INVALIDATIONS_KEPT { invalidated.pop_front(); }
        }
        Stale::new(changed, &stayed)
    }

    /// Whether the `stale` files broke something `reads` read; only those
    /// files are looked at.
    pub fn is_stale(&self, stale: &Stale, reads: &Reads) -> bool {
        if stale.changed.is_empty() { return false }
        let passes = |path: &Path, test: &reads::ScanTest| self.passes(path, reads::read_unrecorded(path).0.as_deref(), test);
        let holds = |dep: &Dep| match dep {
            Dep::Module(ask, _) if !self.module_sees(ask, &stale.changed, |graph_reads| {
                !stale.holds(graph_reads, &|d| self.holds_judging(d, stale.strict), &passes)
            }) => true,
            dep => self.holds_judging(dep, stale.strict),
        };
        !stale.holds(reads, &holds, &passes)
    }

    /// What one of `kept` recorded that changes to `paths` could change
    /// (described, for an explainer), if anything; `stayed[i]`: `paths[i]`
    /// was edited, not created or deleted. A server drops changes nothing
    /// it lints or read could see (build output, scratch folders) instead
    /// of making every answer go.
    pub fn could_see<'r>(&self, paths: &[PathBuf], stayed: &[bool], mut kept: impl Iterator<Item = &'r Reads>) -> Option<String> {
        if paths.is_empty() { return None }
        let seen = RefCell::new(None::<String>);
        let note = |dep: &Dep| { seen.borrow_mut().get_or_insert_with(|| format!("{} {}", cache::dep_kind(dep), dep.path().display())); };
        // Walks and listings filtered by path see only what they admit.
        let unlisted = |dep: &Dep| matches!(dep, Dep::List(..) | Dep::IsDir(..) | Dep::Discovered(..) | Dep::Requested(..))
            && !paths.iter().any(|path| dep.touches(path) && dep.admits(path));
        // A module graph's own reads: what chose and resolved its files.
        let graph = Stale::new(paths, stayed);
        let graph_sees = |reads: &Reads| !graph.holds(reads, &|dep| unlisted(dep) || { note(dep); false }, &|_, _| false);
        let unaffected = |dep: &Dep| {
            let unaffected = match dep {
                Dep::Module(ask, _) => !self.module_sees(ask, paths, &graph_sees),
                dep => unlisted(dep),
            };
            if !unaffected { note(dep) }
            unaffected
        };
        let stale = Stale::new(paths, stayed);
        let scanned = |path: &Path, _: &reads::ScanTest| { note(&Dep::Text(reads::dep_path(path), 0)); false };
        let seeing = kept.any(|recorded| !stale.holds(recorded, &unaffected, &scanned));
        seeing.then(|| seen.into_inner().unwrap_or_else(|| "a listing".into()))
    }

    /// Code token spans of `unit`'s front-end parse, if its language uses one.
    fn unit_tokens(&self, unit: &units::Unit) -> Option<std::rc::Rc<crate::grammar::frontend::Tokens>> {
        let front = unit.parsed.front?;
        let native = &self.grammar.natives[front];
        let options: Vec<_> = self.language_options.values(unit.lang, Path::new(&unit.rel)).collect();
        native.frontend.file(FileInput {
            tree: &unit.parsed.tree,
            text: &unit.text,
            front: native,
            path: &unit.path,
            options: &options,
            state: unit.parsed.state.clone(),
        }).tokens()
    }

    /// One parsed file's native facts, from front end `front`.
    fn native_facts<'t>(
        &'t self,
        front: usize,
        tree: &'t Tree,
        run: &Run<'t>,
        (path, rel): (&'t Path, &Path),
        state: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Box<dyn Native + 't> {
        let native = &self.grammar.natives[front];
        let options: Vec<_> = self.language_options.values(run.lang, rel).collect();
        native.frontend.file(FileInput {
            tree,
            text: run.text,
            front: native,
            path,
            options: &options,
            state,
        })
    }

    pub fn lint(&self, path: &Path, text: &str) -> Vec<Diagnostic> {
        self.run().lint(path, text)
    }

    fn lint_in(&self, programs: &program::Snapshot, rule_jobs: usize, path: &Path, text: &str) -> Vec<Diagnostic> {
        let found = self.lint_rules(programs, rule_jobs, path, text, None, None);
        programs.lint_ended(&self.units);
        found
    }

    /// Whether any rule marked in `only` can apply to `rel` (ignoring text-only
    /// `requires` gates, so callable without reading `rel` from disk).
    pub fn any_rule_applies(&self, rel: &Path, only: &[bool]) -> bool {
        if self.ignores.matches(rel) { return false }
        let Some(lang) = self.grammar.lang_for(rel) else { return false };
        let settings = self.scopes.for_file(rel, &self.rules);
        let severity = |i: usize| settings.as_ref().map_or(self.rules[i].severity, |s| s.severity[i]);
        let occurs = &self.occurs[lang];
        self.rules.iter().enumerate().any(|(i, f)| only[i] && f.applies_to(rel, lang, occurs, severity(i)))
    }

    /// Which of the index-reading checks not yet in `found` run on `path`
    /// (applies there and its `requires` hold), marked into `found`, indexed
    /// like the rules. True when every reader is found.
    fn note_index_readers(&self, path: &Path, found: &mut [bool]) -> bool {
        let reader = |i: usize| self.rules[i].checks() && self.rules[i].reads_index;
        let rel = self.relative(path);
        if self.ignores.matches(&rel) { return false }
        let Some(lang) = self.grammar.lang_for(&rel) else { return false };
        let settings = self.scopes.for_file(&rel, &self.rules);
        let severity = |i: usize| settings.as_ref().map_or(self.rules[i].severity, |s| s.severity[i]);
        let occurs = &self.occurs[lang];
        let mut text: Option<Option<std::sync::Arc<str>>> = None;
        let unfound: Vec<usize> = (0..self.rules.len()).filter(|&i| reader(i) && !found[i]).collect();
        for i in unfound {
            let rule = &self.rules[i];
            if !rule.applies_to(&rel, lang, occurs, severity(i)) { continue }
            if !rule.requires.is_empty() {
                let text = text.get_or_insert_with(|| reads::read_unrecorded(path).0);
                if !text.as_deref().is_some_and(|t| rule.requires.iter().all(|re| re.is_match(t))) { continue }
            }
            found[i] = true;
        }
        (0..self.rules.len()).all(|i| !reader(i) || found[i])
    }

    /// The `index` rules the readers `readers` marks read, as a mask over the rules.
    fn indexes_read_by(&self, readers: &[bool]) -> Vec<bool> {
        let mut all = false;
        let mut names = crate::fx_hash::FxHashSet::default();
        for (rule, _) in self.rules.iter().zip(readers).filter(|(_, &on)| on) {
            match &rule.indexes_read {
                IndexesRead::None => {}
                IndexesRead::All => all = true,
                IndexesRead::Named(list) => names.extend(list.iter().map(String::as_str)),
            }
        }
        self.rules.iter().map(|rule| rule.files() && (all || names.contains(rule.name.as_str()))).collect()
    }

    /// The `index` rules some check running on one of `files` reads, as a
    /// mask over the rules: a run linting none of their readers files nothing.
    pub fn needed_indexes_for(&self, files: &[(u64, PathBuf)]) -> Vec<bool> {
        let mut readers = vec![false; self.rules.len()];
        if self.reads_index {
            for (_, path) in files {
                if self.note_index_readers(path, &mut readers) { break }
            }
        }
        self.indexes_read_by(&readers)
    }

    /// Of `needed`, the `index` rules the checks running on `path` read, by
    /// rule position.
    pub fn file_needed_indexes(&self, path: &Path, needed: &[bool]) -> Vec<usize> {
        let mut readers = vec![false; self.rules.len()];
        self.note_index_readers(path, &mut readers);
        if !readers.contains(&true) { return Vec::new() }
        self.indexes_read_by(&readers).into_iter().zip(needed).enumerate()
            .filter(|(_, (read, &need))| *read && need)
            .map(|(i, _)| i)
            .collect()
    }

    /// A lint with the rules `only` marks (`None`: all).
    fn lint_rules(&self, programs: &program::Snapshot, rule_jobs: usize, path: &Path, text: &str, only: Option<&[bool]>, met: Option<&Meeting>) -> Vec<Diagnostic> {
        self.lint_rules_at(programs, rule_jobs, path, text, only, met, None, &[])
    }

    /// [`Self::lint_rules`], optionally restricting evaluation to nodes covering
    /// at least one sorted byte offset in `offsets` (plus any `seeds` fields).
    #[allow(clippy::too_many_arguments)]
    fn lint_rules_at(&self, programs: &program::Snapshot, rule_jobs: usize, path: &Path, text: &str, only: Option<&[bool]>, met: Option<&Meeting>, offsets: Option<&[usize]>, seeds: &[navigation::Seed]) -> Vec<Diagnostic> {
        let rel = self.relative(path);
        if self.ignores.matches(&rel) {
            return Vec::new();
        }
        let Some(lang) = self.grammar.lang_for(&rel) else { return Vec::new() };
        // `index` rules alone (filing) never read the index.
        let reading = only.is_none_or(|only| self.rules.iter().zip(only).any(|(rule, &on)| on && !rule.files()))
            .then(|| self.reading_index()).flatten();
        let reads_index = reading.is_some();
        let settings = self.scopes.for_file(&rel, &self.rules);
        let severity = |i: usize| settings.as_ref().map_or(self.rules[i].severity, |s| s.severity[i]);
        // Transforms and highlights run only when asked for (mapping a file,
        // an editor colouring it), never when linting it.
        // A rule whose `requires` the text misses is off here: when that
        // leaves nothing, the file is never parsed.
        let mut gated = false;
        let occurs = &self.occurs[lang];
        let active: Vec<bool> = self.rules.iter().enumerate()
            .map(|(i, f)| {
                let on = only.map_or(f.lints(), |only| only[i]) && f.applies_to(&rel, lang, occurs, severity(i));
                if !on { return false }
                let passes = f.requires.iter().all(|regex| regex.is_match(text));
                gated |= !passes;
                passes
            })
            .collect();
        if let (Some(meeting), Some(only)) = (met, only) {
            // One kept off here by its own `files`, `ignore` or severity could
            // apply after an edit of it: as good as met.
            for (i, _) in self.rules.iter().enumerate().filter(|&(i, f)| only[i] && !active[i] && !f.other_languages(lang, occurs)) {
                meeting.met[i].store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if !active.iter().any(|a| *a) {
            if let (true, Some(meeting)) = (gated, met) { meeting.gated.store(true, std::sync::atomic::Ordering::Relaxed) }
            return Vec::new();
        }
        // Some of a lint's rules (an index, rules changed since a save) plan
        // the tree the whole lint does, so they read what they read there.
        let linting = only.is_some_and(|only| self.rules.iter().zip(only).all(|(f, &on)| !on || f.lints()));
        let planned: std::borrow::Cow<'_, [bool]> = if !linting { std::borrow::Cow::Borrowed(&active) } else {
            self.rules.iter().enumerate()
                .map(|(i, f)| active[i] || (f.lints() && f.applies_to(&rel, lang, occurs, severity(i)) && f.requires.iter().all(|regex| regex.is_match(text))))
                .collect()
        };

        // Overlays only matter when an active rule can see inside them, and
        // each tree only when an active rule targets its layers.
        let mut targets = vec![false; self.grammar.matchers.len()];
        let (mut wants_layers, mut wants_native) = (false, false);
        // The native front end reading this file, if any.
        let accepting = self.grammar.native_for(lang);
        // Token kinds the active rules use (a node per token costs): the
        // ones they target, and brackets for `opener.x`. All of them when a
        // read would see the difference (`children.x`, `previous.x` on a token).
        let kind_count = accepting.map_or(0, |front| self.grammar.natives[front].frontend.kinds().len());
        let mut token_kinds = vec![false; kind_count];
        let (mut all_tokens, mut token_fields, mut lang_layers) = (false, false, false);
        let token_kind = |m: u32| {
            self.grammar.native_kind(m).filter(|k| Some(usize::from(k.front)) == accepting && k.is_token()).map(|k| usize::from(k.kind))
        };
        // A layer some active rule targets or reads by name (`opener.x`,
        // `descendants(x)`): its nodes must be built.
        let mut need = |m: u32, targets: &mut [bool]| {
            if !occurs[m as usize] {
                return;
            }
            if self.grammar.native_kind(m).is_some() {
                if let Some(k) = token_kind(m) {
                    token_kinds[k] = true;
                }
                return;
            }
            targets[m as usize] = true;
            wants_layers = true;
            // Pattern layers inside token layers need those nodes too.
            for &h in &self.grammar.native_hosts[m as usize] {
                if let Some(k) = token_kind(h) {
                    token_kinds[k] = true;
                }
            }
        };
        for (f, _) in self.rules.iter().zip(planned.iter()).filter(|(_, a)| **a) {
            wants_native |= f.requires_native;
            for &m in &f.layer_reads {
                need(m, &mut targets);
            }
            for t in &f.targets {
                match *t {
                    Target::Matcher(m) | Target::Field(m, _) | Target::Nodes(m, _) => need(m, &mut targets),
                    Target::Lang(_) => lang_layers = true,
                }
            }
            all_tokens |= f.all_tokens;
            token_fields |= f.token_fields;
        }
        // Type questions about this file read what imported files are
        // parsed with (reference directives). When no rule wants layers,
        // only those are built, so rules see the tree they saw without them.
        let rule_layers = lang_layers || targets.iter().any(|&wanted| wanted);
        if wants_native {
            for &m in &self.semantic_layers {
                need(m, &mut targets);
            }
        }
        wants_layers |= lang_layers;
        if token_kinds.iter().any(|&k| k) && all_tokens || token_fields {
            if let Some(front) = accepting {
                let frontend = &self.grammar.natives[front].frontend;
                for (kind, wanted) in token_kinds.iter_mut().enumerate() {
                    *wanted |= frontend.is_token(kind as u16);
                }
            }
        }
        let overlays: Vec<bool> = self.reach.iter().map(|r| r.iter().zip(&targets).any(|(r, t)| *r && *t)).collect();
        // One tree per file: where a front end reads the file, its tree with
        // the pattern layers grafted in; elsewhere the pattern layers' own.
        let front = match wants_layers || wants_native {
            true => accepting.map(|index| (index, &self.grammar.natives[index])),
            false => None,
        };
        let file = rel.to_string_lossy().replace('\\', "/");
        // Navigation queries (`offsets.is_some()`, non-editor) reuse the cached
        // full tree, line index, and resolved names across unseen-symbol asks.
        if let (Some(offsets), Some((index, _))) = (offsets.filter(|_| programs.editor.is_none() && met.is_none()), front) {
            let groups = self.rule_groups(&active, text.len(), rule_jobs);
            if groups.len() <= 1 {
                let lint_revision = self.invalidation.load(std::sync::atomic::Ordering::Acquire);
                let content_hash = reads::hash_bytes(text.as_bytes());
                let plan_key = std::hash::BuildHasher::hash_one(
                    &crate::fx_hash::FxBuild::default(),
                    &(lang, index, wants_layers, &overlays, !rule_layers, &token_kinds),
                );
                if let Ok(nav) = programs.nav_parsed(lint_revision, path, content_hash, plan_key, text, || {
                    self.parse(path, text, units::ParsePlan { lang, front: Some(index), layers: wants_layers, overlays: &overlays, child_layers: !rule_layers, tokens: &token_kinds, recover: true })
                }) {
                    let tree = &nav.parsed.tree;
                    let combined_offsets: std::borrow::Cow<'_, [usize]> = if seeds.is_empty() {
                        std::borrow::Cow::Borrowed(offsets)
                    } else {
                        let mut merged = offsets.to_vec();
                        for (id, node) in tree.nodes.iter().enumerate() {
                            for (matcher, label, filter) in seeds {
                                if node.matcher == *matcher {
                                    for child in tree.fields(id as u32, *label) {
                                        let child_node = &tree.nodes[child as usize];
                                        if let Some(want) = filter.as_deref() {
                                            if text.get(child_node.start as usize..child_node.end as usize) != Some(want) {
                                                continue;
                                            }
                                        }
                                        merged.push(child_node.start as usize);
                                    }
                                }
                            }
                        }
                        merged.sort_unstable();
                        merged.dedup();
                        std::borrow::Cow::Owned(merged)
                    };
                    if combined_offsets.is_empty() {
                        return Vec::new();
                    }
                    let mut out = Vec::new();
                    let run = Run {
                        path,
                        lang,
                        text,
                        lines: &nav.lines,
                        file: &file,
                        active: &active,
                        settings: settings.as_deref(),
                        met: None,
                        offsets: Some(&combined_offsets),
                        nav_names: Some(&nav.names),
                    };
                    let facts = self.native_facts(index, tree, &run, (path, &rel), nav.parsed.state.clone());
                    let dirty = crate::footprint::Dirty::default();
                    if !reads::is_tracking() {
                        let _ = crate::parts::quiet(|| self.check_tree(tree, &run, programs, Some(&*facts), &mut out, None, dirty));
                    } else {
                        let (_, own) = reads::track(|| self.check_tree(tree, &run, programs, Some(&*facts), &mut out, None, dirty));
                        reads::note_group(&std::sync::Arc::new(own));
                    }
                    return out;
                }
            }
        }
        let lines = LineIndex::new(text);
        let run = Run { path, lang, text, lines: &lines, file: &file, active: &active, settings: settings.as_deref(), met, offsets, nav_names: None };
        let mut out = Vec::new();
        let mut pattern_tree = wants_layers;
        let mut fallback_active = None;
        if let Some((index, _)) = front {
            let parsed = self.parse(path, text, units::ParsePlan { lang, front: Some(index), layers: wants_layers, overlays: &overlays, child_layers: !rule_layers, tokens: &token_kinds, recover: true });
            match parsed {
                Ok(parsed) => {
                    // Only rules reading the tree lose anything in an unread stretch.
                    for broken in parsed.broken.iter().filter(|_| wants_native) {
                        out.push(engine_warning(broken.at as usize, unread_message(broken, text, &lines)));
                    }
                    let recovered = !parsed.broken.is_empty();
                    let mut tree = parsed.tree;
                    let lint_revision = self.invalidation.load(std::sync::atomic::Ordering::Acquire);
                    let rules_started = std::time::Instant::now();
                    let groups = self.rule_groups(&active, text.len(), rule_jobs);
                    // An editor's lint starts from the last one of this file
                    // when only an edit of it came between: the tree keeps
                    // its ids, and every read records what it read.
                    let mut carries: Vec<_> = (0..groups.len()).map(|_| None).collect();
                    let mut dirty = crate::footprint::Dirty::default();
                    if programs.editor.is_some() {
                        match self.editor_memory(programs, path).filter(|memory| !recovered && memory.groups.len() == groups.len()) {
                            Some(memory) => {
                                let edit = editing::changed_span(&memory.text, text);
                                tree = tree.renumbered_after(&memory.tree, edit);
                                tree.track();
                                if let Some(changed) = tree.changed_since(&memory.tree, edit) {
                                    if *memory.text != *text { dirty = changed }
                                    carries = memory.groups;
                                }
                            }
                            None => tree.track(),
                        }
                    }
                    let mut kept = Vec::with_capacity(groups.len());
                    if groups.len() <= 1 {
                        let facts = self.native_facts(index, &tree, &run, (path, &rel), parsed.state);
                        let carry = carries.get_mut(0).and_then(Option::take);
                        if programs.editor.is_none() && !reads::is_tracking() {
                            let _ = crate::parts::quiet(|| self.check_tree(&tree, &run, programs, Some(&*facts), &mut out, carry, dirty));
                        } else {
                            let (world, own) = reads::track(|| self.check_tree(&tree, &run, programs, Some(&*facts), &mut out, carry, dirty));
                            let own = std::sync::Arc::new(own);
                            reads::note_group(&own);
                            kept.push(world.map(|world| (world, own)));
                        }
                    } else {
                        // A big file sets the floor of a whole run: its rules
                        // run in groups on several threads, each with its own
                        // facts (the parsed tree and token stream are shared).
                        std::thread::scope(|s| {
                            let tree = &tree;
                            let rel = &rel;
                            let handles: Vec<_> = groups
                                .iter()
                                .zip(carries.iter_mut())
                                .map(|(mask, carry)| {
                                    let state = parsed.state.clone();
                                    let run = Run { active: mask, ..run };
                                    let carry = editing::Handed(carry.take());
                                    let dirty = dirty.clone();
                                    let family = crate::alloc::family();
                                    // Reads are tracked per thread: pass them on.
                                    std::thread::Builder::new().stack_size(WORKER_STACK).spawn_scoped(s, move || {
                                        let _pool = crate::alloc::own_pool_in(family);
                                        let _index = reads_index.then(|| self.reading_index()).flatten();
                                        let carry = carry;
                                        let ((part, world), reads) = crate::parts::linting(path, || reads::track(|| {
                                            let facts = self.native_facts(index, tree, &run, (path, rel), state);
                                            let mut part = Vec::new();
                                            let world = self.check_tree(tree, &run, programs, Some(&*facts), &mut part, carry.0, dirty);
                                            (part, world)
                                        }));
                                        let reads = std::sync::Arc::new(reads);
                                        (part, editing::Handed(world.map(|world| (world, reads.clone()))), reads)
                                    }).expect("rule group thread")
                                })
                                .collect();
                            for h in handles {
                                let (part, world, group_reads) = h.join().expect("rule group");
                                reads::note_group(&group_reads);
                                out.extend(part);
                                kept.push(world.0);
                            }
                        });
                    }
                    if recovered {
                        self.offer_tree_fixes(&mut out);
                    }
                    if tree.too_deep {
                        out.push(engine_warning(0, "nesting is too deep to follow; some structure in this file was skipped".into()));
                    }
                    if let Some(p) = &self.profile {
                        Profile::add_time(&p.rules_nanos, rules_started.elapsed());
                        p.note_file(&file, rules_started.elapsed());
                    }
                    if let Some(memories) = &programs.editor {
                        let fit = kept.iter().all(|group| group.as_ref().is_some_and(|(_, reads)| !editing::overgrown(reads)));
                        // A recovered tree's error nodes are no base to carry an edit's lint from.
                        if fit && !recovered && tree.regions().is_some() {
                            memories.keep(path.to_path_buf(), editing::FileMemory { text: text.into(), tree, revision: lint_revision, groups: kept });
                        }
                    }
                    pattern_tree = false;
                }
                // Only native-free rules can use root-only pattern layers.
                Err((at, msg)) if wants_native => {
                    fallback_active = Some(self.rules.iter().zip(&active).map(|(rule, active)| *active && !rule.requires_native).collect::<Vec<_>>());
                    out.push(engine_warning(at as usize, format!("could not parse this file: {msg}; checks that need its syntax tree are incomplete")));
                }
                Err(_) => {}
            }
        }

        if pattern_tree {
            let run = Run { active: fallback_active.as_deref().unwrap_or(&active), ..run };
            let tree = self.parse(path, text, units::ParsePlan { lang, front: None, layers: true, overlays: &overlays, child_layers: false, tokens: &[], recover: false }).expect("pattern parse").tree;
            let rules_started = std::time::Instant::now();
            self.check_tree(&tree, &run, programs, None, &mut out, None, crate::footprint::Dirty::default());
            if tree.too_deep {
                out.push(engine_warning(0, "nesting is too deep to follow; some structure in this file was skipped".into()));
            }
            if let Some(p) = &self.profile {
                Profile::add_time(&p.rules_nanos, rules_started.elapsed());
                p.note_file(&file, rules_started.elapsed());
            }
        }
        let suppressions = Suppressions::parse(text, &lines);
        if !suppressions.is_empty() {
            if only.is_none() {
                out.extend(self.ignore_name_warnings(&suppressions));
            }
            // A filing is no problem: suppressions never drop one.
            let filing: Vec<&str> = self.rules.iter().filter(|rule| rule.files()).map(|rule| rule.name.as_str()).collect();
            out.retain(|d| filing.contains(&d.rule.as_str()) || suppressions.allows(d, &lines));
        }
        self.defer(&mut out);
        Diagnostic::dedup(&mut out);
        if only.is_none() && self.rules.iter().enumerate().any(|(i, rule)| matches!(rule.kind, crate::config::ast::RuleKind::Transform) && rule.applies_to(&rel, lang, occurs, severity(i))) {
            self.keep_fixes_mapping_takes(path, text, &mut out);
        }
        out
    }

    /// In a file transforms map, fixes and suggestions apply only where the
    /// mapping takes every edit as written ([`transform::Mapped::takes`]).
    /// Their problems are still reported.
    fn keep_fixes_mapping_takes(&self, path: &Path, text: &str, found: &mut [Diagnostic]) {
        if !found.iter().any(|d| d.fix.is_some() || !d.suggestions.is_empty()) {
            return;
        }
        let mapped = self.mapped(path, text);
        let fits = |fix: &Fix| fix.edits.iter().all(|edit| mapped.takes(text, edit));
        for d in found.iter_mut() {
            d.fix.take_if(|fix| !fits(fix));
            d.suggestions.retain(|suggestion| fits(&suggestion.fix));
        }
    }

    /// `defer to`: a deferring rule's problem goes wherever its region (where
    /// it is reported, and what its fix and suggestions rewrite) overlaps a
    /// problem of a rule it names that is itself kept.
    fn defer(&self, found: &mut Vec<Diagnostic>) {
        let deferring: Vec<(&str, &[String])> = self.rules.iter().filter(|rule| !rule.defers.is_empty())
            .map(|rule| (rule.name.as_str(), rule.defers.as_slice())).collect();
        if deferring.is_empty() || !found.iter().any(|d| deferring.iter().any(|(name, _)| *name == d.rule)) {
            return;
        }
        let deferral = Deferral {
            regions: found.iter().map(|d| std::iter::once(d.start..d.end)
                .chain(d.fix.iter().chain(d.suggestions.iter().map(|s| &s.fix)).map(|fix| fix.range.clone())).collect()).collect(),
            names: found.iter().map(|d| deferring.iter().find(|(name, _)| *name == d.rule).map(|(_, names)| *names)).collect(),
            found: &found[..],
        };
        let mut states = vec![DeferState::Open; found.len()];
        let kept: Vec<bool> = (0..found.len()).map(|i| deferral.kept(i, &mut states)).collect();
        let mut index = 0;
        found.retain(|_| { index += 1; kept[index - 1] });
    }

    /// On a tree read through recovery, fixes of rules that need the tree
    /// are offered as suggestions, never applied by `--fix`: what they read
    /// may stop at an unread region. Transforms keep theirs (mapping is
    /// their output).
    fn offer_tree_fixes(&self, found: &mut [Diagnostic]) {
        for d in found.iter_mut().filter(|d| d.fix.is_some()) {
            let tree_rule = self.rules.iter().any(|rule| rule.name == d.rule && rule.requires_native && !matches!(rule.kind, crate::config::ast::RuleKind::Transform));
            if let Some(fix) = d.fix.take_if(|_| tree_rule) {
                d.suggestions.insert(0, Suggestion { title: format!("Fix: {}", d.message), fix });
            }
        }
    }

    /// Which [`Compiled::fronts`] shape `path`'s parse: 0 when none.
    pub fn front_state(&self, path: &Path) -> u64 {
        self.fronts.state(&self.relative(path))
    }

    /// The shape of `text`'s parse as `path` ([`crate::grammar::frontend::Frontend::shape`]),
    /// as lint reads it (recovering); 0 where no front end reads it.
    pub fn tree_shape(&self, path: &Path, text: &str) -> u64 {
        let rel = self.relative(path);
        let Some(lang) = self.grammar.lang_for(&rel) else { return 0 };
        let Some(front) = self.grammar.native_for(lang) else { return 0 };
        let options: Vec<_> = self.language_options.values(lang, &rel).collect();
        let frontend = &self.grammar.natives[front].frontend;
        frontend.parse(text, &rel, &options, true).map_or(1, |parsed| frontend.shape(&parsed) | 2)
    }

    /// Whether `text` parses whole (no recovery) as `path`'s language;
    /// `true` where no front end reads it.
    pub fn parses(&self, path: &Path, text: &str) -> bool {
        let rel = self.relative(path);
        let Some(lang) = self.grammar.lang_for(&rel) else { return true };
        let Some(front) = self.grammar.native_for(lang) else { return true };
        let options: Vec<_> = self.language_options.values(lang, &rel).collect();
        self.grammar.natives[front].frontend.parse(text, &rel, &options, false).is_ok()
    }

    /// The active rules split into masks to run side by side: one group
    /// unless the file is big enough to be worth the duplicated attribute
    /// and fact work.
    fn rule_groups(&self, active: &[bool], len: usize, jobs: usize) -> Vec<Vec<bool>> {
        let on: Vec<usize> = (0..active.len()).filter(|&i| active[i]).collect();
        let k = if jobs <= 1 || len < self.split_at { 1 } else { (len / self.split_at.max(1)).clamp(2, 8).min(jobs).min(on.len().max(1)) };
        if k <= 1 {
            return vec![active.to_vec()];
        }
        let mut groups = vec![vec![false; active.len()]; k];
        for (i, &fi) in on.iter().enumerate() {
            groups[i % k][fi] = true;
        }
        groups
    }

    /// The compiled parse plan for units read only for semantic questions:
    /// how many token kinds are attached, how many matchers of all the
    /// layer mask enables, and whether child layers follow that mask.
    pub fn unit_plan(&self) -> (usize, usize, usize, bool) {
        let tokens = self.unit_token_kinds.iter().flatten().filter(|&&on| on).count();
        (tokens, self.unit_overlays.iter().filter(|&&on| on).count(), self.unit_overlays.len(), self.unit_child_layers)
    }

    /// Why [`Linter::unit_plan`] attaches tokens.
    pub fn unit_token_reasons(&self) -> &[String] {
        &self.unit_token_reasons
    }

    /// A context on `tree`'s root outside any rule: for the tree's names,
    /// which native facts answer name questions from.
    pub(super) fn tree_ctx<'a>(
        &'a self,
        lang: usize,
        tree: &'a Tree,
        (source, lines, file): (&'a str, &'a crate::line_index::LineIndex, &'a str),
        memo: &'a AttrMemo<'a>,
        reindented: &'a RefCell<HashMap<usize, String>>,
        native: Option<&'a (dyn Native + 'a)>,
    ) -> Ctx<'a> {
        Ctx {
            grammar: &self.grammar,
            names: &self.names,
            lang,
            tree,
            node: tree.root,
            source,
            lines,
            file,
            file_id: 0,
            options: &[],
            language_options: Some(&self.language_options),
            reindented,
            attrs: &self.attrs,
            memo,
            locals: None,
            native,
            indents: &NO_INDENTS,
            indent_reset: None,
            profile: self.profile.as_ref(),
            world: None,
        }
    }

    /// Runs every active rule on the nodes of `tree` they target.
    /// In an editor's run (the tree tracked), starts from `carry`, keeping
    /// every answer and node's diagnostics what `dirty` changed leaves
    /// standing, and returns what the next lint of the file starts from.
    fn check_tree<'a>(&'a self, tree: &'a Tree, run: &Run<'a>, programs: &'a program::Snapshot, native: Option<&'a (dyn Native + 'a)>, out: &mut Vec<Diagnostic>,
        carry: Option<(editing::WorldCarry, std::sync::Arc<Reads>)>, dirty: crate::footprint::Dirty) -> Option<editing::WorldCarry> {
        crate::footprint::tracking(tree, run.text, || self.check_tracked(tree, run, programs, native, out, carry, dirty))
    }

    fn check_tracked<'a>(&'a self, tree: &'a Tree, run: &Run<'a>, programs: &'a program::Snapshot, native: Option<&'a (dyn Native + 'a)>, out: &mut Vec<Diagnostic>,
        carry: Option<(editing::WorldCarry, std::sync::Arc<Reads>)>, mut dirty: crate::footprint::Dirty) -> Option<editing::WorldCarry> {
        let _owner = crate::alloc::heap::Owner::enter(crate::alloc::heap::RULES);
        // Nodes run in document order, so a rule's indentation fix of a line
        // is known before it checks the lines below. Per rule: what one rule
        // fixes never changes what another sees, so rules can run apart.
        let reindented: Vec<RefCell<HashMap<usize, String>>> = self.rules.iter().map(|_| RefCell::default()).collect();
        let memo = AttrMemo::default();
        if let Some(slot) = run.nav_names {
            if let Some(cached) = slot.get() {
                memo.seed_names(cached.clone());
            }
        }
        let no_reindent = RefCell::default();
        let tree_ctx = self.tree_ctx(run.lang, tree, (run.text, run.lines, run.file), &memo, &no_reindent, native);
        let world = world::LintWorld::in_run(self, run.path, tree_ctx, programs);
        let _noting = Noting::start(memo.file_vm(), run.met);
        let editor = programs.editor.is_some() && tree.regions().is_some();
        memo.file_vm().set_firewall(editor.then_some(tree.root));
        let root_ctx = Ctx { node: tree.root, world: Some(&world), ..tree_ctx };
        let wall_value = |attr: u16| crate::vm::Host::attr(&root_ctx, tree.root, attr).map(|value| crate::vm::to_value(value, &root_ctx, run.text).fingerprint());
        let mut walls = Vec::new();
        let mut kept: Vec<Option<editing::NodeResult>> = Vec::new();
        if let Some((mut carried, previous)) = carry {
            editing::replay(&previous, run.path);
            // The names, numbered as before, and what changed in them. Name
            // conditions read only the tree.
            let mut conditions = std::mem::take(&mut carried.conditions);
            conditions.retain(|&(node, _), (_, read)| {
                let kept = tree.regions().is_some_and(|regions| regions.chunk(node).is_some()) && !read.meets(&dirty);
                if kept { read.shift(&dirty) }
                kept
            });
            *memo.name_conditions.borrow_mut() = conditions;
            *memo.previous_names.borrow_mut() = carried.names.take();
            if let Some(before) = memo.previous_names.borrow().as_deref() {
                let names = Ctx { world: Some(&world), ..tree_ctx }.names();
                if !names.same_shape(before) {
                    dirty.union(&crate::footprint::Dirty::all());
                } else if let Some(regions) = tree.regions() {
                    let (changed, uses) = names.changed_since(before);
                    for node in uses { dirty.add_atom(crate::footprint::Atom::table(crate::footprint::tables::USES, node)) }
                    for node in changed {
                        if regions.chunk(node).is_some() { dirty.add(&regions.atom(crate::footprint::Read::Names, node)) }
                    }
                }
            }
            kept = std::mem::take(&mut carried.results);
            walls = std::mem::take(&mut carried.walls);
            world.carry_in(carried, &mut dirty);
            // A wall the edit reached changes for its readers only when its
            // value does.
            for (attr, before, read) in &mut walls {
                if read.meets(&dirty) && wall_value(*attr) != Some(*before) { dirty.add_atom(crate::vm::wall_atom(*attr)) }
            }
        }
        let mut results: Vec<Option<editing::NodeResult>> = Vec::new();
        if editor { results.resize_with(tree.nodes.len(), || None) }
        // Resolve reachability before dispatch: a reference may select a
        // declaration earlier in the tree, and several owners can reach it.
        let mut linked: crate::fx_hash::FxHashMap<u32, Vec<usize>> = Default::default();
        let selection_owners = if self.by_selection.values().flatten().any(|(_, rules)| rules.iter().any(|&fi| run.active[fi])) {
            tree.order.as_slice()
        } else { &[] };
        for &owner in selection_owners {
            let Some(selections) = self.by_selection.get(&tree.node(owner).matcher) else { continue };
            for (selection, rules) in selections {
                if !rules.iter().any(|&fi| run.active[fi]) { continue; }
                // Its selection runs here, and can fail here.
                for &fi in rules.iter().filter(|&&fi| run.active[fi]) { run.meets(fi) }
                let nodes = match selection {
                    NodeSelection::Attribute(attr) => {
                        memo.enter_node(owner);
                        let ctx = Ctx { node: owner, world: Some(&world), ..tree_ctx };
                        let session = crate::vm::Session::new(&ctx, owner, &[]);
                        let selected = session.value(&crate::vm::VExpr::Attr(*attr), None);
                        match selected {
                            Some(Value::Null) => Ok(Vec::new()),
                            Some(Value::Node(node, _)) => Ok(vec![node]),
                            Some(Value::List(values)) => values.iter().filter(|value| !matches!(value, Value::Null))
                                .map(|value| match value {
                                    Value::Node(node, _) => Ok(*node),
                                    _ => Err("expected a node, a list of nodes, or null".into()),
                                }).collect(),
                            Some(_) => Err("expected a node, a list of nodes, or null".into()),
                            None => Err(session.error()),
                        }
                    }
                };
                match nodes {
                    Ok(nodes) => for node in nodes {
                        if tree.nodes.get(node as usize).is_none() { continue; }
                        let selected = linked.entry(node).or_default();
                        for &fi in rules.iter().filter(|&&fi| run.active[fi]) {
                            if !selected.contains(&fi) { selected.push(fi); }
                        }
                    },
                    Err(error) => {
                        let names = rules.iter().filter(|&&fi| run.active[fi]).map(|&fi| self.rules[fi].name.as_str()).collect::<Vec<_>>().join(", ");
                        let node = tree.node(owner);
                        out.push(Diagnostic::new(
                            ENGINE_RULE.into(), Severity::Error, format!("node selection for `{names}` failed here: {error}"),
                            None, node.start as usize, node.end as usize,
                        ));
                    },
                }
            }
        }
        for rules in linked.values_mut() { rules.sort_unstable(); }
        // In non-editor runs without `met`, a rule whose first `when` only reads
        // a unique root-node ancestor (`root_kind.flag`, etc.)
        // evaluates identically for every non-root node: once it fails on one
        // non-root node, skip the rule for the rest of the file.
        let hoist_eligible = !editor && run.met.is_none();
        let root_matcher = tree.node(tree.root).matcher;
        let unique_root_matcher = hoist_eligible
            && root_matcher != ROOT
            && root_matcher != TEXT
            && tree.nodes.iter().enumerate().all(|(i, n)| i as u32 == tree.root || n.matcher != root_matcher);
        let mut file_skip = if unique_root_matcher { vec![false; self.rules.len()] } else { Vec::new() };
        for &id in &tree.order {
            let node = tree.node(id);
            if let Some(offsets) = run.offsets {
                let (start, end) = (node.start as usize, node.end as usize);
                let i = offsets.partition_point(|&at| at < start);
                if offsets.get(i).is_none_or(|&at| at > end) {
                    continue;
                }
            }
            let linked_here = linked.get(&id).cloned().unwrap_or_default();
            // A node whose diagnostics read nothing the edit changed keeps
            // them (none of its rules reads indentation fixes above it).
            if let Some(previous) = kept.get_mut(id as usize).and_then(Option::take) {
                let found = (previous.linked == linked_here && !previous.read.meets(&dirty))
                    .then(|| editing::shifted(&previous.found, &dirty)).flatten();
                if let Some(found) = found {
                    out.extend(found.iter().cloned());
                    results[id as usize] = Some(editing::NodeResult { read: previous.read.shifted(&dirty), linked: linked_here, found });
                    continue;
                }
            }
            let outer = editor.then(crate::footprint::begin);
            let before = out.len();
            let mut applied = false;
            let mut indented = false;
            let field_rules = tree.label(id).zip(tree.owner(id))
                .and_then(|(label, owner)| self.by_field.get(&(tree.node(owner).matcher, label)));
            memo.enter_node(id);
            let mut apply = |fi: usize| {
                if run.active[fi] {
                    if !file_skip.is_empty() && id != tree.root && file_skip[fi] {
                        return;
                    }
                    run.meets(fi);
                    applied = true;
                    indented |= !self.rules[fi].indents.is_empty();
                    memo.enter_rule(fi as u32);
                    let ctx = Ctx {
                        grammar: &self.grammar,
                        names: &self.names,
                        lang: run.lang,
                        tree,
                        node: id,
                        source: run.text,
                        lines: run.lines,
                        file: run.file,
                        file_id: 0,
                        options: run.settings.and_then(|s| s.options[fi].as_deref()).unwrap_or(&[]),
                        language_options: Some(&self.language_options),
                        reindented: &reindented[fi],
                        attrs: &self.attrs,
                        memo: &memo,
                        locals: Some((fi as u32, &self.rules[fi].locals_vm, &self.rules[fi].target_layers)),
                        native,
                        indents: &self.rules[fi].indents,
                        indent_reset: self.rules[fi].indent_reset.as_ref(),
                        profile: self.profile.as_ref(),
                        world: Some(&world),
                    };
                    let mut first_failed = false;
                    let found = match &self.profile {
                        Some(profile) => profile.time_rule(fi, || self.apply_each(&self.rules[fi], &ctx, &mut first_failed)),
                        None => self.apply_each(&self.rules[fi], &ctx, &mut first_failed),
                    };
                    if first_failed
                        && !file_skip.is_empty()
                        && id != tree.root
                        && self.rules[fi].each.is_none()
                        && self.rules[fi].indents.is_empty()
                        && self.rules[fi].when_vm.first().is_some_and(|e| Self::only_reads_ancestor(e, root_matcher))
                    {
                        file_skip[fi] = true;
                    }
                    for mut d in found {
                        if let Some(settings) = run.settings {
                            d.severity = settings.severity[fi];
                        }
                        if let Some([edit]) = d.fix.as_ref().map(|fix| fix.edits.as_slice()) {
                            record_reindent(&mut reindented[fi].borrow_mut(), run.text, run.lines, edit);
                        }
                        out.push(d);
                    }
                }
            };
            match node.matcher {
                ROOT => self.by_lang.iter().filter(|(_, l)| l.is_none_or(|l| l == run.lang)).for_each(|&(fi, _)| apply(fi)),
                TEXT => {}
                m => self.by_matcher[m as usize].iter().for_each(|&fi| apply(fi)),
            }
            if let Some(list) = field_rules {
                list.iter().for_each(|&fi| apply(fi));
            }
            for &fi in &linked_here {
                let direct = match node.matcher {
                    ROOT => self.by_lang.iter().any(|&(rule, lang)| rule == fi && lang.is_none_or(|lang| lang == run.lang)),
                    TEXT => false,
                    m => self.by_matcher[m as usize].contains(&fi),
                };
                if !direct && field_rules.is_none_or(|rules| !rules.contains(&fi)) { apply(fi); }
            }
            if let Some(outer) = outer {
                let read = crate::footprint::end(outer);
                if applied && !indented {
                    results[id as usize] = Some(editing::NodeResult { read, linked: linked_here, found: out[before..].to_vec() });
                }
            }
        }
        if let Some(slot) = run.nav_names {
            if slot.get().is_none() {
                if let Some(cached) = memo.names_cached() {
                    if cached.value.complete {
                        let _ = slot.set(cached);
                    }
                }
            }
        }
        self.attrs.report_vm_stats(&memo, tree, run.file);
        programs.editor.is_some().then(|| {
            // Walls computed now, with their values; the others as kept.
            let computed = memo.file_vm().walls();
            let mut kept_walls: Vec<_> = walls.into_iter().filter(|(attr, ..)| !computed.iter().any(|(now, _)| now == attr))
                .map(|(attr, value, read)| (attr, value, read.shifted(&dirty))).collect();
            kept_walls.extend(computed.into_iter().filter_map(|(attr, read)| Some((attr, wall_value(attr)?, read))));
            let mut carry = world.carry_out();
            carry.names = memo.names_resolved();
            carry.conditions = memo.name_conditions.take();
            carry.results = results;
            carry.walls = kept_walls;
            carry
        })
    }

/// Whether `e` evaluates identically on every non-root node of a tree whose
/// unique node of kind `root_matcher` is `tree.root`: every node read happens
/// under `VExpr::OnAncestor(root_matcher, _)` (and contains no rule `Local`).
fn only_reads_ancestor(e: &crate::vm::VExpr, root_matcher: u32) -> bool {
    use crate::vm::VExpr;
    fn no_local(e: &VExpr) -> bool {
        match e {
            VExpr::Local(_) => false,
            VExpr::Const(_) | VExpr::Node | VExpr::Text | VExpr::Parent | VExpr::Offset | VExpr::EndOffset
            | VExpr::Index | VExpr::Line | VExpr::Attr(_) | VExpr::ParentAttr(_) | VExpr::Field(_)
            | VExpr::FieldPresent(_) | VExpr::FieldCount(_) | VExpr::Is { .. } | VExpr::InField(..)
            | VExpr::InFields(_) | VExpr::Bound(_) | VExpr::Option(_) | VExpr::Builtin(_) | VExpr::Fact { .. }
            | VExpr::Ancestor(..) | VExpr::Containing(_) => true,
            VExpr::Not(a) | VExpr::Neg(a) | VExpr::IsNull(a) | VExpr::NonEmpty(a) | VExpr::OnParent(a)
            | VExpr::OnField(_, a) | VExpr::OnSibling(_, a) | VExpr::OnAncestor(_, a) | VExpr::FieldElse(_, a)
            | VExpr::IsValue(a, _) | VExpr::IsTests(a, _) | VExpr::Key(a, _) | VExpr::Position(a, _)
            | VExpr::Pattern(a, _) | VExpr::Inlined(_, a, _) | VExpr::Trait(a, ..) => no_local(a),
            VExpr::Binary(_, a, b) | VExpr::Coalesce(a, b) | VExpr::Nullish(a, b) | VExpr::Let(a, _, b) => {
                no_local(a) && no_local(b)
            }
            VExpr::If(c, a, b) => no_local(c) && no_local(a) && no_local(b),
            VExpr::Member(a, _, p) => no_local(a) && p.as_deref().is_none_or(no_local),
            VExpr::Call(_, args) | VExpr::List(args) | VExpr::Record(_, args) | VExpr::Template(args)
            | VExpr::QueryCall(_, _, args) => args.iter().all(no_local),
            _ => false,
        }
    }
    match e {
        VExpr::Const(_) | VExpr::Option(_) => true,
        VExpr::OnAncestor(m, inner) => *m == root_matcher && no_local(inner),
        VExpr::Not(a) | VExpr::Neg(a) | VExpr::IsNull(a) | VExpr::NonEmpty(a) | VExpr::Key(a, _) => {
            Self::only_reads_ancestor(a, root_matcher)
        }
        VExpr::Binary(_, a, b) | VExpr::Coalesce(a, b) | VExpr::Nullish(a, b) => {
            Self::only_reads_ancestor(a, root_matcher) && Self::only_reads_ancestor(b, root_matcher)
        }
        VExpr::If(c, a, b) => {
            Self::only_reads_ancestor(c, root_matcher)
                && Self::only_reads_ancestor(a, root_matcher)
                && Self::only_reads_ancestor(b, root_matcher)
        }
        VExpr::Call(_, args) => args.iter().all(|a| Self::only_reads_ancestor(a, root_matcher)),
        _ => false,
    }
}

/// The rule's diagnostics on one node: one, or one per `each` item.
    fn apply_each(&self, f: &Rule, ctx: &Ctx, first_failed: &mut bool) -> Vec<Diagnostic> {
        #[cfg(feature = "work")]
        let _work = crate::work::enter("rule", || {
            use std::hash::{Hash, Hasher};
            let mut hash = crate::fx_hash::FxHasher::default();
            f.name.hash(&mut hash);
            let key = hash.finish();
            (key, key, f.name.clone())
        });
        #[cfg(feature = "work")]
        let _owner = crate::work::owner(&f.name);
        if f.each.is_none() {
            if let Some(first_when) = f.when_vm.first() {
                if let Some(Some(false)) = crate::vm::holds_fast(ctx, ctx.node, first_when) {
                    *first_failed = true;
                    return Vec::new();
                }
            }
            let session = crate::vm::Session::new(ctx, ctx.node, &f.locals_vm);
            return self.apply_item(f, ctx, &session, None, first_failed).into_iter().collect();
        }
        // Rule `let`s never read the item: one session serves every item.
        let session = crate::vm::Session::new(ctx, ctx.node, &f.locals_vm);
        let failed = |e: String| {
            let node = ctx.tree.node(ctx.node);
            vec![f.failure(e, node.start as usize, node.end as usize)]
        };
        if !f.node_when.is_empty() {
            // Guard lambdas are compiled after the rule's item slot even
            // though these guards do not read that item yet.
            let ready = (|| {
                for i in 0..f.node_when.len() {
                    if !self.condition_holds(&session, Some(crate::vm::V::Null), &f.node_when_vm, i)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            })();
            match ready {
                Ok(true) => {}
                Ok(false) => return Vec::new(),
                Err(e) => return failed(e),
            }
        }
        let mut out = Vec::new();
        let vm_items = f.each_vm.as_ref().and_then(|e| session.items(e));
        match vm_items {
            Some(items) => {
                let mut ignored = false;
                for item in items {
                    out.extend(self.apply_item(f, ctx, &session, Some(item), &mut ignored));
                }
            }
            None => {
                return failed(session.error());
            }
        }
        out
    }

    /// One report, optionally bound to an `each` item.
    fn apply_item(&self, f: &Rule, ctx: &Ctx, session: &crate::vm::Session<'_, Ctx>, item: Option<crate::vm::V>, first_failed: &mut bool) -> Option<Diagnostic> {
        let node = ctx.tree.node(ctx.node);
        let (start, end) = (node.start as usize, node.end as usize);
        let failed = |e: String| f.failure(e, start, end);
        for i in 0..f.when.len() {
            match self.condition_holds(session, item, &f.when_vm, i) {
                Ok(true) => {}
                Ok(false) => {
                    if i == 0 { *first_failed = true; }
                    return None;
                }
                Err(e) => return Some(failed(e)),
            }
        }
        let fix = match f.fix.as_ref().map(|plan| self.fix_here(plan, ctx, session, item, start, end)).transpose() {
            // Already what the fix wants: nothing to report.
            Ok(Some(Some(fix))) if !fix.changes() => return None,
            Ok(fix) => fix.flatten(),
            Err(e) => return Some(failed(e)),
        };
        let mut suggestions = Vec::new();
        for plan in &f.suggestions {
            match self.fix_here(plan, ctx, session, item, start, end) {
                Ok(Some(fix)) if fix.changes() => match self.clause(session, item, plan.title.as_ref().and_then(|t| t.vm.as_ref())) {
                    Ok(title) => suggestions.push(Suggestion { title: title.text().into_owned(), fix }),
                    Err(e) => return Some(failed(e)),
                },
                Ok(_) => {}
                Err(e) => return Some(failed(e)),
            }
        }
        let (start, end) = match (f.report, &fix) {
            (Report::Change, Some(Fix { edits, .. })) if !edits.is_empty() => (edits[0].start, edits[0].end),
            (Report::End, _) => (end, end),
            _ => (start, end),
        };
        // Offsets locate points; only records and nodes select a span.
        let (start, end) = match &f.report_at {
            Some(_) => {
                let boundary = |n: f64| {
                    let mut at = (n.max(0.0) as usize).min(ctx.source.len());
                    while !ctx.source.is_char_boundary(at) {
                        at -= 1;
                    }
                    at
                };
                let span = self.clause(session, item, f.report_at_vm.as_ref()).and_then(|v| match v {
                    Value::Node(id, _) => {
                        let n = ctx.tree.node(id);
                        Ok((n.start as usize, n.end as usize))
                    }
                    Value::Record(_) => {
                        let s = boundary(v.key("start").num()?);
                        let e = match v.key("end") {
                            Value::Null => end.max(s),
                            e => boundary(e.num()?).max(s),
                        };
                        Ok((s, e))
                    }
                    v => v.num().map(|n| {
                        let s = boundary(n);
                        (s, s)
                    }),
                });
                match span {
                    Ok(span) => span,
                    Err(e) => return Some(failed(e)),
                }
            }
            None => (start, end),
        };
        // Through the VM: `[index, text]` in one expression.
        let message_vm = f.message_vm.as_ref();
        let lowered = message_vm.and_then(|vm| match session.value(vm, item)? {
            Value::List(pair) => Some((pair.get(1)?.text().into_owned(), pair.first()?.num().ok()? as usize)),
            _ => None,
        });
        let (message, message_index) = match (&f.message, lowered) {
            (Some(_), Some((text, index))) => (text, Some(index)),
            (Some(_), None) => return Some(failed(session.error())),
            (None, _) => (f.name.clone(), Some(0)),
        };
        Some(Diagnostic { fix, suggestions, ..Diagnostic::new(f.name.clone(), f.severity, message, message_index, start, end) })
    }

    /// A fix or suggestion at this node; `None` when its `if` does not hold.
    fn fix_here(&self, plan: &FixPlan, ctx: &Ctx, session: &crate::vm::Session<'_, Ctx>, item: Option<crate::vm::V>, start: usize, end: usize) -> Result<Option<Fix>, String> {
        if let Some(when) = &plan.when {
            if !self.clause(session, item, when.vm.as_ref())?.truthy() {
                return Ok(None);
            }
        }
        let mut regions = Vec::with_capacity(plan.parts.len());
        let mut moved = None;
        for part in &plan.parts {
            let text = self.clause(session, item, part.text.vm.as_ref())?.text().into_owned();
            if part.target == FixTarget::File {
                if text.is_empty() {
                    return Err("`fix file as` needs a path".to_owned());
                }
                let at = |path: &str| crate::config::source::normalize_path(&self.root.join(path));
                let to = at(&text);
                moved = (to != at(ctx.file)).then_some(to);
                continue;
            }
            let (start, end) = match &part.at {
                Some(at) => explicit_fix_region(ctx, self.clause(session, item, at.vm.as_ref())?)?,
                None => fix_region(ctx.source, start, end, part.target),
            };
            regions.push(Region { start, end, text });
        }
        Fix::from_regions(ctx.source, regions).map(|fix| Some(Fix { moved, ..fix }))
    }
}

/// What every rule run over one file shares.
struct Run<'a> {
    path: &'a Path,
    lang: usize,
    text: &'a str,
    lines: &'a LineIndex,
    file: &'a str,
    active: &'a [bool],
    /// Inside a `files` block: the severities and runtime options there.
    settings: Option<&'a scopes::FileSettings>,
    /// What a mapping notes per rule (only kept when asked for).
    met: Option<&'a Meeting>,
    /// When set, evaluate rules only on nodes covering at least one sorted
    /// byte offset in this slice.
    offsets: Option<&'a [usize]>,
    /// Shared resolved-names slot for cached navigation parses.
    nav_names: Option<&'a std::sync::OnceLock<reads::Cached<std::sync::Arc<crate::names::Resolved>>>>,
}

impl Run<'_> {
    fn meets(&self, rule: usize) {
        if let Some(meeting) = self.met { meeting.met[rule].store(true, std::sync::atomic::Ordering::Relaxed) }
    }
}

/// What a mapping run notes about the file and each rule.
pub(crate) struct Meeting {
    /// Per rule: whether it met a node of the file.
    pub(crate) met: Vec<AtomicBool>,
    /// Text gates (`requires`) turned off every rule that would have run:
    /// the file was never parsed.
    pub(crate) gated: AtomicBool,
    /// The `fn`s called and `let` attributes read, by id.
    pub(crate) noted: std::sync::Mutex<(crate::fx_hash::FxHashSet<u32>, crate::fx_hash::FxHashSet<u16>)>,
}

impl Meeting {
    pub(crate) fn new(rules: usize) -> Meeting {
        Meeting { met: (0..rules).map(|_| AtomicBool::new(false)).collect(), gated: AtomicBool::new(false), noted: Default::default() }
    }
}

/// While alive, `vm` notes what a mapping run evaluates; then hands it to
/// the run's meeting.
struct Noting<'m> {
    vm: &'m crate::vm::FileVm,
    meeting: &'m Meeting,
}

impl<'m> Noting<'m> {
    fn start(vm: &'m crate::vm::FileVm, meeting: Option<&'m Meeting>) -> Option<Noting<'m>> {
        let meeting = meeting?;
        vm.note_evaluated();
        Some(Noting { vm, meeting })
    }
}

impl Drop for Noting<'_> {
    fn drop(&mut self) {
        let (functions, attrs) = self.vm.take_noted();
        let mut noted = self.meeting.noted.lock().expect("noted");
        noted.0.extend(functions);
        noted.1.extend(attrs);
    }
}

/// Minimal cached resolution host for verifying whether a changed file's
/// `pulled` specifiers all land inside the already-walked program set.
struct PullsCheckHost<'a> {
    anchor: &'a Path,
    listings: RefCell<crate::fx_hash::FxHashMap<std::ffi::OsString, Option<std::sync::Arc<reads::Listing>>>>,
    configs: RefCell<crate::fx_hash::FxHashMap<PathBuf, std::sync::Arc<crate::names::modules::resolution::Configuration>>>,
    links: RefCell<crate::fx_hash::FxHashMap<PathBuf, Option<PathBuf>>>,
    texts: RefCell<crate::fx_hash::FxHashMap<std::ffi::OsString, Option<std::sync::Arc<str>>>>,
}

impl<'a> PullsCheckHost<'a> {
    fn new(anchor: &'a Path) -> Self {
        Self { anchor, listings: Default::default(), configs: Default::default(), links: Default::default(), texts: Default::default() }
    }

    fn listing(&self, dir: &Path) -> Option<std::sync::Arc<reads::Listing>> {
        let key = dir.as_os_str();
        if let Some(found) = self.listings.borrow().get(key) { return found.clone() }
        let listing = reads::list_known(dir, &|parent| self.listing(parent)).map(std::sync::Arc::new);
        self.listings.borrow_mut().insert(key.to_os_string(), listing.clone());
        listing
    }

    fn missing_folder(&self, path: &Path) -> bool {
        reads::missing_ancestor(path, &|dir| self.listing(dir)).is_some()
    }
}

impl crate::names::modules::resolution::Host for PullsCheckHost<'_> {
    fn program(&self) -> crate::names::question::Known<u32> { crate::names::question::Known::Yes(0) }
    fn path(&self, _: u32) -> crate::names::question::Known<PathBuf> { crate::names::question::Known::Yes(self.anchor.join("_")) }
    fn text(&self, path: &Path, _: &crate::names::question::QueryContext) -> crate::names::question::Known<Option<String>> {
        let key = path.as_os_str();
        if let Some(found) = self.texts.borrow().get(key) {
            return crate::names::question::Known::Yes(found.as_deref().map(str::to_owned));
        }
        let text = if reads::overlaid(path).is_none()
            && (self.missing_folder(path)
                || path.parent().and_then(|dir| self.listing(dir)).is_some_and(|listing| !reads::is_file_listed(path, &listing)))
        {
            None
        } else {
            reads::read_unrecorded(path).0
        };
        self.texts.borrow_mut().insert(key.to_os_string(), text.clone());
        crate::names::question::Known::Yes(text.as_deref().map(str::to_owned))
    }
    fn is_file(&self, path: &Path, _: &crate::names::question::QueryContext) -> crate::names::question::Known<bool> {
        if reads::overlaid(path).is_none() && self.missing_folder(path) {
            return crate::names::question::Known::Yes(false);
        }
        let found = match path.parent().and_then(|dir| self.listing(dir)) {
            Some(listing) => reads::is_file_listed(path, &listing),
            None => reads::is_file_unrecorded(path),
        };
        crate::names::question::Known::Yes(found)
    }
    fn is_dir(&self, path: &Path, _: &crate::names::question::QueryContext) -> crate::names::question::Known<bool> {
        if self.missing_folder(path) {
            return crate::names::question::Known::Yes(false);
        }
        let found = match path.parent().and_then(|dir| self.listing(dir)) {
            Some(listing) => reads::is_dir_listed(path, &listing),
            None => reads::is_dir_unrecorded(path),
        };
        crate::names::question::Known::Yes(found)
    }
    fn scope(&self, _: &Path, _: &crate::names::question::QueryContext) -> crate::names::question::Known<Option<crate::names::question::ScopeRef>> {
        crate::names::question::Known::Yes(None)
    }
    fn ambient(&self, _: u32, _: &str, _: u64, _: &crate::names::question::QueryContext) -> crate::names::question::Known<Option<crate::names::question::ScopeRef>> {
        crate::names::question::Known::Yes(None)
    }
    fn configuration(
        &self,
        _: &crate::names::modules::resolution::Settings,
        directory: &Path,
        load: &mut dyn FnMut() -> Result<std::sync::Arc<crate::names::modules::resolution::Configuration>, ()>,
    ) -> Result<std::sync::Arc<crate::names::modules::resolution::Configuration>, ()> {
        if let Some(found) = self.configs.borrow().get(directory) {
            return Ok(found.clone());
        }
        let loaded = load()?;
        self.configs.borrow_mut().insert(directory.to_path_buf(), loaded.clone());
        Ok(loaded)
    }
    fn link(&self, dir: &Path, _: &crate::names::question::QueryContext) -> crate::names::question::Known<Option<PathBuf>> {
        if let Some(found) = self.links.borrow().get(dir) {
            return crate::names::question::Known::Yes(found.clone());
        }
        let found = match dir.parent().and_then(|parent| self.listing(parent)) {
            Some(listing) if !reads::may_be_link(dir, &listing) => None,
            _ => reads::resolve_link_unrecorded(dir),
        };
        self.links.borrow_mut().insert(dir.to_path_buf(), found.clone());
        crate::names::question::Known::Yes(found)
    }
}

/// What a [`reads::ScanTest::Pulls`] keeps per file: its pulled specifiers
/// and whether it would join a program (`None`: a root, in regardless),
/// hashed, with bit 0 encoding `contributes`, bit 1 encoding `pulled_in`,
/// and bit 2 encoding `joins == Some(true)`.
pub(crate) fn pulls_hash(specifiers: &[String], joins: Option<bool>, contributes: bool) -> u64 {
    let raw = reads::hash_bytes(format!("{joins:?}\n{}", specifiers.join("\n")).as_bytes());
    (raw & !7) | (u64::from(joins == Some(true)) << 2) | (u64::from(joins.is_some()) << 1) | u64::from(contributes)
}

/// One file's problems as `defer to` weighs them ([`Linter::defer`]).
struct Deferral<'a> {
    found: &'a [Diagnostic],
    /// Per problem: where it is reported, and the ranges its fixes rewrite.
    regions: Vec<Vec<std::ops::Range<usize>>>,
    /// Per problem: the rules its rule defers to, when it defers.
    names: Vec<Option<&'a [String]>>,
}

#[derive(Clone, Copy, PartialEq)]
enum DeferState { Open, Weighing, Kept, Dropped }

impl Deferral<'_> {
    /// Whether problem `i` stays: no kept problem of a rule it defers to
    /// overlaps it. A named problem that defers in turn is weighed first; one
    /// already being weighed (a cycle) counts as kept.
    fn kept(&self, i: usize, states: &mut [DeferState]) -> bool {
        match states[i] {
            DeferState::Kept | DeferState::Weighing => return true,
            DeferState::Dropped => return false,
            DeferState::Open => {}
        }
        let Some(names) = self.names[i] else {
            states[i] = DeferState::Kept;
            return true;
        };
        states[i] = DeferState::Weighing;
        let rule = &self.found[i].rule;
        let hidden = (0..self.found.len()).any(|j| {
            let other = &self.found[j].rule;
            j != i && other != rule && names.iter().any(|name| crate::path_globs::wildcard(name, other))
                && self.regions[i].iter().any(|a| self.regions[j].iter().any(|b| overlaps(a, b)))
                && self.kept(j, states)
        });
        states[i] = if hidden { DeferState::Dropped } else { DeferState::Kept };
        !hidden
    }
}

static ACTIVE_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

thread_local! {
    static WORKER_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Marks the calling thread as an active worker in [`ACTIVE_WORKERS`] so nested
/// helpers do not oversubscribe the machine while workers are busy.
pub struct WorkerGuard(bool);

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if self.0 {
            ACTIVE_WORKERS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            WORKER_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
}

pub fn worker_active() -> WorkerGuard {
    let entered = WORKER_DEPTH.with(|d| {
        let prev = d.get();
        d.set(prev + 1);
        prev == 0
    });
    if entered {
        ACTIVE_WORKERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    WorkerGuard(entered)
}

/// Partitions `0..total` into `workers` contiguous slices so each worker starts
/// in a different region of a path-sorted file list (warming distinct project
/// configs in parallel instead of convoying on the same `Memo::get` condvar),
/// then steals from whichever slice has the most remaining items.
pub struct WorkSteal {
    ranges: Vec<(std::sync::atomic::AtomicUsize, usize)>,
}

impl WorkSteal {
    pub fn new(total: usize, workers: usize) -> Self {
        let workers = workers.max(1).min(total.max(1));
        let mut ranges = Vec::with_capacity(workers);
        for w in 0..workers {
            let start = w * total / workers;
            let end = (w + 1) * total / workers;
            ranges.push((std::sync::atomic::AtomicUsize::new(start), end));
        }
        Self { ranges }
    }

    pub fn next(&self, worker: usize) -> Option<usize> {
        if let Some((cursor, end)) = self.ranges.get(worker) {
            let idx = cursor.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if idx < *end { return Some(idx) }
        }
        loop {
            let mut best = None;
            let mut best_rem = 0usize;
            for (i, (cursor, end)) in self.ranges.iter().enumerate() {
                let cur = cursor.load(std::sync::atomic::Ordering::Relaxed);
                if cur < *end {
                    let rem = *end - cur;
                    if rem > best_rem {
                        best_rem = rem;
                        best = Some(i);
                    }
                }
            }
            let victim = best?;
            let (cursor, end) = &self.ranges[victim];
            let idx = cursor.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if idx < *end { return Some(idx) }
        }
    }
}

/// Temporarily releases this worker's slot in [`ACTIVE_WORKERS`] while sleeping
/// on a `Condvar` so the thread building a shared program answer can use the
/// idle cores.
pub(crate) struct WorkerPark(bool);

impl Drop for WorkerPark {
    fn drop(&mut self) {
        if self.0 {
            ACTIVE_WORKERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

pub(crate) fn park_worker() -> WorkerPark {
    let active = WORKER_DEPTH.with(|d| d.get() > 0);
    if active {
        ACTIVE_WORKERS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
    WorkerPark(active)
}

/// How many worker threads an inner parallel helper may spawn without
/// oversubscribing `available_parallelism`.
pub(crate) fn nested_workers(wanted: usize) -> usize {
    let cap = std::thread::available_parallelism().map_or(1, usize::from);
    let active = ACTIVE_WORKERS.load(std::sync::atomic::Ordering::Relaxed);
    cap.saturating_sub(active).min(wanted).max(1)
}

/// Byte ranges share text; an empty range overlaps what holds its offset.
fn overlaps(a: &std::ops::Range<usize>, b: &std::ops::Range<usize>) -> bool {
    if a.is_empty() || b.is_empty() { a.start <= b.end && b.start <= a.end } else { a.start < b.end && b.start < a.end }
}

/// What a recovering parse says about a region it could not read.
fn unread_message(broken: &crate::grammar::frontend::Broken, text: &str, lines: &LineIndex) -> String {
    let first = lines.line_of(broken.start as usize) + 1;
    let last = lines.line_of((broken.end as usize).saturating_sub(1).max(broken.start as usize).min(text.len())) + 1;
    let span = if first == last { format!("line {first}") } else { format!("lines {first}-{last}") };
    format!("could not parse this: {}; {span} read as plain text", broken.message)
}

fn engine_warning(at: usize, message: String) -> Diagnostic {
    Diagnostic::new(ENGINE_RULE.into(), Severity::Warn, message, None, at, at)
}

/// The text a fix rewrites: the node, or the whitespace just before or
/// after it (stopping at a comment or code).
fn fix_region(source: &str, start: usize, end: usize, target: FixTarget) -> (usize, usize) {
    match target {
        FixTarget::Node => (start, end),
        FixTarget::SpaceBefore => {
            let ws = source[..start].len() - source[..start].trim_end().len();
            (start - ws, start)
        }
        FixTarget::SpaceAfter => {
            let ws = source[end..].len() - source[end..].trim_start().len();
            (end, end + ws)
        }
        // Never a region: `fix_here` takes it as the file's new path.
        FixTarget::File => (start, start),
    }
}

fn explicit_fix_region(ctx: &Ctx<'_>, value: Value<'_>) -> Result<(usize, usize), String> {
    let boundary = |value: Value<'_>| {
        let Value::Num(number) = value else { return Err("fix span offsets must be numbers".to_owned()) };
        if !number.is_finite() || number < 0.0 || number.fract() != 0.0 || number > ctx.source.len() as f64 {
            return Err("fix span offsets must be finite integers within the file".to_owned());
        }
        let offset = number as usize;
        if !ctx.source.is_char_boundary(offset) {
            return Err("fix span offsets must be UTF-8 boundaries".to_owned());
        }
        Ok(offset)
    };
    let (start, end) = match value {
        Value::Node(id, _) => {
            let node = ctx.tree.node(id);
            (boundary(Value::Num(node.start as f64))?, boundary(Value::Num(node.end as f64))?)
        }
        Value::Record(_) => (boundary(value.key("start"))?, boundary(value.key("end"))?),
        value => {
            let at = boundary(value)?;
            (at, at)
        }
    };
    if start > end {
        return Err("fix span start must not follow its end".to_owned());
    }
    Ok((start, end))
}

/// Remembers a fix that only rewrites a line's leading whitespace, as that
/// line's indentation once fixed.
fn record_reindent(reindented: &mut HashMap<usize, String>, source: &str, lines: &LineIndex, edit: &Edit) {
    if !edit.text.bytes().all(|b| b == b' ' || b == b'\t') {
        return;
    }
    let line = lines.line_of(edit.start);
    let line_start = lines.line_start(line);
    let text = lines.line_text(source, line);
    let ws_end = line_start + text.len() - text.trim_start_matches([' ', '\t']).len();
    // A second fix on the same line overlaps the first, which wins.
    if edit.end > ws_end || reindented.contains_key(&line) {
        return;
    }
    let fixed = format!("{}{}{}", &source[line_start..edit.start], edit.text, &source[edit.end..ws_end]);
    reindented.insert(line, fixed);
}
