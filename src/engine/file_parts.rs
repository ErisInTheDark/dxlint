//! The engine's side of [`crate::parts`]: describing a unit's version from
//! its tree and names, and judging part reads against a file as it reads now.

use std::sync::{Arc, Mutex};

use crate::fx_hash::FxHashMap;
use crate::names::Resolved;
use crate::parts::{name_hash, Diff, FileParts, Member, Name, Part, PartReads};

use super::reads::{self, DepPath};
use super::units::Unit;
use super::Linter;

/// Versions of files as they read now, and how older versions differ from them.
#[derive(Default)]
pub(super) struct Judged {
    now: Mutex<FxHashMap<DepPath, (u64, Arc<std::sync::OnceLock<Option<Arc<FileParts>>>>)>>,
    diffs: Mutex<FxHashMap<(DepPath, u64, u64), Arc<Diff>>>,
    /// Each file's text hash, as of an invalidation revision: files change
    /// only through invalidations, and many part reads name one file.
    hashes: Mutex<FxHashMap<DepPath, (u64, u64)>>,
}

/// Diffs kept at most: each is small, but a long session judges many.
const DIFFS_KEPT: usize = 4096;

impl Linter {
    /// Whether part `read` of `parts` (an earlier version of `path`) reads
    /// the same in the file as it reads now.
    pub(super) fn part_holds(&self, path: &DepPath, parts: &Arc<FileParts>, read: &PartReads, strict: bool) -> bool {
        let hash = self.text_hash(path);
        if hash == parts.hash { return true }
        let Some(now) = self.parts_now(path, hash) else { return false };
        let key = (path.clone(), parts.hash, now.hash);
        let found = self.parts.diffs.lock().expect("part diffs").get(&key).cloned();
        let diff = found.unwrap_or_else(|| {
            let diff = Arc::new(parts.diff(&now));
            let mut diffs = self.parts.diffs.lock().expect("part diffs");
            if diffs.len() >= DIFFS_KEPT { diffs.clear() }
            diffs.insert(key, diff.clone());
            diff
        });
        parts.holds_all(&diff, read, strict)
    }

    /// `path`'s text hash now.
    fn text_hash(&self, path: &DepPath) -> u64 {
        let revision = self.invalidation.load(std::sync::atomic::Ordering::Acquire);
        if let Some(&(at, hash)) = self.parts.hashes.lock().expect("part hashes").get(path) {
            if at == revision { return hash }
        }
        let (_, hash) = reads::read_unrecorded(path);
        self.parts.hashes.lock().expect("part hashes").insert(path.clone(), (revision, hash));
        hash
    }

    /// `path`'s parts as its text (hashing `hash`) reads now; `None` when
    /// it does not parse. Concurrent asks for the same `(path, hash)` share one
    /// description instead of parsing in parallel.
    pub(super) fn parts_now(&self, path: &DepPath, hash: u64) -> Option<Arc<FileParts>> {
        let slot = {
            let mut map = self.parts.now.lock().expect("parts now");
            if let Some((stored_hash, slot)) = map.get(path) {
                if *stored_hash == hash {
                    slot.clone()
                } else {
                    let slot = Arc::new(std::sync::OnceLock::new());
                    map.insert(path.clone(), (hash, slot.clone()));
                    slot
                }
            } else {
                let slot = Arc::new(std::sync::OnceLock::new());
                map.insert(path.clone(), (hash, slot.clone()));
                slot
            }
        };
        slot.get_or_init(|| self.alone_unit(path, |world, unit| Arc::new(super::world::describe_alone(world, unit)))).clone()
    }

    /// The opaque body of `unit` holding byte `at`, if any.
    pub(super) fn body_index(&self, unit: &Unit, at: u32) -> Option<u32> {
        self.bodies(unit)?.body_at(at).map(|index| index as u32)
    }

    /// `unit`'s parts, given its resolved names (`None`: unknown, so every
    /// read of it is of the whole file), what its top-level scope
    /// publishes, by name (`None`: a computed publication), and what its
    /// module scopes declare, hashed ([`FileParts::modules`]).
    pub(super) fn describe(&self, unit: &Unit, names: Option<&Resolved>, published: &[(Option<String>, u32)], modules: Option<u64>) -> FileParts {
        let tree = &unit.parsed.tree;
        let source = &*unit.text;
        let text = source.as_bytes();
        let slice = |start: u32, end: u32| &text[(start as usize).min(text.len())..(end as usize).min(text.len())];
        let coarse = self.bodies(unit);
        let body_spans: Vec<(u32, u32)> = coarse.as_ref().map(|bodies| bodies.spans().collect()).unwrap_or_default();
        let body_at = |at: u32| {
            let after = body_spans.partition_point(|&(start, _)| start <= at);
            (after > 0 && at < body_spans[after - 1].1).then(|| after - 1)
        };
        // Statements: the top level's children (below wrappers holding the
        // whole file), each with the text before it. Layers grafted beside
        // them (comments, line endings) are no statements.
        let mut layer_root_ids: Vec<u32> = tree.layer_roots.iter().map(|&(root, _)| root).collect();
        layer_root_ids.sort_unstable();
        let syntax = |node: u32| layer_root_ids.is_empty() || layer_root_ids.binary_search(&node).is_err();
        // A child holding every other child (a program node beside an end
        // token) wraps the statements.
        let mut top = tree.root;
        loop {
            let children: Vec<u32> = tree.children(top).iter().map(|edge| edge.node).filter(|&node| syntax(node)).collect();
            let holds_all = |child: u32| {
                let (start, end) = (tree.node(child).start, tree.node(child).end);
                children.iter().map(|&other| tree.node(other))
                    .all(|other| other.start == other.end || other.start >= start && other.end <= end)
            };
            match children.iter().copied().find(|&child| holds_all(child) && !tree.children(child).is_empty()) {
                Some(wrapper) => top = wrapper,
                None => break,
            }
        }
        let tokens = self.unit_tokens(unit);
        let mut statements: Vec<Part> = Vec::new();
        let mut stmt_leading: Vec<u32> = Vec::new();
        let mut previous = 0u32;
        for node in tree.children(top).iter().map(|edge| edge.node).filter(|&node| syntax(node)) {
            let node = tree.node(node);
            if node.end <= previous { continue }
            let start = if tokens.is_some() { node.start } else { previous };
            statements.push(Part { start, end: node.end, ..Part::default() });
            stmt_leading.push(previous);
            previous = node.end;
        }
        let ends: Vec<u32> = statements.iter().map(|part| part.end).collect();
        let statement_at = |at: u32| {
            let index = ends.partition_point(|&end| end <= at);
            (index < ends.len()).then_some(index)
        };
        let raw_hash_span = |start: u32, end: u32| {
            use std::hash::{BuildHasher, Hasher};
            let mut hasher = crate::fx_hash::FxBuild::default().build_hasher();
            let mut at = start;
            for &(body_start, body_end) in body_spans.iter().filter(|&&(s, e)| s >= start && e <= end) {
                hasher.write(slice(at, body_start));
                hasher.write_u8(0xFF);
                at = body_end;
            }
            hasher.write(slice(at, end));
            hasher.finish()
        };
        let mut syntax_nodes: Vec<(u32, u32, u32, u32, u16)> = Vec::new();
        if tokens.is_some() {
            let mut layer_mask = vec![false; tree.nodes.len()];
            for &(root, _) in &tree.layer_roots {
                let mut stack = vec![root];
                while let Some(id) = stack.pop() {
                    if let Some(slot) = layer_mask.get_mut(id as usize) {
                        if !*slot {
                            *slot = true;
                            for edge in tree.children(id) { stack.push(edge.node) }
                        }
                    }
                }
            }
            syntax_nodes.reserve(tree.nodes.len());
            for (id, n) in tree.nodes.iter().enumerate() {
                if layer_mask[id] { continue }
                if body_at(n.start).is_some_and(|b| n.end <= body_spans[b].1 && (n.start > body_spans[b].0 || n.end < body_spans[b].1)) { continue }
                let label = tree.label(id as u32).unwrap_or(u16::MAX);
                syntax_nodes.push((n.start, n.end, id as u32, n.matcher, label));
            }
            let cmp = |a: &(u32, u32, u32, u32, u16), b: &(u32, u32, u32, u32, u16)| {
                a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2))
            };
            if !syntax_nodes.is_sorted_by(|a, b| cmp(a, b).is_le()) {
                syntax_nodes.sort_unstable_by(cmp);
            }
        }
        let hash_tokens_and_ast = |start: u32, end: u32, skips: &[(u32, u32, bool)]| -> u64 {
            let Some(tokens) = tokens.as_deref() else {
                use std::hash::{BuildHasher, Hasher};
                let mut hasher = crate::fx_hash::FxBuild::default().build_hasher();
                let mut at = start;
                for &(s, e, body) in skips {
                    if s < at { continue }
                    hasher.write(slice(at, s));
                    if body { hasher.write_u8(0xFF) }
                    at = e;
                }
                hasher.write(slice(at, end));
                return hasher.finish();
            };
            use std::hash::{BuildHasher, Hasher};
            let mut hasher = crate::fx_hash::FxBuild::default().build_hasher();
            let mut skip_idx = 0usize;
            for &(ts, te) in tokens.within(start, end) {
                while skip_idx < skips.len() && skips[skip_idx].1 <= ts {
                    if skips[skip_idx].2 { hasher.write_u8(0xFF); }
                    skip_idx += 1;
                }
                if skip_idx < skips.len() && ts >= skips[skip_idx].0 && te <= skips[skip_idx].1 { continue }
                hasher.write_u8(0xFE);
                hasher.write(slice(ts, te));
            }
            while skip_idx < skips.len() {
                if skips[skip_idx].2 { hasher.write_u8(0xFF); }
                skip_idx += 1;
            }
            hasher.write_u8(0xFC);
            let mut node_idx = syntax_nodes.partition_point(|n| n.0 < start);
            let mut skip_idx = 0usize;
            while node_idx < syntax_nodes.len() && syntax_nodes[node_idx].0 < end {
                let (ns, ne, _, matcher, label) = syntax_nodes[node_idx];
                node_idx += 1;
                if ne > end { continue }
                while skip_idx < skips.len() && skips[skip_idx].1 <= ns { skip_idx += 1; }
                if skip_idx < skips.len() && ns >= skips[skip_idx].0 && ne <= skips[skip_idx].1 { continue }
                hasher.write_u8(0xFD);
                hasher.write_u32(matcher);
                hasher.write_u16(label);
            }
            hasher.finish()
        };
        let hash_span = |start: u32, end: u32| {
            let skips: Vec<(u32, u32, bool)> = body_spans.iter().filter(|&&(s, e)| s >= start && e <= end).map(|&(s, e)| (s, e, true)).collect();
            hash_tokens_and_ast(start, end, &skips)
        };
        let outside = raw_hash_span(0, text.len() as u32);
        for (i, part) in statements.iter_mut().enumerate() {
            part.hash = hash_span(part.start, part.end);
            part.raw_hash = raw_hash_span(stmt_leading[i], part.end);
            part.shell = part.hash;
        }
        // The statement's tokens/structure outside its members (and trailing
        // punctuation separators between them), bodies blanked as in `hash_span`:
        // equal to its hash without members.
        let shell_hash = |part: &Part, sep_ends: &[u32]| {
            let inside_member = |start: u32, end: u32| part.members.iter().any(|member| start >= member.start && end <= member.end);
            let mut skips: Vec<(u32, u32, bool)> = part.members.iter().zip(sep_ends).map(|(member, &sep_end)| (member.start, sep_end, false)).collect();
            skips.extend(body_spans.iter().filter(|&&(start, end)| start >= part.start && end <= part.end && !inside_member(start, end)).map(|&(start, end)| (start, end, true)));
            skips.sort_unstable();
            hash_tokens_and_ast(part.start, part.end, &skips)
        };
        let mut bodies: Vec<Part> = body_spans.iter().map(|&(start, end)| Part { start, end, hash: reads::hash_bytes(slice(start, end)), ..Part::default() }).collect();
        // What the file publishes is known from its tree alone.
        let mut published_by: Vec<Vec<Name>> = vec![Vec::new(); statements.len()];
        for (name, node) in published {
            let Some(statement) = statement_at(tree.node(*node).start) else { continue };
            match name {
                Some(name) => published_by[statement].push(name_hash(name)),
                None => statements[statement].computed = true,
            }
        }
        for (part, mut names) in statements.iter_mut().zip(published_by.iter().cloned()) {
            names.sort_unstable();
            names.dedup();
            part.declares = names.into_boxed_slice();
        }
        let mut declared_names = FxHashMap::default();
        let precise = names.is_some_and(|names| names.complete && names.failures.is_empty());
        let failed = names.is_some() && !precise;
        if names.is_none() {
            // Unresolved: every word may be a name declared or mentioned.
            let words = |start: u32, end: u32, skip: &[(u32, u32)]| -> Box<[Name]> {
                let mut found: Vec<Name> = Vec::new();
                let mut at = start;
                let mut spans = Vec::new();
                for &(s, e) in skip.iter().filter(|&&(s, e)| s >= start && e <= end) { spans.push((at, s)); at = e }
                spans.push((at, end));
                for (from, to) in spans {
                    let span = std::str::from_utf8(slice(from, to)).unwrap_or_default();
                    found.extend(span.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).filter(|w| !w.is_empty()).map(name_hash));
                }
                found.sort_unstable();
                found.dedup();
                found.into_boxed_slice()
            };
            for part in &mut statements {
                part.mentions = words(part.start, part.end, &body_spans);
                let mut declares: Vec<Name> = part.declares.iter().chain(part.mentions.iter()).copied().collect();
                declares.sort_unstable();
                declares.dedup();
                part.declares = declares.into_boxed_slice();
            }
            for part in &mut bodies { part.mentions = words(part.start, part.end, &[]) }
        }
        if let (Some(names), true) = (names, precise) {
            let key = |node: u32| -> Name {
                match names.keys.get(&node) {
                    Some(Some(key)) => name_hash(key),
                    _ => {
                        let syntax = tree.node(node);
                        name_hash(std::str::from_utf8(slice(syntax.start, syntax.end)).unwrap_or_default())
                    }
                }
            };
            let module_scopes: Vec<u32> = names.scopes.iter().enumerate().filter(|(_, scope)| scope.node == tree.root).map(|(index, _)| index as u32).collect();
            let mut mentions: Vec<Vec<Name>> = vec![Vec::new(); statements.len()];
            let mut body_mentions: Vec<Vec<Name>> = vec![Vec::new(); bodies.len()];
            let mut declares: Vec<Vec<Name>> = published_by;
            let mut refers: Vec<Vec<u32>> = vec![Vec::new(); statements.len()];
            let mut body_refers: Vec<Vec<u32>> = vec![Vec::new(); bodies.len()];
            let mut outside_mentions: Vec<(u32, Name)> = Vec::new();
            let mut mention = |at: u32, name: Name| match body_at(at) {
                Some(body) => body_mentions[body].push(name),
                None => if let Some(statement) = statement_at(at) {
                    mentions[statement].push(name);
                    outside_mentions.push((at, name));
                },
            };
            // Only top-level names matter to other files: locals are reached
            // only through their statements.
            for (&node, &(scope, ..)) in names.declared.iter() {
                if !module_scopes.contains(&scope) { continue }
                let name = key(node);
                declared_names.insert(node, name);
                mention(tree.node(node).start, name);
                if let Some(statement) = statement_at(tree.node(node).start) { declares[statement].push(name) }
            }
            for (&used, &declaration) in names.declaration.iter() {
                let Some(&name) = declared_names.get(&declaration) else { continue };
                let at = tree.node(used).start;
                mention(at, name);
                let Some(target) = statement_at(tree.node(declaration).start) else { continue };
                match body_at(at) {
                    Some(body) => body_refers[body].push(target as u32),
                    None => if let Some(statement) = statement_at(at).filter(|&statement| statement != target) { refers[statement].push(target as u32) },
                }
            }
            let names_of = |mut list: Vec<Name>| { list.sort_unstable(); list.dedup(); list.into_boxed_slice() };
            let indices = |mut list: Vec<u32>| { list.sort_unstable(); list.dedup(); list.into_boxed_slice() };
            let mut members = members(tree, names, &self.names, &module_scopes, &statements, &body_spans, tokens.as_deref(), &slice, &key, &syntax);
            for (at, name) in outside_mentions {
                let Some(statement) = statement_at(at) else { continue };
                let list = &mut members[statement];
                let after = list.partition_point(|(member, ..)| member.start <= at);
                if after > 0 && at < list[after - 1].0.end { list[after - 1].3.push(name) }
            }
            for (index, part) in statements.iter_mut().enumerate() {
                part.mentions = names_of(std::mem::take(&mut mentions[index]));
                part.declares = names_of(std::mem::take(&mut declares[index]));
                part.refers = indices(std::mem::take(&mut refers[index]));
                let mut sep_ends = Vec::new();
                part.members = std::mem::take(&mut members[index]).into_iter().map(|(mut member, raw_start, sep_end, mentions)| {
                    member.hash = hash_span(member.start, member.end);
                    member.raw_hash = raw_hash_span(raw_start, member.end);
                    member.mentions = names_of(mentions);
                    sep_ends.push(sep_end);
                    member
                }).collect();
                part.shell = shell_hash(part, &sep_ends);
                if !part.members.is_empty() {
                    use std::hash::{BuildHasher, Hasher};
                    let mut hasher = crate::fx_hash::FxBuild::default().build_hasher();
                    hasher.write(slice(stmt_leading[index], part.start));
                    hasher.write_u64(part.shell);
                    part.raw_hash = hasher.finish();
                }
            }
            for (index, part) in bodies.iter_mut().enumerate() {
                part.mentions = names_of(std::mem::take(&mut body_mentions[index]));
                part.refers = indices(std::mem::take(&mut body_refers[index]));
            }
        }
        FileParts::new((unit.path.clone(), unit.hash), outside, statements, bodies, (precise, failed), declared_names, coarse, modules)
    }
}

/// Per statement, its members (start, end and declared names; hashes come
/// later) with room for their mentions: the declaring nodes of the scopes
/// the statement opens below the module scope, outermost only (a method's
/// parameters belong to the method), each with the text since its previous
/// sibling. A declaration holding its own scope's opener (a class naming
/// itself inside) is the statement's, not a member. A declaration inside a
/// statement of the scope (`export const x = 1` in a namespace) counts as that
/// whole statement, so the statement's other text stays out of the shell.
fn members<'a>(
    tree: &dx_tree::Tree,
    names: &Resolved,
    names_table: &crate::names::Names,
    module_scopes: &[u32],
    statements: &[Part],
    body_spans: &[(u32, u32)],
    tokens: Option<&crate::grammar::frontend::Tokens>,
    slice: &impl Fn(u32, u32) -> &'a [u8],
    key: impl Fn(u32) -> Name,
    syntax: impl Fn(u32) -> bool,
) -> Vec<Vec<(Member, u32, u32, Vec<Name>)>> {
    let mut by_node: FxHashMap<u32, Vec<Name>> = FxHashMap::default();
    let mut computed_nodes: crate::fx_hash::FxHashSet<u32> = Default::default();
    for (&node, &(scope, declaring, ..)) in names.declared.iter() {
        if module_scopes.contains(&scope) { continue }
        let Some(opener_node) = names.scopes.get(scope as usize).map(|info| info.node) else { continue };
        let opener = tree.node(opener_node);
        let span = tree.node(declaring);
        if span.start <= opener.start && opener.end <= span.end { continue }
        // Up to the opener's child: the statement of the scope holding it.
        let mut member = declaring;
        while let Some(parent) = tree.parent(member).filter(|&parent| parent != opener_node) {
            member = parent;
        }
        if tree.parent(member).is_none() { member = declaring }
        by_node.entry(member).or_default().push(key(node));
    }
    let inside_body = |start: u32, end: u32| {
        let after = body_spans.partition_point(|&(bs, _)| bs <= start);
        after > 0 && end <= body_spans[after - 1].1
    };
    // Also collect direct children of non-module scopes whose matcher can
    // declare keyed members into that scope (e.g. computed-key interface or
    // class members whose key wasn't statically resolved into `names.declared`).
    for (scope_idx, info) in names.scopes.iter().enumerate() {
        if module_scopes.contains(&(scope_idx as u32)) { continue }
        let opener_node = info.node;
        let opener = tree.node(opener_node);
        if inside_body(opener.start, opener.end) { continue }
        for edge in tree.children(opener_node) {
            let child = edge.node;
            if !syntax(child) || by_node.contains_key(&child) { continue }
            let span = tree.node(child);
            if span.start <= opener.start && opener.end <= span.end { continue }
            let can_declare = names_table.kinds.get(span.matcher as usize).is_some_and(|k|
                k.declares.iter().any(|d| d.key.is_some() && !d.enclosing && (d.nearest & info.classes) != 0)
            );
            if can_declare {
                computed_nodes.insert(child);
                by_node.entry(child).or_default();
            }
        }
    }
    let ends: Vec<u32> = statements.iter().map(|part| part.end).collect();
    // Precompute (before_end, next_start) for syntax children of each parent
    // holding members, turning O(M^2) per-member sibling scans into O(M).
    let mut sibling_info: FxHashMap<u32, FxHashMap<u32, (Option<u32>, Option<u32>)>> = FxHashMap::default();
    let mut found: Vec<Vec<(u32, u32, u32, Member)>> = vec![Vec::new(); statements.len()];
    for (node, mut declares) in by_node {
        let span = tree.node(node);
        let statement = ends.partition_point(|&end| end <= span.start);
        if statement >= statements.len() || span.end > statements[statement].end { continue }
        let (before, next_start, parent_end) = tree.parent(node).map_or((None, None, statements[statement].end), |parent| {
            let parent_span = tree.node(parent);
            let children = tree.children(parent);
            if children.len() <= 8 {
                let mut prev = Some(parent_span.start);
                let mut found_before = None;
                let mut found_next = None;
                let mut seen = false;
                for edge in children {
                    let child = edge.node;
                    if !syntax(child) { continue }
                    if seen {
                        found_next = Some(tree.node(child).start);
                        break;
                    }
                    if child == node {
                        found_before = prev;
                        seen = true;
                    } else {
                        prev = Some(tree.node(child).end);
                    }
                }
                (found_before.or(Some(parent_span.start)), found_next, parent_span.end)
            } else {
                let map = sibling_info.entry(parent).or_insert_with(|| {
                    let mut map: FxHashMap<u32, (Option<u32>, Option<u32>)> = FxHashMap::with_capacity_and_hasher(children.len(), Default::default());
                    let mut prev_node: Option<u32> = None;
                    let mut prev_end = Some(parent_span.start);
                    for edge in children {
                        let child = edge.node;
                        if !syntax(child) { continue }
                        let child_span = tree.node(child);
                        if let Some(p) = prev_node {
                            if let Some(slot) = map.get_mut(&p) {
                                slot.1 = Some(child_span.start);
                            }
                        }
                        map.insert(child, (prev_end, None));
                        prev_node = Some(child);
                        prev_end = Some(child_span.end);
                    }
                    map
                });
                let (before, next_start) = map.get(&node).copied().unwrap_or((Some(parent_span.start), None));
                (before, next_start, parent_span.end)
            }
        });
        let raw_start = before.filter(|&end| end >= statements[statement].start && end <= span.start).unwrap_or(span.start);
        let start = if tokens.is_some() { span.start } else { raw_start };
        let mut sep_end = span.end;
        if let Some(tokens) = tokens {
            let limit = next_start.unwrap_or(parent_end);
            let mut idx = tokens.after(span.end).unwrap_or(tokens.0.len());
            while idx < tokens.0.len() {
                let (ts, te) = tokens.0[idx];
                if te > limit || te >= parent_end { break }
                let tok = slice(ts, te);
                if tok.iter().any(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$') { break }
                sep_end = te;
                idx += 1;
            }
        }
        declares.sort_unstable();
        declares.dedup();
        let computed = computed_nodes.contains(&node);
        found[statement].push((span.start, raw_start, sep_end, Member { start, end: span.end, computed, declares: declares.into(), ..Member::default() }));
    }
    found.into_iter().map(|mut list| {
        list.sort_unstable_by_key(|(at, _, _, member)| (*at, std::cmp::Reverse(member.end)));
        let mut kept: Vec<(Member, u32, u32, Vec<Name>)> = Vec::new();
        for (at, mut raw_start, sep_end, mut member) in list {
            if let Some((last, ..)) = kept.last() {
                // Inside the previous one: a nested scope's, read through it.
                if at < last.end { continue }
                raw_start = raw_start.max(last.end);
                if tokens.is_none() { member.start = member.start.max(last.end); }
            }
            kept.push((member, raw_start, sep_end, Vec::new()));
        }
        kept
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parts::Read;

    /// A new named export publishes its name only: a default import's
    /// readers keep what they read.
    #[test]
    fn a_new_named_export_leaves_the_default_export_alone() {
        let root = std::env::temp_dir().join("dxlint-parts-default");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("tmp dir");
        let linter = crate::engine::tests::linter_at(&root, "import .ts\nlang js \"*.ts\"\n");
        let path = root.join("a.ts");
        let parts = |text: &str| {
            std::fs::write(&path, text).expect("write");
            linter.invalidate(std::slice::from_ref(&path));
            linter.parts_now(&reads::dep_path(&path), reads::read_unrecorded(&path).1).expect("parses")
        };
        let before = parts("class A {}\nexport default A;\n");
        let after = parts("class A {}\nexport default A;\nexport const x = 1;\n");
        let diff = before.diff(&after);
        assert!(before.holds_all(&diff, &PartReads::new([Read::Name(name_hash("default"))]), false), "{}", diff.summary());
        assert!(!before.holds_all(&diff, &PartReads::new([Read::Name(name_hash("x"))]), false), "a lookup of the new export finds it now");
    }

    /// A namespace that only gained a member is the same statement around
    /// other members: its readers keep what they read of the rest.
    #[test]
    fn a_member_added_to_a_namespace_reshapes_it() {
        let root = std::env::temp_dir().join("dxlint-parts-namespace");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("tmp dir");
        let linter = crate::engine::tests::linter_at(&root, "import .ts\nlang js \"*.ts\"\n");
        let path = root.join("a.ts");
        let parts = |text: &str| {
            std::fs::write(&path, text).expect("write");
            linter.invalidate(std::slice::from_ref(&path));
            linter.parts_now(&reads::dep_path(&path), reads::read_unrecorded(&path).1).expect("parses")
        };
        let before = parts("export namespace N {\n\texport function f(a: number): number { return a; }\n}\nexport const g = N.f(1);\n");
        // A reader of `g` reads statement 1 and, through it, `N`'s shell and `f`.
        let reads = PartReads::new([Read::Statement(1), Read::Shell(0), Read::Member(0, 0)]);
        for member in ["const z = 1;", "export const z = 1;"] {
            let after = parts(&format!("export namespace N {{\n\texport function f(a: number): number {{ return a; }}\n\n\t{member}\n}}\nexport const g = N.f(1);\n"));
            let diff = before.diff(&after);
            assert!(before.holds_all(&diff, &reads, false), "{member}: {}", diff.summary());
        }
    }
}
