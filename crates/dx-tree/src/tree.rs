//! The finished layer tree of one file: nodes reachable from the root, with
//! parents and field labels resolved.

use crate::steps::{ATTR_STEP, IT, PARENT};
use dx_core::fx_hash::FxHashMap;
use dx_pattern::compile::NO_LABEL;
use std::any::Any;
use std::sync::OnceLock;

mod descendants;

const NONE: u32 = u32::MAX;

/// `Node::matcher` of the file's root node.
pub const ROOT: u32 = u32::MAX;
/// `Node::matcher` of plain text captures (`name:/\w+/`).
pub const TEXT: u32 = u32::MAX - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edge {
    pub label: u16,
    pub node: u32,
}

/// A node while a tree is being built; [`Tree`] packs it into a [`Syntax`]
/// plus its slice of the tree's edges.
#[derive(Debug, Clone)]
pub struct Node {
    pub matcher: u32,
    pub start: u32,
    pub end: u32,
    pub children: Vec<Edge>,
}

/// A finished tree's node; its children are [`Tree::children`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Syntax {
    pub matcher: u32,
    pub start: u32,
    pub end: u32,
}

/// The grammar questions a tree asks: which matchers are in named layers,
/// and which matcher specialises another.
pub trait Matchers {
    fn in_layer(&self, matcher: u32) -> bool;
    fn is_a(&self, matcher: u32, of: u32) -> bool;
    /// Whether any matcher `m` with `is_a(m, of)` has its bit set in `present`.
    fn has_any(&self, of: u32, present: &[u64]) -> bool {
        let _ = (of, present);
        true
    }
}

/// [`Tree::field_one`]: how many nodes a field holds, the node when one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldOne {
    None,
    One(u32),
    Many,
}

pub struct Tree {
    pub nodes: Vec<Syntax>,
    /// `edges[first[id]..first[id + 1]]` are node `id`'s children, sorted by start.
    first: Vec<u32>,
    edges: Vec<Edge>,
    parent: Vec<u32>,
    label: Vec<u16>,
    field_indices: OnceLock<Vec<usize>>,
    descendants: OnceLock<descendants::Index>,
    descendant_walks: std::sync::atomic::AtomicU8,
    cache: OnceLock<Box<dyn Any + Send + Sync>>,
    /// Reachable nodes in document order (pre-order).
    pub order: Vec<u32>,
    pub root: u32,
    /// `(node, start, end)` of nodes' insides (their `*`), sorted by node.
    holes: Vec<(u32, u32, u32)>,
    /// Nesting went past the parser's depth limit somewhere.
    pub too_deep: bool,
    /// `(root node, layer)` of each named layer's tree in this file.
    pub layer_roots: Vec<(u32, u16)>,
    /// Nodes whose children overlap (`@dec export default class`: the
    /// `default` keyword lies inside the decorated class), sorted. Lookups
    /// by position search all their children.
    overlapping: Vec<u32>,
    /// An editor's file: reads of children, parents and subtrees are
    /// recorded ([`crate::footprint`]). Kinds, labels and spans are not:
    /// a node keeps its id across edits only while those stay the same.
    regions: Option<Box<crate::footprint::Regions>>,
    /// Another file's tree, as other files' reads of it are recorded
    /// ([`dx_core::parts`]); `None` for the file being linted.
    pub owner: Option<std::sync::Arc<dx_core::parts::Owner>>,
    /// Bitset of concrete matcher ids occurring on reachable nodes in this tree
    /// (excluding `ROOT` and `TEXT`), for O(1) absence short-circuits.
    present: Box<[u64]>,
    /// Whether any reachable node in this tree has matcher `TEXT` (always false
    /// for native front-end trees, allowing field/owner traversals to skip
    /// per-child `nodes[id].matcher` loads).
    pub has_text_nodes: bool,
}

fn build_present(nodes: &[Syntax], order: &[u32]) -> (Box<[u64]>, bool) {
    let mut max = 0usize;
    let has_text = nodes.iter().any(|n| n.matcher == TEXT);
    for &id in order {
        let m = nodes[id as usize].matcher;
        if m != ROOT && m != TEXT {
            let m = m as usize;
            if m >= max { max = m + 1; }
        }
    }
    if max == 0 { return (Box::new([]), has_text); }
    let mut bits = vec![0u64; max.div_ceil(64)];
    for &id in order {
        let m = nodes[id as usize].matcher;
        if m != ROOT && m != TEXT {
            let m = m as usize;
            bits[m >> 6] |= 1u64 << (m & 63);
        }
    }
    (bits.into_boxed_slice(), has_text)
}

impl Tree {
    /// A tree from a native front end's nodes (already using this grammar's
    /// matcher and label ids).
    pub fn from_native(nodes: Vec<Node>, root: u32) -> Tree {
        Tree::from_nodes(nodes, Vec::new(), root, false)
    }

    /// The named layer (index into the grammar's layers) a node is in, or
    /// `None` for the default layer.
    pub fn layer_of(&self, mut id: u32) -> Option<u16> {
        if self.layer_roots.is_empty() {
            return None;
        }
        loop {
            if let Some(&(_, l)) = self.layer_roots.iter().find(|&&(r, _)| r == id) {
                return Some(l);
            }
            id = self.parent(id)?;
        }
    }

    /// The root node of a named layer's tree, when the file has one.
    pub fn layer_root(&self, l: u16) -> Option<u32> {
        self.layer_roots.iter().find(|&&(_, x)| x == l).map(|&(r, _)| r)
    }

    /// Packs a front end's building nodes and their insides into a tree.
    pub fn from_nodes(built: Vec<Node>, holes: Vec<(u32, u32, u32)>, root: u32, too_deep: bool) -> Tree {
        let nodes: Vec<Syntax> = built.iter().map(|n| Syntax { matcher: n.matcher, start: n.start, end: n.end }).collect();
        let mut first = Vec::with_capacity(built.len() + 1);
        let mut edges = Vec::with_capacity(built.iter().map(|n| n.children.len()).sum());
        let mut overlapping = Vec::new();
        for (id, node) in built.into_iter().enumerate() {
            first.push(edges.len() as u32);
            let from = edges.len();
            edges.extend(node.children);
            let children = &mut edges[from..];
            if !children.windows(2).all(|pair| nodes[pair[0].node as usize].start <= nodes[pair[1].node as usize].start) {
                children.sort_by_key(|e| nodes[e.node as usize].start);
            }
            let mut reach = 0;
            for e in children.iter() {
                let Syntax { start, end, .. } = nodes[e.node as usize];
                if start < reach && start < end {
                    overlapping.push(id as u32);
                    break;
                }
                reach = reach.max(end);
            }
        }
        first.push(edges.len() as u32);
        let n = nodes.len();
        let mut parent = vec![NONE; n];
        let mut label = vec![NO_LABEL; n];
        let mut order = Vec::new();
        let mut stack = vec![root];
        // Parent slots mark reachability; reserve the root until the walk ends.
        parent[root as usize] = root;
        // Memoised nodes can be shared by several would-be parents; the
        // first one reached in document order owns them.
        while let Some(id) = stack.pop() {
            order.push(id);
            for edge in edges[first[id as usize] as usize..first[id as usize + 1] as usize].iter().rev() {
                let c = edge.node as usize;
                if parent[c] == NONE {
                    parent[c] = id;
                    label[c] = edge.label;
                    stack.push(edge.node);
                }
            }
        }
        parent[root as usize] = NONE;
        let (present, has_text_nodes) = build_present(&nodes, &order);
        Tree { nodes, first, edges, parent, label, field_indices: OnceLock::new(), descendants: OnceLock::new(), descendant_walks: std::sync::atomic::AtomicU8::new(0), cache: OnceLock::new(), order, root, holes, too_deep, layer_roots: Vec::new(), overlapping, regions: None, owner: None, present, has_text_nodes }
    }

    /// Records reads of this tree from now on: it is an editor's file.
    pub fn track(&mut self) {
        let regions = crate::footprint::Regions::new(&self.order, self.nodes.len(), |id| self.parent_of(id));
        self.regions = Some(Box::new(regions));
    }

    /// Its chunks, when reads of it are recorded.
    pub fn regions(&self) -> Option<&crate::footprint::Regions> {
        self.regions.as_deref()
    }

    #[inline]
    fn read(&self, read: crate::footprint::Read, id: u32) {
        if let Some(regions) = &self.regions { regions.note(read, id) }
    }

    /// Records a read of `id`'s whole text (its `start..end` slice). A
    /// leaf's text is part of what it is: an edit of it gives it a new id.
    #[inline]
    pub fn read_text(&self, id: u32) {
        if let Some(regions) = &self.regions {
            if !self.edges_of(id).is_empty() { regions.note_subtree(id) }
        }
    }

    /// `id`'s text in `source`, recorded.
    pub fn text<'s>(&self, source: &'s str, id: u32) -> &'s str {
        self.read_text(id);
        let node = &self.nodes[id as usize];
        &source[node.start as usize..node.end as usize]
    }

    /// The node's children in document order.
    pub fn children(&self, id: u32) -> &[Edge] {
        self.read(crate::footprint::Read::Structure, id);
        self.edges_of(id)
    }

    fn edges_of(&self, id: u32) -> &[Edge] {
        &self.edges[self.first[id as usize] as usize..self.first[id as usize + 1] as usize]
    }

    fn parent_of(&self, id: u32) -> Option<u32> {
        Some(self.parent[id as usize]).filter(|&p| p != NONE)
    }

    /// Rebuilds the tree after `change` edits its nodes.
    ///
    /// For tests that shape trees by hand.
    #[doc(hidden)]
    pub fn edit(&mut self, change: impl FnOnce(&mut Vec<Node>)) {
        let mut nodes = self.built();
        change(&mut nodes);
        let layer_roots = std::mem::take(&mut self.layer_roots);
        *self = Tree::from_nodes(nodes, std::mem::take(&mut self.holes), self.root, self.too_deep);
        self.layer_roots = layer_roots;
    }

    /// This tree of an edited text, renumbered so every node `previous`
    /// (the tree of the text before) also has keeps its id there: same
    /// matcher, field label and span, positions after the edit moved, and
    /// (for a node without children) the same text. Other nodes take new
    /// ids, so an id never names two different nodes; ids no node takes
    /// stay as empty text nodes nothing reaches.
    pub fn renumbered_after(self, previous: &Tree, edit: crate::footprint::Edit) -> Tree {
        let crate::footprint::Edit { start, old_end, .. } = edit;
        let moved = |at: u32| (at <= start || at >= old_end).then(|| edit.moved(at));
        let key = |tree: &Tree, id: u32, at: (u32, u32)| (tree.nodes[id as usize].matcher, tree.label[id as usize], at.0, at.1);
        // Per key, the first old node not yet taken; `later` chains the
        // others with that key in document order.
        let mut kept: FxHashMap<(u32, u16, u32, u32), (u32, u32)> = FxHashMap::default();
        kept.reserve(previous.order.len());
        let mut later = vec![NONE; previous.nodes.len()];
        for &id in &previous.order {
            let node = previous.nodes[id as usize];
            // A leaf holding the edit keeps its span but not its text.
            let rewritten = previous.edges_of(id).is_empty() && node.start <= start && old_end <= node.end
                && node.start < node.end && (start < old_end || node.start < start && start < node.end);
            if let (Some(s), Some(e), false) = (moved(node.start), moved(node.end), rewritten) {
                match kept.entry(key(previous, id, (s, e))) {
                    std::collections::hash_map::Entry::Occupied(mut ids) => {
                        later[ids.get().1 as usize] = id;
                        ids.get_mut().1 = id;
                    }
                    std::collections::hash_map::Entry::Vacant(slot) => { slot.insert((id, id)); }
                }
            }
        }
        let n = self.nodes.len();
        let mut to = vec![NONE; n];
        for &id in &self.order {
            let node = self.nodes[id as usize];
            if let Some(ids) = kept.get_mut(&key(&self, id, (node.start, node.end))) {
                if ids.0 != NONE {
                    to[id as usize] = ids.0;
                    ids.0 = if ids.0 == ids.1 { NONE } else { later[ids.0 as usize] };
                }
            }
        }
        let mut next = previous.nodes.len() as u32;
        for slot in to.iter_mut().filter(|slot| **slot == NONE) {
            *slot = next;
            next += 1;
        }
        let total = (next as usize).max(to.iter().map(|&id| id as usize + 1).max().unwrap_or(0));
        // The same tree with every id `id` moved to `to[id]`.
        let mut from = vec![NONE; total];
        let mut nodes = vec![Syntax { matcher: TEXT, start: 0, end: 0 }; total];
        let (mut parent, mut label) = (vec![NONE; total], vec![NO_LABEL; total]);
        for id in 0..n {
            let new = to[id] as usize;
            from[new] = id as u32;
            nodes[new] = self.nodes[id];
            parent[new] = self.parent_of(id as u32).map_or(NONE, |p| to[p as usize]);
            label[new] = self.label[id];
        }
        let mut first = Vec::with_capacity(total + 1);
        let mut edges = Vec::with_capacity(self.edges.len());
        for &old in &from {
            first.push(edges.len() as u32);
            if old != NONE {
                edges.extend(self.edges_of(old).iter().map(|edge| Edge { label: edge.label, node: to[edge.node as usize] }));
            }
        }
        first.push(edges.len() as u32);
        let mut overlapping: Vec<u32> = self.overlapping.iter().map(|&id| to[id as usize]).collect();
        overlapping.sort_unstable();
        let mut holes: Vec<(u32, u32, u32)> = self.holes.iter().map(|&(node, s, e)| (to[node as usize], s, e)).collect();
        holes.sort_unstable();
        Tree {
            nodes, first, edges, parent, label,
            field_indices: OnceLock::new(), descendants: OnceLock::new(), descendant_walks: std::sync::atomic::AtomicU8::new(0), cache: OnceLock::new(),
            order: self.order.iter().map(|&id| to[id as usize]).collect(),
            root: to[self.root as usize], holes, too_deep: self.too_deep,
            layer_roots: self.layer_roots.iter().map(|&(root, layer)| (to[root as usize], layer)).collect(),
            overlapping, regions: None, owner: self.owner.clone(), present: self.present.clone(), has_text_nodes: self.has_text_nodes,
        }
    }

    /// This tree without the nodes under each of `insides`, which stay as
    /// leaves with their spans. The other nodes keep their order, with new ids.
    pub fn without_insides(&self, insides: &[u32]) -> Tree {
        let n = self.nodes.len();
        let mut dropped = vec![false; n];
        let mut pending: Vec<u32> = insides.iter().flat_map(|&inside| self.edges_of(inside).iter().map(|edge| edge.node)).collect();
        while let Some(id) = pending.pop() {
            if !std::mem::replace(&mut dropped[id as usize], true) {
                pending.extend(self.edges_of(id).iter().map(|edge| edge.node));
            }
        }
        let mut to = vec![NONE; n];
        let mut kept = 0;
        for id in 0..n {
            if !dropped[id] {
                to[id] = kept;
                kept += 1;
            }
        }
        let kept = kept as usize;
        let survives = |id: u32| to[id as usize] != NONE;
        let mut nodes = Vec::with_capacity(kept);
        let mut parent = Vec::with_capacity(kept);
        let mut label = Vec::with_capacity(kept);
        let mut first = Vec::with_capacity(kept + 1);
        let mut edges = Vec::with_capacity(self.edges.len().min(kept));
        for id in (0..n).filter(|&id| !dropped[id]) {
            nodes.push(self.nodes[id]);
            parent.push(self.parent_of(id as u32).map_or(NONE, |p| to[p as usize]));
            label.push(self.label[id]);
            first.push(edges.len() as u32);
            edges.extend(self.edges_of(id as u32).iter().filter(|edge| survives(edge.node))
                .map(|edge| Edge { label: edge.label, node: to[edge.node as usize] }));
        }
        first.push(edges.len() as u32);
        edges.shrink_to_fit();
        let mapped = |ids: &[u32]| -> Vec<u32> { ids.iter().filter(|&&id| survives(id)).map(|&id| to[id as usize]).collect() };
        let order = mapped(&self.order);
        let (present, has_text_nodes) = build_present(&nodes, &order);
        Tree {
            nodes, first, edges, parent, label,
            field_indices: OnceLock::new(), descendants: OnceLock::new(), descendant_walks: std::sync::atomic::AtomicU8::new(0), cache: OnceLock::new(),
            order,
            root: to[self.root as usize],
            holes: self.holes.iter().filter(|hole| survives(hole.0)).map(|&(node, start, end)| (to[node as usize], start, end)).collect(),
            too_deep: self.too_deep,
            layer_roots: self.layer_roots.iter().filter(|layer| survives(layer.0)).map(|&(root, layer)| (to[root as usize], layer)).collect(),
            overlapping: mapped(&self.overlapping),
            regions: None, owner: self.owner.clone(), present, has_text_nodes,
        }
    }

    /// What `edit` changed between `previous` (the tracked tree of the old
    /// text) and this tracked tree renumbered after it
    /// ([`Tree::renumbered_after`]): the chunks whose nodes were removed,
    /// got other children or parents, moved to another chunk, or hold the
    /// edit; and the edited range. `None` when either is not tracked.
    pub fn changed_since(&self, previous: &Tree, edit: crate::footprint::Edit) -> Option<crate::footprint::Dirty> {
        use crate::footprint::Read;
        let (now, before) = (self.regions()?, previous.regions()?);
        let mut dirty = crate::footprint::Dirty::edit(edit);
        // The edited text lies in the own text of the innermost node holding
        // it, and beneath each chunk root holding it.
        let holds = |id: &u32| {
            let node = previous.nodes[*id as usize];
            node.start <= edit.start && edit.old_end <= node.end
        };
        for &id in previous.order.iter().filter(|id| holds(id)) {
            if before.chunk(id) == Some(id) { dirty.add_atom(crate::footprint::Atom::subtree(id)) }
        }
        // In document order, a node holding the edit after another is inside
        // it. Only it and the holders between it and its chunk's root are
        // nodes below a root whose text changed (none roots a chunk).
        if let Some(&innermost) = previous.order.iter().filter(|id| holds(id)).last() {
            if before.chunk(innermost) != Some(innermost) { dirty.add(&before.atom(Read::Text, innermost)) }
        }
        let kind = |tree: &Tree, id: u32| crate::footprint::Atom::table(crate::footprint::tables::KINDS, tree.nodes[id as usize].matcher);
        let len = self.nodes.len().max(previous.nodes.len());
        for id in 0..len as u32 {
            // A node removed (or added) was reached only through reads its
            // removal changes (its parent's children, the names tables), or
            // a search for its kind.
            let (old, new) = match (before.chunk(id), now.chunk(id)) {
                (Some(old), Some(new)) => (old, new),
                (Some(_), None) => {
                    dirty.add_atom(kind(previous, id));
                    continue
                }
                (None, Some(_)) => {
                    dirty.add_atom(kind(self, id));
                    continue
                }
                (None, None) => continue,
            };
            if old != new {
                dirty.add(&before.all_of(id));
                dirty.add(&now.all_of(id));
                continue;
            }
            if self.edges_of(id) != previous.edges_of(id) {
                dirty.add(&before.atom(Read::Structure, id));
            }
            if self.parent_of(id) != previous.parent_of(id) {
                dirty.add(&before.atom(Read::Link, id));
                dirty.add_atom(kind(self, id));
            }
        }
        Some(dirty)
    }

    /// Ids this tree holds beyond its reachable nodes: renumbering after
    /// edits leaves the ids of removed nodes empty.
    pub fn spare_ids(&self) -> usize {
        self.nodes.len() - self.order.len()
    }

    /// The tree's nodes as building nodes.
    ///
    /// For tests that derive trees from it.
    #[doc(hidden)]
    pub fn built(&self) -> Vec<Node> {
        (0..self.nodes.len() as u32).map(|id| {
            let Syntax { matcher, start, end } = self.nodes[id as usize];
            Node { matcher, start, end, children: self.children(id).to_vec() }
        }).collect()
    }

    pub fn descendant_nodes(&self, node: u32, kinds: &[u32], field: Option<u16>) -> Option<impl Iterator<Item = u32> + '_> {
        // Nodes of these kinds: kept ones keep their kind and place, so only
        // an edit adding, removing or moving one changes the answer.
        match (field, &self.regions) {
            (None, Some(_)) => for &kind in kinds { crate::footprint::table(crate::footprint::tables::KINDS, kind) },
            _ => self.read_text(node),
        }
        // Avoid building a whole-file descendants index for a handful of small
        // subtree queries on large trees (e.g. checking a single namespace body
        // in a large `.d.ts` unit); fall back to the direct O(subtree) walk
        // until the tree is queried repeatedly or on a large span.
        if self.descendants.get().is_none() && node != self.root && self.nodes.len() > 256 {
            let root = self.node(self.root);
            let sub = self.node(node);
            let root_len = root.end.saturating_sub(root.start);
            let sub_len = sub.end.saturating_sub(sub.start);
            if sub_len.saturating_mul(8) < root_len
                && self.descendant_walks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4
            {
                return None;
            }
        }
        self.descendants.get_or_init(|| crate::footprint::quiet(|| descendants::Index::new(self))).iter(self, node, kinds, field)
    }

    /// Caches one derived table for this tree's whole life. A tree holds
    /// one: asking for a second type panics.
    pub fn cached<T: Any + Send + Sync>(&self, build: impl FnOnce() -> T) -> &T {
        self.cache.get_or_init(|| Box::new(build())).downcast_ref::<T>().expect("a tree caches one table")
    }

    pub fn semantic_node(&self, node: u32) -> Option<u32> {
        self.semantic_node_with(node, &mut || true)
    }

    pub fn semantic_node_with(&self, mut node: u32, step: &mut impl FnMut() -> bool) -> Option<u32> {
        for _ in 0..=self.nodes.len() {
            self.nodes.get(node as usize)?;
            let Some(child) = self.capture_child(node) else { return Some(node) };
            if !step() { return None }
            node = child;
        }
        None
    }

    pub fn capture_child(&self, node: u32) -> Option<u32> {
        // Only text captures: other nodes' children are not read.
        if self.nodes.get(node as usize)?.matcher != TEXT { return None }
        match self.children(node) {
            [child] if child.label == NO_LABEL => Some(child.node),
            _ => None,
        }
    }

    pub fn capture_owner_with(&self, node: u32, step: &mut impl FnMut() -> bool) -> Option<u32> {
        let mut node = self.semantic_node_with(node, step)?;
        for _ in 0..=self.nodes.len() {
            let Some(parent) = self.parent(node) else { return Some(node) };
            if self.capture_child(parent) != Some(node) { return Some(node) }
            if !step() { return None }
            node = parent;
        }
        None
    }

    pub fn semantic_follow(&self, node: u32, path: &[u16]) -> Option<Vec<u32>> {
        self.semantic_follow_with(node, path, &mut || true)
    }

    pub fn semantic_follow_with(&self, node: u32, path: &[u16], step: &mut impl FnMut() -> bool) -> Option<Vec<u32>> {
        let mut nodes = vec![self.semantic_node_with(node, step)?];
        for &label in path {
            if label == IT { continue }
            let mut next = Vec::new();
            for node in nodes {
                if label == PARENT {
                    let owner = self.capture_owner_with(node, step)?;
                    if let Some(parent) = self.parent(owner) {
                        next.push(self.semantic_node_with(parent, step)?);
                    }
                } else if label < ATTR_STEP {
                    for child in self.fields(node, label) {
                        next.push(self.semantic_node_with(child, step)?);
                    }
                }
            }
            nodes = next;
        }
        Some(nodes)
    }

    /// Where a node's inside (its `*`) starts and ends, if its pattern has one.
    pub fn hole(&self, id: u32) -> Option<(u32, u32)> {
        self.read(crate::footprint::Read::Structure, id);
        let i = self.holes.binary_search_by_key(&id, |h| h.0).ok()?;
        Some((self.holes[i].1, self.holes[i].2))
    }

    pub fn node(&self, id: u32) -> &Syntax {
        &self.nodes[id as usize]
    }

    pub fn parent(&self, id: u32) -> Option<u32> {
        self.read(crate::footprint::Read::Link, id);
        self.parent_of(id)
    }

    /// The field label this node has inside its parent.
    pub fn label(&self, id: u32) -> Option<u16> {
        Some(self.label[id as usize]).filter(|&l| l != NO_LABEL)
    }

    /// The adjacent child in the same field, using the first occurrence
    /// when memoised nodes appear in several child edges.
    pub fn field_sibling(&self, id: u32, after: bool) -> Option<u32> {
        let parent = self.parent(id)?;
        let label = self.label(id)?;
        let mut same = self.children(parent).iter().filter(|edge| edge.label == label);
        let mut previous = None;
        while let Some(edge) = same.next() {
            if edge.node == id {
                return if after { same.next().map(|edge| edge.node) } else { previous };
            }
            previous = Some(edge.node);
        }
        None
    }

    /// The node's ordinal within its parent's children of the same field.
    pub fn field_index(&self, id: u32) -> Option<usize> {
        self.field_index_with(id, || {})
    }

    fn field_index_with(&self, id: u32, mut inspected: impl FnMut()) -> Option<usize> {
        let parent = self.parent(id)?;
        if self.label(id).is_none() {
            return Some(0);
        }
        self.read(crate::footprint::Read::Structure, parent);
        let indices = self.field_indices.get_or_init(|| {
            let mut indices = vec![usize::MAX; self.nodes.len()];
            let mut counts = FxHashMap::<u16, usize>::default();
            for &parent in &self.order {
                counts.clear();
                for edge in self.edges_of(parent) {
                    inspected();
                    let child = edge.node as usize;
                    // A shared node belongs to its resolved parent; duplicate edges
                    // stop the old scan at the first occurrence, using its resolved label.
                    if self.parent[child] == parent && indices[child] == usize::MAX {
                        indices[child] = counts.get(&self.label[child]).copied().unwrap_or(0);
                    }
                    *counts.entry(edge.label).or_default() += 1;
                }
            }
            indices
        });
        Some(indices[id as usize])
    }

    pub fn is_root(&self, id: u32) -> bool {
        self.nodes[id as usize].matcher == ROOT
    }

    pub fn is_text(&self, id: u32) -> bool {
        self.nodes[id as usize].matcher == TEXT
    }

    /// Fields of `id` labelled `label`, in document order. Looks through
    /// text captures (`sig:(name:ident ...)`) but not into child matchers,
    /// which own their own fields.
    pub fn fields(&self, id: u32, label: u16) -> Vec<u32> {
        let mut out = Vec::new();
        self.visit_fields(id, label, &mut |node| {
            out.push(node);
            true
        });
        out
    }

    /// [`Self::fields`] without building the list: `visit` sees each in
    /// order until it returns false. False when it stopped early.
    pub fn visit_fields(&self, id: u32, label: u16, visit: &mut impl FnMut(u32) -> bool) -> bool {
        if !self.has_text_nodes {
            for e in self.children(id) {
                if e.label == label && !visit(e.node) {
                    return false;
                }
            }
            return true;
        }
        for e in self.children(id) {
            let go_on = if e.label == label {
                visit(e.node)
            } else if self.nodes[e.node as usize].matcher == TEXT {
                self.visit_fields(e.node, label, visit)
            } else {
                true
            };
            if !go_on {
                return false;
            }
        }
        true
    }

    /// A field read: no node, one, or several (then see [`Self::fields`]).
    pub fn field_one(&self, id: u32, label: u16) -> FieldOne {
        if !self.has_text_nodes {
            let mut found = FieldOne::None;
            for e in self.children(id) {
                if e.label == label {
                    match found {
                        FieldOne::None => found = FieldOne::One(e.node),
                        _ => return FieldOne::Many,
                    }
                }
            }
            return found;
        }
        let mut found = FieldOne::None;
        self.visit_fields(id, label, &mut |node| match found {
            FieldOne::None => {
                found = FieldOne::One(node);
                true
            }
            _ => {
                found = FieldOne::Many;
                false
            }
        });
        found
    }

    /// The matcher node a labelled node is a field of (skipping text
    /// captures in between).
    pub fn owner(&self, id: u32) -> Option<u32> {
        let mut p = self.parent(id)?;
        if !self.has_text_nodes {
            return Some(p);
        }
        while self.nodes[p as usize].matcher == TEXT {
            p = self.parent(p)?;
        }
        Some(p)
    }

    /// The deepest layer node (not labelled text) whose span contains `pos`,
    /// ignoring `skip` (the node asking) and its descendants, in the default
    /// layer.
    pub fn innermost_at(&self, g: &dyn Matchers, pos: u32, skip: u32) -> Option<u32> {
        let mut id = self.innermost_with_text(g, pos, skip);
        // Labelled text inside a layer belongs to that layer.
        while self.nodes[id as usize].matcher == TEXT {
            id = self.parent(id)?;
        }
        Some(id)
    }

    /// As [`Tree::innermost_at`], but labelled text (a native node's `?.`,
    /// a field of text) counts as a node.
    ///
    /// Reads (for an editor's file) the found node's span and each node's
    /// parent on the way: a node newly holding `pos` either lies inside
    /// that span or now parents a node on the way.
    pub fn innermost_with_text(&self, g: &dyn Matchers, pos: u32, skip: u32) -> u32 {
        let mut id = self.root;
        'descend: loop {
            self.read(crate::footprint::Read::Link, id);
            // Children are sorted by start and mostly disjoint: the container
            // can only be a late child starting at or before `pos`. Where
            // they overlap, an earlier one may hold `pos` past a later one
            // (and a new sibling could too: where `pos` lies among
            // overlapping children, they are read whole).
            let overlap = self.overlapping.binary_search(&id).is_ok();
            let children = self.edges_of(id);
            let upto = children.partition_point(|e| self.nodes[e.node as usize].start <= pos);
            if overlap && children[..upto].iter().filter(|e| pos < self.nodes[e.node as usize].end).count() > 1 {
                self.read(crate::footprint::Read::Structure, id);
            }
            for e in children[..upto].iter().rev() {
                let n = &self.nodes[e.node as usize];
                // Named layers (their roots, their nodes) are other trees.
                let other = n.matcher == ROOT || n.matcher != TEXT && g.in_layer(n.matcher);
                if e.node == skip || other {
                    continue;
                }
                if pos < n.end {
                    id = e.node;
                    continue 'descend;
                }
                if !overlap {
                    break;
                }
            }
            break;
        }
        if self.regions.is_some() {
            let found = self.nodes[id as usize];
            crate::footprint::positions(found.start as usize, found.end as usize);
        }
        id
    }

    /// Whether concrete matcher `m` appears anywhere in this tree.
    #[inline]
    pub fn has_matcher(&self, m: u32) -> bool {
        let idx = (m as usize) >> 6;
        self.present.get(idx).is_some_and(|&word| (word >> (m & 63)) & 1 != 0)
    }

    /// Whether any concrete matcher in `kinds` appears anywhere in this tree.
    #[inline]
    pub fn has_any_matcher(&self, kinds: &[u32]) -> bool {
        kinds.iter().any(|&m| self.has_matcher(m))
    }

    /// The closest node of matcher `m` (or a specialisation of it), starting
    /// at `id` itself.
    pub fn ancestor(&self, g: &dyn Matchers, mut id: u32, m: u32) -> Option<u32> {
        if self.regions.is_none() && !g.has_any(m, &self.present) {
            return None;
        }
        loop {
            let here = self.nodes[id as usize].matcher;
            if here != ROOT && here != TEXT && g.is_a(here, m) {
                return Some(id);
            }
            id = self.parent(id)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_nodes_keep_first_parent_labels_and_stable_document_order() {
        let edge = |node, label| Edge { node, label };
        let node = |start, end, children| Node { matcher: TEXT, start, end, children };
        let nodes = vec![
            node(2, 3, Vec::new()),
            node(0, 3, vec![edge(0, 20)]),
            node(4, 7, vec![edge(0, 21)]),
            node(0, 0, Vec::new()),
            node(8, 9, Vec::new()),
            Node { matcher: ROOT, start: 0, end: 10, children: vec![edge(2, 12), edge(3, 11), edge(1, 10)] },
        ];
        let tree = Tree::from_native(nodes, 5);
        assert_eq!(tree.order, [5, 3, 1, 0, 2]);
        assert_eq!(tree.parent(0), Some(1));
        assert_eq!(tree.label(0), Some(20));
        assert_eq!(tree.parent(5), None);
        assert_eq!(tree.label(5), None);
        assert_eq!(tree.parent(4), None);
        assert_eq!(tree.label(4), None);
        assert_eq!(tree.fields(5, 10), [1]);
        assert_eq!(tree.fields(1, 20), [0]);
    }

    #[test]
    fn dropping_insides_keeps_the_rest_of_the_tree_connected() {
        let edge = |node, label| Edge { node, label };
        let node = |start, end, children| Node { matcher: TEXT, start, end, children };
        let tree = Tree::from_native(vec![
            node(0, 1, Vec::new()),
            node(3, 4, Vec::new()),
            node(2, 5, vec![edge(1, 20)]),
            node(6, 7, Vec::new()),
            Node { matcher: ROOT, start: 0, end: 8, children: vec![edge(0, 10), edge(2, 11), edge(3, 12)] },
        ], 4);
        let without = tree.without_insides(&[2]);
        assert_eq!(without.nodes.len(), 4);
        let (body, after) = (without.fields(without.root, 11)[0], without.fields(without.root, 12)[0]);
        assert!(without.children(body).is_empty());
        assert_eq!((without.nodes[body as usize].start, without.nodes[body as usize].end), (2, 5));
        assert_eq!(without.parent(after), Some(without.root));
        assert_eq!(without.order.len(), 4);
        assert_eq!((without.nodes[after as usize].start, without.label(after)), (6, Some(12)));
    }

    #[test]
    fn field_indices_match_sibling_scans_with_shared_and_unlabelled_nodes() {
        let edge = |node, label| Edge { node, label };
        let node = |start, end, children| Node { matcher: TEXT, start, end, children };
        let tree = Tree::from_native(vec![
            node(2, 3, vec![]),
            node(0, 4, vec![edge(0, 2), edge(3, 2), edge(0, 3)]),
            node(5, 8, vec![edge(0, 7), edge(4, 7), edge(5, NO_LABEL), edge(5, 9)]),
            node(0, 1, vec![]),
            node(6, 7, vec![]),
            node(7, 8, vec![]),
            node(10, 11, vec![]),
            Node { matcher: ROOT, start: 0, end: 12, children: vec![edge(2, 11), edge(1, 10)] },
        ], 7);
        for id in 0..tree.nodes.len() as u32 {
            let expected = tree.parent(id).map(|parent| tree.children(parent).iter()
                .take_while(|edge| edge.node != id).filter(|edge| Some(edge.label) == tree.label(id)).count());
            assert_eq!(tree.field_index(id), expected, "shared node {id}");
            let siblings: Vec<_> = tree.parent(id).into_iter().flat_map(|parent| tree.children(parent).iter())
                .filter(|edge| Some(edge.label) == tree.label(id)).map(|edge| edge.node).collect();
            let at = siblings.iter().position(|&node| node == id);
            assert_eq!(tree.field_sibling(id, false), at.and_then(|at| at.checked_sub(1)).map(|at| siblings[at]));
            assert_eq!(tree.field_sibling(id, true), at.and_then(|at| siblings.get(at + 1).copied()));
        }
        for count in 0..64 {
            let mut nodes: Vec<_> = (0..count).map(|i| node(i, i + 1, vec![])).collect();
            nodes.push(Node { matcher: ROOT, start: 0, end: count, children: (0..count).rev()
                .map(|i| edge(i, if i % 3 == 0 { NO_LABEL } else { (i % 3) as u16 })).collect() });
            let tree = Tree::from_native(nodes, count);
            for id in 0..=count {
                let expected = tree.parent(id).map(|parent| tree.children(parent).iter()
                    .take_while(|edge| edge.node != id).filter(|edge| Some(edge.label) == tree.label(id)).count());
                assert_eq!(tree.field_index(id), expected, "width {count}, node {id}");
            }
        }
    }

    #[test]
    fn reading_each_field_index_does_not_rescan_wide_sibling_prefixes() {
        let count = 4096;
        let mut nodes: Vec<_> = (0..count).map(|i| Node { matcher: TEXT, start: i, end: i + 1, children: vec![] }).collect();
        nodes.push(Node { matcher: ROOT, start: 0, end: count, children: (0..count).map(|i| Edge { node: i, label: 1 }).collect() });
        let tree = Tree::from_native(nodes, count);
        let mut inspected = 0;
        for id in 0..count {
            assert_eq!(tree.field_index_with(id, || inspected += 1), Some(id as usize));
        }
        assert!(inspected <= count as usize * 2, "reading {count} siblings inspected {inspected} edges");
    }
}
