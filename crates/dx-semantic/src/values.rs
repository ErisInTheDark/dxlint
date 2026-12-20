//! Values: `unwraps`, `fits`, `could` / `always`, `through` generics.

use super::memo::Memo;
use super::question::{FrameId, Known, Leaf, NodeRef, NodeValue, ScopeRef, Target};
use super::semantic::Semantic;
use super::Value;

pub use dx_names::values::compile;
pub use dx_names::values::{Carrier, CarrierRecipe, Identity, IndexedMode, IndexedRecipe, Key, Member, MemberOrigin, MemberSource};

mod algebra;
mod carriers;
#[cfg(feature = "work")]
mod census;
mod conditional;
mod enumerated;
mod eval;
mod indexed;
mod keys;
mod members;
mod metadata;
mod modified;
pub mod products;
mod reduction;

#[derive(Default)]
pub(crate) struct State {
    values: Memo<Leaf, NodeValue>,
    /// Leaves whose values are being evaluated (outermost first), each with
    /// [`Values::cycle_mark`] when it started and its asker's allowance: a
    /// leaf's value is a fact of its own.
    /// Each also keeps what the work around it had read
    /// ([`dx_tree::footprint::begin`]): a leaf's value records only its own reads.
    evaluating: std::cell::RefCell<Vec<(Leaf, u64, super::question::Asker, dx_tree::footprint::Reading)>>,
    /// Reads of a leaf still being evaluated (its seed). An unknown value
    /// computed after such a read may only reflect the unfinished cycle, so
    /// it is not kept.
    cycle_reads: std::cell::Cell<u64>,
    /// Value questions asked ([`Values::value_reads`]): an attribute that
    /// asked none answers alike in every frame.
    value_reads: std::cell::Cell<u64>,
    /// Entries of the `Known` memos being computed ([`Values::memoized`]),
    /// by memo and key hash, innermost last.
    pending: std::cell::RefCell<Vec<(usize, u64)>>,
    /// Pending entries something read while they were still being computed:
    /// the heads of cycles.
    cycle_heads: std::cell::RefCell<dx_core::fx_hash::FxHashSet<(usize, u64)>>,
    /// Whether a cycle head is being computed again: heads inside it don't
    /// retry too, so the extra work stays one recomputation.
    retrying: std::cell::Cell<bool>,
    /// Kept facts that ran out of their own allowance, by [`fact_tag`]:
    /// reading one cuts the reader, as computing it did
    /// ([`Values::read_kept`]).
    ran_out: std::cell::RefCell<dx_core::fx_hash::FxHashSet<(usize, u64)>>,
    /// Kept unknowns that read an unfinished cycle, by [`fact_tag`], with
    /// the [`super::question::Budget::fact_epoch`] they hold for
    /// ([`Values::keep_provisional`]).
    provisional: std::cell::RefCell<dx_core::fx_hash::FxHashMap<(usize, u64), u64>>,
    widened: Memo<Leaf, NodeValue>,
    traits: Memo<(Leaf, u16), Known<bool>>,
    optional: Memo<Leaf, Known<bool>>,
    identities: Memo<Leaf, Known<Option<Identity>>>,
    members: Memo<Leaf, Known<Vec<Member>>>,
    member_keys: super::memo::Walled<(Leaf, Key), Known<Option<Member>>, { dx_tree::footprint::tables::MEMBER_KEYS }>,
    key_paths: Memo<(Leaf, Vec<u16>), Key>,
    member_closed: Memo<Leaf, Known<bool>>,
    bound_arguments: Memo<Leaf, Known<Option<NodeValue>>>,
    carriers: Memo<Leaf, Known<Option<Carrier>>>,
    /// What each product inherits its members from (`Array<T>` of `T[]`):
    /// every trait and member question about it asks.
    product_bases: Memo<Leaf, Known<Option<NodeValue>>>,
    /// Globals named without arguments whose frames don't depend on where
    /// they are named (`Symbol` in every `Symbol.dispose` key), by importer.
    instances: Memo<(u32, Box<str>, u64), NodeValue>,
    /// Resolved member keys of `{global, class, path}` queries (e.g.
    /// `Symbol.dispose` / `Symbol.asyncDispose`), by importer.
    pub(super) global_keys: Memo<(u32, Box<str>, u64, Box<[Key]>), Key>,
}

impl State {
    /// Drops what an edit of the linted file may change.
    pub(crate) fn forget(&self, dirty: &dx_tree::footprint::Dirty) {
        self.values.forget(dirty);
        self.widened.forget(dirty);
        self.traits.forget(dirty);
        self.optional.forget(dirty);
        self.identities.forget(dirty);
        self.members.forget(dirty);
        self.member_keys.forget(dirty);
        self.key_paths.forget(dirty);
        self.member_closed.forget(dirty);
        self.bound_arguments.forget(dirty);
        self.carriers.forget(dirty);
        self.product_bases.forget(dirty);
        self.instances.forget(dirty);
        self.global_keys.forget(dirty);
        self.ran_out.borrow_mut().clear();
        self.provisional.borrow_mut().clear();
    }

    /// The innermost leaf still being evaluated: where a question cut short
    /// by its budget ran out ([`dx_core::profile::Profile::record_cut_root`]).
    pub(super) fn innermost(&self) -> Option<Leaf> {
        self.evaluating.borrow().last().map(|&(leaf, ..)| leaf)
    }

    /// Ends a root question: nothing is in progress any more (every open
    /// leaf already settled, so nothing is lost here).
    pub(super) fn end_root(&self) {
        debug_assert!(self.evaluating.borrow().is_empty(), "a leaf left open past its root");
        self.evaluating.borrow_mut().clear();
        self.pending.borrow_mut().clear();
        self.cycle_heads.borrow_mut().clear();
        self.retrying.set(false);
    }
}

pub struct Values<'a> {
    pub(crate) semantic: &'a Semantic<'a>,
}

/// A memoised fact's identity: its memo and its key.
pub fn fact_tag<M, K: std::hash::Hash>(memo: &M, key: &K) -> (usize, u64) {
    use std::hash::BuildHasher;
    (memo as *const M as usize, dx_core::fx_hash::FxBuild::default().hash_one(key))
}

impl<'a> std::ops::Deref for Values<'a> {
    type Target = Semantic<'a>;

    fn deref(&self) -> &Self::Target {
        self.semantic
    }
}

/// `DXLINT_LOCAL_VALUES=1`: every world evaluates other files' values itself
/// (A/B ruler).
fn share_values() -> bool {
    static LOCAL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !*LOCAL.get_or_init(|| std::env::var_os("DXLINT_LOCAL_VALUES").is_some())
}

/// `DXLINT_TRACE_UNKNOWN=1` (work builds): every memoised fact and value
/// that ends unknown prints to stderr, innermost first, with how many
/// facts were open around it: where an unknown answer came from.
#[cfg(feature = "work")]
pub(crate) fn trace_unknown() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DXLINT_TRACE_UNKNOWN").is_some())
}

/// `DXLINT_TRACE_MATCH=<text>` (work builds): every value settled for a
/// site whose text holds `<text>` prints with a hash of its shape, known
/// ones too, so two runs' outputs diff at the first answer that parts ways.
#[cfg(feature = "work")]
pub fn trace_match() -> Option<&'static str> {
    static MATCH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    MATCH.get_or_init(|| std::env::var("DXLINT_TRACE_MATCH").ok()).as_deref()
}

/// `DXLINT_TRACE_CYCLE=<text>` (work builds): every read of a memo entry or
/// value still being computed whose label holds `<text>` prints the memo
/// entries and values in progress, outermost first: the path a cycle took.
#[cfg(feature = "work")]
fn trace_cycle() -> Option<&'static str> {
    static MATCH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    MATCH.get_or_init(|| std::env::var("DXLINT_TRACE_CYCLE").ok()).as_deref()
}

#[cfg(feature = "work")]
thread_local! {
    /// Labels of the memo entries being computed, while `DXLINT_TRACE_CYCLE` is set.
    static CYCLE_MEMOS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A memo entry in progress, for [`trace_cycle`].
#[cfg(feature = "work")]
struct CycleFrame(bool);

#[cfg(feature = "work")]
impl CycleFrame {
    fn enter(label: impl FnOnce() -> String) -> Self {
        if trace_cycle().is_none() { return CycleFrame(false) }
        CYCLE_MEMOS.with(|memos| memos.borrow_mut().push(label()));
        CycleFrame(true)
    }
}

#[cfg(feature = "work")]
impl Drop for CycleFrame {
    fn drop(&mut self) {
        if self.0 { CYCLE_MEMOS.with(|memos| { memos.borrow_mut().pop(); }) }
    }
}

impl Values<'_> {
    pub fn values(&self, leaf: Leaf) -> NodeValue {
        #[cfg(feature = "work")]
        let _work = dx_core::work::enter("value", || self.census_leaf(leaf));
        self.note_value_read();
        self.world.note_entered(leaf);
        // File 0 is the linted file; others' values are work every file
        // that reads them repeats.
        let _foreign = match (self.world.profile(), leaf.target) {
            (Some(profile), Target::Node(node)) if node.file != 0 => self.world.path(node.file).zip(self.world.path(0))
                .map(|(path, linted)| profile.foreign_scope(path, node.node, linted)),
            _ => None,
        };
        let foreign = matches!(leaf.target, Target::Node(NodeRef { file, .. }) | Target::Scope(ScopeRef { file, .. }) if file != 0);
        if !foreign { return eval::values(self, leaf) }
        if !share_values() { return eval::values(self, leaf) }
        let Known::Yes(leaf) = self.semantic.leaf(leaf) else { return NodeValue::Unknown };
        if let Some(value) = eval::kept_value(self, leaf) { return value }
        let outer = dx_tree::footprint::begin();
        let value = self.world.shared_value(leaf, self.semantic, &mut || eval::values(self, leaf));
        let read = dx_tree::footprint::end(outer);
        if value != NodeValue::Unknown {
            self.semantic.values.values.insert_read(leaf, value.clone(), read);
        }
        value
    }

    /// `leaf`'s value worked out in this session, past the memo and the
    /// run's shared store: for a world making the shared answer itself.
    pub fn evaluate_unshared(&self, leaf: Leaf) -> NodeValue {
        eval::values(self, leaf)
    }

    /// Value questions asked so far (values, recipes, syntax followed
    /// through frames): the answers that may differ by frame.
    pub fn value_reads(&self) -> u64 {
        self.semantic.values.value_reads.get()
    }

    pub fn note_value_read(&self) {
        self.semantic.values.value_reads.set(self.semantic.values.value_reads.get() + 1);
    }

    pub fn unwrap_recipe(&self, leaf: Leaf) -> Known<Option<&Value>> {
        let Known::Yes(leaf) = self.semantic.leaf(leaf) else { return Known::Unknown };
        let Target::Node(node) = leaf.target else { return Known::Yes(None) };
        let Some(tree) = self.semantic.tree(node.file) else { return Known::Unknown };
        let Some(data) = tree.nodes.get(node.node as usize) else { return Known::Unknown };
        let Some(kind) = self.tables.kinds.get(data.matcher as usize) else { return Known::Yes(None) };
        let classes = self.question.get(leaf.frame).filter(|frame| frame.owner == node).map_or(0, |frame| frame.classes);
        let unwraps = kind.unwraps.iter().filter(|unwrap| unwrap.classes & classes != 0)
            .chain(kind.unwraps.iter().filter(|unwrap| unwrap.classes == 0));
        for unwrap in unwraps {
            if unwrap.effect.is_some() { continue }
            let matched = match unwrap.when {
                None => Known::Yes(true),
                Some(condition) => self.world.condition(leaf, condition, self.semantic),
            };
            match matched {
                Known::Yes(false) => continue,
                Known::Unknown => return Known::Unknown,
                Known::Yes(true) => return unwrap.value.as_ref().map_or(Known::Unknown, |value| Known::Yes(Some(value))),
            }
        }
        Known::Yes(None)
    }

    /// Records that a question read something still being decided further
    /// up (a cycle outside the memos here: item conditions, attributes), so
    /// unknown answers computed meanwhile are not kept.
    pub fn note_cycle_read(&self) {
        let state = &self.semantic.values;
        state.cycle_reads.set(state.cycle_reads.get() + 1);
    }

    /// [`trace_cycle`]: a read of `label`, still being computed.
    #[cfg(feature = "work")]
    pub(crate) fn trace_cycle_read(&self, kind: &str, label: impl FnOnce() -> String) {
        let Some(needle) = trace_cycle() else { return };
        let label = label().replace(['\n', '\r', '\t'], " ");
        if !label.contains(needle) { return }
        let short = |text: String| text.chars().take(120).collect::<String>();
        eprintln!("CYCLE {kind} {}", short(label));
        CYCLE_MEMOS.with(|memos| for memo in memos.borrow().iter() { eprintln!("  memo  {}", short(memo.replace(['\n', '\r', '\t'], " "))) });
        let leaves: Vec<Leaf> = self.semantic.values.evaluating.borrow().iter().map(|&(leaf, ..)| leaf).collect();
        for leaf in leaves { eprintln!("  value {}", short(self.census_leaf(leaf).2.replace(['\n', '\r', '\t'], " "))) }
    }

    /// A count of what makes an unknown depend on who asked: reads of
    /// answers still undecided, and refusals to go deeper (how deep a fact
    /// is reached depends on its asker). See [`Self::cycled_since`].
    pub fn cycle_mark(&self) -> u64 {
        self.semantic.values.cycle_reads.get() + self.question.budget.depth_cuts()
    }

    /// Whether anything since `mark` makes an unknown answer unfit to keep.
    pub fn cycled_since(&self, mark: u64) -> bool {
        self.cycle_mark() > mark
    }

    /// Computes the fact `tag` ([`fact_tag`]) on its own allowance
    /// ([`super::question::Budget::fact`]), noting whether it ran out for
    /// later readers ([`Self::read_kept`]).
    pub fn fact<R>(&self, tag: (usize, u64), units: u32, compute: impl FnOnce() -> R) -> Result<R, super::question::Cut> {
        #[cfg(feature = "work")]
        let started = dx_core::work::fact_begin();
        let answer = self.question.budget.fact(units, compute);
        #[cfg(feature = "work")]
        dx_core::work::fact_end(started, answer.as_ref().err().copied() == Some(super::question::Cut::RanOut));
        #[cfg(feature = "work")]
        if answer.as_ref().err().copied() == Some(super::question::Cut::RanOut) {
            dx_core::work::fact_steps(std::any::type_name::<R>(), self.question.budget.last_spent().max(50), || "ran out".to_owned());
        }
        self.note_ended(tag, answer.as_ref().err().copied());
        answer
    }

    /// Notes how fact `tag` ended, for readers of its kept answer (an answer
    /// not kept can be computed again and end differently).
    pub(crate) fn note_ended(&self, tag: (usize, u64), cut: Option<super::question::Cut>) {
        let mut ran_out = self.semantic.values.ran_out.borrow_mut();
        if cut == Some(super::question::Cut::RanOut) { ran_out.insert(tag); } else { ran_out.remove(&tag); }
    }

    /// Keeps fact `tag`'s unknown answer, which read an unfinished cycle,
    /// only while the outermost fact that began in `epoch` runs: inside it
    /// every ask would compute the same unknown again (the cycle is still
    /// unfinished there), and recomputing it per ask multiplied along every
    /// chain through the cycle. Reading it is itself a cycle read, so
    /// nothing kept for good rests on it; once that fact ends it is computed
    /// afresh.
    pub(crate) fn keep_provisional(&self, tag: (usize, u64), epoch: u64) {
        self.semantic.values.provisional.borrow_mut().insert(tag, epoch);
    }

    /// Reading a kept unknown of fact `tag`: `None` when it is final, else
    /// whether it is a provisional answer still in force (reading it is a
    /// cycle read) rather than an expired one (forgotten here: compute it
    /// afresh).
    pub(crate) fn read_provisional(&self, tag: (usize, u64)) -> Option<bool> {
        let state = &self.semantic.values;
        let mut provisional = state.provisional.borrow_mut();
        let epoch = *provisional.get(&tag)?;
        if epoch == self.question.budget.fact_epoch() {
            state.cycle_reads.set(state.cycle_reads.get() + 1);
            return Some(true);
        }
        provisional.remove(&tag);
        Some(false)
    }

    /// Fact `tag` got a final answer: it is no longer provisional.
    pub(crate) fn settle_provisional(&self, tag: (usize, u64)) {
        let mut provisional = self.semantic.values.provisional.borrow_mut();
        if !provisional.is_empty() { provisional.remove(&tag); }
    }

    /// Reading the kept answer of fact `tag` cuts the reader when computing
    /// it ran out, as computing it did: the same whichever asker met it
    /// first.
    pub fn read_kept(&self, tag: (usize, u64)) {
        if self.semantic.values.ran_out.borrow().contains(&tag) { self.question.budget.exhaust() }
    }

    /// A `Known` memo entry: while `compute` runs, the key reads as unknown
    /// (cutting recursion) and such a read counts as a cycle read. An
    /// unknown answer computed after a cycle read is kept only
    /// provisionally ([`Self::keep_provisional`]): it may only reflect the
    /// unfinished cycle, and keeping it for good would make later answers
    /// depend on which question happened to reach the cycle first. The head
    /// of a cycle that comes out unknown is computed once more, now that the
    /// answers inside its cycle are settled: its answer can then be kept
    /// instead of every later ask recomputing the whole cycle.
    pub(super) fn memoized<K, T>(&self, memo: &Memo<K, Known<T>>, key: K, compute: impl Fn() -> Known<T>) -> Known<T>
    where K: Clone + Eq + std::hash::Hash + 'static, T: Clone {
        self.memoized_with(memo, key, || Some(()), compute)
    }

    /// [`Self::memoized`], where asking first needs `enter` (a budget step or
    /// nesting guard, held while computing); a kept answer then cuts its
    /// reader as computing it did ([`Self::read_kept`]).
    pub(super) fn memoized_with<K, T, G>(&self, memo: &Memo<K, Known<T>>, key: K, enter: impl FnOnce() -> Option<G>,
        compute: impl Fn() -> Known<T>) -> Known<T>
    where K: Clone + Eq + std::hash::Hash + 'static, T: Clone {
        let state = &self.semantic.values;
        let kept = memo.get(&key);
        let tag = fact_tag(memo, &key);
        if kept.is_some() && state.pending.borrow().contains(&tag) {
            state.cycle_reads.set(state.cycle_reads.get() + 1);
            state.cycle_heads.borrow_mut().insert(tag);
            #[cfg(feature = "work")]
            self.trace_cycle_read(std::any::type_name::<K>(), || self.census_any(&key).2);
            return Known::Unknown;
        }
        // Asking costs the same whether the answer is kept or not.
        let Some(_entered) = enter() else { return Known::Unknown };
        if let Some(answer) = kept {
            match matches!(answer, Known::Unknown).then(|| self.read_provisional(tag)).flatten() {
                Some(true) => return Known::Unknown,
                Some(false) => {}
                None => {
                    self.read_kept(tag);
                    return answer;
                }
            }
        }
        let _site = self.world.profile().map(|_| dx_core::profile::StepSite::enter(std::any::type_name::<(K, T)>()));
        #[cfg(feature = "work")]
        let _work = dx_core::work::enter(std::any::type_name::<(K, T)>(), || self.census_any(&key));
        // A walled answer's readers read only the answer.
        let wall = memo.entry_atom(&key);
        let outer = dx_tree::footprint::begin();
        memo.insert(key.clone(), Known::Unknown);
        state.pending.borrow_mut().push(tag);
        #[cfg(feature = "work")]
        let _cycle_frame = CycleFrame::enter(|| format!("{} {}", std::any::type_name::<K>(), self.census_any(&key).2));
        let mark = self.cycle_mark();
        let epoch = self.question.budget.fact_epoch();
        let unpaid = std::cell::Cell::new(false);
        let fact = || match self.fact(tag, super::question::Budget::per_question(), &compute) {
            Ok(answer) => answer,
            Err(cut) => {
                unpaid.set(cut == super::question::Cut::Unpaid);
                Known::Unknown
            }
        };
        let mut answer = fact();
        #[cfg(feature = "work")]
        dx_core::work::fact_steps(std::any::type_name::<(K, T)>(), self.question.budget.last_spent(), || self.census_any(&key).2);
        if matches!(answer, Known::Unknown) && state.cycle_heads.borrow_mut().remove(&tag) && !state.retrying.get() {
            state.retrying.set(true);
            answer = fact();
            state.retrying.set(false);
        }
        state.cycle_heads.borrow_mut().remove(&tag);
        state.pending.borrow_mut().pop();
        #[cfg(feature = "work")]
        {
            let unknown = matches!(answer, Known::Unknown);
            let matched = trace_match().is_some_and(|needle| self.census_any(&key).2.contains(needle));
            if unknown && trace_unknown() || matched {
                let kind = std::any::type_name::<(K, T)>();
                let label = if unknown { "UNKNOWN fact" } else { "KNOWN fact" };
                eprintln!("{label} {} {kind} {}", state.pending.borrow().len(), self.census_any(&key).2.replace(['\n', '\r', '\t'], ""));
            }
        }
        if matches!(answer, Known::Unknown) && unpaid.get() {
            memo.remove(&key);
        } else if matches!(answer, Known::Unknown) && self.cycled_since(mark) {
            self.keep_provisional(tag, epoch);
        } else {
            self.settle_provisional(tag);
            memo.insert(key, answer.clone());
        }
        match wall {
            Some(atom) => dx_tree::footprint::resume_behind(outer, atom),
            None => dx_tree::footprint::resume(outer),
        }
        answer
    }

    /// `compute`, reusing what another linted file derived for fact `key`.
    fn across_files<T>(&self, key: super::question::FactKey, into: fn(T) -> super::question::Fact, from: fn(super::question::Fact) -> Option<T>,
        compute: impl Fn() -> Known<T>) -> Known<T> {
        let fact = self.world.shared_fact(&key, self.semantic, &mut || match compute() {
            Known::Yes(answer) => Some(into(answer)),
            Known::Unknown => None,
        });
        fact.and_then(from).map_or(Known::Unknown, Known::Yes)
    }

    /// [`Self::across_files`] for a yes-or-no fact.
    pub(super) fn flag_across_files(&self, key: super::question::FactKey, compute: impl Fn() -> Known<bool>) -> Known<bool> {
        use super::question::Fact;
        self.across_files(key, Fact::Flag, |fact| match fact { Fact::Flag(flag) => Some(flag), _ => None }, compute)
    }

    pub(super) fn member_across_files(&self, at: Leaf, key: &Key, compute: impl Fn() -> Known<Option<Member>>) -> Known<Option<Member>> {
        use super::question::{Fact, FactKey};
        self.across_files(FactKey::MemberKey(at, key.clone()), Fact::Member, |fact| match fact { Fact::Member(member) => Some(member), _ => None }, compute)
    }

    pub(super) fn members_across_files(&self, at: Leaf, compute: impl Fn() -> Known<Vec<Member>>) -> Known<Vec<Member>> {
        use super::question::{Fact, FactKey};
        self.across_files(FactKey::Members(at), Fact::Members, |fact| match fact { Fact::Members(members) => Some(members), _ => None }, compute)
    }

    /// Fact `key` worked out in this session, past the memos and the run's
    /// shared store: for a world making the shared answer itself
    /// ([`super::question::World::shared_fact`]). `None`: unknown.
    pub fn derive_fact(&self, key: &super::question::FactKey) -> Option<super::question::Fact> {
        use super::question::{Fact, FactKey};
        use indexed::MemberRequest;
        match key {
            FactKey::Trait(leaf, id) => self.direct_trait(*leaf, *id).known().map(Fact::Flag),
            FactKey::Optional(leaf) => self.direct_optional(*leaf).known().map(Fact::Flag),
            FactKey::Closed(leaf) => self.direct_closed(*leaf).known().map(Fact::Flag),
            FactKey::MemberKey(leaf, member) => self.direct_members(*leaf, MemberRequest::Key(member)).known().map(|mut members| Fact::Member(members.pop())),
            FactKey::Members(leaf) => self.direct_members(*leaf, MemberRequest::Listing).known().map(Fact::Members),
            // Comparisons nest in an outer one's search: asked as any asker does.
            FactKey::Accepts(expected, actual) => self.semantic.calls().accepts(expected, actual).known().map(Fact::Flag),
        }
    }

    /// Whether `memo`'s answer for `key` is being computed right now (an
    /// ask would be a cycle).
    pub(super) fn computing<K, T>(&self, memo: &Memo<K, Known<T>>, key: &K) -> bool
    where K: std::hash::Hash {
        self.semantic.values.pending.borrow().contains(&fact_tag(memo, key))
    }

    /// Whether `leaf` fits `trait_id`, declared or through a trait it fits
    /// that implies it (`trait shaped implies object`).
    pub fn fits(&self, leaf: Leaf, trait_id: u16) -> Known<bool> {
        let direct = self.declared_trait(leaf, trait_id);
        let implying = self.tables.vocabulary.implying.get(usize::from(trait_id)).copied().unwrap_or(0);
        if direct != Known::Yes(false) || implying == 0 { return direct }
        let mut answer = Known::Yes(false);
        for source in 0..64u16 {
            if implying & (1 << source) == 0 { continue }
            match self.declared_trait(leaf, source) {
                Known::Yes(true) => return Known::Yes(true),
                Known::Unknown => answer = Known::Unknown,
                Known::Yes(false) => {}
            }
        }
        answer
    }

    /// [`Self::fits`] by the leaf's own declared traits only: implied traits
    /// match, but never make an intersection impossible (`number & {brand}`
    /// stays a number though shapes imply `object`).
    pub(crate) fn declared_trait(&self, leaf: Leaf, trait_id: u16) -> Known<bool> {
        if trait_id < 64 {
            match leaf.target {
                Target::Traits(bits) => return Known::Yes(bits & (1u64 << trait_id) != 0),
                Target::Node(node) => {
                    let Some(tree) = self.semantic.tree(node.file) else { return Known::Unknown };
                    let Some(data) = tree.nodes.get(node.node as usize) else { return Known::Unknown };
                    if data.matcher != dx_tree::TEXT {
                        let Some(kind) = self.tables.kinds.get(data.matcher as usize) else { return Known::Yes(false) };
                        let mask = 1u64 << trait_id;
                        if let Some((unconditional, possible)) = kind.fits_summary {
                            if unconditional & mask != 0 { return Known::Yes(true) }
                            if possible & mask == 0 { return Known::Yes(false) }
                        } else if let Some(answer) = self.fixed_fits_kind(kind, None, trait_id) {
                            return answer;
                        }
                    }
                }
                _ => {}
            }
        }
        let Known::Yes(leaf) = self.semantic.leaf(leaf) else { return Known::Unknown };
        if let Some(answer) = self.fixed_trait(leaf, trait_id) { return answer }
        // A scope's fits are what its declaration declares: one answer for
        // every instantiation (frame) of it.
        if matches!(leaf.target, Target::Scope(_)) && leaf.frame != FrameId::ROOT {
            return self.declared_trait(Leaf { frame: FrameId::ROOT, ..leaf }, trait_id);
        }
        self.memoized_with(&self.semantic.values.traits, (leaf, trait_id),
            || (trait_id < 64 && self.question.budget.hop()).then_some(()),
            || self.flag_across_files(super::question::FactKey::Trait(leaf, trait_id), || self.direct_trait(leaf, trait_id)))
    }

    /// A trait answer the leaf's shape alone settles, without the memo: a
    /// trait set's own bits; a node whose kind fits the trait without
    /// condition (as [`Self::direct_fits`] would find); or one whose kind
    /// declares no fit (and no open fit) for it at all. Only conditional fits
    /// are worth a memo entry.
    fn fixed_trait(&self, leaf: Leaf, trait_id: u16) -> Option<Known<bool>> {
        if trait_id >= 64 { return None }
        match leaf.target {
            Target::Traits(bits) => Some(Known::Yes(bits & (1 << trait_id) != 0)),
            Target::Key(id) => Some(self.key_trait(id, trait_id)),
            Target::Node(node) => self.fixed_fits(node, None, trait_id),
            // A scope's fits are its owner's, filtered by the scope's classes.
            Target::Scope(scope) => {
                let info = self.world.names(scope.file)?.scopes.get(scope.scope as usize)?;
                self.fixed_fits(NodeRef { file: scope.file, node: info.node }, Some(info.classes), trait_id)
            }
            // The global object fits nothing itself: std pairs it with a
            // trait set naming its traits.
            Target::Globals(_) => Some(Known::Yes(false)),
            _ => None,
        }
    }

    /// [`Self::direct_fits`] where no condition decides: a fit applying
    /// without one, or no fit (nor open fit) applying at all. View-filtered
    /// fits apply only to a scope whose `classes` meet their views.
    fn fixed_fits(&self, node: NodeRef, classes: Option<u64>, trait_id: u16) -> Option<Known<bool>> {
        let data = self.semantic.tree(node.file)?.nodes.get(node.node as usize)?;
        let Some(kind) = self.tables.kinds.get(data.matcher as usize) else { return Some(Known::Yes(false)) };
        self.fixed_fits_kind(kind, classes, trait_id)
    }

    fn fixed_fits_kind(&self, kind: &crate::KindNames, classes: Option<u64>, trait_id: u16) -> Option<Known<bool>> {
        if classes.is_none() {
            if let Some((unconditional, possible)) = kind.fits_summary {
                let mask = 1u64 << trait_id;
                if unconditional & mask != 0 { return Some(Known::Yes(true)) }
                if possible & mask == 0 { return Some(Known::Yes(false)) }
                return None;
            }
        }
        let applies = |views: u64| views == 0 || classes.is_some_and(|classes| classes & views != 0);
        let mut declared = false;
        for &(bits, views, when) in &kind.fits {
            if bits & (1 << trait_id) == 0 || !applies(views) { continue }
            if when.is_none() { return Some(Known::Yes(true)) }
            declared = true;
        }
        let open = kind.open_fits.iter().any(|&(views, _)| applies(views));
        (!declared && !open).then_some(Known::Yes(false))
    }

    fn direct_trait(&self, leaf: Leaf, trait_id: u16) -> Known<bool> {
        match leaf.target {
            Target::Traits(bits) => Known::Yes(bits & (1 << trait_id) != 0),
            Target::Key(id) => self.key_trait(id, trait_id),
            Target::Product(_) => self.product_fits(leaf, trait_id),
            Target::Modified(_) => match self.modified_source(leaf) {
                Some(source) => self.fits(source, trait_id),
                None => Known::Unknown,
            },
            Target::Scope(scope) => match self.world.names(scope.file)
                .and_then(|names| names.scopes.get(scope.scope as usize)) {
                Some(info) => self.direct_fits(leaf, NodeRef { file: scope.file, node: info.node }, trait_id, true),
                None => Known::Unknown,
            },
            Target::Node(node) => self.direct_fits(leaf, node, trait_id, true),
            Target::Globals(_) => Known::Yes(false),
        }
    }

    /// Whether a node site's own kind declares `trait_id`, ignoring `open`
    /// fits: for traits naming a site's shape (a spread argument) rather
    /// than its value, which an open value (`any`) leaves undecided.
    pub fn declared_fits(&self, leaf: Leaf, trait_id: u16) -> Known<bool> {
        let Known::Yes(leaf) = self.semantic.leaf(leaf) else { return Known::Unknown };
        match leaf.target {
            Target::Node(node) if trait_id < 64 => self.direct_fits(leaf, node, trait_id, false),
            _ => self.fits(leaf, trait_id),
        }
    }

    fn direct_fits(&self, leaf: Leaf, node: NodeRef, trait_id: u16, open: bool) -> Known<bool> {
        let Some(tree) = self.semantic.tree(node.file) else { return Known::Unknown };
        let Some(node_data) = tree.nodes.get(node.node as usize) else { return Known::Unknown };
        let Some(kind) = self.tables.kinds.get(node_data.matcher as usize) else { return Known::Yes(false) };
        let mut unknown = false;
        for &(bits, views, when) in &kind.fits {
            if bits & (1 << trait_id) == 0 {
                continue;
            }
            if !self.question.budget.step() {
                return Known::Unknown;
            }
            if views != 0 {
                let Target::Scope(scope) = leaf.target else { continue };
                let Some(info) = self.world.names(scope.file).and_then(|names| names.scopes.get(scope.scope as usize)) else {
                    return Known::Unknown;
                };
                if info.classes & views == 0 { continue }
            }
            match when.map_or(Known::Yes(true), |condition| self.world.condition(leaf, condition, self.semantic)) {
                Known::Yes(true) => return Known::Yes(true),
                Known::Unknown => unknown = true,
                Known::Yes(false) => {}
            }
        }
        for &(views, when) in kind.open_fits.iter().filter(|_| open) {
            if !self.question.budget.step() { return Known::Unknown }
            if views != 0 {
                let Target::Scope(scope) = leaf.target else { continue };
                let Some(info) = self.world.names(scope.file).and_then(|names| names.scopes.get(scope.scope as usize)) else {
                    return Known::Unknown;
                };
                if info.classes & views == 0 { continue }
            }
            if !matches!(when.map_or(Known::Yes(true), |condition| self.world.condition(leaf, condition, self.semantic)),
                Known::Yes(false)) {
                unknown = true;
            }
        }
        if unknown { Known::Unknown } else { Known::Yes(false) }
    }

    pub fn could(&self, value: &NodeValue, traits: u64) -> Known<bool> {
        self.quantify(value, traits, false, false)
    }

    pub fn always(&self, value: &NodeValue, traits: u64) -> Known<bool> {
        self.quantify(value, traits, true, false)
    }

    /// [`Self::always`] by declared traits only (what a target demands of a
    /// source: a shape implies `object` but doesn't require it).
    pub fn always_declared(&self, value: &NodeValue, traits: u64) -> Known<bool> {
        self.quantify(value, traits, true, true)
    }

    /// Whether some leaf of an intersection row declares a trait exclusive
    /// with `trait_id`, so the row can't fit `trait_id` (`T & object` is
    /// never `null`, whatever an open `T` may be).
    pub(crate) fn row_excludes(&self, row: &[Leaf], trait_id: u16) -> Known<bool> {
        for group in &self.tables.exclusive {
            if group & (1 << trait_id) == 0 { continue }
            for other in (0..64u16).filter(|&other| other != trait_id && group & (1 << other) != 0) {
                for &leaf in row {
                    if !self.question.budget.step() { return Known::Unknown }
                    if self.declared_trait(leaf, other) == Known::Yes(true) { return Known::Yes(true) }
                }
            }
        }
        Known::Yes(false)
    }

    fn quantify(&self, value: &NodeValue, traits: u64, every: bool, declared: bool) -> Known<bool> {
        let NodeValue::Alternatives(alternatives) = value else { return Known::Unknown };
        let mut unknown = false;
        for alternative in alternatives {
            if !self.question.budget.hop() {
                return Known::Unknown;
            }
            let mut complete = true;
            let mut uncertain = false;
            for trait_id in 0..64 {
                if traits & (1 << trait_id) == 0 {
                    continue;
                }
                let mut fitted = false;
                let mut maybe = false;
                for &leaf in alternative {
                    if !self.question.budget.hop() {
                        return Known::Unknown;
                    }
                    let fits = if declared { self.declared_trait(leaf, trait_id) } else { self.fits(leaf, trait_id) };
                    match fits {
                        Known::Yes(true) => { fitted = true; break }
                        Known::Unknown => maybe = true,
                        Known::Yes(false) => {}
                    }
                }
                if !fitted {
                    complete = false;
                    if maybe {
                        uncertain = true;
                    } else {
                        uncertain = false;
                        break;
                    }
                }
            }
            if every && !complete && !uncertain {
                return Known::Yes(false);
            }
            if !every && complete {
                return Known::Yes(true);
            }
            unknown |= uncertain;
        }
        if unknown { Known::Unknown } else { Known::Yes(every) }
    }

    pub fn evaluate(&self, at: Leaf, expression: &Value) -> NodeValue {
        self.note_value_read();
        eval::evaluate(self, at, expression)
    }

    pub(crate) fn evaluate_optional(&self, at: Leaf, expression: &Value) -> Known<Option<NodeValue>> {
        self.note_value_read();
        eval::evaluate_optional(self, at, expression)
    }

    pub fn combine(&self, inputs: impl IntoIterator<Item = NodeValue>, intersection: bool) -> NodeValue {
        eval::combine(self, inputs, intersection)
    }

    pub fn key(&self, at: Leaf, expression: &Value) -> Known<Key> {
        let Known::Yes(at) = self.semantic.leaf(at) else { return Known::Unknown };
        let request = match expression {
            Value::Path(path) => Some((at, path.clone())),
            _ => None,
        };
        if let Some(key) = request.as_ref().and_then(|request| self.semantic.values.key_paths.get(request)) {
            return Known::Yes(key);
        }
        let outer = dx_tree::footprint::begin();
        let answer = self.direct_key(at, expression);
        let read = dx_tree::footprint::end(outer);
        if let (Some(request), Known::Yes(key)) = (request, &answer) {
            self.semantic.values.key_paths.insert_read(request, key.clone(), read);
        }
        answer
    }

    fn direct_key(&self, at: Leaf, expression: &Value) -> Known<Key> {
        if !self.question.budget.step() {
            return Known::Unknown;
        }
        match expression {
            Value::Text(text) => Known::Yes(Key::Text(text.clone())),
            Value::Ordinal(index) => Known::Yes(Key::Ordinal(*index)),
            Value::Path(path) => {
                let mut answer = None;
                if let Some((&super::POSITION, prefix)) = path.split_last() {
                    let Known::Yes(sites) = self.follow(at, prefix) else { return Known::Unknown };
                    for site in sites {
                        if !self.question.budget.step() { return Known::Unknown }
                        let Known::Yes(Some(index)) = self.semantic.position(site) else { return Known::Unknown };
                        let Ok(position) = u32::try_from(index) else {
                            return Known::Unknown;
                        };
                        let key = Key::Ordinal(position);
                        if answer.as_ref().is_some_and(|previous| previous != &key) { return Known::Unknown }
                        answer = Some(key);
                    }
                } else if let Some((attribute, prefix)) = path.split_last()
                    .and_then(|(&last, prefix)| super::attribute_step(last).map(|attribute| (attribute, prefix))) {
                    let Known::Yes(sites) = self.follow(at, prefix) else { return Known::Unknown };
                    for site in sites {
                        if !self.question.budget.step() { return Known::Unknown }
                        let Known::Yes(value) = self.world.attribute(site, attribute, self.semantic) else { return Known::Unknown };
                        // A node-valued key (a computed `[key]`) is that
                        // expression's value, seen from the same frame.
                        let key = match (&value, site.target) {
                            (dx_ir::value::Value::Node(node, _), Target::Node(owner)) => {
                                let leaf = Leaf { target: Target::Node(NodeRef { file: owner.file, node: *node }), frame: site.frame };
                                let Known::Yes(key) = self.value_key(&self.values(leaf)) else { return Known::Unknown };
                                key
                            }
                            _ => {
                                let Some(key) = Self::expression_key(value) else { return Known::Unknown };
                                key
                            }
                        };
                        if answer.as_ref().is_some_and(|previous| previous != &key) { return Known::Unknown }
                        answer = Some(key);
                    }
                } else {
                    return self.value_key(&self.evaluate(at, expression));
                }
                answer.map_or(Known::Unknown, Known::Yes)
            }
            // Any other recipe (`from instance "Symbol" ... at "iterator"`)
            // keys by the value it evaluates to.
            _ => self.value_key(&self.evaluate(at, expression)),
        }
    }

    fn expression_key(value: dx_ir::value::Value<'static>) -> Option<Key> {
        match value {
            dx_ir::value::Value::Str(text) => Some(Key::Text((&*text).into())),
            dx_ir::value::Value::Num(number) if number >= 0.0 && number <= u32::MAX as f64 && number.fract() == 0.0 => {
                Some(Key::Ordinal(number as u32))
            }
            _ => None,
        }
    }

    pub fn sites(&self, at: Leaf, expression: &Value) -> Known<Vec<Leaf>> {
        eval::sites(self, at, expression)
    }

    fn scopes(&self, at: Leaf, from: &Value, classes: u64) -> Known<Vec<Leaf>> {
        use super::question::ScopeRef;
        let Some(_nested) = self.question.budget.nest() else { return Known::Unknown };
        let Known::Yes(sites) = self.sites(at, from) else { return Known::Unknown };
        let mut leaves = Vec::new();
        for site in sites {
            if !self.question.budget.step() { return Known::Unknown }
            let node = match site.target {
                Target::Traits(_) | Target::Product(_) | Target::Modified(_) | Target::Key(_) | Target::Globals(_) => return Known::Unknown,
                Target::Node(node) => node,
                Target::Scope(scope) => {
                    let Some(info) = self.world.names(scope.file).and_then(|names| names.scopes.get(scope.scope as usize)) else {
                        return Known::Unknown;
                    };
                    NodeRef { file: scope.file, node: info.node }
                }
            };
            let Some(names) = self.world.names(node.file) else { return Known::Unknown };
            let Some(tree) = self.semantic.tree(node.file) else { return Known::Unknown };
            let Some(text) = self.world.text(node.file) else { return Known::Unknown };
            let index = names.index(tree, text, &|text| self.world.name_key(node.file, text));
            let opened = |declared: u32| index.opened(declared).filter(|&scope| names.scopes[scope as usize].classes & classes != 0);
            // A declaration that opens none of these scopes reads the
            // declarations merged into it: a namespace declared after its
            // type alias or interface.
            let owner = |name: u32| names.declared.get(&name).map_or(name, |&(_, owner, ..)| owner);
            let mut owners = vec![node.node];
            if opened(node.node).next().is_none() {
                owners.extend(names.merged.iter().filter(|&(_, &first)| owner(first) == node.node).map(|(&later, _)| owner(later)));
            }
            for declared in owners {
                for scope in opened(declared) {
                    if !self.question.budget.step() { return Known::Unknown }
                    let leaf = Leaf { target: Target::Scope(ScopeRef { file: node.file, scope }), frame: site.frame };
                    if !leaves.contains(&leaf) { leaves.push(leaf) }
                }
            }
        }
        Known::Yes(leaves)
    }

    pub fn arguments(&self, at: Leaf, path: &[u16]) -> Known<Vec<NodeValue>> {
        self.arguments_using(at, path, None)
    }

    fn arguments_using(&self, at: Leaf, path: &[u16], value: Option<&Value>) -> Known<Vec<NodeValue>> {
        let sites = {
            let Some(_nested) = self.question.budget.nest() else { return Known::Unknown };
            if path == [super::PRODUCT_ITEMS] {
                return if value.is_none() { self.product_items(at) } else { Known::Unknown };
            }
            let Known::Yes(sites) = self.follow(at, path) else { return Known::Unknown };
            sites
        };
        self.argument_values(sites, value)
    }

    fn argument_values(&self, sites: Vec<Leaf>, value: Option<&Value>) -> Known<Vec<NodeValue>> {
        let Some(_nested) = self.question.budget.nest() else { return Known::Unknown };
        let mut arguments = Vec::with_capacity(sites.len());
        for site in sites {
            if !self.question.budget.step() { return Known::Unknown }
            arguments.push(value.map_or_else(|| self.values(site), |value| self.evaluate(site, value)));
        }
        Known::Yes(arguments)
    }

    pub fn origin(&self, at: Leaf) -> Known<Option<Leaf>> {
        let mut frame = at.frame;
        while frame != super::question::FrameId::ROOT {
            if !self.question.budget.step() { return Known::Unknown }
            let Some(binding) = self.question.get(frame) else { return Known::Unknown };
            if let Some(origin) = binding.through {
                return match self.semantic.leaf(origin) {
                    Known::Yes(origin) => Known::Yes(Some(origin)),
                    Known::Unknown => Known::Unknown,
                };
            }
            frame = binding.parent;
        }
        Known::Yes(None)
    }

    pub fn declaration_owner(&self, node: NodeRef) -> Known<NodeRef> {
        let Known::Yes(leaf) = self.semantic.leaf(Leaf { target: Target::Node(node), frame: super::question::FrameId::ROOT }) else { return Known::Unknown };
        let Target::Node(node) = leaf.target else { return Known::Unknown };
        if !self.question.budget.hop() { return Known::Unknown }
        let Some(names) = self.world.names(node.file) else { return Known::Unknown };
        let classes = names.declared.get(&node.node).map(|&(_, _, classes, _)| classes)
            .or_else(|| names.asked.get(&node.node).map(|lookup| lookup.classes)).unwrap_or(0);
        let name = names.declaration_in(node.node, classes);
        let owner = names.bindings.get(&name).copied()
            .or_else(|| names.declared.get(&name).map(|&(_, owner, ..)| owner)).unwrap_or(name);
        let Some(tree) = self.semantic.tree(node.file) else { return Known::Unknown };
        if tree.nodes.get(owner as usize).is_none() { return Known::Unknown }
        Known::Yes(NodeRef { file: node.file, node: owner })
    }

    /// The declaration a name reference resolves to, across files (imports,
    /// globals) when nothing in its own file declares it; the first of
    /// merged declarations.
    pub fn resolved_declaration(&self, node: NodeRef) -> Known<NodeRef> {
        let Known::Yes(local) = self.declaration_owner(node) else { return Known::Unknown };
        if local != node { return Known::Yes(local) }
        let Some(names) = self.world.names(node.file) else { return Known::Unknown };
        if !names.asked.contains_key(&node.node) || names.declaration.contains_key(&node.node) { return Known::Yes(local) }
        let leaf = Leaf { target: Target::Node(node), frame: super::question::FrameId::ROOT };
        match self.definitions(leaf, leaf) {
            Known::Yes(definitions) => match definitions.first().map(|definition| definition.target) {
                Some(Target::Node(definition)) => self.declaration_owner(definition),
                _ => Known::Yes(local),
            },
            Known::Unknown => Known::Unknown,
        }
    }

    pub fn bound_argument(&self, formal: Leaf) -> Known<Option<NodeValue>> {
        let Known::Yes(formal) = self.semantic.leaf(formal) else { return Known::Unknown };
        self.memoized(&self.semantic.values.bound_arguments, formal, || self.find_bound_argument(formal))
    }

    /// The file whose globals `at` sees.
    pub(crate) fn importer(&self, at: Leaf) -> Option<u32> {
        Some(match at.target {
            // Trait-only values belong to no file: globals as the linted file sees them.
            Target::Traits(_) | Target::Key(_) => 0,
            Target::Node(node) => node.file,
            Target::Scope(scope) => scope.file,
            Target::Globals(globals) => globals.file,
            Target::Product(_) => {
                let Known::Yes(Some(product)) = self.product_info(at) else { return None };
                match product.source.target {
                    Target::Node(node) => node.file,
                    Target::Scope(scope) => scope.file,
                    _ => return None,
                }
            }
            Target::Modified(_) => return self.importer(self.modified_source(at)?),
        })
    }

    /// The program declares no global `name` of `classes` (no library loaded
    /// it), as opposed to not knowing.
    pub(super) fn global_absent(&self, at: Leaf, name: &str, classes: u64) -> bool {
        self.importer(at).is_some_and(|importer| matches!(self.semantic.modules().global(importer, name, classes), Known::Yes(targets) if targets.is_empty()))
    }

    /// `value` with its generic declarations (`take` of `take<Callback>`)
    /// bound to the values at `arguments`, in order; as it is when nothing in
    /// it is generic (a constructor value whose signatures are).
    fn instantiate(&self, at: Leaf, value: &NodeValue, arguments: &[u16]) -> NodeValue {
        let Known::Yes(sites) = self.follow(at, arguments) else { return NodeValue::Unknown };
        let NodeValue::Alternatives(rows) = value else { return NodeValue::Unknown };
        let slots: Vec<Option<NodeValue>> = sites.iter().map(|&site| Some(self.values(site))).collect();
        let mut instantiated = false;
        let mut bound = Vec::with_capacity(rows.len());
        for row in rows {
            let mut leaves = Vec::with_capacity(row.len());
            for &leaf in row {
                if !self.question.budget.step() { return NodeValue::Unknown }
                if let Target::Node(node) = leaf.target {
                    if self.semantic.generic_scope(node) == Some(node.node) && self.semantic.declares_formals(node) {
                        let Known::Yes(classes) = self.question.owner_classes(leaf.frame, node) else { return NodeValue::Unknown };
                        let frame = self.question.bind_slots(leaf.frame, node, Some(at), slots.clone(), classes);
                        leaves.push(Leaf { frame, ..leaf });
                        instantiated = true;
                        continue;
                    }
                }
                leaves.push(leaf);
            }
            bound.push(leaves);
        }
        if instantiated { NodeValue::rows(bound) } else { value.clone() }
    }

    fn instance(&self, at: Leaf, name: &str, classes: u64, arguments: &[Value]) -> NodeValue {
        let Some(_nested) = self.question.budget.nest() else { return NodeValue::Unknown };
        let Some(importer) = self.importer(at) else { return NodeValue::Unknown };
        let kept = arguments.is_empty().then(|| (importer, Box::<str>::from(name), classes));
        if let Some(value) = kept.as_ref().and_then(|key| self.semantic.values.instances.get(key)) { return value }
        let outer = dx_tree::footprint::begin();
        let (value, site_free) = self.new_instance(at, importer, name, classes, arguments);
        let read = dx_tree::footprint::end(outer);
        if let (Some(key), true) = (kept, site_free && value != NodeValue::Unknown) {
            self.semantic.values.instances.insert_read(key, value.clone(), read);
        }
        value
    }

    /// The value of global `name` instantiated with `arguments`, and whether
    /// it reads nothing of where it was named.
    fn new_instance(&self, at: Leaf, importer: u32, name: &str, classes: u64, arguments: &[Value]) -> (NodeValue, bool) {
        const UNKNOWN: (NodeValue, bool) = (NodeValue::Unknown, false);
        let Known::Yes(targets) = self.semantic.modules().global(importer, name, classes) else { return UNKNOWN };
        if targets.is_empty() { return UNKNOWN }
        let type_class = self.tables.vocabulary.declaration_class("type");
        if targets.len() > 1 && (type_class == 0 || classes & type_class == 0) { return UNKNOWN }
        let mut args = Vec::new();
        for argument in arguments {
            if !self.question.budget.step() { return UNKNOWN }
            args.push(self.evaluate(at, argument));
        }
        let mut values = Vec::new();
        let mut site_free = true;
        for target in targets {
            if !self.question.budget.step() { return UNKNOWN }
            let Target::Node(node) = target else { return UNKNOWN };
            let Known::Yes(owner) = self.declaration_owner(node) else { return UNKNOWN };
            let shared = if args.is_empty() { self.shared_frame(owner, classes) } else { None };
            let frame = shared.unwrap_or_else(|| {
                // A declaration generic only in its own formals, given every
                // argument, reads nothing from where it was named: every site
                // instantiating `Awaited<Promise<X>>` shares one frame (and
                // its answers).
                if self.semantic.generic_scope(owner) == Some(owner.node) && self.semantic.declares_formals(owner) {
                    return self.question.bind_definition(super::question::FrameId::ROOT, owner, None, Some(args.clone()), classes);
                }
                site_free = false;
                let through = match at.target { Target::Node(_) => Some(at), _ => None };
                self.question.bind_definition(at.frame, owner, through, Some(args.clone()), classes)
            });
            values.push(self.values(Leaf { target: Target::Node(owner), frame }));
        }
        (eval::combine(self, values, true), site_free)
    }

    /// Declaration name `name` and the declarations merged into it that
    /// combine with its value (overloads, interface merging, a namespace
    /// merged into a class or function), as the global publication route
    /// gives. A plain redeclaration (`var a; var a`) keeps the first one's.
    /// Later declarations come by their own owners: their names resolve to
    /// the first.
    fn combined_declarations(&self, name: NodeRef, classes: u64) -> Known<Vec<Target>> {
        let found = Target::Node(name);
        let Some(names) = self.world.names(name.file) else { return Known::Unknown };
        let first = names.merged.get(&name.node).copied().unwrap_or(name.node);
        let later = names.merged_into(first);
        if later.is_empty() { return Known::Yes(vec![found]) }
        let Some(tree) = self.semantic.tree(name.file) else { return Known::Unknown };
        // A value also takes the members a merged declaration's own scope
        // gives (a namespace merged into a class or function).
        let value = classes == 0 || classes & self.tables.vocabulary.declaration_class("value") != 0;
        let combines = |owner: u32| tree.nodes.get(owner as usize)
            .and_then(|data| self.tables.kinds.get(data.matcher as usize))
            .is_some_and(|kind| !kind.calls.signatures.is_empty() || !kind.calls.sources.is_empty() || kind.member_defaults != 0
                || value && kind.fits.iter().any(|&(_, views, _)| views != 0));
        // Only what declares the asked classes: `type sql` merged with a
        // function and a namespace `sql` gives the value no type alias.
        let declares = |other: u32| classes == 0 || names.declared.get(&other).is_some_and(|&(_, _, declared, _)| declared & classes != 0);
        let mut owners: Vec<u32> = std::iter::once(first).chain(later.iter().copied())
            .filter(|&other| other != name.node && declares(other))
            .map(|other| names.declared.get(&other).map_or(other, |&(_, owner, ..)| owner))
            .filter(|&owner| combines(owner)).collect();
        owners.sort_unstable();
        Known::Yes(std::iter::once(found).chain(owners.into_iter().map(|node| Target::Node(NodeRef { file: name.file, node }))).collect())
    }

    fn definitions(&self, leaf: Leaf, through: Leaf) -> Known<Vec<Leaf>> {
        let Target::Node(node) = leaf.target else { return Known::Unknown };
        let Some(_nested) = self.question.budget.nest() else { return Known::Unknown };
        let Some(tree) = self.semantic.tree(node.file) else { return Known::Unknown };
        let Some(data) = tree.nodes.get(node.node as usize) else { return Known::Unknown };
        if let Some(kind) = self.tables.kinds.get(data.matcher as usize) {
            for (recipe, when) in &kind.defines {
                if !self.question.budget.step() { return Known::Unknown }
                match when.map_or(Known::Yes(true), |when| self.world.condition(leaf, when, self.semantic)) {
                    Known::Yes(false) => continue,
                    Known::Unknown => return Known::Unknown,
                    Known::Yes(true) => {}
                }
                let Known::Yes(sites) = self.sites(leaf, recipe) else { return Known::Unknown };
                let mut definitions = Vec::new();
                for site in sites {
                    if !self.question.budget.step() { return Known::Unknown }
                    let (target, owner) = match site.target {
                        Target::Traits(_) | Target::Product(_) | Target::Modified(_) | Target::Key(_) | Target::Globals(_) => return Known::Unknown,
                        Target::Node(node) => {
                            let Known::Yes(owner) = self.declaration_owner(node) else { return Known::Unknown };
                            (Target::Node(owner), owner)
                        },
                        Target::Scope(scope) => {
                            let Some(info) = self.world.names(scope.file).and_then(|names| names.scopes.get(scope.scope as usize)) else {
                                return Known::Unknown;
                            };
                            (site.target, NodeRef { file: scope.file, node: info.node })
                        },
                    };
                    let binding = self.question.get(site.frame).filter(|frame| frame.owner == owner);
                    let frame = if binding.is_some_and(|frame| frame.args.is_some() || frame.through.is_some()) {
                        site.frame
                    } else {
                        // A definition found in several classes (`import Box
                        // = ns.Box`) reads in the view its reference asks.
                        let found = binding.map_or(0, |frame| frame.classes);
                        let asked = self.question.get(leaf.frame).map_or(0, |frame| frame.classes);
                        let view = if found & asked != 0 { found & asked } else { found };
                        self.definition_frame(site.frame, owner, through, view)
                    };
                    let definition = Leaf { target, frame };
                    // An alias of an alias (`import Again = Alias`) defines
                    // what its target defines.
                    let aliases = owner != node && matches!(target, Target::Node(_)) && self.semantic.tree(owner.file)
                        .and_then(|tree| tree.nodes.get(owner.node as usize))
                        .and_then(|data| self.tables.kinds.get(data.matcher as usize))
                        .is_some_and(|kind| !kind.defines.is_empty());
                    let followed = if aliases {
                        match self.definitions(definition, through) {
                            Known::Yes(leaves) if !leaves.is_empty() => leaves,
                            _ => vec![definition],
                        }
                    } else { vec![definition] };
                    for definition in followed {
                        if !definitions.contains(&definition) { definitions.push(definition) }
                    }
                }
                return Known::Yes(definitions);
            }
        }
        let Some(names) = self.world.names(node.file) else { return Known::Unknown };
        // A name with no key reads only through a module route (`import("./m")`).
        let keyless = names.keys.get(&node.node) == Some(&None);
        let recorded = names.asked.get(&node.node).map(|lookup| lookup.classes)
            .or_else(|| names.declared.get(&node.node).map(|&(_, _, classes, _)| classes));
        // A node that is no name can still resolve through a module route
        // (`import("./m")`), as a value; else it defines nothing.
        let routed = self.tables.kinds.get(data.matcher as usize).is_some_and(|kind| !kind.modules.items.is_empty());
        let unnamed = routed && recorded.is_none() && !names.keys.contains_key(&node.node) && !names.declaration.contains_key(&node.node);
        let classes = recorded.or_else(|| unnamed.then(|| self.tables.vocabulary.declaration_class("value")).filter(|&classes| classes != 0));
        let declaration = names.declaration_in(node.node, classes.unwrap_or(0));
        let name = (names.declaration.contains_key(&node.node) || names.declared.contains_key(&declaration)).then_some(declaration);
        let modules = self.semantic.modules();
        let route = match classes {
            Some(classes) => modules.definition(node, classes),
            None => Known::Yes(None),
        };
        let targets = match route {
            Known::Unknown => return Known::Unknown,
            // A module route naming one declaration brings what merges into
            // it (`export = X` of a class and namespace `X`); a global route
            // already lists every merged one.
            Known::Yes(Some(targets)) => match &targets[..] {
                &[Target::Node(name)] => match self.combined_declarations(name, classes.unwrap_or(0)) {
                    Known::Yes(all) => all,
                    Known::Unknown => return Known::Unknown,
                },
                _ => targets,
            },
            Known::Yes(None) if keyless => return Known::Unknown,
            Known::Yes(None) if unnamed => return Known::Yes(Vec::new()),
            Known::Yes(None) => match name {
                Some(name) => match self.combined_declarations(NodeRef { file: node.file, node: name }, classes.unwrap_or(0)) {
                    Known::Yes(all) => all,
                    Known::Unknown => return Known::Unknown,
                },
                None => {
                    let Some(classes) = classes else { return Known::Yes(Vec::new()) };
                    let Some(tree) = self.semantic.tree(node.file) else { return Known::Unknown };
                    let Some(text) = self.world.text(node.file) else { return Known::Unknown };
                    let at = tree.node(node.node);
                    let key = match names.keys.get(&node.node) {
                        Some(Some(key)) => std::borrow::Cow::Borrowed(&**key),
                        Some(None) => return Known::Unknown,
                        None => self.world.name_key(node.file, &text[at.start as usize..at.end as usize]),
                    };
                    match modules.global(node.file, &key, classes) {
                        Known::Yes(targets) if !targets.is_empty() => targets,
                        _ => return Known::Unknown,
                    }
                }
            },
        };
        let mut leaves = Vec::new();
        for target in targets {
            if !self.question.budget.step() { return Known::Unknown }
            let (target, owner) = match target {
                Target::Traits(_) | Target::Product(_) | Target::Modified(_) | Target::Key(_) | Target::Globals(_) => return Known::Unknown,
                Target::Node(node) => {
                    let Known::Yes(owner) = self.declaration_owner(node) else { return Known::Unknown };
                    (Target::Node(owner), owner)
                }
                Target::Scope(scope) => {
                    let Some(info) = self.world.names(scope.file).and_then(|names| names.scopes.get(scope.scope as usize)) else {
                        return Known::Unknown;
                    };
                    (target, NodeRef { file: scope.file, node: info.node })
                }
            };
            let frame = self.definition_frame(leaf.frame, owner, through, classes.unwrap_or(0));
            leaves.push(Leaf { target, frame });
        }
        Known::Yes(leaves)
    }

    /// The frame a reference (`through`, under `parent`) reads `owner` in,
    /// with view `classes`. A declaration with no type parameters around it
    /// instantiates nothing, so every reference shares one frame (only the
    /// view matters): a 2,000-member enum is evaluated once, not per
    /// reference.
    fn definition_frame(&self, parent: super::question::FrameId, owner: NodeRef, through: Leaf, classes: u64) -> super::question::FrameId {
        // An owner that reads its arguments from where it was reached
        // (`import Box = ns.Box`: `Box<number>`'s) keeps that reference.
        if !self.reads_arguments(owner) {
            if let Some(shared) = self.shared_frame(owner, classes) { return shared }
        }
        // A bare reference (`Map`) to a declaration generic only in its own
        // formals binds every formal to its default, whoever refers: all
        // such references share one frame, read through the declaration.
        // Likewise, a non-call reference whose explicit type arguments are all
        // pure-syntax trait values (`Set<string>`, `Map<string, number>`) binds
        // them directly in a root frame independent of where it was written.
        if self.semantic.generic_scope(owner) == Some(owner.node) && !self.reads_arguments(owner) {
            if let Known::Yes(Some(sites)) = self.declared_argument_sites(through) {
                if sites.is_empty() {
                    let declaration = Leaf { target: Target::Node(owner), frame: super::question::FrameId::ROOT };
                    return self.question.bind_definition(super::question::FrameId::ROOT, owner, Some(declaration), None, classes);
                }
                if self.through_not_invoke(through)
                    && self.owner_formal_count(owner) == Some(sites.len())
                {
                    if let Some(args) = self.canonical_arguments(&sites) {
                        return self.question.bind_definition(super::question::FrameId::ROOT, owner, None, Some(args), classes);
                    }
                }
            }
        }
        let through = match through.target { Target::Node(_) => Some(through), _ => None };
        self.question.bind_definition(parent, owner, through, None, classes)
    }

    /// Whether `through` is a syntax node whose kind declares no invocations
    /// (so nothing inside `owner` can read a call receiver through it).
    fn through_not_invoke(&self, through: Leaf) -> bool {
        let Target::Node(node) = through.target else { return false };
        self.semantic.tree(node.file)
            .and_then(|tree| tree.nodes.get(node.node as usize))
            .and_then(|data| self.tables.kinds.get(data.matcher as usize))
            .is_some_and(|kind| kind.calls.invokes.is_empty())
    }

    /// Exact count of generic formals declared directly on `owner`, when
    /// determined from syntax alone (a single unconditional `generics` path).
    fn owner_formal_count(&self, owner: NodeRef) -> Option<usize> {
        let tree = self.semantic.tree(owner.file)?;
        let data = tree.nodes.get(owner.node as usize)?;
        let kind = self.tables.kinds.get(data.matcher as usize)?;
        if kind.generics.len() != 1 { return None }
        let (path, when) = &kind.generics[0];
        if when.is_some() { return None }
        if path.iter().any(|&label| label >= super::ATTR_STEP && label != super::PARENT && label != super::IT) {
            return None;
        }
        tree.semantic_follow_with(owner.node, path, &mut || true).map(|nodes| nodes.len())
    }

    /// Converts explicit type argument `sites` to canonical run-wide
    /// `NodeValue`s when every site resolves without evaluating any value body:
    /// pure-syntax `Value::Traits`, unions/parentheses thereof, or references
    /// whose foreign declarations' values are already kept run-wide
    /// (`world.shared_value_kept`).
    fn canonical_arguments(&self, sites: &[Leaf]) -> Option<Vec<NodeValue>> {
        let mut args = Vec::with_capacity(sites.len());
        for &site in sites {
            let val = self.canonical_argument(site, 0)?;
            if val == NodeValue::Unknown { return None }
            args.push(val);
        }
        Some(args)
    }

    fn canonical_argument(&self, site: Leaf, depth: u8) -> Option<NodeValue> {
        if depth > 4 { return None }
        let Target::Node(node) = site.target else { return None };
        let names = self.world.names(node.file)?;
        if names.declared.contains_key(&node.node)
            || names.declaration.contains_key(&node.node)
            || names.merged.contains_key(&node.node)
        {
            return None;
        }
        let Known::Yes(Some(recipe)) = self.unwrap_recipe(site) else { return None };
        let plain_steps = |path: &[u16]| path.iter().all(|&l| l < super::ATTR_STEP && l != super::PARENT && l != super::IT);
        match recipe {
            Value::Traits(bits) => Some(NodeValue::leaf(Leaf { target: Target::Traits(*bits), frame: super::question::FrameId::ROOT })),
            Value::Union(parts) if !parts.is_empty() && parts.iter().all(|p| matches!(p, Value::Traits(_))) => {
                let rows: Vec<Vec<Leaf>> = parts.iter().map(|p| match p {
                    Value::Traits(bits) => vec![Leaf { target: Target::Traits(*bits), frame: super::question::FrameId::ROOT }],
                    _ => unreachable!(),
                }).collect();
                Some(self.normalize(NodeValue::rows(rows)))
            }
            Value::Path(path) if !path.is_empty() && plain_steps(path) => {
                let tree = self.semantic.tree(node.file)?;
                let children = tree.semantic_follow_with(node.node, path, &mut || true)?;
                if children.len() != 1 { return None }
                let child = Leaf { target: Target::Node(NodeRef { file: node.file, node: children[0] }), frame: site.frame };
                self.canonical_argument(child, depth + 1)
            }
            Value::Spread { intersection: false, path, value: None } if !path.is_empty() && plain_steps(path) => {
                let tree = self.semantic.tree(node.file)?;
                let children = tree.semantic_follow_with(node.node, path, &mut || true)?;
                if children.is_empty() { return None }
                let mut vals = Vec::with_capacity(children.len());
                for child in children {
                    let v = self.canonical_argument(Leaf { target: Target::Node(NodeRef { file: node.file, node: child }), frame: site.frame }, depth + 1)?;
                    if v == NodeValue::Unknown { return None }
                    vals.push(v);
                }
                Some(eval::combine(self, vals, false))
            }
            Value::Spread { intersection: true, path, value: None } => {
                let (&super::DECLARATION, prefix) = path.split_last()? else { return None };
                if prefix.is_empty() || !plain_steps(prefix) { return None }
                let tree = self.semantic.tree(node.file)?;
                let owners = tree.semantic_follow_with(node.node, prefix, &mut || true)?;
                if owners.len() != 1 { return None }
                let target = Leaf { target: Target::Node(NodeRef { file: node.file, node: owners[0] }), frame: site.frame };
                let Known::Yes(leaves) = self.definitions(target, site) else { return None };
                if leaves.is_empty() { return None }
                let mut vals = Vec::with_capacity(leaves.len());
                for leaf in leaves {
                    let foreign = match leaf.target {
                        Target::Node(n) => n.file != 0,
                        Target::Scope(s) => s.file != 0,
                        _ => false,
                    };
                    if !foreign { return None }
                    let val = self.world.shared_value_kept(leaf, self.semantic)?;
                    if val == NodeValue::Unknown { return None }
                    vals.push(val);
                }
                Some(eval::combine(self, vals, true))
            }
            _ => None,
        }
    }

    /// Whether `owner`'s kind declares `arguments` of its own (an alias
    /// passing a reference's type arguments on).
    fn reads_arguments(&self, owner: NodeRef) -> bool {
        self.semantic.tree(owner.file).and_then(|tree| tree.nodes.get(owner.node as usize))
            .and_then(|data| self.tables.kinds.get(data.matcher as usize))
            .is_some_and(|kind| !kind.arguments.is_empty())
    }

    /// The one frame every reach of `owner` (with view `classes`) shares
    /// when no type parameters are around it: nothing it holds depends on
    /// where it was reached from. `None` for owners that may instantiate.
    pub(super) fn shared_frame(&self, owner: NodeRef, classes: u64) -> Option<super::question::FrameId> {
        (self.semantic.tree(owner.file).is_some() && (self.semantic.generic_scope(owner).is_none() || self.semantic.shares_one_frame(owner)))
            .then(|| self.question.bind_definition(super::question::FrameId::ROOT, owner, None, None, classes))
    }

    fn find_bound_argument(&self, formal: Leaf) -> Known<Option<NodeValue>> {
        if !self.question.budget.step() { return Known::Unknown }
        let mut frame = formal.frame;
        'frames: while frame != super::question::FrameId::ROOT {
            if !self.question.budget.step() { return Known::Unknown }
            let Some(binding) = self.question.get(frame) else { return Known::Unknown };
            let Some(tree) = self.semantic.tree(binding.owner.file) else { return Known::Unknown };
            let Some(node) = tree.nodes.get(binding.owner.node as usize) else { return Known::Unknown };
            if let Some(kind) = self.tables.kinds.get(node.matcher as usize) {
                let owner = Leaf { target: Target::Node(binding.owner), frame };
                for (path, when) in &kind.generics {
                    match when.map_or(Known::Yes(true), |condition| self.world.condition(owner, condition, self.semantic)) {
                        Known::Yes(false) => continue,
                        Known::Unknown => return Known::Unknown,
                        Known::Yes(true) => {}
                    }
                    let Known::Yes(parameters) = self.follow(owner, path) else { return Known::Unknown };
                    for (position, parameter) in parameters.iter().enumerate() {
                        if !self.question.budget.step() { return Known::Unknown }
                        if parameter.target != formal.target { continue }
                        if let Some(arguments) = binding.args {
                            match self.question.argument_slot(arguments, position) {
                                Known::Yes(super::question::Argument::Bound(value)) => return Known::Yes(Some(value)),
                                Known::Yes(super::question::Argument::Unbound) => return Known::Yes(None),
                                Known::Yes(super::question::Argument::Inherited) => {
                                    frame = binding.parent;
                                    continue 'frames;
                                }
                                Known::Unknown => return Known::Unknown,
                            }
                        } else {
                            let Some(through) = binding.through else { return Known::Yes(None) };
                            // The frame bare references share ([`Values::definition_frame`]).
                            if through.target == Target::Node(binding.owner) {
                                return self.default_argument(Leaf { target: parameter.target, frame });
                            }
                            return self.declared_argument(through, position, Leaf { target: parameter.target, frame });
                        }
                    }
                }
            }
            frame = binding.parent;
        }
        Known::Yes(None)
    }

    pub fn declared_arguments(&self, at: Leaf) -> Known<Option<Vec<NodeValue>>> {
        let Some(_nested) = self.question.budget.nest() else { return Known::Unknown };
        match self.declared_argument_sites(at) {
            Known::Yes(Some(sites)) => match self.argument_values(sites, None) {
                Known::Yes(arguments) => Known::Yes(Some(arguments)),
                Known::Unknown => Known::Unknown,
            },
            Known::Yes(None) => Known::Yes(None),
            Known::Unknown => Known::Unknown,
        }
    }

    /// The argument the reference `at` gives `formal` (at `position`); a
    /// reference taking type arguments that leaves it out (`Map<K>`) gives
    /// its default.
    fn declared_argument(&self, at: Leaf, position: usize, formal: Leaf) -> Known<Option<NodeValue>> {
        let Some(_nested) = self.question.budget.nest() else { return Known::Unknown };
        let Known::Yes(sites) = self.declared_argument_sites(at) else { return Known::Unknown };
        let Some(sites) = sites else { return Known::Yes(None) };
        let Some(&site) = sites.get(position) else { return self.default_argument(formal) };
        let Some(_value) = self.question.budget.nest() else { return Known::Unknown };
        if !self.question.budget.step() { return Known::Unknown }
        Known::Yes(Some(self.values(site)))
    }

    pub(crate) fn declared_argument_sites(&self, at: Leaf) -> Known<Option<Vec<Leaf>>> {
        let Known::Yes(at) = self.semantic.leaf(at) else { return Known::Unknown };
        let Some(_nested) = self.question.budget.nest() else { return Known::Unknown };
        let Target::Node(node) = at.target else { return Known::Yes(None) };
        let Some(tree) = self.semantic.tree(node.file) else { return Known::Unknown };
        let Some(node) = tree.nodes.get(node.node as usize) else { return Known::Unknown };
        let Some(kind) = self.tables.kinds.get(node.matcher as usize) else { return Known::Unknown };
        let mut answer = None;
        for (path, when) in &kind.arguments {
            if !self.question.budget.step() { return Known::Unknown }
            match when.map_or(Known::Yes(true), |when| self.world.condition(at, when, self.semantic)) {
                Known::Yes(false) => continue,
                Known::Unknown => return Known::Unknown,
                Known::Yes(true) => {}
            }
            if answer.is_some() { return Known::Unknown }
            let Known::Yes(sites) = self.follow(at, path) else { return Known::Unknown };
            answer = Some(sites);
        }
        Known::Yes(answer)
    }

    pub fn follow(&self, at: Leaf, path: &[u16]) -> Known<Vec<Leaf>> {
        // Declarations and references reached are framed by where they are.
        if path.iter().any(|&label| label == super::THROUGH || label == super::DECLARATION) { self.note_value_read() }
        // A modified value's syntax is its source's.
        let at = self.modified_source(at).unwrap_or(at);
        let Known::Yes(at) = self.semantic.leaf(at) else { return Known::Unknown };
        let mut leaves = vec![at];
        for &label in path {
            let mut next = Vec::new();
            for leaf in leaves {
                if !self.question.budget.hop() {
                    return Known::Unknown;
                }
                if label == super::IT {
                    next.push(leaf);
                    continue;
                }
                let node = match leaf.target {
                    Target::Traits(_) | Target::Product(_) | Target::Modified(_) | Target::Key(_) | Target::Globals(_) => return Known::Unknown,
                    Target::Node(node) => node,
                    Target::Scope(scope) => {
                        let Some(names) = self.world.names(scope.file) else { return Known::Unknown };
                        let Some(scope_info) = names.scopes.get(scope.scope as usize) else { return Known::Unknown };
                        NodeRef { file: scope.file, node: scope_info.node }
                    }
                };
                let Some(tree) = self.semantic.tree(node.file) else { return Known::Unknown };
                if tree.nodes.get(node.node as usize).is_none() {
                    return Known::Unknown;
                }
                match label {
                    super::THROUGH => {
                        let mut frame = leaf.frame;
                        while let Some(binding) = self.question.get(frame) {
                            if !self.question.budget.step() {
                                return Known::Unknown;
                            }
                            if let Some(through) = binding.through {
                                next.push(through);
                                break;
                            }
                            frame = binding.parent;
                        }
                    }
                    super::DECLARATION => {
                        match self.definitions(leaf, at) {
                            Known::Yes(leaves) => next.extend(leaves),
                            Known::Unknown => return Known::Unknown,
                        }
                    }
                    super::POSITION => return Known::Unknown,
                    label if super::query_step(label) => return Known::Unknown,
                    _ if super::attribute_step(label).is_some() => {
                        use dx_ir::value::Value as Expression;
                        let Some(attribute_id) = super::attribute_step(label) else { unreachable!() };
                        let Known::Yes(attribute) = self.world.attribute(leaf, attribute_id, self.semantic) else {
                            return Known::Unknown;
                        };
                        let items = match &attribute {
                            Expression::Null => &[][..],
                            Expression::List(items) => items.as_ref(),
                            Expression::Node(..) => std::slice::from_ref(&attribute),
                            _ => return Known::Unknown,
                        };
                        for item in items {
                            if !self.question.budget.hop() { return Known::Unknown }
                            let Expression::Node(child, _) = item else { return Known::Unknown };
                            if tree.nodes.get(*child as usize).is_none() { return Known::Unknown }
                            next.push(Leaf { target: Target::Node(NodeRef { file: node.file, node: *child }), frame: leaf.frame });
                        }
                    }
                    _ => {
                        let Known::Yes(children) = self.semantic.follow(leaf, &[label]) else { return Known::Unknown };
                        next.extend(children);
                    }
                }
            }
            leaves = Vec::with_capacity(next.len());
            for leaf in next {
                let Known::Yes(leaf) = self.semantic.leaf(leaf) else { return Known::Unknown };
                leaves.push(leaf);
            }
        }
        Known::Yes(leaves)
    }
}

#[cfg(test)]
mod tests;
