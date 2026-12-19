use super::{Match, Value};
use dx_core::fx_hash::FxHashMap;
use crate::question::{Known, Leaf, NodeValue, Target};
use crate::values::{Key, Values};

/// How many times one relation (by declarations, whatever their
/// instantiations) may nest inside itself.
const DEEPLY_NESTED: usize = 5;

/// `DXLINT_TRACE_RELATE=<steps>` (work builds): every relation of two values
/// (acceptance or call inference) that spent at least `<steps>` budget steps
/// prints its mode, steps, answer and both values, innermost first: which
/// comparisons a costly selection paid for.
#[cfg(feature = "work")]
fn trace_relate() -> Option<u64> {
    static MIN: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *MIN.get_or_init(|| std::env::var("DXLINT_TRACE_RELATE").ok().and_then(|steps| steps.parse().ok()))
}

/// `relate` under [`trace_relate`].
fn traced(mode: &str, expected: &NodeValue, actual: &NodeValue, values: &Values<'_>, relate: impl FnOnce() -> Known<bool>) -> Known<bool> {
    #[cfg(feature = "work")]
    if let Some(min) = trace_relate() {
        let before = values.question.budget.steps_taken();
        let answer = relate();
        let spent = values.question.budget.steps_taken().saturating_sub(before);
        if spent >= min {
            eprintln!("RELATE {mode} {spent} steps -> {answer:?}\n  expected {}\n  actual   {}", values.census_label(expected), values.census_label(actual));
        }
        return answer;
    }
    let _ = (mode, expected, actual, values);
    relate()
}

/// Where slot `node` can be named, as (file, start, end): the nearest
/// declaration above it that declares generics (a function, a method, an
/// alias), else its top-level statement.
fn slot_scope(node: super::NodeRef, values: &Values<'_>) -> Option<(u32, u32, u32)> {
    let tree = values.semantic.tree(node.file)?;
    let declares_generics = |at: u32| {
        let Some(kind) = tree.nodes.get(at as usize).and_then(|data| values.semantic.tables.kinds.get(data.matcher as usize)) else { return false };
        kind.generics.iter().any(|(path, _)| match path.as_slice() {
            [label] => tree.children(at).iter().any(|edge| edge.label == *label),
            _ => false,
        })
    };
    let mut at = node.node;
    while let Some(parent) = tree.parent(at) {
        if declares_generics(parent) || tree.parent(parent).is_none() {
            if declares_generics(parent) { at = parent }
            break;
        }
        at = parent;
    }
    let data = tree.nodes.get(at as usize)?;
    Some((node.file, data.start, data.end))
}

pub(super) fn accepts(expected: &NodeValue, actual: &NodeValue, values: &Values<'_>) -> Known<bool> {
    let Known::Yes(mut run) = Run::new(values, &[], &[]) else { return Known::Unknown };
    traced("accept", expected, actual, values, || run.compare(expected, actual))
}

#[derive(Clone, Default)]
struct Candidate {
    locked: Option<NodeValue>,
    covariant: Vec<NodeValue>,
    contravariant: Vec<NodeValue>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode { Accept, Infer }

pub(super) struct Run<'a, 'world> {
    pub(super) values: &'a Values<'world>,
    positions: FxHashMap<super::NodeRef, usize>,
    candidates: Vec<Candidate>,
    pending: Vec<(NodeValue, NodeValue)>,
    expanding: Vec<Leaf>,
    validating: bool,
    /// Relating a callback argument in call inference ([`Self::deferring`]).
    callback: bool,
    /// Where each slot can be named ([`slot_scope`], [`Self::reaches_slots`]).
    scopes: Vec<(u32, u32, u32)>,
    reach: FxHashMap<Leaf, bool>,
}

impl<'a, 'world> Run<'a, 'world> {
    pub(super) fn new(values: &'a Values<'world>, slots: &[Leaf], supplied: &[Option<NodeValue>]) -> Known<Self> {
        let mut positions = FxHashMap::default();
        for (position, slot) in slots.iter().enumerate() {
            if !values.question.budget.step() { return Known::Unknown }
            let Target::Node(node) = slot.target else { return Known::Unknown };
            if positions.insert(node, position).is_some() { return Known::Unknown }
        }
        let candidates = slots.iter().enumerate().map(|(position, _)| Candidate {
            locked: supplied.get(position).cloned().flatten(), ..Candidate::default()
        }).collect();
        let scopes = positions.keys().map(|&node| slot_scope(node, values).unwrap_or((node.file, 0, u32::MAX))).collect();
        Known::Yes(Self {
            values, positions, candidates, pending: Vec::new(), expanding: Vec::new(), validating: false, callback: false,
            scopes, reach: FxHashMap::default(),
        })
    }

    /// Whether `value` may hold one of the slots: a slot itself, a node
    /// where they can be named, or a value read through a frame binding
    /// either. Unclassified values may. A pair that can't infers nothing,
    /// so it relates as plain acceptance (TypeScript's
    /// `couldContainTypeVariables`) instead of being expanded for captures.
    fn reaches_slots(&mut self, value: &NodeValue) -> bool {
        let NodeValue::Alternatives(rows) = value else { return true };
        rows.iter().flatten().any(|&leaf| self.leaf_reaches(leaf))
    }

    fn leaf_reaches(&mut self, leaf: Leaf) -> bool {
        if let Some(&known) = self.reach.get(&leaf) { return known }
        // In progress (a frame binding a value read through itself): may.
        self.reach.insert(leaf, true);
        let values = self.values;
        let answer = match leaf.target {
            Target::Node(node) => self.positions.contains_key(&node) || self.names_slots(node) || self.frame_reaches(leaf.frame),
            // A scope (a type literal's members) can name the slots as its node can.
            Target::Scope(scope) => match values.semantic.world.names(scope.file).and_then(|names| names.scopes.get(scope.scope as usize)) {
                Some(info) => self.names_slots(super::NodeRef { file: scope.file, node: info.node }) || self.frame_reaches(leaf.frame),
                None => true,
            },
            Target::Traits(_) | Target::Key(_) | Target::Globals(_) => self.frame_reaches(leaf.frame),
            Target::Product(_) | Target::Modified(_) => true,
        };
        self.reach.insert(leaf, answer);
        answer
    }

    fn names_slots(&self, node: super::NodeRef) -> bool {
        let Some(tree) = self.values.semantic.tree(node.file) else { return true };
        let Some(data) = tree.nodes.get(node.node as usize) else { return true };
        self.scopes.iter().any(|&(file, start, end)| file == node.file && start <= data.start && data.end <= end)
    }

    fn frame_reaches(&mut self, start: crate::question::FrameId) -> bool {
        const MAX_FRAMES: usize = 32;
        let mut pending = vec![start];
        let mut seen = Vec::new();
        while let Some(id) = pending.pop() {
            if id == crate::question::FrameId::ROOT || seen.contains(&id) { continue }
            if seen.len() >= MAX_FRAMES { return true }
            seen.push(id);
            let Some(frame) = self.values.question.get(id) else { return true };
            if let Some(args) = frame.args {
                let Some((_, args)) = self.values.question.arguments(args) else { return true };
                for value in args.iter().flatten() {
                    if self.reaches_slots(value) { return true }
                }
            }
            if let Some(through) = frame.through {
                match through.target {
                    Target::Node(node) if !self.positions.contains_key(&node) && !self.names_slots(node) => pending.push(through.frame),
                    _ => return true,
                }
            }
            pending.push(frame.parent);
        }
        false
    }

    /// Whether the call inference argument being related is a callback the
    /// call may type: its unknown parameters are skipped and its unknown
    /// parts leave the relation undecided, for the second pass.
    pub(super) fn deferring(&mut self, callback: bool) {
        self.callback = callback;
    }

    pub(super) fn inferring_callback(&self) -> bool {
        self.callback && self.capturing()
    }

    /// Whether `value` is one of this run's formals, alone.
    pub(super) fn is_slot(&self, value: &NodeValue) -> bool {
        matches!(value, NodeValue::Alternatives(rows) if matches!(rows.as_slice(), [row] if matches!(row.as_slice(), [leaf] if self.slot(*leaf).is_some())))
    }

    pub(super) fn slot(&self, leaf: Leaf) -> Option<usize> {
        match leaf.target { Target::Node(node) => self.positions.get(&node).copied(), _ => None }
    }

    pub(super) fn capturing(&self) -> bool {
        self.mode() == Mode::Infer && !self.validating
    }

    pub(super) fn mode(&self) -> Mode {
        if self.positions.is_empty() { Mode::Accept } else { Mode::Infer }
    }

    pub(super) fn recipe(&mut self, at: Leaf, recipe: &Value) -> NodeValue {
        if self.positions.is_empty() { return self.values.evaluate(at, recipe) }
        if !self.values.question.budget.step() { return NodeValue::Unknown }
        match recipe {
            // The node itself inside its own recipe (`unwraps self & ...`):
            // its leaf, as evaluation gives it, not a cycle.
            Value::Current => match self.values.semantic.leaf(at) {
                Known::Yes(leaf) if self.expanding.last() == Some(&leaf) => NodeValue::leaf(leaf),
                _ => self.raw_leaf(at),
            },
            Value::Captured(value) => (**value).clone(),
            Value::Product(recipe) => {
                let values = self.values;
                values.produce_product(at, recipe, |site| match &recipe.value {
                    Some(value) => self.recipe(site, value),
                    None => self.raw_leaf(site),
                })
            }
            // A value question (`it.inferred ?? fallback`) has no syntax
            // sites: its answer is a finished value, else the fallback's.
            Value::Either(left, right) if matches!(&**left, Value::Path(path) if path.last().is_some_and(|&step| crate::query_step(step))) => {
                match self.values.evaluate_optional(at, left) {
                    Known::Yes(Some(value)) => value,
                    Known::Yes(None) => self.recipe(at, right),
                    Known::Unknown => NodeValue::Unknown,
                }
            }
            // Likewise a value question alone (`body.widened`): no sites.
            Value::Path(path) if path.last().is_some_and(|&step| crate::query_step(step)) => {
                self.values.evaluate(at, recipe)
            }
            Value::Path(_) | Value::Either(..) | Value::Scope { .. } | Value::From(..) => {
                // A recipe with no syntax sites (`returned default void`):
                // its finished value.
                let Known::Yes(sites) = self.values.sites(at, recipe) else { return self.values.evaluate(at, recipe) };
                if sites.is_empty() { return NodeValue::Unknown }
                let parts: Vec<_> = sites.into_iter().map(|site| self.raw_leaf(site)).collect();
                self.values.combine(parts, false)
            }
            Value::Union(parts) | Value::Intersection(parts) => {
                let inputs: Vec<_> = parts.iter().map(|part| self.recipe(at, part)).collect();
                self.values.combine(inputs, matches!(recipe, Value::Intersection(_)))
            }
            Value::Modified { source, required, readonly, flags } => {
                let source = self.recipe(at, source);
                self.values.modify(source, *required, *readonly, flags)
            }
            Value::Spread { intersection, path, value } => {
                let Known::Yes(sites) = self.values.follow(at, path) else { return NodeValue::Unknown };
                let inputs: Vec<_> = sites.into_iter().map(|site| match value {
                    Some(value) => self.recipe(site, value),
                    None => self.raw_leaf(site),
                }).collect();
                self.values.combine(inputs, *intersection)
            }
            _ => self.values.evaluate(at, recipe),
        }
    }

    fn raw_leaf(&mut self, leaf: Leaf) -> NodeValue {
        if self.positions.is_empty() { return self.values.values(leaf) }
        let Known::Yes(leaf) = self.values.semantic.leaf(leaf) else { return NodeValue::Unknown };
        if self.slot(leaf).is_some() { return NodeValue::leaf(leaf) }
        if self.expanding.contains(&leaf) { return NodeValue::Unknown }
        let Some(_nest) = self.values.question.budget.nest() else { return NodeValue::Unknown };
        self.expanding.push(leaf);
        let answer = match self.values.unwrap_recipe(leaf) {
            Known::Yes(None | Some(Value::Current)) => NodeValue::leaf(leaf),
            Known::Yes(Some(recipe)) => self.recipe(leaf, recipe),
            Known::Unknown => NodeValue::Unknown,
        };
        self.expanding.pop();
        answer
    }

    fn expand(&mut self, value: &NodeValue) -> NodeValue {
        if self.positions.is_empty() { return self.values.expand(value) }
        let NodeValue::Alternatives(rows) = value else { return NodeValue::Unknown };
        let mut alternatives = Vec::new();
        for row in rows {
            let parts: Vec<_> = row.iter().map(|&leaf| self.raw_leaf(leaf)).collect();
            alternatives.push(self.values.combine(parts, true));
        }
        self.values.combine(alternatives, false)
    }

    /// [`Run::relate`] for an inference input that may itself wait on this
    /// inference (an untyped callback reads its parameters from it): an
    /// undecidable relation leaves the captures as they were.
    pub(super) fn relate_or_skip(&mut self, expected: &NodeValue, actual: &NodeValue) -> Known<bool> {
        let saved = self.candidates.clone();
        let read = self.values.world.unknown_read();
        let answer = self.relate(expected, actual);
        if answer == Known::Unknown {
            self.candidates = saved;
            if let Some(read) = read { self.values.world.forget_unknown_reads(read) }
        }
        answer
    }

    pub(super) fn relate(&mut self, expected: &NodeValue, actual: &NodeValue) -> Known<bool> {
        if self.positions.is_empty() { return self.values.calls().accepts(expected, actual) }
        if !self.reaches_slots(expected) && !self.reaches_slots(actual) { return self.values.calls().accepts(expected, actual) }
        let Some(_nest) = self.values.question.budget.nest() else { return Known::Unknown };
        let pair = (expected.clone(), actual.clone());
        if self.pending.contains(&pair) { return Known::Unknown }
        // The same declarations related inside themselves again and again,
        // each time through fresh instances (`Promise<Promise<...>>`), only
        // regress: stop undecided, as TypeScript's deeply nested check,
        // instead of nesting until the question runs out of depth.
        let declarations = |value: &NodeValue| match value {
            NodeValue::Alternatives(rows) => Some(rows.iter().map(|row| row.iter().map(|leaf| leaf.target).collect::<Vec<_>>()).collect::<Vec<_>>()),
            NodeValue::Unknown => None,
        };
        let (expected_declarations, actual_declarations) = (declarations(expected), declarations(actual));
        if self.pending.iter().filter(|(e, a)| declarations(e) == expected_declarations && declarations(a) == actual_declarations)
            .nth(DEEPLY_NESTED - 1).is_some() {
            return Known::Unknown;
        }
        self.pending.push(pair);
        let values = self.values;
        let result = traced(if self.validating { "validate" } else { "infer" }, expected, actual, values, || self.compare(expected, actual));
        self.pending.pop();
        result
    }

    fn compare(&mut self, expected: &NodeValue, actual: &NodeValue) -> Known<bool> {
        if self.positions.is_empty() && matches!(actual, NodeValue::Alternatives(rows) if rows.is_empty()) {
            return Known::Yes(true);
        }
        let expected = self.expand(expected);
        if matches!(&expected, NodeValue::Alternatives(rows)
            if rows.iter().any(|row| universal_target(row, self.values) == Known::Yes(true))) {
            return Known::Yes(true);
        }
        let actual = self.expand(actual);
        if let NodeValue::Alternatives(rows) = &expected {
            if rows.len() == 1 && rows[0].len() == 1 {
                if let Some(slot) = self.slot(rows[0][0]) {
                    return self.capture(slot, &actual, true);
                }
            }
        }
        if let NodeValue::Alternatives(rows) = &actual {
            if rows.len() == 1 && rows[0].len() == 1 {
                if let Some(slot) = self.slot(rows[0][0]) {
                    return self.capture(slot, &expected, false);
                }
            }
        }
        self.alternatives(&expected, &actual)
    }

    fn capture(&mut self, slot: usize, value: &NodeValue, covariant: bool) -> Known<bool> {
        if let Some(locked) = self.candidates[slot].locked.clone() {
            if !self.validating { return Known::Yes(true) }
            return if covariant { self.relate(&locked, value) } else { self.relate(value, &locked) };
        }
        if self.validating { return Known::Unknown }
        // A callback's unknown part infers nothing: the relation stays
        // undecided, for the second pass.
        if self.callback && *value == NodeValue::Unknown { return Known::Unknown }
        let candidates = if covariant { &mut self.candidates[slot].covariant } else { &mut self.candidates[slot].contravariant };
        if !candidates.contains(value) { candidates.push(value.clone()) }
        Known::Yes(true)
    }

    pub(super) fn arguments(&self) -> Known<Vec<Option<NodeValue>>> {
        let mut arguments = Vec::new();
        for candidate in &self.candidates {
            if let Some(value) = &candidate.locked { arguments.push(Some(value.clone())); continue }
            let covariant = (!candidate.covariant.is_empty()).then(|| self.values.combine(candidate.covariant.clone(), false));
            let contravariant = (!candidate.contravariant.is_empty()).then(|| self.values.combine(candidate.contravariant.clone(), true));
            let selected = match (covariant, contravariant) {
                (Some(covariant), Some(contravariant)) => {
                    let mut fits = true;
                    for constraint in &candidate.contravariant {
                        match self.values.calls().accepts(constraint, &covariant) {
                            Known::Yes(false) => fits = false,
                            Known::Unknown => return Known::Unknown,
                            Known::Yes(true) => {}
                        }
                    }
                    Some(if fits { covariant } else { contravariant })
                }
                (covariant, contravariant) => covariant.or(contravariant),
            };
            arguments.push(selected);
        }
        Known::Yes(arguments)
    }

    pub(super) fn match_value(&mut self, at: Leaf, pattern: &Value, actual: &NodeValue, slots: &[Leaf]) -> Known<Match> {
        let pattern = self.recipe(at, pattern);
        let Known::Yes(accepted) = self.relate(&pattern, actual) else { return Known::Unknown };
        if self.positions.is_empty() { return Known::Yes(Match { accepted, arguments: Vec::new() }) }
        let Known::Yes(arguments) = self.arguments() else { return Known::Unknown };
        let locked: Vec<_> = self.candidates.iter().map(|candidate| candidate.locked.is_some()).collect();
        let Known::Yes(Some(arguments)) = self.values.calls().constrained_arguments(at, None, slots, arguments, &locked) else { return Known::Unknown };
        for (candidate, argument) in self.candidates.iter_mut().zip(&arguments) {
            candidate.locked = argument.clone();
        }
        self.validating = true;
        let Known::Yes(accepted) = self.relate(&pattern, actual) else { return Known::Unknown };
        Known::Yes(Match { accepted, arguments })
    }

    fn alternatives(&mut self, expected: &NodeValue, actual: &NodeValue) -> Known<bool> {
        if matches!(actual, NodeValue::Alternatives(arms) if arms.is_empty()) {
            return Known::Yes(true);
        }
        let NodeValue::Alternatives(expected) = expected else { return Known::Unknown };
        let NodeValue::Alternatives(actual) = actual else { return Known::Unknown };
        let mut unknown = false;
        for actual in actual {
            // A source arm the target lists as is, or one declared to extend
            // it, relates without comparing members of any arm (TypeScript's
            // identity check against a union; an incompatible `extends` is
            // a TypeScript error). Validating a match (every slot locked)
            // relates like acceptance.
            if (self.positions.is_empty() || self.validating)
                && (expected.iter().any(|row| row == actual) || self.derives(expected, actual)) { continue }
            // A literal fits a value standing for finite alternatives (an
            // enum type) only as one of them: `1` is no `Fruit` whose only
            // member is `0`, though both are numbers.
            let spelled_target = self.literal_target(expected, actual);
            let target = spelled_target.as_deref().unwrap_or(&expected[..]);
            let mut answer = self.choose(target, |run, expected| run.alternative(expected, actual));
            // A value that stands for finite alternatives (an enum type)
            // fits a target its alternatives each fit (`E` to `E.A | E.B`,
            // a numeric `E` to `number`).
            if answer != Known::Yes(true) && actual.len() == 1 {
                if let Some(spelled) = self.enumerated_arm(actual) {
                    let whole = NodeValue::Alternatives(expected.clone());
                    match self.alternatives(&whole, &spelled) {
                        Known::Yes(true) => answer = Known::Yes(true),
                        Known::Unknown if answer == Known::Yes(false) => answer = Known::Unknown,
                        _ => {}
                    }
                }
            }
            match answer {
                Known::Yes(false) => return Known::Yes(false),
                Known::Unknown => unknown = true,
                Known::Yes(true) => {}
            }
        }
        if unknown { Known::Unknown } else { Known::Yes(true) }
    }

    /// `expected` with its lone enumerating leaves spelled out, when
    /// `actual` is a literal (a value identity) and any are; else `None`.
    fn literal_target(&self, expected: &[Vec<Leaf>], actual: &[Leaf]) -> Option<Vec<Vec<Leaf>>> {
        let [leaf] = actual else { return None };
        if !matches!(self.values.identity(*leaf), Known::Yes(Some(crate::values::Identity::Value(_)))) { return None }
        if !expected.iter().any(|row| row.len() == 1 && self.enumerated_arm(row).is_some()) { return None }
        let NodeValue::Alternatives(rows) = self.values.enumerated(&NodeValue::rows(expected.to_vec())) else { return None };
        Some(rows.to_vec())
    }

    /// The alternatives a lone enumerating leaf spells out; `None` for any
    /// other arm (or one that spells out nothing new).
    fn enumerated_arm(&self, actual: &[Leaf]) -> Option<NodeValue> {
        let [_] = actual else { return None };
        let arm = NodeValue::rows(vec![actual.to_vec()]);
        let spelled = self.values.enumerated(&arm);
        (spelled != arm && !matches!(spelled, NodeValue::Unknown)).then_some(spelled)
    }

    fn alternative(&mut self, expected: &[Leaf], actual: &[Leaf]) -> Known<bool> {
        let values = self.values;
        if !values.question.budget.step() { return Known::Unknown }
        if expected.len() == 1 {
            if let Some(slot) = self.slot(expected[0]) {
                return self.capture(slot, &NodeValue::rows(vec![actual.to_vec()]), true);
            }
        }
        if actual.len() == 1 {
            if let Some(slot) = self.slot(actual[0]) {
                return self.capture(slot, &NodeValue::rows(vec![expected.to_vec()]), false);
            }
        }
        if self.positions.is_empty() && expected == actual { return Known::Yes(true) }
        // Every part the target requires, given as is (`A & B` from
        // `A & B & S`): nothing to compare or infer.
        if !expected.is_empty() && expected.iter().all(|leaf| self.slot(*leaf).is_none() && actual.contains(leaf)) { return Known::Yes(true) }
        // A slot intersected with more (`S & Component`, an open slot with
        // its bound): the actual infers the slot, as TypeScript infers to
        // each part of an intersection target; only a validated match must
        // also fit the rest (a bound the inferred value misses is the
        // instantiation's problem, not this inference's).
        if expected.len() > 1 {
            let (slots, rest): (Vec<Leaf>, Vec<Leaf>) = expected.iter().partition(|leaf| self.slot(**leaf).is_some());
            if !slots.is_empty() && !rest.is_empty() {
                let whole = NodeValue::rows(vec![actual.to_vec()]);
                let mut answer = if self.validating { self.relate(&NodeValue::rows(vec![rest]), &whole) } else { Known::Yes(true) };
                // A primitive arm (traits, keys) would capture widened, losing
                // the literal its bound must check (`1` against `enum { A }`):
                // the slot keeps its bound instead.
                let primitive = actual.iter().all(|leaf| matches!(leaf.target, Target::Traits(_) | Target::Key(_)));
                for leaf in slots.into_iter().filter(|_| !primitive) {
                    let Some(slot) = self.slot(leaf) else { continue };
                    match self.capture(slot, &whole, true) {
                        Known::Yes(false) => answer = Known::Yes(false),
                        Known::Unknown if answer == Known::Yes(true) => answer = Known::Unknown,
                        _ => {}
                    }
                }
                return answer;
            }
        }
        // Given a slot intersected with more (a parameter list `PARAMS &
        // readonly unknown[]` meeting a callback's): the slot infers from the
        // target, and stands for it once instantiated.
        if actual.len() > 1 && actual.iter().any(|leaf| self.slot(*leaf).is_some()) && expected.iter().all(|leaf| self.slot(*leaf).is_none()) {
            let whole = NodeValue::rows(vec![expected.to_vec()]);
            let mut answer = Known::Yes(true);
            for &leaf in actual {
                let Some(slot) = self.slot(leaf) else { continue };
                match self.capture(slot, &whole, false) {
                    Known::Yes(false) => answer = Known::Yes(false),
                    Known::Unknown if answer == Known::Yes(true) => answer = Known::Unknown,
                    _ => {}
                }
            }
            return answer;
        }
        if let ([expected], [actual]) = (expected, actual) {
            match self.products(*expected, *actual) {
                Known::Yes(Some(answer)) => return Known::Yes(answer),
                Known::Yes(None) => {}
                Known::Unknown => return Known::Unknown,
            }
            if !self.positions.is_empty() && self.related_arguments(*expected, *actual) { return Known::Yes(true) }
        }
        if !self.positions.is_empty() && expected.len() > 1 && self.related_merged(expected, actual) { return Known::Yes(true) }
        // An array or tuple type expected where an instance of the generic it
        // stands for is given (`readonly T[]` and `ReadonlyArray<X>`): the
        // product's inherited instance infers from the given one's type
        // arguments, as one reference to another.
        if let ([product], true) = (expected, !self.positions.is_empty() && actual.len() > 1) {
            if let Known::Yes(Some(NodeValue::Alternatives(rows))) = values.product_base(*product) {
                if let [row] = &rows[..] {
                    if row.len() > 1 && self.related_merged(row, actual) { return Known::Yes(true) }
                }
            }
        }
        // Merged declarations make one row of several leaves: pair them up.
        if self.positions.is_empty() && !expected.is_empty() && expected.len() == actual.len()
            && expected.iter().zip(actual).all(|(expected, actual)| self.same_instantiation(*expected, *actual)) {
            return Known::Yes(true);
        }
        let target = universal_target(expected, values);
        if target == Known::Yes(true) { return Known::Yes(true) }
        let source = universal_source(actual, values);
        if source == Known::Yes(true) { return Known::Yes(true) }
        // A top value not proven dynamic (`unknown`: open, so `any` stays a
        // possible trait) fits only a top target.
        if target == Known::Yes(false) && universal_target(actual, values) == Known::Yes(true) { return Known::Yes(false) }
        if target == Known::Unknown || source == Known::Unknown { return Known::Unknown }
        let expected_value = NodeValue::rows(vec![expected.to_vec()]);
        let actual_value = NodeValue::rows(vec![actual.to_vec()]);
        let mut described = false;
        let mut unknown = false;
        // A category the target may or may not declare: undecided, unless
        // the target is a shape its members prove the actual fits (what a
        // shape declares of itself, `thenable` from a `then` member read
        // through an index signature, its members already settle).
        let mut declared_unknown = false;
        let mut shaped = false;
        let categories = values.tables.exclusive.iter().fold(0, |all, group| all | group);
        for trait_id in 0..64 {
            let bit = 1 << trait_id;
            if categories & bit == 0 { continue }
            // What the target declares, not what its traits imply: a shape
            // implies `object` yet takes a primitive with those members.
            match values.always_declared(&expected_value, bit) {
                Known::Yes(false) => {}
                Known::Unknown => declared_unknown = true,
                Known::Yes(true) => {
                    described = true;
                    match values.always(&actual_value, bit) {
                        Known::Yes(false) => return Known::Yes(false),
                        Known::Unknown => unknown = true,
                        Known::Yes(true) => {}
                    }
                }
            }
        }
        for &leaf in expected {
            if matches!(leaf.target, Target::Traits(_)) { continue }
            match identity(leaf, actual, values) {
                Known::Yes(Some(false)) => return Known::Yes(false),
                Known::Yes(Some(true)) => described = true,
                Known::Yes(None) => {}
                Known::Unknown => unknown = true,
            }
            match self.spelled(leaf, actual) {
                Known::Yes(Some(false)) => return Known::Yes(false),
                Known::Yes(Some(true)) => described = true,
                Known::Yes(None) => {}
                Known::Unknown => unknown = true,
            }
            match values.member_shape(leaf) {
                Known::Yes(true) => {
                    described = true;
                    // A shape (even `{}`) needs a value that has members:
                    // a nullable one has none to read.
                    let nullable = values.tables.vocabulary.trait_bit("nullable");
                    if nullable != 0 && values.always(&actual_value, nullable) == Known::Yes(true) { return Known::Yes(false) }
                    match self.members(&NodeValue::leaf(leaf), &actual_value) {
                        Known::Yes(false) => return Known::Yes(false),
                        Known::Unknown => unknown = true,
                        Known::Yes(true) => shaped = true,
                    }
                }
                Known::Unknown => unknown = true,
                Known::Yes(false) => {}
            }
        }
        match super::signature_accepts::accepts(&expected_value, &actual_value, self) {
            Known::Yes(Some(false)) => return Known::Yes(false),
            Known::Yes(Some(true)) => described = true,
            Known::Yes(None) => {}
            Known::Unknown => unknown = true,
        }
        if declared_unknown && !shaped { unknown = true }
        if unknown || !described { Known::Unknown } else { Known::Yes(true) }
    }

    /// Whether a declared base of `actual`, however deep, is one of the
    /// `expected` rows (the same declarations as the same instantiations).
    fn derives(&mut self, expected: &[Vec<Leaf>], actual: &[Leaf]) -> bool {
        const MAX_BASES: usize = 32;
        let values = self.values;
        // A base has members: a target without any (`string`) names none, and
        // reading the apparent bases of each arm is the costly part.
        if expected.iter().flatten().all(|&leaf| values.member_shape(leaf) == Known::Yes(false)) { return false }
        let mut pending = vec![actual.to_vec()];
        let mut seen: Vec<Vec<Leaf>> = Vec::new();
        while let Some(row) = pending.pop() {
            for &leaf in &row {
                if !values.question.budget.hop() { return false }
                let Known::Yes(bases) = values.bases(leaf) else { return false };
                for base in bases {
                    let NodeValue::Alternatives(rows) = base else { continue };
                    let [base] = rows.as_slice() else { continue };
                    if seen.contains(base) { continue }
                    // Several bases make one row (`extends Component, Ext`): any
                    // row they hold whole is a base.
                    if expected.iter().any(|row| row == base || !row.is_empty() && row.iter().all(|leaf| base.contains(leaf)) || self.covariant_row(row, base)) { return true }
                    if seen.len() >= MAX_BASES { return false }
                    seen.push(base.clone());
                    pending.push(base.clone());
                }
            }
        }
        false
    }

    /// The same declarations leaf by leaf, each expected type argument
    /// accepting the actual one (TypeScript's covariant default for a
    /// generic's arguments): `Entity<Human>` fits `Entity<unknown>`.
    fn covariant_row(&mut self, expected: &[Leaf], actual: &[Leaf]) -> bool {
        let values = self.values;
        if expected.is_empty() || expected.len() != actual.len()
            || expected.iter().zip(actual).any(|(expected, actual)| expected.target != actual.target) { return false }
        expected.iter().zip(actual).all(|(&expected, &actual)| {
            if matches!(expected.target, Target::Modified(_)) { return expected == actual }
            match (values.carrier(expected), values.carrier(actual)) {
                (Known::Yes(None), Known::Yes(None)) => expected == actual,
                (Known::Yes(Some(left)), Known::Yes(Some(right))) => left.declaration == right.declaration
                    && left.arguments.len() == right.arguments.len()
                    && left.arguments.iter().zip(&right.arguments).all(|(left, right)| left == right || self.relate(left, right) == Known::Yes(true)),
                _ => false,
            }
        })
    }

    /// Two instantiations of one generic declaration, inferred from their
    /// type arguments pair by pair (TypeScript's inference from type
    /// arguments) instead of their whole member structure. False (with the
    /// captures as they were) when a pair doesn't relate: the structure
    /// decides then.
    fn related_arguments(&mut self, expected: Leaf, actual: Leaf) -> bool {
        let values = self.values;
        if matches!(expected.target, Target::Modified(_)) || matches!(actual.target, Target::Modified(_)) { return false }
        let (Known::Yes(Some(left)), Known::Yes(Some(right))) = (values.carrier(expected), values.carrier(actual)) else { return false };
        if !left.same_declaration(&right) || left.arguments.is_empty() || left.arguments.len() != right.arguments.len() { return false }
        let saved = self.candidates.clone();
        let related = left.arguments.iter().zip(&right.arguments).all(|(left, right)| self.relate_arguments(left, right));
        if !related { self.candidates = saved }
        related
    }

    /// Two carriers' arguments related pair by pair. A carrier's argument is
    /// its value outside this run, where a formal stands with its constraint
    /// (`S & T`): that value is the formal itself here.
    fn relate_arguments(&mut self, expected: &NodeValue, actual: &NodeValue) -> bool {
        let (expected, actual) = (self.formal(expected), self.formal(actual));
        self.relate(&expected, &actual) == Known::Yes(true)
    }

    fn formal(&self, value: &NodeValue) -> NodeValue {
        let NodeValue::Alternatives(rows) = value else { return value.clone() };
        let Some(&slot) = rows.first().and_then(|row| row.iter().find(|&&leaf| self.slot(leaf).is_some())) else { return value.clone() };
        if rows.len() == 1 && rows[0].len() == 1 { return value.clone() }
        if self.values.values(slot) == *value { NodeValue::leaf(slot) } else { value.clone() }
    }

    /// [`Self::related_arguments`] for one generic merged from several
    /// declarations (`Map` across lib files), a row of one leaf per
    /// declaration: each expected declaration's arguments inferred from the
    /// actual instance of that same declaration. Relating their members
    /// instead walks every member of every declaration and recurses through
    /// each `this`-returning method into a fresh instance of the same type.
    fn related_merged(&mut self, expected: &[Leaf], actual: &[Leaf]) -> bool {
        let values = self.values;
        if expected.len() != actual.len() { return false }
        if expected.iter().chain(actual).any(|leaf| matches!(leaf.target, Target::Modified(_))) { return false }
        let carriers = |row: &[Leaf]| row.iter().map(|&leaf| match values.carrier(leaf) {
            Known::Yes(Some(carrier)) if !carrier.arguments.is_empty() => Some(carrier),
            _ => None,
        }).collect::<Option<Vec<_>>>();
        let (Some(left), Some(right)) = (carriers(expected), carriers(actual)) else { return false };
        let saved = self.candidates.clone();
        for expected in &left {
            let Some(actual) = right.iter().find(|actual| actual.same_declaration(expected)) else {
                self.candidates = saved;
                return false;
            };
            if expected.arguments.len() != actual.arguments.len()
                || !expected.arguments.iter().zip(&actual.arguments).all(|(left, right)| self.relate_arguments(left, right)) {
                self.candidates = saved;
                return false;
            }
        }
        true
    }

    /// Whether both are instances of the same generic declaration with
    /// arguments that accept each other both ways (`Map<string, string>`
    /// reached from two sites): the same type, whatever its members say.
    fn same_instantiation(&mut self, expected: Leaf, actual: Leaf) -> bool {
        let values = self.values;
        // A modified value (`Readonly<T>`) reports its source's carrier.
        if matches!(expected.target, Target::Modified(_)) || matches!(actual.target, Target::Modified(_)) { return false }
        let (Known::Yes(Some(left)), Known::Yes(Some(right))) = (values.carrier(expected), values.carrier(actual)) else { return false };
        if !left.same_declaration(&right) || left.arguments.len() != right.arguments.len() { return false }
        left.arguments.iter().zip(&right.arguments).all(|(left, right)| left == right
            || self.relate(left, right) == Known::Yes(true) && self.relate(right, left) == Known::Yes(true))
    }

    /// Arrays and tuples relate by their elements: an array accepts any
    /// product whose every element its item accepts (an empty one too); a
    /// tuple accepts a tuple of its length, position by position. A readonly
    /// product never fits a mutable one. None when either isn't a product.
    fn products(&mut self, expected: Leaf, actual: Leaf) -> Known<Option<bool>> {
        let values = self.values;
        let (Known::Yes(Some(expected)), Known::Yes(Some(actual))) = (values.product_info(expected), values.product_info(actual)) else {
            return match (values.product_info(expected), values.product_info(actual)) {
                (Known::Unknown, _) | (_, Known::Unknown) => Known::Unknown,
                _ => Known::Yes(None),
            };
        };
        if actual.readonly && !expected.readonly { return Known::Yes(Some(false)) }
        let open = |element: &crate::question::ProductElement| element.repeated || element.values;
        let mut unknown = false;
        if !expected.elements.is_empty() && expected.elements.iter().all(open) {
            let item = values.combine(expected.elements.iter().map(|element| element.value.clone()), false);
            for element in &actual.elements {
                if !values.question.budget.step() { return Known::Unknown }
                match self.relate(&item, &element.value) {
                    Known::Yes(false) => return Known::Yes(Some(false)),
                    Known::Unknown => unknown = true,
                    Known::Yes(true) => {}
                }
            }
            return if unknown { Known::Unknown } else { Known::Yes(Some(true)) };
        }
        if expected.elements.iter().any(open) || actual.elements.iter().any(open) { return Known::Yes(None) }
        if actual.elements.len() > expected.elements.len() { return Known::Yes(Some(false)) }
        for (position, slot) in expected.elements.iter().enumerate() {
            if !values.question.budget.step() { return Known::Unknown }
            let Some(element) = actual.elements.get(position) else {
                if slot.optional { continue }
                return Known::Yes(Some(false));
            };
            if element.optional && !slot.optional { return Known::Yes(Some(false)) }
            match self.relate(&slot.value, &element.value) {
                Known::Yes(false) => return Known::Yes(Some(false)),
                Known::Unknown => unknown = true,
                Known::Yes(true) => {}
            }
        }
        if unknown { Known::Unknown } else { Known::Yes(Some(true)) }
    }

    fn members(&mut self, expected: &NodeValue, actual: &NodeValue) -> Known<bool> {
        let Known::Yes(rows) = self.values.shape_members(expected) else { return Known::Unknown };
        let mut unknown = false;
        // An index signature (`Record<string, never>`) constrains every
        // named member the actual value has in its key domain. An actual
        // whose members can't be listed (an open parameter) is related
        // through its own indexers below.
        let indexers: Vec<_> = rows.iter().flatten().filter(|member| matches!(member.key, Key::Domain(_))).cloned().collect();
        let actual_rows = if indexers.is_empty() { None } else { self.values.shape_members(actual).known() };
        if let (Some(actual_rows), NodeValue::Alternatives(actual_leaves)) = (&actual_rows, actual) {
            // An actual keyed by another domain alone (a list's ordinal
            // index for a text one) has no index of the expected kind.
            use dx_config::ast::values::KeyDomain;
            for indexer in &indexers {
                let Key::Domain(wanted) = indexer.key else { continue };
                let covers = |domain: KeyDomain| domain == wanted || (wanted == KeyDomain::Ordinal && domain == KeyDomain::Text);
                for (row, leaves) in actual_rows.iter().zip(actual_leaves) {
                    let product = leaves.iter().any(|leaf| matches!(leaf.target, Target::Product(_)));
                    let mut domains = row.iter().filter_map(|member| match member.key { Key::Domain(domain) => Some(domain), _ => None })
                        .chain(product.then_some(KeyDomain::Ordinal)).peekable();
                    if domains.peek().is_some() && !domains.any(covers) { return Known::Yes(false) }
                }
            }
        }
        let listed = actual_rows.is_some();
        if let Some(actual_rows) = actual_rows {
            for indexer in &indexers {
                for named in actual_rows.iter().flatten().filter(|named| !matches!(named.key, Key::Domain(_)) && indexer.key.may_alias(&named.key)) {
                    if !self.values.question.budget.step() { return Known::Unknown }
                    let value = self.member_value(named);
                    for source in &indexer.sources {
                        let expected = match &source.value {
                            Some(recipe) => self.recipe(source.site, recipe),
                            None => self.raw_leaf(source.site),
                        };
                        match self.relate(&expected, &value) {
                            Known::Yes(false) => return Known::Yes(false),
                            Known::Unknown => unknown = true,
                            Known::Yes(true) => {}
                        }
                    }
                }
            }
        }
        for member in rows.into_iter().flatten() {
            // An index signature is never required: the actual's own one (if
            // any) relates to it, its listed named members did above.
            let indexer = matches!(member.key, Key::Domain(_));
            let Known::Yes(available) = self.values.keyed_members(actual, &member.key) else { return Known::Unknown };
            for available in available {
                let Some(available) = available else {
                    match member.required {
                        _ if indexer && listed => continue,
                        _ if indexer => { unknown = true; continue }
                        Known::Yes(false) => continue,
                        Known::Yes(true) if self.values.closed(actual) == Known::Yes(true) => return Known::Yes(false),
                        _ => { unknown = true; continue }
                    }
                };
                match (member.required, available.required) {
                    _ if indexer => {}
                    (Known::Yes(true), Known::Yes(false)) => return Known::Yes(false),
                    (Known::Unknown, _) | (Known::Yes(true), Known::Unknown) => unknown = true,
                    _ => {}
                }
                let actual = self.member_value(&available);
                for source in &member.sources {
                    let expected = match &source.value {
                        Some(recipe) => self.recipe(source.site, recipe),
                        None => self.raw_leaf(source.site),
                    };
                    match self.relate(&expected, &actual) {
                        Known::Yes(false) => return Known::Yes(false),
                        Known::Unknown => unknown = true,
                        Known::Yes(true) => {}
                    }
                }
            }
        }
        if unknown { Known::Unknown } else { Known::Yes(true) }
    }

    fn member_value(&mut self, member: &crate::values::Member) -> NodeValue {
        let mut parts = Vec::new();
        for source in &member.sources {
            parts.push(match &source.value {
                Some(recipe) => self.recipe(source.site, recipe),
                None => self.raw_leaf(source.site),
            });
        }
        self.values.combine(parts, true)
    }

    pub(super) fn branch(&mut self, f: impl FnOnce(&mut Self) -> Known<bool>) -> Known<bool> {
        let original = self.candidates.clone();
        let result = f(self);
        if result != Known::Yes(true) { self.candidates = original }
        result
    }

    pub(super) fn choose<T>(&mut self, choices: &[T], mut test: impl FnMut(&mut Self, &T) -> Known<bool>) -> Known<bool> {
        let original = self.candidates.clone();
        let mut failed = None;
        let mut unknown = false;
        for choice in choices {
            self.candidates = original.clone();
            match test(self, choice) {
                Known::Yes(true) => return Known::Yes(true),
                Known::Yes(false) => { if failed.is_none() { failed = Some(self.candidates.clone()) } }
                Known::Unknown => unknown = true,
            }
        }
        self.candidates = failed.unwrap_or(original);
        if unknown { Known::Unknown } else { Known::Yes(false) }
    }
}

fn universal_target(row: &[Leaf], values: &Values<'_>) -> Known<bool> {
    if row.is_empty() { return Known::Yes(false) }
    let mut unknown = false;
    for &leaf in row {
        match values.top(leaf) {
            Known::Yes(false) => return Known::Yes(false),
            Known::Unknown => unknown = true,
            Known::Yes(true) => {}
        }
    }
    if unknown { Known::Unknown } else { Known::Yes(true) }
}

fn universal_source(row: &[Leaf], values: &Values<'_>) -> Known<bool> {
    match universal_target(row, values) {
        Known::Yes(true) => {}
        answer => return answer,
    }
    let mut unknown = false;
    for &leaf in row {
        match values.dynamic(leaf) {
            Known::Yes(true) => return Known::Yes(true),
            Known::Unknown => unknown = true,
            Known::Yes(false) => {}
        }
    }
    if unknown { Known::Unknown } else { Known::Yes(false) }
}

fn identity(expected: Leaf, actual: &[Leaf], values: &Values<'_>) -> Known<Option<bool>> {
    let expected = match values.identity(expected) {
        Known::Yes(Some(identity)) => identity,
        Known::Yes(None) => return Known::Yes(None),
        Known::Unknown => return Known::Unknown,
    };
    let mut unknown = false;
    for &actual in actual {
        if !values.question.budget.step() { return Known::Unknown }
        match values.identity(actual) {
            Known::Yes(Some(actual)) if expected == actual => return Known::Yes(Some(true)),
            Known::Unknown => unknown = true,
            _ => {}
        }
    }
    if unknown { Known::Unknown } else { Known::Yes(Some(false)) }
}
