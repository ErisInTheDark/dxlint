//! Value handles: rules walk a value graph themselves (their own recursion,
//! pruning and seen sets) through opaque `{ value_handle }` records. A
//! handle names one interned value of the linted file's question context;
//! foreign or stale handles read as unknown.

use dx_ir::value::Value;
use crate::names::question::{Handle, Known, NodeValue};
use crate::semantic::Semantic;
use crate::names::values::Key;

use super::values::{lookup_in, member_key, member_parameters_in, member_sites_in, project, project_path, project_traits, project_with, source_value, trait_ids};
use super::QueryFunction;

const FIELD: &str = "value_handle";

pub(super) static FUNCTIONS: &[QueryFunction] = &[
    QueryFunction { name: "value_parts", arity: 1, call: |semantic, at, args| parts(semantic, semantic.values().values(at), args) },
    QueryFunction { name: "value_trait_parts", arity: 2, call: |semantic, at, args| trait_parts(semantic, semantic.values().values(at), args) },
    QueryFunction { name: "value_has_trait", arity: 2, call: |semantic, at, args| has_trait(semantic, semantic.values().values(at), args) },
    QueryFunction { name: "value_may_have_carrier", arity: 1, call: |semantic, at, _| may_have_carrier(semantic, semantic.values().values(at)) },
    QueryFunction { name: "value_alternatives", arity: 1, call: |semantic, at, args| alternatives(semantic, semantic.values().values(at), args) },
    QueryFunction { name: "node_site", arity: 1, call: |semantic, at, _| match semantic.leaf(at) {
        Known::Yes(crate::names::question::Leaf { target: crate::names::question::Target::Node(node), .. }) => match site_record(semantic, node) {
            Some(site) => Known::Yes(site),
            None => Known::Unknown,
        },
        Known::Yes(_) => Known::Yes(Value::Null),
        Known::Unknown => Known::Unknown,
    } },
    QueryFunction { name: "value_expected_handle", arity: 1, call: |semantic, at, _| match semantic.calls().expected(at) {
        Known::Yes(Some(value)) => Known::Yes(handle(semantic, value)),
        Known::Yes(None) => Known::Yes(Value::Null),
        Known::Unknown => Known::Unknown,
    } },
    QueryFunction { name: "value_union", arity: 2, call: |semantic, at, args| union(semantic, semantic.values().values(at), args) },
    QueryFunction { name: "value_same", arity: 2, call: |semantic, at, args| same(semantic, semantic.values().values(at), args) },
    QueryFunction { name: "value_children", arity: 3, call: |semantic, at, args| children(semantic, semantic.values().values(at), args) },
    QueryFunction { name: "value_signatures", arity: 1, call: |semantic, at, args| signatures(semantic, semantic.values().values(at), args) },
    QueryFunction { name: "value_constructors", arity: 1, call: |semantic, at, args| constructors(semantic, semantic.values().values(at), args) },
    QueryFunction { name: "value_signature_sites", arity: 1, call: |semantic, at, args| signature_sites(semantic, semantic.values().values(at), args) },
    QueryFunction { name: "value_constructor_sites", arity: 1, call: |semantic, at, args| constructor_sites(semantic, semantic.values().values(at), args) },
    QueryFunction { name: "value_bases", arity: 1, call: |semantic, at, args| bases(semantic, semantic.values().values(at), args) },
    QueryFunction { name: "call_selection", arity: 1, call: selection },
    QueryFunction { name: "call_binding", arity: 1, call: |semantic, at, _| binding(semantic, at, None) },
    QueryFunction { name: "call_binding_at", arity: 2, call: |semantic, at, args| {
        let Some(Value::List(names)) = args.first() else { return Known::Yes(Value::Null) };
        let labels = &semantic.world.grammar().labels;
        let path: Option<Vec<u16>> = names.iter().map(|name| labels.get(&name.text())).collect();
        match path {
            Some(path) => binding(semantic, at, Some(&path)),
            None => Known::Yes(Value::Null),
        }
    } },
    QueryFunction { name: "site_text", arity: 2, call: site_text },
    QueryFunction { name: "site_mentions", arity: 3, call: site_mentions },
    QueryFunction { name: "site_field", arity: 3, call: site_field },
    QueryFunction { name: "site_parent", arity: 2, call: site_parent },
    QueryFunction { name: "site_span", arity: 2, call: site_span },
    QueryFunction { name: "declaration_origin", arity: 2, call: declaration_origin },
    QueryFunction { name: "declaration_value", arity: 2, call: declaration_value },
    QueryFunction { name: "value_sources", arity: 1, call: |semantic, at, _| sources(semantic, at) },
    QueryFunction { name: "site_sources", arity: 2, call: |semantic, _, args| {
        use crate::names::question::{FrameId, Leaf, NodeRef, Target};
        match args.first().and_then(site_of) {
            Some((file, node)) => sources(semantic, Leaf { target: Target::Node(NodeRef { file, node }), frame: FrameId::ROOT }),
            None => Known::Yes(Value::Null),
        }
    } },
];

/// A query reading a handle subject instead of a node.
pub struct HandleFunction {
    pub name: &'static str,
    pub call: fn(&Semantic<'_>, NodeValue, &[Value<'static>]) -> Known<Value<'static>>,
}

static HANDLES: &[HandleFunction] = &[
    HandleFunction { name: "value_parts", call: parts },
    HandleFunction { name: "value_alternatives", call: alternatives },
    HandleFunction { name: "value_union", call: union },
    HandleFunction { name: "value_same", call: same },
    HandleFunction { name: "value_children", call: children },
    HandleFunction { name: "value_signatures", call: signatures },
    HandleFunction { name: "value_constructors", call: constructors },
    HandleFunction { name: "value_signature_sites", call: signature_sites },
    HandleFunction { name: "value_constructor_sites", call: constructor_sites },
    HandleFunction { name: "value_bases", call: bases },
    HandleFunction { name: "value_constituents", call: |semantic, value, _| project(semantic, value) },
    HandleFunction { name: "value_trait_parts", call: trait_parts },
    HandleFunction { name: "value_has_trait", call: has_trait },
    HandleFunction { name: "value_constituent_traits", call: |semantic, value, args| match trait_ids(semantic, args.first()) {
        Some(wanted) => project_traits(semantic, value, &wanted),
        None => Known::Unknown,
    } },
    HandleFunction { name: "value_at", call: project_path },
    HandleFunction { name: "value_lookup", call: |semantic, value, args| match handle_key(semantic, &value, args.first()) {
        Some(key) => lookup_in(semantic, value, &key),
        None => Known::Unknown,
    } },
    HandleFunction { name: "value_member_sites", call: |semantic, value, args| match handle_key(semantic, &value, args.first()) {
        Some(key) => member_sites_in(semantic, value, &key),
        None => Known::Unknown,
    } },
    HandleFunction { name: "member_call_parameters", call: |semantic, value, args| match handle_key(semantic, &value, args.first()) {
        Some(key) => member_parameters_in(semantic, &value, &key),
        None => Known::Unknown,
    } },
    HandleFunction { name: "value_has_member", call: |semantic, value, args| match handle_key(semantic, &value, args.first()) {
        Some(key) => match semantic.values().has_member(&value, &key) {
            Known::Yes(found) => Known::Yes(Value::Bool(found)),
            Known::Unknown => Known::Unknown,
        },
        None => Known::Unknown,
    } },
    // `value_accepts(allowing, given, _, _)`: handles are already values,
    // so the read modes of the node form do not apply.
    HandleFunction { name: "value_accepts", call: |semantic, value, args| {
        let Some(given) = args.first().and_then(handle_of).and_then(|handle| semantic.question.handle_value(handle)) else { return Known::Unknown };
        match semantic.calls().accepts(&value, &given) {
            Known::Yes(accepted) => Known::Yes(Value::Bool(accepted)),
            Known::Unknown => Known::Unknown,
        }
    } },
];

/// A handle question's key; a global key (`{global: "Symbol", path:
/// ["dispose"]}`) resolves in the program of the handle's value.
fn handle_key(semantic: &Semantic<'_>, value: &NodeValue, key: Option<&Value<'static>>) -> Option<Key> {
    let key = key?;
    if let Some(key) = member_key(key) { return Some(key) }
    let NodeValue::Alternatives(rows) = value else { return None };
    let at = *rows.first()?.first()?;
    super::values::query_key(semantic, at, key).known()
}

pub fn handle_id(name: &str) -> Option<crate::queries::HandleId> {
    HANDLES.iter().position(|function| function.name == name).map(|index| crate::queries::HandleId(index as u16))
}

pub fn handle_function(id: crate::queries::HandleId) -> Option<&'static HandleFunction> {
    HANDLES.get(id.0 as usize)
}

/// The handle a rule value carries, if it is one.
pub fn handle_of(value: &Value<'_>) -> Option<Handle> {
    let Value::Record(fields) = value else { return None };
    let [(key, Value::Num(number))] = &fields[..] else { return None };
    if &**key != FIELD { return None }
    Handle::from_number(*number)
}

pub(super) fn handle(semantic: &Semantic<'_>, value: NodeValue) -> Value<'static> {
    let canonical = semantic.calls().without_incidental_frames(&value, true);
    Value::record(vec![(FIELD.into(), Value::Num(semantic.question.handle(canonical).number()))])
}

/// Whether the subject's value and the handle in `args[0]` are provably the
/// same value: equal once incidental frames are dropped, or instances of
/// one declaration whose arguments are the same (`Map<string, string>`
/// from two sites). True or null; never false (sameness is only proven).
fn same(semantic: &Semantic<'_>, value: NodeValue, args: &[Value<'static>]) -> Known<Value<'static>> {
    let Some(other) = args.first().and_then(handle_of).and_then(|handle| semantic.question.handle_value(handle)) else { return Known::Unknown };
    if same_value(semantic, &value, &other, SAME_DEPTH) { Known::Yes(Value::Bool(true)) } else { Known::Yes(Value::Null) }
}

/// How deep instantiation arguments are compared.
const SAME_DEPTH: u8 = 8;

fn same_value(semantic: &Semantic<'_>, left: &NodeValue, right: &NodeValue, depth: u8) -> bool {
    use crate::names::question::Target;
    if *left == NodeValue::Unknown || *right == NodeValue::Unknown || depth == 0 || !semantic.question.budget.step() { return false }
    let calls = semantic.calls();
    let (left, right) = (calls.without_incidental_frames(left, true), calls.without_incidental_frames(right, true));
    if left == right { return true }
    let (NodeValue::Alternatives(left), NodeValue::Alternatives(right)) = (&left, &right) else { return false };
    let ([left], [right]) = (left.as_slice(), right.as_slice()) else { return false };
    // Merged declarations (`interface Map` in several lib files) make one
    // row of several leaves: they must pair up one by one.
    if left.is_empty() || left.len() != right.len() { return false }
    let values = semantic.values();
    left.iter().zip(right).all(|(left, right)| {
        // A modified value (`Readonly<T>`) shares its source's carrier.
        if matches!(left.target, Target::Modified(_)) || matches!(right.target, Target::Modified(_)) { return false }
        let (Known::Yes(Some(a)), Known::Yes(Some(b))) = (values.carrier(*left), values.carrier(*right)) else { return false };
        a.declaration == b.declaration && a.arguments.len() == b.arguments.len()
            && a.arguments.iter().zip(&b.arguments).all(|(a, b)| same_value(semantic, a, b, depth - 1))
    })
}

/// The union of the subject's value and each handle in `args[0]`, as one
/// handle (no handles: the subject's own). Any unknown input is unknown.
fn union(semantic: &Semantic<'_>, value: NodeValue, args: &[Value<'static>]) -> Known<Value<'static>> {
    let Some(Value::List(others)) = args.first() else { return Known::Unknown };
    let mut inputs = vec![value];
    for other in others.iter() {
        let Some(other) = handle_of(other).and_then(|handle| semantic.question.handle_value(handle)) else { return Known::Unknown };
        inputs.push(other);
    }
    let combined = semantic.values().combine(inputs, false);
    if combined == NodeValue::Unknown { return Known::Unknown }
    Known::Yes(handle(semantic, combined))
}

/// Each alternative's handle, without describing it: `[]` is never.
/// Each alternative's handle; an enumerating leaf (an enum type) gives one
/// per alternative it enumerates (its members), as case analysis sees it.
fn alternatives(semantic: &Semantic<'_>, value: NodeValue, _: &[Value<'static>]) -> Known<Value<'static>> {
    let NodeValue::Alternatives(rows) = semantic.values().enumerated(&value) else { return Known::Unknown };
    let mut arms = Vec::with_capacity(rows.len());
    for row in rows {
        if row.is_empty() || !semantic.question.budget.step() { return Known::Unknown }
        arms.push(handle(semantic, NodeValue::rows(vec![row])));
    }
    Known::Yes(Value::list(arms))
}

/// Each alternative as `{ handle, parts }`: the arm's handle (its leaves
/// together) and its constituents, each with its own handle.
fn parts(semantic: &Semantic<'_>, value: NodeValue, _: &[Value<'static>]) -> Known<Value<'static>> {
    let NodeValue::Alternatives(rows) = value else { return Known::Unknown };
    let mut arms = Vec::with_capacity(rows.len());
    for row in rows {
        if row.is_empty() || !semantic.question.budget.step() { return Known::Unknown }
        let arm = NodeValue::rows(vec![row.clone()]);
        let projected = project_with(semantic, arm.clone(), &mut |semantic, argument| Known::Yes(handle(semantic, argument)));
        let Known::Yes(Value::List(projected)) = projected else { return Known::Unknown };
        let Some(Value::List(constituents)) = projected.first() else { return Known::Unknown };
        let parts = constituents.iter().zip(&row).map(|(part, &leaf)| with_handle(part, handle(semantic, NodeValue::leaf(leaf))))
            .collect::<Option<Vec<_>>>();
        let Some(parts) = parts else { return Known::Unknown };
        arms.push(Value::record(vec![("handle".into(), handle(semantic, arm)), ("parts".into(), Value::list(parts))]));
    }
    Known::Yes(Value::list(arms))
}

/// [`parts`] projected to the traits asked for ([`project_traits`]).
fn trait_parts(semantic: &Semantic<'_>, value: NodeValue, args: &[Value<'static>]) -> Known<Value<'static>> {
    let Some(wanted) = trait_ids(semantic, args.first()) else { return Known::Unknown };
    let NodeValue::Alternatives(rows) = value else { return Known::Unknown };
    let mut arms = Vec::with_capacity(rows.len());
    for row in rows {
        if row.is_empty() || !semantic.question.budget.step() { return Known::Unknown }
        let arm = NodeValue::rows(vec![row.clone()]);
        let Known::Yes(Value::List(projected)) = project_traits(semantic, arm.clone(), &wanted) else { return Known::Unknown };
        let Some(Value::List(constituents)) = projected.first() else { return Known::Unknown };
        let parts = constituents.iter().zip(&row).map(|(part, &leaf)| with_handle(part, handle(semantic, NodeValue::leaf(leaf))))
            .collect::<Option<Vec<_>>>();
        let Some(parts) = parts else { return Known::Unknown };
        arms.push(Value::record(vec![("handle".into(), handle(semantic, arm)), ("parts".into(), Value::list(parts))]));
    }
    Known::Yes(Value::list(arms))
}

/// Whether any part of `value` certainly has the trait named by the argument:
/// `value_trait_parts` for those who read nothing else of the parts.
fn has_trait(semantic: &Semantic<'_>, value: NodeValue, args: &[Value<'static>]) -> Known<Value<'static>> {
    let Some(Value::Str(name)) = args.first() else { return Known::Unknown };
    let name: &str = name;
    let Some(id) = semantic.tables.vocabulary.traits.iter().position(|known| **known == *name).and_then(|i| u16::try_from(i).ok()) else {
        return Known::Unknown;
    };
    let NodeValue::Alternatives(rows) = value else { return Known::Unknown };
    if rows.iter().any(Vec::is_empty) { return Known::Unknown }
    let values = semantic.values();
    for row in rows {
        if !semantic.question.budget.step() { return Known::Unknown }
        for leaf in row {
            if !semantic.question.budget.step() { return Known::Unknown }
            if values.fits(leaf, id) == Known::Yes(true) {
                return Known::Yes(Value::Bool(true));
            }
            if semantic.question.budget.exhausted() { return Known::Unknown }
        }
    }
    Known::Yes(Value::Bool(false))
}

/// False when no part of `value` has a carrier and all of it is known, so
/// `value_parts` would show none: most values are spared describing.
fn may_have_carrier(semantic: &Semantic<'_>, value: NodeValue) -> Known<Value<'static>> {
    let NodeValue::Alternatives(rows) = value else { return Known::Yes(Value::Bool(true)) };
    let values = semantic.values();
    for leaf in rows.into_iter().flatten() {
        if !semantic.question.budget.step() { return Known::Yes(Value::Bool(true)) }
        if !matches!(values.carrier(leaf), Known::Yes(None)) { return Known::Yes(Value::Bool(true)) }
    }
    Known::Yes(Value::Bool(false))
}

fn with_handle(part: &Value<'static>, handle: Value<'static>) -> Option<Value<'static>> {
    let Value::Record(fields) = part else { return None };
    let mut fields = fields.to_vec();
    fields.push(("handle".into(), handle));
    Some(Value::record(fields))
}

/// The edges out of one arm: its members (`members` true; only when the
/// arm's members are all known) and the selected carrier arguments of each
/// constituent (`arguments` a list of indexes; `null` is an unknown
/// selection, so unknown).
fn children(semantic: &Semantic<'_>, value: NodeValue, args: &[Value<'static>]) -> Known<Value<'static>> {
    let [Value::Bool(members), arguments] = args else { return Known::Unknown };
    let indexes = match arguments {
        Value::List(indexes) => indexes.iter().map(|index| match index {
            Value::Num(index) if *index >= 0.0 && index.fract() == 0.0 && *index <= f64::from(u32::MAX) => Some(*index as usize),
            _ => None,
        }).collect::<Option<Vec<_>>>(),
        _ => None,
    };
    let Some(indexes) = indexes else { return Known::Unknown };
    let NodeValue::Alternatives(rows) = &value else { return Known::Unknown };
    let [row] = &rows[..] else { return Known::Unknown };
    if row.is_empty() { return Known::Unknown }
    // Generic recursion (`Frozen<T>` holding `Frozen<T>`) binds a new frame
    // per level, so its handles never repeat: past this depth the walk is
    // unknown instead of endless.
    if row.iter().any(|leaf| frame_depth(semantic, leaf.frame) > MAX_FRAME_DEPTH) { return Known::Unknown }
    let values = semantic.values();
    let mut edges = Vec::new();
    if *members {
        // Constituents without members of their own (trait-only parts such
        // as the intersection marker, function types) add none and leave
        // the arm's listing complete.
        let mut owning = Vec::with_capacity(row.len());
        for &leaf in row {
            // Products (tuples) list their own elements, never inherited
            // methods.
            match values.product_info(leaf) {
                Known::Yes(Some(product)) => {
                    for (index, element) in product.elements.into_iter().enumerate() {
                        if !semantic.question.budget.step() { return Known::Unknown }
                        // A rest element (`...string[]`) stands for its items.
                        let item = if element.repeated {
                            values.member(&element.value, &Key::Domain(crate::config::ast::values::KeyDomain::Ordinal))
                        } else { element.value };
                        edges.push(Value::record(vec![
                            ("handle".into(), handle(semantic, item)),
                            ("member".into(), Value::record(vec![
                                ("key".into(), Value::Num(index as f64)),
                                ("optional".into(), Value::Bool(element.optional)),
                                ("repeated".into(), Value::Bool(element.repeated)),
                                ("values".into(), Value::Bool(element.values)),
                                ("sources".into(), Value::list(Vec::new())),
                            ])),
                            ("argument".into(), Value::Null),
                            ("part".into(), Value::Null),
                        ]));
                    }
                    continue;
                }
                Known::Unknown => return Known::Unknown,
                Known::Yes(None) => {}
            }
            match own_member_free(semantic, leaf) {
                Known::Yes(true) => {}
                Known::Yes(false) => owning.push(leaf),
                Known::Unknown => return Known::Unknown,
            }
        }
        let owning = NodeValue::rows(vec![owning]);
        let listed = match &owning {
            NodeValue::Alternatives(rows) if rows[0].is_empty() => Vec::new(),
            _ => {
                if values.closed(&owning) != Known::Yes(true) { return Known::Unknown }
                let Known::Yes(mut listed) = values.members(&owning) else { return Known::Unknown };
                let Some(listed) = listed.pop() else { return Known::Unknown };
                listed
            }
        };
        for member in listed {
            if !semantic.question.budget.step() || member.sources.is_empty() { return Known::Unknown }
            let mut sources = Vec::with_capacity(member.sources.len());
            for source in &member.sources {
                let Known::Yes(source) = source_value(semantic, source) else { return Known::Unknown };
                sources.push(source);
            }
            let child = values.combine(member.sources.iter().map(|source| {
                source.value.as_ref().map_or_else(|| values.values(source.site), |recipe| values.evaluate(source.site, recipe))
            }), true);
            if semantic.question.budget.exhausted() { return Known::Unknown }
            edges.push(Value::record(vec![
                ("handle".into(), handle(semantic, child)),
                ("member".into(), Value::record(vec![
                    ("key".into(), key_value(&member.key)),
                    ("optional".into(), member.required.known().map_or(Value::Null, |required| Value::Bool(!required))),
                    ("sources".into(), Value::list(sources)),
                ])),
                ("argument".into(), Value::Null),
                ("part".into(), Value::Null),
            ]));
        }
    }
    if !indexes.is_empty() {
        for (part, &leaf) in row.iter().enumerate() {
            if !semantic.question.budget.step() { return Known::Unknown }
            let carrier = match values.carrier(leaf) {
                Known::Yes(Some(carrier)) => carrier,
                Known::Yes(None) => continue,
                Known::Unknown => return Known::Unknown,
            };
            for &index in &indexes {
                let Some(argument) = carrier.arguments.get(index) else { continue };
                edges.push(Value::record(vec![
                    ("handle".into(), handle(semantic, argument.clone())),
                    ("member".into(), Value::Null),
                    ("argument".into(), Value::Num(index as f64)),
                    ("part".into(), Value::Num(part as f64)),
                ]));
            }
        }
    }
    Known::Yes(Value::list(edges))
}

/// The call signatures of each union arm, as handles: per header
/// `{parameters, receiver, has_receiver, result}` where `parameters` is a
/// list of handles (null when unreadable), `receiver`/`result` handles (null
/// when absent or unreadable; `has_receiver` false absent, null unknown).
fn signatures(semantic: &Semantic<'_>, value: NodeValue, _: &[Value<'static>]) -> Known<Value<'static>> {
    headers_of(semantic, value, crate::names::calls::InvokeKind::Call)
}

/// The values one value (a part handle, a single leaf, or an intersection of
/// leaves such as a merged class and namespace) inherits its members from, as
/// handles in declaration order: declared bases (`members ... inherits`), a
/// product's base, a primitive's apparent wrapper. `[]` when it has none; null
/// when unknown or a union of multiple arms.
fn bases(semantic: &Semantic<'_>, value: NodeValue, _: &[Value<'static>]) -> Known<Value<'static>> {
    let NodeValue::Alternatives(rows) = value else { return Known::Unknown };
    let [row] = rows.as_slice() else { return Known::Unknown };
    if row.is_empty() { return Known::Unknown }
    let mut out = Vec::new();
    for &leaf in row {
        let Known::Yes(bases) = semantic.values().bases(leaf) else { return Known::Unknown };
        for base in bases {
            let h = handle(semantic, base);
            if !out.contains(&h) { out.push(h) }
        }
    }
    Known::Yes(Value::list(out))
}

/// [`signatures`] for `new`.
fn constructors(semantic: &Semantic<'_>, value: NodeValue, _: &[Value<'static>]) -> Known<Value<'static>> {
    headers_of(semantic, value, crate::names::calls::InvokeKind::Construct)
}

/// Only the `{file, node}` sites of each union arm's call signatures, without
/// evaluating their parameter, receiver, or result values.
fn signature_sites(semantic: &Semantic<'_>, value: NodeValue, _: &[Value<'static>]) -> Known<Value<'static>> {
    header_sites_of(semantic, value, crate::names::calls::InvokeKind::Call)
}

/// [`signature_sites`] for `new`.
fn constructor_sites(semantic: &Semantic<'_>, value: NodeValue, _: &[Value<'static>]) -> Known<Value<'static>> {
    header_sites_of(semantic, value, crate::names::calls::InvokeKind::Construct)
}

/// The headers a call or `new` node selects: `{selected: [site], uncertain,
/// choices: [{site, parameters: [site]}]}` (several sites when the choice
/// stays open); null when unknown or not an invocation.
fn selection(semantic: &Semantic<'_>, at: crate::names::question::Leaf, _: &[Value<'static>]) -> Known<Value<'static>> {
    match semantic.calls().selection(at) {
        Known::Yes(Some(selection)) => {
            let mut sites = Vec::new();
            let mut choices = Vec::with_capacity(selection.choices.len());
            for choice in &selection.choices {
                let site = site_value(choice.header.site);
                if !sites.contains(&site) { sites.push(site.clone()) }
                let parameters = choice.mapping.iter().map(|(parameter, _)| site_value(*parameter)).collect();
                choices.push(Value::record(vec![
                    ("site".into(), site),
                    ("parameters".into(), Value::list(parameters)),
                ]));
            }
            Known::Yes(Value::record(vec![
                ("selected".into(), Value::list(sites)),
                ("uncertain".into(), Value::Bool(selection.uncertain)),
                ("choices".into(), Value::list(choices)),
            ]))
        }
        Known::Yes(None) => Known::Yes(Value::Null),
        Known::Unknown => Known::Unknown,
    }
}

/// The call's selected signatures in their bound frames (generic
/// parameters instantiated for this call): `{uncertain, choices: [{site,
/// result, parameters: [{site, rest, value, arguments}]}]}`, `result` and `value`
/// as handles, `arguments` the `{file, node}` sites each parameter receives
/// (several for a rest parameter). Null when not an invocation. With a
/// `path` of field names (`call_binding_at`), each choice also has `at`:
/// the value at that path from the signature's node, read in the bound
/// frame (`["return_type", "type"]`: a type guard's instantiated target).
fn binding(semantic: &Semantic<'_>, at: crate::names::question::Leaf, path: Option<&[u16]>) -> Known<Value<'static>> {
    let selection = match semantic.calls().selection(at) {
        Known::Yes(Some(selection)) => selection,
        Known::Yes(None) => return Known::Yes(Value::Null),
        Known::Unknown => return Known::Unknown,
    };
    let mut choices = Vec::new();
    for choice in &selection.choices {
        let result = match semantic.calls().header_result(choice.header) {
            Known::Yes(result) => handle(semantic, result),
            Known::Unknown => Value::Null,
        };
        let mut parameters = Vec::new();
        for (parameter, actuals) in &choice.mapping {
            if !semantic.question.budget.step() { return Known::Unknown }
            let rest = match semantic.calls().is_rest(*parameter) {
                Known::Yes(rest) => Value::Bool(rest),
                Known::Unknown => Value::Null,
            };
            parameters.push(Value::record(vec![
                ("site".into(), site_value(*parameter)),
                ("rest".into(), rest),
                ("value".into(), handle(semantic, semantic.values().values(*parameter))),
                ("arguments".into(), Value::list(actuals.iter().map(|&actual| site_value(actual)).collect())),
            ]));
        }
        let mut fields = vec![
            ("site".into(), site_value(choice.header.site)),
            ("result".into(), result),
            ("parameters".into(), Value::list(parameters)),
        ];
        if let Some(path) = path {
            let reached = match semantic.values().follow(choice.header.site, path) {
                Known::Yes(leaves) => {
                    let values = semantic.values();
                    let reached: Vec<_> = leaves.into_iter().map(|leaf| values.values(leaf)).collect();
                    handle(semantic, values.combine(reached, false))
                }
                Known::Unknown => Value::Null,
            };
            fields.push(("at".into(), reached));
        }
        choices.push(Value::record(fields));
    }
    Known::Yes(Value::record(vec![
        ("uncertain".into(), Value::Bool(selection.uncertain)),
        ("choices".into(), Value::list(choices)),
    ]))
}

/// A `{file, node}` site's source, in any file of the program: `{text,
/// leading}` where `leading` is the text between the previous sibling (or
/// the parent's start) and the node (its comments, a keyword). Token and
/// pattern layer nodes, built only when some rule reads them, are no
/// siblings of a front end's node: which rules run never changes it.
/// Null when unavailable.
fn site_text(semantic: &Semantic<'_>, _: crate::names::question::Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    let Some((file, node)) = args.first().and_then(site_of) else { return Known::Yes(Value::Null) };
    semantic.world.note_raw_text(file, node);
    let (Some(tree), Some(text)) = (semantic.world.tree(file), semantic.world.text(file)) else { return Known::Unknown };
    let Some(data) = tree.nodes.get(node as usize) else { return Known::Yes(Value::Null) };
    let grammar = semantic.world.grammar();
    let native = |id: u32| grammar.matchers.get(tree.node(id).matcher as usize).and_then(|matcher| matcher.native);
    let structural = native(node).is_some();
    let before = tree.parent(node).map_or(0, |parent| {
        let siblings = tree.children(parent);
        siblings.iter().filter(|edge| !structural || native(edge.node).is_some_and(|kind| !kind.is_token()))
            .map(|edge| tree.node(edge.node)).filter(|sibling| sibling.end <= data.start)
            .map(|sibling| sibling.end).max().unwrap_or(tree.node(parent).start)
    });
    let slice = |from: u32, to: u32| text.get(from as usize..to as usize).map(str::to_owned);
    let (Some(own), Some(leading)) = (slice(data.start, data.end), slice(before.min(data.start), data.start)) else { return Known::Yes(Value::Null) };
    Known::Yes(Value::record(vec![("text".into(), Value::from(own)), ("leading".into(), Value::from(leading))]))
}

/// Whether the file of a `{file, node}` site spells the text anywhere: a file
/// that doesn't can't hold what a scan of it would look for.
fn site_mentions(semantic: &Semantic<'_>, _: crate::names::question::Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    let (Some((file, _)), Some(needle)) = (args.first().and_then(site_of), args.get(1)) else { return Known::Yes(Value::Null) };
    match semantic.world.text_mentions(file, &needle.text()) {
        Some(mentions) => Known::Yes(Value::Bool(mentions)),
        None => Known::Unknown,
    }
}

/// The children of a `{file, node}` site under one field, in any program
/// file, as sites (`site_record`); null when not a site or no such field.
fn site_field(semantic: &Semantic<'_>, _: crate::names::question::Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    use crate::names::question::NodeRef;
    let Some((file, node)) = args.first().and_then(site_of) else { return Known::Yes(Value::Null) };
    let Some(label) = args.get(1).and_then(|field| semantic.world.grammar().labels.get(&field.text())) else { return Known::Yes(Value::Null) };
    let Some(tree) = semantic.world.tree(file) else { return Known::Unknown };
    if tree.nodes.get(node as usize).is_none() { return Known::Yes(Value::Null) }
    let mut sites = Vec::new();
    for child in tree.fields(node, label) {
        let Some(site) = site_record(semantic, NodeRef { file, node: child }) else { return Known::Unknown };
        sites.push(site);
    }
    Known::Yes(Value::list(sites))
}

/// `{file, offset, end}` for a `{file, node}` site in any program file: `file`
/// is the path string, `offset`/`end` are byte offsets. Null when unavailable.
fn site_span(semantic: &Semantic<'_>, _: crate::names::question::Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    let Some((file, node)) = args.first().and_then(site_of) else { return Known::Yes(Value::Null) };
    let (Some(path), Some(tree)) = (semantic.world.path(file), semantic.world.tree(file)) else { return Known::Unknown };
    let Some(data) = tree.nodes.get(node as usize) else { return Known::Yes(Value::Null) };
    Known::Yes(Value::record(vec![
        ("file".into(), Value::from(path.to_string_lossy().replace('\\', "/"))),
        ("offset".into(), Value::Num(f64::from(data.start))),
        ("end".into(), Value::Num(f64::from(data.end))),
    ]))
}

/// The parent of a `{file, node}` site, in any program file, as a site;
/// null at the root or when not a site.
fn site_parent(semantic: &Semantic<'_>, _: crate::names::question::Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    use crate::names::question::NodeRef;
    let Some((file, node)) = args.first().and_then(site_of) else { return Known::Yes(Value::Null) };
    let Some(tree) = semantic.world.tree(file) else { return Known::Unknown };
    if tree.nodes.get(node as usize).is_none() { return Known::Yes(Value::Null) }
    let Some(parent) = tree.parent(node) else { return Known::Yes(Value::Null) };
    match site_record(semantic, NodeRef { file, node: parent }) {
        Some(site) => Known::Yes(site),
        None => Known::Unknown,
    }
}

/// The value a `{file, node}` declaration site unwraps to, as a handle
/// (read at the root frame, in any program file); null when not a site.
fn declaration_value(semantic: &Semantic<'_>, _: crate::names::question::Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    use crate::names::question::{FrameId, Leaf, NodeRef, Target};
    let Some((file, node)) = args.first().and_then(site_of) else { return Known::Yes(Value::Null) };
    match semantic.values().values(Leaf { target: Target::Node(NodeRef { file, node }), frame: FrameId::ROOT }) {
        NodeValue::Unknown => Known::Unknown,
        value => Known::Yes(handle(semantic, value)),
    }
}

/// One step of where a value comes from, read off the language's value
/// recipe: `{combine, sites}`. A reference's site is the declaration it
/// resolves to; union and intersection recipes list their parts
/// (`combine` is `union` / `intersection`, else `one`). Sites are `{file,
/// node, kind, name}`, `name` being the declared name when the site
/// declares one. `sites` is empty when the node holds its own value; the
/// whole answer is null when the recipe can't be followed (computed
/// values, products, calls).
fn sources(semantic: &Semantic<'_>, at: crate::names::question::Leaf) -> Known<Value<'static>> {
    use crate::names::question::Target;
    use crate::names::values::compile::Value as Recipe;
    let values = semantic.values();
    let mut recipe = match values.unwrap_recipe(at) {
        Known::Yes(Some(recipe)) => recipe,
        Known::Yes(None) => return Known::Yes(sources_record("one", Vec::new())),
        Known::Unknown => return Known::Unknown,
    };
    while let Recipe::Excludes { from: Some(inner), .. } = recipe { recipe = inner }
    let own = || Known::Yes(Vec::new());
    let (combine, leaves) = match recipe {
        Recipe::Current | Recipe::Excludes { from: None, .. } | Recipe::Traits(_) | Recipe::Text(_) => ("one", own()),
        Recipe::Union(parts) | Recipe::Intersection(parts) => {
            let mut all = Vec::new();
            for part in parts {
                match values.sites(at, part) {
                    Known::Yes(found) => all.extend(found),
                    Known::Unknown => return Known::Yes(Value::Null),
                }
            }
            (if matches!(recipe, Recipe::Union(_)) { "union" } else { "intersection" }, Known::Yes(all))
        }
        Recipe::Spread { intersection, value: None, .. } => (if *intersection { "intersection" } else { "union" }, values.sites(at, recipe)),
        Recipe::Path(_) | Recipe::Either(..) | Recipe::From(..) | Recipe::Scope { .. } => ("one", values.sites(at, recipe)),
        _ => return Known::Yes(Value::Null),
    };
    let Known::Yes(leaves) = leaves else { return Known::Yes(Value::Null) };
    let Known::Yes(at) = semantic.leaf(at) else { return Known::Unknown };
    let mut sites = Vec::new();
    for leaf in leaves {
        if !semantic.question.budget.step() { return Known::Unknown }
        if leaf.target == at.target { continue }
        let Target::Node(node) = leaf.target else { return Known::Yes(Value::Null) };
        let Some(site) = site_record(semantic, node) else { return Known::Unknown };
        if !sites.contains(&site) { sites.push(site) }
    }
    Known::Yes(sources_record(combine, sites))
}

fn sources_record(combine: &str, sites: Vec<Value<'static>>) -> Value<'static> {
    Value::record(vec![("combine".into(), Value::from(combine.to_string())), ("sites".into(), Value::list(sites))])
}

/// `{file, node, kind, name}` for a node of any program file.
pub(super) fn site_record(semantic: &Semantic<'_>, node: crate::names::question::NodeRef) -> Option<Value<'static>> {
    let tree = semantic.world.tree(node.file)?;
    let matcher = semantic.world.grammar().matchers.get(tree.nodes.get(node.node as usize)?.matcher as usize)?;
    Some(Value::record(vec![
        ("file".into(), Value::Num(f64::from(node.file))),
        ("node".into(), Value::Num(f64::from(node.node))),
        ("kind".into(), Value::from(matcher.name.clone())),
        ("name".into(), declared_name(semantic, node)),
    ]))
}

/// The name a node declares: itself when it is a declared name, else the
/// first name whose declaring node it is. Null for none or computed names.
fn declared_name(semantic: &Semantic<'_>, node: crate::names::question::NodeRef) -> Value<'static> {
    let Some(names) = semantic.world.names(node.file) else { return Value::Null };
    let name = if names.declared.contains_key(&node.node) && !names.implicit.contains_key(&node.node) {
        Some(node.node)
    } else {
        names.declared_by(node.node)
    };
    let Some(name) = name else { return Value::Null };
    match names.keys.get(&name) {
        Some(Some(key)) => Value::from(key.to_string()),
        Some(None) => Value::Null,
        None => {
            let text = semantic.world.tree(node.file).and_then(|tree| tree.nodes.get(name as usize))
                .zip(semantic.world.text(node.file))
                .and_then(|(data, text)| text.get(data.start as usize..data.end as usize));
            text.map_or(Value::Null, |text| Value::from(semantic.world.name_key(node.file, text).into_owned()))
        }
    }
}

/// A `{file, node}` site record's numbers.
pub(super) fn site_of(site: &Value<'static>) -> Option<(u32, u32)> {
    let Value::Record(fields) = site else { return None };
    let number = |name: &str| fields.iter().find(|(key, _)| &**key == name).and_then(|(_, value)| match value {
        Value::Num(n) if *n >= 0.0 && n.fract() == 0.0 && *n <= f64::from(u32::MAX) => Some(*n as u32),
        _ => None,
    });
    Some((number("file")?, number("node")?))
}

/// Where a `{file, node}` site's file comes from: `{path, kind, package}`
/// with kind `library`, `package` (package named) or `project`.
fn declaration_origin(semantic: &Semantic<'_>, _: crate::names::question::Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    use crate::names::modules::resolution::Origin;
    let Some((file, _)) = args.first().and_then(site_of) else { return Known::Yes(Value::Null) };
    let (Some(path), Known::Yes(origin)) = (semantic.world.path(file), semantic.world.origin(file)) else { return Known::Unknown };
    let (kind, package) = match origin {
        Origin::Library => ("library", Value::Null),
        Origin::Package(name) => ("package", Value::from(name.to_string())),
        Origin::Project => ("project", Value::Null),
    };
    Known::Yes(Value::record(vec![
        ("path".into(), Value::from(path.to_string_lossy().replace('\\', "/"))),
        ("kind".into(), Value::from(kind.to_string())),
        ("package".into(), package),
    ]))
}

fn site_value(site:crate::names::question::Leaf) -> Value<'static> {
    match site.target {
        crate::names::question::Target::Node(node) => Value::record(vec![
            ("file".into(), Value::Num(f64::from(node.file))),
            ("node".into(), Value::Num(f64::from(node.node))),
        ]),
        _ => Value::Null,
    }
}

fn header_sites_of(semantic: &Semantic<'_>, value: NodeValue, kind: crate::names::calls::InvokeKind) -> Known<Value<'static>> {
    let calls = semantic.calls();
    let Known::Yes(arms) = calls.headers(&value, kind) else { return Known::Unknown };
    let mut alternatives = Vec::with_capacity(arms.len());
    for arm in arms {
        let mut sites = Vec::with_capacity(arm.len());
        for header in arm {
            if !semantic.question.budget.step() { return Known::Unknown }
            sites.push(site_value(header.site));
        }
        alternatives.push(Value::list(sites));
    }
    Known::Yes(Value::list(alternatives))
}

fn headers_of(semantic: &Semantic<'_>, value: NodeValue, kind: crate::names::calls::InvokeKind) -> Known<Value<'static>> {
    let values = semantic.values();
    let calls = semantic.calls();
    let Known::Yes(arms) = calls.headers(&value, kind) else { return Known::Unknown };
    let mut alternatives = Vec::with_capacity(arms.len());
    for arm in arms {
        let mut headers = Vec::with_capacity(arm.len());
        for header in arm {
            if !semantic.question.budget.step() { return Known::Unknown }
            let parameters = match calls.parameters(header) {
                Known::Yes(parameters) => Value::list(parameters.into_iter().map(|parameter| handle(semantic, values.values(parameter))).collect()),
                Known::Unknown => Value::Null,
            };
            let (receiver, has_receiver) = match calls.receiver(header) {
                Known::Yes(Some(receiver)) => (handle(semantic, values.values(receiver)), Value::Bool(true)),
                Known::Yes(None) => (Value::Null, Value::Bool(false)),
                Known::Unknown => (Value::Null, Value::Null),
            };
            let result = calls.header_result(header).known().map_or(Value::Null, |result| handle(semantic, result));
            if semantic.question.budget.exhausted() { return Known::Unknown }
            headers.push(Value::record(vec![
                ("site".into(), site_value(header.site)),
                ("parameters".into(), parameters),
                ("receiver".into(), receiver),
                ("has_receiver".into(), has_receiver),
                ("result".into(), result),
            ]));
        }
        alternatives.push(Value::list(headers));
    }
    Known::Yes(Value::list(alternatives))
}

/// See [`crate::values::Values::own_member_free`].
fn own_member_free(semantic: &Semantic<'_>, at: crate::names::question::Leaf) -> Known<bool> {
    semantic.values().own_member_free(at)
}

const MAX_FRAME_DEPTH: usize = 24;

/// How many frames `frame` reads through (parents and references), counted
/// up to just past [`MAX_FRAME_DEPTH`].
fn frame_depth(semantic: &Semantic<'_>, frame: crate::names::question::FrameId) -> usize {
    let mut pending = vec![(frame, 0)];
    let mut reached: crate::fx_hash::FxHashMap<crate::names::question::FrameId, usize> = Default::default();
    let mut deepest = 0;
    while let Some((id, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        if deepest > MAX_FRAME_DEPTH { break }
        if reached.get(&id).is_some_and(|&seen| seen >= depth) { continue }
        reached.insert(id, depth);
        let Some(frame) = semantic.question.get(id) else { continue };
        pending.push((frame.parent, depth + 1));
        if let Some(through) = frame.through { pending.push((through.frame, depth + 1)) }
    }
    deepest
}

pub(super) fn key_value(key: &Key) -> Value<'static> {
    match key {
        Key::Text(text) => Value::from(text.to_string()),
        Key::Ordinal(index) => Value::Num(f64::from(*index)),
        Key::Symbol(node) => Value::record(vec![("symbol".into(), Value::record(vec![
            ("file".into(), Value::Num(f64::from(node.file))),
            ("node".into(), Value::Num(f64::from(node.node))),
        ]))]),
        Key::Domain(domain) => Value::record(vec![("domain".into(), Value::from(match domain {
            crate::config::ast::values::KeyDomain::Text => "text",
            crate::config::ast::values::KeyDomain::Ordinal => "ordinal",
            crate::config::ast::values::KeyDomain::Symbol => "symbol",
        }))]),
    }
}
