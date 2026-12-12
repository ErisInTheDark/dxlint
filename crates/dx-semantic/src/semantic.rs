//! One root question's engines. Borrowed handles share its memo state.

use std::cell::{Cell, Ref, RefCell};
use std::rc::Rc;

use super::question::{FrameId, Known, Leaf, NodeRef, QueryContext, Target, World};
use super::values::Values;
use super::Names;

pub struct Semantic<'a> {
    pub world: &'a dyn World,
    pub tables: &'a Names,
    pub question: &'a QueryContext,
    state: Rc<State>,
    /// 1-slot cache for file 0's tree (the linted file): avoids repeated virtual
    /// `World::tree(0)` calls on every `Semantic::leaf`.
    file0_tree: Cell<*const dx_tree::Tree>,
    /// 4-slot MRU cache for foreign (`file > 0`) trees: avoids repeated virtual
    /// `World::tree` + `Arena::get` `RefCell` borrows when alternating across files.
    /// Stored as raw pointers to preserve covariance of `Semantic<'a>` over `'a`.
    recent_trees: Cell<[(u32, *const dx_tree::Tree); 4]>,
}

#[derive(Clone, Copy)]
struct FrameMeta {
    /// `u32::MAX` when uncached.
    owner_file: u32,
    parent: FrameId,
    /// `u32::MAX` when the owner has no generic scope (sees all formals).
    start: u32,
    end: u32,
}

impl FrameMeta {
    const UNSET: Self = Self { owner_file: u32::MAX, parent: FrameId::ROOT, start: 0, end: 0 };
}

#[derive(Default)]
pub struct State {
    pub(crate) values: super::values::State,
    pub(crate) calls: super::calls::State,
    pub(crate) narrowing_places: super::narrowing::State,
    pub(crate) effects: Rc<super::effects::State>,
    pub name_queries: Rc<crate::name_queries::Memo>,
    pub(crate) modules: super::modules::queries::State,
    /// Semantic attributes read inside questions, by what their answer can
    /// depend on, and flags (bit 0: read something unknown; bit 1: asked no
    /// value question, so the `FrameId::ROOT` entry serves every frame).
    attributes: super::memo::Memo<AttributeKey, (dx_ir::vm::Packed, u8)>,
    defects: RefCell<Vec<Defect>>,
    /// [`Semantic::generic_scope`] by owner: syntax alone decides it, and
    /// frames ask it for every leaf they reach.
    generic_scopes: super::memo::Memo<NodeRef, Option<u32>>,
    /// Per `FrameId`, cached `(owner_file, parent, outer generic scope byte span)`
    /// for single-borrow O(depth) lookup in `relevant_frame`.
    frame_scopes: RefCell<Vec<FrameMeta>>,
    /// [`Semantic::shares_one_frame`] by owner.
    single_frames: super::memo::Memo<NodeRef, bool>,
}

/// A semantic attribute on a node, read where a question's frame (and a
/// scope of the node's file the question stands at) applies: everything its
/// answer can see. Kept compact: big files keep hundreds of thousands.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct AttributeKey {
    pub file: u32,
    pub node: u32,
    pub frame: FrameId,
    /// `u32::MAX` when no scope applies.
    pub scope: u32,
    pub attr: u16,
}

const ATTR_UNKNOWN: u8 = 1;
const ATTR_FRAME_FREE: u8 = 2;
const ATTR_NO_FRAME_READ: u8 = 4;

impl std::ops::Deref for Semantic<'_> {
    type Target = State;
    fn deref(&self) -> &State { &self.state }
}

/// One file's semantic answers and frame arena, with a fresh budget per
/// root question. Every memoised answer is a fact computed on its own
/// allowance, so a root that runs out answers unknown itself but keeps
/// every fact it computed (frames are interned, so their keys mean the same
/// in every root).
#[derive(Default)]
pub struct Session {
    question: QueryContext,
    state: RefCell<Rc<State>>,
    revision: Cell<u64>,
}

impl Session {
    pub fn run<R>(&self, world: &dyn World, tables: &Names, run: impl FnOnce(&Semantic<'_>) -> Known<R>) -> Known<R> {
        let _owner = dx_core::alloc::heap::Owner::enter(dx_core::alloc::heap::SEMANTIC);
        let revision = world.revision();
        if self.revision.replace(revision) != revision { self.state.replace(Rc::default()); }
        self.question.budget.restart();
        self.question.budget.trace(world.profile().is_some());
        let semantic = Semantic { world, tables, question: &self.question, state: self.state.borrow().clone(), file0_tree: Cell::new(std::ptr::null()), recent_trees: Cell::new([(0, std::ptr::null()); 4]) };
        let outer = dx_tree::footprint::begin();
        let answer = run(&semantic);
        dx_tree::footprint::resume(outer);
        if let Some(profile) = world.profile() {
            profile.record_semantic_budget(
                u64::from(super::question::Budget::per_question() - self.question.budget.remaining()),
                u64::from(super::question::Budget::per_question()),
                self.question.budget.limited(),
            );
            profile.flush_steps(self.question.budget.limited());
        }
        let failed = self.question.budget.limited();
        if let (true, Some(profile)) = (failed, world.profile()) {
            let inner = semantic.values.innermost().and_then(|leaf| match leaf.target {
                Target::Node(node) => world.tree(node.file).zip(world.text(node.file))
                    .and_then(|(tree, text)| { let n = tree.node(node.node); text.get(n.start as usize..n.end as usize).map(str::to_owned) }),
                _ => None,
            });
            profile.note_cut_inner(inner);
        }
        semantic.values.end_root();
        if failed {
            if let Some(profile) = world.profile() {
                dx_core::profile::Profile::add(&profile.semantic_budget_limits, 1);
                profile.note_budget_limit();
            }
            semantic.defects.borrow_mut().clear();
            // Whatever was half built when the budget ran out is not an answer.
            return Known::Unknown;
        }
        answer
    }
}

impl Session {
    /// The session's answers so far, with the ids they use, to carry into
    /// the next lint of the same file ([`Session::carry_in`]).
    pub fn carry_out(&self) -> (Rc<State>, super::question::Interned) {
        (self.state.replace(Rc::default()), self.question.interned())
    }

    /// Drops answers that read something `dirty` changed or sit at a place
    /// `touched` says is gone (nothing when a question is still running).
    pub fn forget(&self, dirty: &dx_tree::footprint::Dirty, touched: &dyn Fn(&super::question::Target) -> bool) {
        if let Some(state) = Rc::get_mut(&mut self.state.borrow_mut()) { state.forget(dirty, touched) }
    }

    /// Starts from carried answers that hold at world revision `revision`.
    pub fn carry_in(&self, (state, interned): (Rc<State>, super::question::Interned), revision: u64) {
        self.state.replace(state);
        self.question.restore(interned);
        self.revision.set(revision);
    }
}

impl State {
    /// Drops what an edit of the linted file may change: answers whose
    /// footprint it meets, and every per-lint cache.
    pub fn forget(&mut self, dirty: &dx_tree::footprint::Dirty, touched: &dyn Fn(&super::question::Target) -> bool) {
        self.values.forget(dirty);
        self.calls.forget(dirty);
        self.narrowing_places.forget(dirty);
        match Rc::get_mut(&mut self.effects) {
            Some(effects) => effects.forget(dirty, touched),
            None => self.effects = Rc::default(),
        }
        // Lists, records and built texts live in the lint's own value arena,
        // which the next lint does not have.
        self.attributes.forget_unless(dirty, |(packed, _)| !matches!(packed.get(), dx_ir::vm::V::List(_) | dx_ir::vm::V::Record(..) | dx_ir::vm::V::Text(_)));
        self.generic_scopes.forget(dirty);
        self.frame_scopes.get_mut().clear();
        self.single_frames.forget(dirty);
        self.name_queries = Rc::default();
        self.modules = Default::default();
        self.defects.get_mut().clear();
    }
}

pub struct Defect {
    pub item: u32,
    pub at: Leaf,
    pub message: Box<str>,
}

impl<'a> Semantic<'a> {
    pub fn new(world: &'a dyn World, tables: &'a Names, question: &'a QueryContext) -> Self {
        Self { world, tables, question, state: Rc::default(), file0_tree: Cell::new(std::ptr::null()), recent_trees: Cell::new([(0, std::ptr::null()); 4]) }
    }

    #[inline]
    pub(crate) fn tree(&self, file: u32) -> Option<&'a dx_tree::Tree> {
        if file == 0 {
            let ptr = self.file0_tree.get();
            if !ptr.is_null() {
                // SAFETY: `ptr` came from `self.world.tree(0)` which borrows `self.world`
                // for `'a`, and `self` does not outlive `'a`.
                return Some(unsafe { &*ptr });
            }
            let tree = self.world.tree(0)?;
            self.file0_tree.set(tree as *const dx_tree::Tree);
            return Some(tree);
        }
        let mut recent = self.recent_trees.get();
        for i in 0..4 {
            let (cached_file, ptr) = recent[i];
            if cached_file == file && !ptr.is_null() {
                if i != 0 {
                    recent.copy_within(0..i, 1);
                    recent[0] = (cached_file, ptr);
                    self.recent_trees.set(recent);
                }
                // SAFETY: `ptr` came from `self.world.tree(file)` which borrows `self.world`
                // for `'a`, and `self` does not outlive `'a`.
                return Some(unsafe { &*ptr });
            }
        }
        let tree = self.world.tree(file)?;
        recent.copy_within(0..3, 1);
        recent[0] = (file, tree as *const dx_tree::Tree);
        self.recent_trees.set(recent);
        Some(tree)
    }

    #[inline]
    pub fn leaf(&self, mut at: Leaf) -> Known<Leaf> {
        let Target::Node(mut node) = at.target else { return Known::Yes(at) };
        let Some(tree) = self.tree(node.file) else { return Known::Unknown };
        if !tree.has_text_nodes {
            if (node.node as usize) >= tree.nodes.len() { return Known::Unknown }
            if at.frame != FrameId::ROOT {
                at.frame = self.relevant_frame(at.frame, node, tree);
            }
            return Known::Yes(at);
        }
        let Some(data) = tree.nodes.get(node.node as usize) else { return Known::Unknown };
        if data.matcher == dx_tree::TEXT {
            let Some(canonical) = tree.semantic_node_with(node.node, &mut || self.question.budget.step()) else { return Known::Unknown };
            node.node = canonical;
            at.target = Target::Node(node);
        }
        if at.frame != FrameId::ROOT {
            at.frame = self.relevant_frame(at.frame, node, tree);
        }
        Known::Yes(at)
    }

    /// The innermost frame in `frame`'s chain that can matter to `node`: one
    /// whose owner's formals `node` can see. Formals are visible only inside
    /// the declarations (around the owner) that declare generics, so frames
    /// of owners elsewhere bind nothing the node reads; dropping
    /// them keeps one memo entry per node (enum members, literals, library
    /// types) instead of one per unrelated instantiation.
    fn relevant_frame(&self, mut frame: super::question::FrameId, node: NodeRef, node_tree: &dx_tree::Tree) -> super::question::FrameId {
        let inner = node_tree.nodes.get(node.node as usize);
        loop {
            // Fast path: walk already-cached frames inside a single RefCell borrow.
            {
                let scopes = self.frame_scopes.borrow();
                while frame != FrameId::ROOT {
                    let Some(&meta) = scopes.get(frame.0 as usize) else { break };
                    if meta.owner_file == u32::MAX { break }
                    if meta.owner_file == node.file {
                        match (meta.start != u32::MAX, inner) {
                            (true, Some(inner)) => {
                                if meta.start <= inner.start && inner.end <= meta.end { return frame }
                            }
                            _ => return frame,
                        }
                    }
                    frame = meta.parent;
                }
            }
            if frame == FrameId::ROOT { return FrameId::ROOT }
            let Some(binding) = self.question.get(frame) else { return frame };
            let (start, end) = self.generic_scope(binding.owner)
                .and_then(|scope| self.tree(binding.owner.file)?.nodes.get(scope as usize))
                .map_or((u32::MAX, 0), |outer| (outer.start, outer.end));
            let meta = FrameMeta { owner_file: binding.owner.file, parent: binding.parent, start, end };
            {
                let mut scopes = self.frame_scopes.borrow_mut();
                let idx = frame.0 as usize;
                if scopes.len() <= idx { scopes.resize(idx + 1, FrameMeta::UNSET); }
                scopes[idx] = meta;
            }
            if meta.owner_file == node.file {
                match (meta.start != u32::MAX, inner) {
                    (true, Some(inner)) => {
                        if meta.start <= inner.start && inner.end <= meta.end { return frame }
                    }
                    _ => return frame,
                }
            }
            frame = meta.parent;
        }
    }

    /// The outermost ancestor-or-self of `owner` declaring generics: where
    /// the formals an instantiation of `owner` binds are visible. `None`
    /// when there is none (or the tree is not loaded).
    pub fn generic_scope(&self, owner: NodeRef) -> Option<u32> {
        if let Some(scope) = self.generic_scopes.get(&owner) { return scope }
        let outer = dx_tree::footprint::begin();
        let scope = self.find_generic_scope(owner);
        // Unloaded trees aren't remembered: they may load later.
        if self.tree(owner.file).is_some() { self.generic_scopes.insert(owner, scope); }
        dx_tree::footprint::resume(outer);
        scope
    }

    fn find_generic_scope(&self, owner: NodeRef) -> Option<u32> {
        let tree = self.tree(owner.file)?;
        let mut scope = None;
        let mut cursor = Some(owner.node);
        while let Some(id) = cursor {
            let declares = tree.nodes.get(id as usize)
                .and_then(|data| self.tables.kinds.get(data.matcher as usize))
                .is_some_and(|kind| !kind.generics.is_empty());
            if declares { scope = Some(id) }
            cursor = tree.parent(id);
        }
        scope
    }

    /// Whether `node` declares formals in its syntax: its kind's generics
    /// paths find some (paths through attributes or value steps can't be
    /// told from syntax: they may).
    pub(crate) fn declares_formals(&self, node: NodeRef) -> bool {
        let Some(tree) = self.tree(node.file) else { return true };
        let Some(kind) = tree.nodes.get(node.node as usize).and_then(|data| self.tables.kinds.get(data.matcher as usize)) else { return false };
        kind.generics.iter().any(|(path, _)| {
            path.iter().any(|&label| label >= super::ATTR_STEP && label != super::PARENT && label != super::IT)
                || tree.semantic_follow_with(node.node, path, &mut || true).is_none_or(|nodes| !nodes.is_empty())
        })
    }

    /// Whether every reference to `owner` reads one value: a plain binding
    /// (neither it nor its parent can be instantiated, unlike callables,
    /// parameters and members, whose values frames or context decide) with
    /// no ancestor declaring formals in syntax (a local of a non-generic
    /// function or class).
    pub(crate) fn shares_one_frame(&self, owner: NodeRef) -> bool {
        if let Some(shared) = self.single_frames.get(&owner) { return shared }
        let outer = dx_tree::footprint::begin();
        let shared = self.find_one_frame(owner);
        self.single_frames.insert(owner, shared);
        dx_tree::footprint::resume(outer);
        shared
    }

    fn find_one_frame(&self, owner: NodeRef) -> bool {
        let Some(tree) = self.tree(owner.file) else { return false };
        let instantiable = |id: u32| tree.nodes.get(id as usize)
            .and_then(|data| self.tables.kinds.get(data.matcher as usize))
            .is_none_or(|kind| !kind.generics.is_empty());
        let mut shared = !instantiable(owner.node) && tree.parent(owner.node).is_none_or(|parent| !instantiable(parent));
        let mut cursor = Some(owner.node);
        while let (true, Some(id)) = (shared, cursor) {
            if self.declares_formals(NodeRef { node: id, ..owner }) { shared = false }
            cursor = tree.parent(id);
        }
        shared
    }

    pub fn parent(&self, at: Leaf) -> Known<Option<Leaf>> {
        let Known::Yes(node) = self.capture_owner(at) else { return Known::Unknown };
        let Some(tree) = self.tree(node.file) else { return Known::Unknown };
        let Some(parent) = tree.parent(node.node) else { return Known::Yes(None) };
        match self.leaf(Leaf { target: Target::Node(NodeRef { node: parent, ..node }), ..at }) {
            Known::Yes(parent) => Known::Yes(Some(parent)),
            Known::Unknown => Known::Unknown,
        }
    }

    pub fn position(&self, at: Leaf) -> Known<Option<usize>> {
        let Known::Yes(node) = self.capture_owner(at) else { return Known::Unknown };
        let Some(tree) = self.tree(node.file) else { return Known::Unknown };
        Known::Yes(tree.field_index(node.node))
    }

    pub fn follow(&self, at: Leaf, path: &[u16]) -> Known<Vec<Leaf>> {
        let Known::Yes(at) = self.leaf(at) else { return Known::Unknown };
        if !matches!(at.target, Target::Node(_)) && path.iter().all(|&label| label == super::IT) {
            for _ in path {
                if !self.question.budget.step() { return Known::Unknown }
            }
            return Known::Yes(vec![at]);
        }
        let node = match at.target {
            Target::Node(node) => node,
            Target::Scope(scope) => {
                let Some(info) = self.world.names(scope.file).and_then(|names| names.scopes.get(scope.scope as usize)) else { return Known::Unknown };
                NodeRef { file: scope.file, node: info.node }
            }
            _ => return Known::Unknown,
        };
        let Some(tree) = self.tree(node.file) else { return Known::Unknown };
        let Some(nodes) = tree.semantic_follow_with(node.node, path, &mut || self.question.budget.step()) else { return Known::Unknown };
        Known::Yes(nodes.into_iter().map(|child| Leaf { target: Target::Node(NodeRef { node: child, ..node }), ..at }).collect())
    }

    fn capture_owner(&self, at: Leaf) -> Known<NodeRef> {
        let Known::Yes(at) = self.leaf(at) else { return Known::Unknown };
        let Target::Node(mut node) = at.target else { return Known::Unknown };
        let Some(tree) = self.tree(node.file) else { return Known::Unknown };
        let Some(owner) = tree.capture_owner_with(node.node, &mut || self.question.budget.step()) else { return Known::Unknown };
        node.node = owner;
        Known::Yes(node)
    }

    pub fn values(&self) -> Values<'_> {
        Values { semantic: self }
    }

    pub fn calls(&self) -> super::calls::Calls<'_> {
        super::calls::Calls { semantic: self }
    }

    pub fn effects(&self) -> super::effects::Effects<'_> {
        super::effects::Effects { semantic: self }
    }

    pub fn modules(&self) -> super::modules::queries::Queries<'_> {
        super::modules::queries::Queries::new(self)
    }

    pub fn narrowing(&self) -> super::narrowing::Narrowing<'_> {
        super::narrowing::Narrowing { semantic: self }
    }

    /// A kept attribute answer: `(value, unknown, value_free, no_frame_read)`.
    pub fn attribute(&self, key: &AttributeKey) -> Option<(dx_ir::vm::V, bool, bool, bool)> {
        self.attributes.get(key).map(|(value, flags)| (
            value.get(),
            flags & ATTR_UNKNOWN != 0,
            flags & ATTR_FRAME_FREE != 0,
            flags & ATTR_NO_FRAME_READ != 0,
        ))
    }

    /// Keeps an attribute answer with what computing it read.
    pub fn remember_attribute(&self, key: AttributeKey, value: dx_ir::vm::V, unknown: bool, frame_free: bool, no_frame_read: bool, read: dx_tree::footprint::Footprint) {
        let flags = (u8::from(unknown) * ATTR_UNKNOWN)
            | (u8::from(frame_free) * ATTR_FRAME_FREE)
            | (u8::from(no_frame_read) * ATTR_NO_FRAME_READ);
        self.attributes.insert_read(key, (dx_ir::vm::Packed::new(value), flags), read);
    }

    pub fn defect(&self, item: u32, at: Leaf, message: impl Into<Box<str>>) {
        Defect::record(&mut self.defects.borrow_mut(), Defect { item, at, message: message.into() });
    }

    pub fn defects(&self) -> Ref<'_, [Defect]> {
        Ref::map(self.defects.borrow(), Vec::as_slice)
    }
}

impl Defect {
    pub fn file(&self) -> Option<u32> {
        match self.at.target {
            super::question::Target::Node(node) => Some(node.file),
            super::question::Target::Scope(scope) => Some(scope.file),
            _ => None,
        }
    }

    fn record(defects: &mut Vec<Defect>, defect: Defect) {
        if !defects.iter().any(|previous| previous.item == defect.item && previous.file() == defect.file()) {
            defects.push(defect);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::question::{FrameId, NodeRef, ScopeRef, Target};

    #[test]
    fn defects_deduplicate_per_item_and_file_not_reference_or_view() {
        let first = Leaf { target: Target::Node(NodeRef::here(0)), frame: FrameId::ROOT };
        let sites = [
            (7, first),
            (7, Leaf { target: Target::Node(NodeRef::here(1)), frame: FrameId::ROOT }),
            (7, Leaf { target: Target::Scope(ScopeRef { file: 0, scope: 0 }), frame: FrameId::ROOT }),
            (8, first),
            (7, Leaf { target: Target::Node(NodeRef { file: 1, node: 0 }), frame: FrameId::ROOT }),
        ];
        let mut defects = Vec::new();
        for (item, at) in sites {
            Defect::record(&mut defects, Defect { item, at, message: "conflict".into() });
        }
        assert_eq!(defects.len(), 3);
        assert_eq!(defects[0].at, first);
        assert_eq!(defects.iter().filter(|defect| defect.item == 7).count(), 2);
    }
}
