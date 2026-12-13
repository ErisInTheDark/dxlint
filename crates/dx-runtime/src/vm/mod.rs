//! Typed expressions lowered at config load, with packed per-file
//! attribute cells. Records and lists use config constants or evaluation
//! scratch; only attribute escapes become persistent file payloads.

use crate::config::ast::BinOp;
use crate::expr::{Builtin, CExpr, Each, FactOf, IsTest, NodeSel, Position, Relative, Value, MAX_CALL_DEPTH};
use crate::grammar::{FieldOne, Grammar, Tree, UserFn, ROOT, TEXT};
use std::sync::OnceLock;

mod records;
mod values;
pub use records::{Begin, FileVm};
pub use records::wall_atom;
pub use values::Config as Values;

pub use dx_ir::vm::{
    intern, Binder, EachKind, Handle, PositionRead, Region, Seq, SeqStage, V, VExpr,
    CELL_OFFSET_MASK, SCRATCH_TEXT,
};
pub(crate) use dx_ir::vm::text_fingerprint;

/// [`V`] as a [`Value`], with the host's tree and source for node texts.
pub fn to_value<'s>(v: V, h: &impl Host, source: &'s str) -> Value<'s> {
    match v {
        V::List(_) | V::Record(..) | V::Text(_) => with_view(h, &values::Arena::default(), |view| view.value(v, h.tree(), source)),
        scalar => scalar.value(h.tree(), source),
    }
}

/// `lowered` (of the rule `let` `e`) computed once per file, when `e` reads
/// only constants and options: per-node work that no node can change.
pub fn hoist(e: &CExpr, lowered: VExpr, functions: &[UserFn]) -> VExpr {
    fn closed(e: &CExpr, functions: &[UserFn], depth: u8) -> bool {
        let own = match e {
            CExpr::Const(_) | CExpr::Param(_) | CExpr::Opt(_) | CExpr::Template(_) | CExpr::Hole(..) | CExpr::List(_)
            | CExpr::Call(..) | CExpr::Not(_) | CExpr::Neg(_) | CExpr::Binary(..) | CExpr::If(..) | CExpr::Record(_)
            | CExpr::Key(..) | CExpr::Each(_) | CExpr::Bind(..) | CExpr::Nullish(..) | CExpr::NonEmpty(_)
            | CExpr::Member(..) | CExpr::Path(..) | CExpr::Test(..) | CExpr::TestDfa(..)
            | CExpr::Builtin(crate::expr::Builtin::File) => true,
            CExpr::UserCall(i, _) => depth > 0 && functions.get(*i as usize).and_then(|function| function.body.get())
                .is_some_and(|body| closed(body, functions, depth - 1)),
            _ => false,
        };
        if !own { return false }
        let mut holds = true;
        e.for_each_child(&mut |child| holds = holds && closed(child, functions, depth));
        holds
    }
    if matches!(lowered, VExpr::Const(_)) || !closed(e, functions, 8) { return lowered }
    VExpr::Hoisted(Box::new(lowered))
}

/// A short reading of a lowered expression, for the work census.
#[cfg(feature = "work")]
fn census_label(e: &VExpr, h: &impl Host, depth: u32) -> String {
    let of = |e: &VExpr| census_label(e, h, depth.saturating_sub(1));
    let args = |list: &[VExpr]| list.iter().map(of).collect::<Vec<_>>().join(", ");
    let function = |i: u32| h.grammar().functions.get(i as usize).map_or("?", |function| function.name.as_str()).to_owned();
    if depth == 0 { return "..".into() }
    match e {
            VExpr::Const(v) => format!("{v:?}"),
            VExpr::Attr(a) => format!(".{}", h.census_attr(*a)),
            VExpr::ParentAttr(a) => format!("parent.{}", h.census_attr(*a)),
            VExpr::Call(called, list) => format!("{}({})", called.name, args(list)),
            VExpr::QueryCall(id, _, list) => format!("?{}({})", h.query_spec(*id).map_or("?", |spec| spec.name), args(list)),
            VExpr::Trait(subject, _, quantifier, _) => format!("?trait {quantifier:?} {}", of(subject)),
            VExpr::Token(read, ..) => format!("Token.{read:?}"),
            VExpr::Fact { fact, .. } => format!("fact {}", crate::expr::facts::FACTS[*fact].name),
            VExpr::Builtin(builtin) => format!("Builtin.{builtin:?}"),
            VExpr::CallFn(i, list) | VExpr::Inlined(i, _, list) => format!("{}({})", function(*i), args(list)),
            VExpr::Binary(op, a, b) => format!("{} {op:?} {}", of(a), of(b)),
            VExpr::Not(a) => format!("!{}", of(a)),
            VExpr::If(c, ..) => format!("if {}", of(c)),
            VExpr::OnField(label, inner) => format!("field{label}.{}", of(inner)),
            VExpr::OnParent(inner) => format!("parent.{}", of(inner)),
            VExpr::OnAncestor(_, inner) => format!("ancestor.{}", of(inner)),
            VExpr::Contains(a, b) => format!("Contains({}, {})", of(a), of(b)),
            VExpr::Let(a, _, b) => format!("Let({}; {})", of(a), of(b)),
            VExpr::Member(a, key, _) => format!("{}.{key}", of(a)),
            VExpr::Key(a, key) => format!("{}[{key}]", of(a)),
            VExpr::Local(i) => format!("local{i}"),
            VExpr::Bound(i) => format!("bound{i}"),
            VExpr::Template(list) => format!("template({})", args(list)),
            VExpr::Position(a, read) => format!("position({}).{read:?}", of(a)),
            VExpr::Each(kind, _, body, _) => format!("{kind:?}(.. => {})", of(body)),
            other => {
                let text = format!("{other:?}");
                let cut = text.find(|c: char| !c.is_alphanumeric()).unwrap_or(text.len());
                text[..cut].to_owned()
            }
        }
}

/// `a op b` (`&&`, `||`) with its cheap terms first. Both give a boolean and
/// every term is pure, so order only decides what work a short circuit skips.
fn cheap_first(op: BinOp, a: VExpr, b: VExpr) -> VExpr {
    fn terms(op: BinOp, e: VExpr, into: &mut Vec<VExpr>) {
        match e {
            VExpr::Binary(inner, a, b) if inner == op => {
                terms(op, *a, into);
                terms(op, *b, into);
            }
            other => into.push(other),
        }
    }
    let mut all = Vec::new();
    terms(op, a, &mut all);
    terms(op, b, &mut all);
    let (cheap, rest): (Vec<VExpr>, Vec<VExpr>) = all.into_iter().partition(VExpr::is_cheap);
    cheap.into_iter().chain(rest)
        .reduce(|chain, term| VExpr::Binary(op, Box::new(chain), Box::new(term)))
        .expect("a binary expression has terms")
}

/// A rule's `when`s with the cheap ones first, for [`cheap_first`]'s reason;
/// `locals` are the rule's lowered `let`s.
pub fn cheap_conditions_first(conditions: Vec<VExpr>, locals: &[VExpr]) -> Vec<VExpr> {
    let cheap = |e: &VExpr| match e {
        VExpr::Local(local) => locals.get(usize::from(*local)).is_some_and(VExpr::is_cheap),
        VExpr::Not(inner) => matches!(&**inner, VExpr::Local(local) if locals.get(usize::from(*local)).is_some_and(VExpr::is_cheap)) || inner.is_cheap(),
        other => other.is_cheap(),
    };
    let (first, rest): (Vec<VExpr>, Vec<VExpr>) = conditions.into_iter().partition(|e| cheap(e));
    first.into_iter().chain(rest).collect()
}

#[derive(Clone)]
enum Lowered {
    V(VExpr),
    Seq(Seq),
    /// A parameter the VM has no value for (a rule's `each` item).
    Unbound,
}

/// What lowering reads: the config's `fn`s, and for rule conditions the
/// rule's `let`s.
struct Scope<'a, 'v> {
    functions: &'a [UserFn],
    locals: &'a [CExpr],
    values: &'v std::cell::RefCell<&'v mut Values>,
}

/// Whether `fn` `body` inlined at a call ([`VExpr::Inlined`]) evaluates just
/// what the call does: it calls no `fn` itself (so arguments and body run at
/// the call's depth either way), and reads each of its `arity` parameters
/// exactly once where it always evaluates it (not in a branch, a
/// short-circuit's right side or a lambda). Then an argument stays a view
/// (`children.x` is walked, not collected) and no frame is built.
fn inlinable(body: &CExpr, arity: u16) -> bool {
    fn count(e: &CExpr, eager: bool, uses: &mut [u8]) -> bool {
        match e {
            CExpr::UserCall(..) => return false,
            CExpr::Param(d) => {
                return match uses.get_mut(usize::from(*d)) {
                    Some(n) => {
                        *n = n.saturating_add(1);
                        eager && *n == 1
                    }
                    None => true,
                };
            }
            _ => {}
        }
        // Children from this index on are evaluated conditionally or repeatedly.
        let lazy_from = match e {
            CExpr::If(..) | CExpr::Binary(BinOp::And | BinOp::Or, ..) | CExpr::Nullish(..) | CExpr::Coalesce(..) | CExpr::Walk(..) => 1,
            CExpr::Each(stage) => 1 + stage.args.len(),
            _ => usize::MAX,
        };
        let (mut ok, mut at) = (true, 0);
        e.for_each_child(&mut |child| {
            ok &= count(child, eager && at < lazy_from, uses);
            at += 1;
        });
        ok
    }
    let mut uses = vec![0u8; usize::from(arity)];
    count(body, true, &mut uses) && uses.iter().all(|&n| n == 1)
}

/// The typed form of an attribute definition.
pub fn lower(e: &CExpr, functions: &[UserFn], values: &mut Values) -> VExpr {
    let values = std::cell::RefCell::new(values);
    scalar(e, &Scope { functions, locals: &[], values: &values }, &[], 0)
}

/// The typed form of a rule condition, `let` or clause; the rule's `let`s
/// are read from their [`Session`] slots. With `item`, the rule's `each`
/// item is frame slot 0 (its lambdas count from 1).
pub fn lower_condition(e: &CExpr, functions: &[UserFn], locals: &[CExpr], values: &mut Values, item: bool) -> VExpr {
    let values = std::cell::RefCell::new(values);
    let args: &[Lowered] = if item { &[Lowered::V(VExpr::Bound(0))] } else { &[] };
    scalar(e, &Scope { functions, locals, values: &values }, args, u16::from(item))
}

fn scalar(e: &CExpr, g: &Scope<'_, '_>, args: &[Lowered], bound: u16) -> VExpr {
    match lower_in(e, g, args, bound) {
        Ok(Lowered::V(v)) => v,
        Ok(Lowered::Seq(s)) => VExpr::Collect(Box::new(s)),
        _ => invalid(e, g),
    }
}

/// `e` as a list the VM can walk.
fn seq(e: &CExpr, g: &Scope<'_, '_>, args: &[Lowered], bound: u16) -> Seq {
    match lower_in(e, g, args, bound) {
        Ok(Lowered::Seq(s)) => s,
        Ok(Lowered::V(VExpr::Field(label))) => Seq::Nodes { children: false, label, item: Box::new(VExpr::Text) },
        Ok(Lowered::V(VExpr::OnField(label, item))) => Seq::Nodes { children: false, label, item },
        Ok(Lowered::V(v)) => Seq::Value(Box::new(v)),
        _ => Seq::Value(Box::new(invalid(e, g))),
    }
}

fn invalid(e: &CExpr, g: &Scope<'_, '_>) -> VExpr {
    g.values.borrow_mut().lowering_errors.push(format!("expression cannot lower to the VM: {e:?}"));
    VExpr::Const(V::Null)
}

/// `args` with `arity` parameters at `param` bound from frame slot `bound`
/// (the rule's `each` item and other unknown parameters below stay unbound).
fn bind_params(args: &[Lowered], param: u16, arity: u16, bound: u16) -> Vec<Lowered> {
    let mut inner = args.to_vec();
    inner.resize(param as usize, Lowered::Unbound);
    inner.extend((0..arity).map(|i| Lowered::V(VExpr::Bound(bound + i))));
    inner
}

/// The `x` of `type_of(x) == "null"`, either way round.
fn null_test<'a>(a: &'a CExpr, b: &'a CExpr) -> Option<&'a CExpr> {
    match (a, b) {
        (CExpr::Call(f, x), CExpr::Const(Value::Str(s))) | (CExpr::Const(Value::Str(s)), CExpr::Call(f, x))
            if f.name == "type_of" && &**s == "null" && x.len() == 1 => Some(&x[0]),
        _ => None,
    }
}

/// `position(offset).key`: the offset and the key's index.
fn position_key<'a>(base: &'a CExpr, key: &str) -> Option<(&'a CExpr, u8)> {
    let CExpr::Position(offset) = base else { return None };
    Some((offset, Position::KEYS.iter().position(|k| *k == key)? as u8))
}

fn constant(v: &Value) -> Option<V> {
    Some(match v {
        Value::Null => V::Null,
        Value::Bool(b) => V::Bool(*b),
        Value::Num(n) => V::Num(*n),
        Value::Str(s) => V::Str(intern(s)),
        _ => return None,
    })
}

fn lower_in<'a>(e: &'a CExpr, g: &Scope<'a, '_>, args: &[Lowered], bound: u16) -> Result<Lowered, &'a CExpr> {
    let boxed = |e: &'a CExpr| -> Result<Box<VExpr>, &'a CExpr> { Ok(Box::new(scalar(e, g, args, bound))) };
    let boxed_seq = |e: &'a CExpr| -> Result<Box<Seq>, &'a CExpr> { Ok(Box::new(seq(e, g, args, bound))) };
    let all = |items: &'a [CExpr]| -> Box<[VExpr]> { items.iter().map(|v| scalar(v, g, args, bound)).collect() };
    Ok(Lowered::V(match e {
        CExpr::Const(v) => VExpr::Const(g.values.borrow_mut().constant(v).ok_or(e)?),
        CExpr::List(items) => {
            let items = all(items);
            match g.values.borrow_mut().constant_items(&items) {
                Some(handle) => VExpr::Const(V::List(handle)),
                None => VExpr::List(items),
            }
        }
        CExpr::Record(entries) => {
            let shape = g.values.borrow_mut().shape(entries.iter().map(|(key, _)| key.clone())).ok_or(e)?;
            let items: Box<[VExpr]> = entries.iter().map(|(_, v)| scalar(v, g, args, bound)).collect();
            match g.values.borrow_mut().constant_items(&items) {
                Some(handle) => VExpr::Const(V::Record(shape, handle)),
                None => VExpr::Record(shape, items),
            }
        }
        // `position(x).line`: only the key read, no record built.
        CExpr::Key(base, key) if position_key(base, key).is_some() => {
            let (offset, at) = position_key(base, key).expect("matched");
            VExpr::Position(boxed(offset)?, PositionRead::Key(at))
        }
        CExpr::Member(base, key, _) if position_key(base, key).is_some() => {
            let (offset, at) = position_key(base, key).expect("matched");
            VExpr::Position(boxed(offset)?, PositionRead::Key(at))
        }
        CExpr::Key(base, key) => VExpr::Key(boxed(base)?, key.clone()),
        CExpr::Member(base, key, part) => VExpr::Member(boxed(base)?, key.to_string().into(),
            part.as_deref().map(boxed).transpose()?),
        CExpr::Path(base, keys, parts) => VExpr::Path(boxed(base)?, keys.iter().map(|k| k.to_string().into()).collect(),
            parts.iter().map(|part| part.as_ref().map(|e| scalar(e, g, args, bound))).collect()),
        CExpr::Hole(inner, _) => return lower_in(inner, g, args, bound),
        CExpr::Param(d) => match args.get(*d as usize) {
            Some(Lowered::Unbound) | None => return Err(e),
            Some(lowered) => return Ok(lowered.clone()),
        },
        CExpr::Attr(a) => VExpr::Attr(*a),
        CExpr::ParentAttr(a) => VExpr::ParentAttr(*a),
        CExpr::Fact(fact, of) => {
            g.values.borrow_mut().register_fact(*fact).ok_or(e)?;
            VExpr::Fact { fact: *fact, of: *of }
        }
        CExpr::FactCall(fact, call_args, receiver) => {
            g.values.borrow_mut().register_fact(*fact).ok_or(e)?;
            VExpr::FactCall { fact: *fact, args: all(call_args), receiver: receiver.as_deref().map(boxed).transpose()? }
        }
        CExpr::FieldElse(label, inner) => VExpr::FieldElse(*label, boxed(inner)?),
        CExpr::Relative(Relative::Children, inner) => {
            return Ok(Lowered::Seq(Seq::Nodes { children: true, label: 0, item: boxed(inner)? }));
        }
        CExpr::Relative(relative, inner) => VExpr::OnSibling(*relative == Relative::Next, boxed(inner)?),
        CExpr::Each(stage) => {
            let arity = u16::from(stage.arity);
            let inner = bind_params(args, stage.depth, arity, bound);
            let body = || -> Result<Box<VExpr>, &'a CExpr> { Ok(Box::new(scalar(&stage.body, g, &inner, bound + arity))) };
            let bind = Binder { slot: bound, indexed: stage.arity == 2 };
            let of = boxed_seq(&stage.input)?;
            return Ok(match (stage.kind, stage.args.as_slice()) {
                (Each::Fold | Each::Scan, [init]) => Lowered::V(VExpr::Fold { of, init: Some(boxed(init)?), body: body()?, slot: bound, states: stage.kind == Each::Scan }),
                (Each::Reduce, []) => Lowered::V(VExpr::Fold { of, init: None, body: body()?, slot: bound, states: false }),
                (Each::Zip, [other]) => Lowered::Seq(Seq::Zip(of, boxed_seq(other)?, body()?, bound)),
                (Each::FlatMap, []) => Lowered::Seq(Seq::FlatMap(of, Box::new(seq(&stage.body, g, &inner, bound + arity)), bind)),
                (Each::SortBy, []) => Lowered::Seq(Seq::SortBy(of, body()?, bind)),
                (kind, []) => {
                    let body = body()?;
                    let stage = match kind {
                        Each::Filter => Some(SeqStage::Filter),
                        Each::Map => Some(SeqStage::Map),
                        Each::TakeWhile => Some(SeqStage::TakeWhile),
                        Each::SkipWhile => Some(SeqStage::SkipWhile),
                        Each::UniqueBy => Some(SeqStage::UniqueBy),
                        _ => None,
                    };
                    if let Some(stage) = stage {
                        Lowered::Seq(Seq::Stage(stage, of, body, bind))
                    } else {
                        Lowered::V(match kind {
                            Each::Find => VExpr::Each(EachKind::Find, of, body, bind),
                            Each::FindLast => VExpr::Each(EachKind::FindLast, of, body, bind),
                            Each::All => VExpr::Each(EachKind::All, of, body, bind),
                            Each::Any => VExpr::Each(EachKind::Any, of, body, bind),
                            Each::MinBy | Each::MaxBy => VExpr::Pick { max: kind == Each::MaxBy, of, key: body, bind },
                            Each::GroupBy => {
                                let shape = g.values.borrow_mut().shape(["key".into(), "items".into()].into_iter()).ok_or(e)?;
                                VExpr::GroupBy { of, key: body, bind, shape }
                            }
                            Each::Partition => {
                                let shape = g.values.borrow_mut().shape(["yes".into(), "no".into()].into_iter()).ok_or(e)?;
                                VExpr::Partition { of, test: body, bind, shape }
                            }
                            _ => return Err(e),
                        })
                    }
                }
                _ => return Err(e),
            });
        }
        CExpr::Bind(value, param, body) => {
            let mut inner = bind_params(args, *param, 0, bound);
            let value = lower_in(value, g, args, bound)?;
            return Ok(match value {
                // A sequence stays a view: walked again where it is used.
                Lowered::Seq(s) => {
                    inner.push(Lowered::Seq(s));
                    match lower_in(body, g, &inner, bound) {
                        Ok(lowered @ (Lowered::V(_) | Lowered::Seq(_))) => lowered,
                        _ => return Err(body),
                    }
                }
                Lowered::V(v) => {
                    inner.push(Lowered::V(VExpr::Bound(bound)));
                    match lower_in(body, g, &inner, bound + 1) {
                        Ok(Lowered::Seq(s)) => Lowered::Seq(Seq::Let(Box::new(v), bound, Box::new(s))),
                        Ok(Lowered::V(b)) => Lowered::V(VExpr::Let(Box::new(v), bound, Box::new(b))),
                        _ => return Err(body),
                    }
                }
                Lowered::Unbound => return Err(e),
            });
        }
        // `[...x]` and `.nodes` remain list views, including pipeline seeds.
        CExpr::Binary(BinOp::Concat, a, b) if matches!(&**a, CExpr::Const(Value::List(items)) if items.is_empty()) => {
            return Ok(Lowered::Seq(seq(b, g, args, bound)));
        }
        CExpr::Binary(op @ (BinOp::Eq | BinOp::Ne), a, b) if null_test(a, b).is_some() => {
            let test = VExpr::IsNull(boxed(null_test(a, b).expect("matched"))?);
            if *op == BinOp::Eq { test } else { VExpr::Not(Box::new(test)) }
        }
        // Kind-only tests on a value, and kind/field tests on this node or
        // its parent, have direct forms; the rest test the value generally.
        CExpr::Is(subject, tests)
            if !matches!(&**subject, CExpr::Builtin(Builtin::Node | Builtin::Parent)) && tests.iter().all(|t| matches!(t, IsTest::Kind(_))) =>
        {
            let kinds: Vec<u32> = tests.iter().flat_map(|t| match t { IsTest::Kind(ids) => ids.clone(), _ => Vec::new() }).collect();
            VExpr::IsValue(boxed(subject)?, kinds.into())
        }
        CExpr::Is(subject, tests)
            if matches!(&**subject, CExpr::Builtin(Builtin::Node | Builtin::Parent))
                && tests.iter().all(|t| matches!(t, IsTest::Kind(_)) || matches!(t, IsTest::Field(..)) && matches!(&**subject, CExpr::Builtin(Builtin::Node))) =>
        {
            let parent = matches!(&**subject, CExpr::Builtin(Builtin::Parent));
            let kinds: Vec<u32> = tests.iter().flat_map(|t| match t { IsTest::Kind(ids) => ids.clone(), _ => Vec::new() }).collect();
            let mut merged: Vec<(u16, Vec<u32>)> = Vec::new();
            for t in tests {
                if let IsTest::Field(ids, label) = t {
                    match merged.iter_mut().find(|(l, _)| *l == *label) {
                        Some((_, existing)) => {
                            for &id in ids {
                                if !existing.contains(&id) { existing.push(id); }
                            }
                        }
                        None => merged.push((*label, ids.clone())),
                    }
                }
            }
            merged.sort_unstable_by_key(|(label, _)| *label);
            let fields: Vec<(u16, Box<[u32]>)> = merged.into_iter().map(|(l, ids)| (l, ids.into())).collect();
            let kinds = (!kinds.is_empty()).then(|| VExpr::Is { parent, kinds: kinds.into() });
            let fields = match fields.len() {
                0 => None,
                1 => fields.into_iter().next().map(|(label, ids)| VExpr::InField(ids, label)),
                _ => Some(VExpr::InFields(fields.into())),
            };
            match (kinds, fields) {
                (Some(a), Some(b)) => VExpr::Binary(BinOp::Or, Box::new(a), Box::new(b)),
                (Some(one), None) | (None, Some(one)) => one,
                (None, None) => return Err(e),
            }
        }
        CExpr::Is(subject, tests) => VExpr::IsTests(boxed(subject)?, tests.clone().into()),
        CExpr::Trait(subject, quantifier, mask) => {
            let (subject, path) = match subject.as_ref() {
                CExpr::Semantic(subject, path) => (subject.as_ref(), path.clone()),
                subject => (subject, crate::names::Value::Path(Vec::new())),
            };
            VExpr::Trait(boxed(subject)?, path, *quantifier, *mask)
        }
        CExpr::Semantic(..) => return Err(e),
        CExpr::QueryCall(id, handle, call_args) => VExpr::QueryCall(*id, *handle, all(call_args)),
        CExpr::Test(value, _) | CExpr::TestDfa(value, _) => VExpr::Pattern(boxed(value)?, Box::new(e.clone())),
        CExpr::Ancestor(matcher, field) => VExpr::Ancestor(*matcher, *field),
        CExpr::Binary(op @ (BinOp::Eq | BinOp::Ne), a, b) if matches!((&**a, &**b), (CExpr::Field(_), CExpr::Const(Value::Null)) | (CExpr::Const(Value::Null), CExpr::Field(_))) => {
            let ((CExpr::Field(label), _) | (_, CExpr::Field(label))) = (&**a, &**b) else { return Err(e) };
            let present = VExpr::FieldPresent(*label);
            if *op == BinOp::Ne { present } else { VExpr::Not(Box::new(present)) }
        }
        CExpr::Binary(op @ (BinOp::And | BinOp::Or), a, b) => cheap_first(*op, *boxed(a)?, *boxed(b)?),
        CExpr::Binary(op, a, b) => VExpr::Binary(*op, boxed(a)?, boxed(b)?),
        CExpr::Not(inner) => VExpr::Not(boxed(inner)?),
        CExpr::Neg(inner) => VExpr::Neg(boxed(inner)?),
        CExpr::If(c, a, b) => VExpr::If(boxed(c)?, boxed(a)?, boxed(b)?),
        CExpr::Call(f, call_args) => match (f.name, call_args.as_slice()) {
            ("count", [CExpr::Field(label)]) => VExpr::FieldCount(*label),
            ("count", [list]) => VExpr::Count(boxed_seq(list)?),
            ("first", [list]) => VExpr::First(boxed_seq(list)?),
            ("last", [list]) => VExpr::Last(boxed_seq(list)?),
            ("sum", [list]) => VExpr::Sum(boxed_seq(list)?),
            ("nonempty", [value]) => VExpr::NonEmpty(boxed(value)?),
            ("take", [list, n]) => return Ok(Lowered::Seq(Seq::Take(boxed_seq(list)?, boxed(n)?))),
            ("drop", [list, n]) => return Ok(Lowered::Seq(Seq::Drop(boxed_seq(list)?, boxed(n)?))),
            ("concat", [a, b]) => return Ok(Lowered::Seq(Seq::Concat(boxed_seq(a)?, boxed_seq(b)?))),
            ("unique", [list]) => return Ok(Lowered::Seq(Seq::Unique(boxed_seq(list)?))),
            // A list view reverses in place; text goes to the function.
            ("reverse", [list]) => match lower_in(list, g, args, bound)? {
                Lowered::Seq(s) => return Ok(Lowered::Seq(Seq::Reverse(Box::new(s)))),
                Lowered::V(v) => VExpr::Call(f, Box::new([v])),
                Lowered::Unbound => return Err(e),
            },
            ("get", [record, key]) => VExpr::Get(boxed(record)?, boxed(key)?),
            ("contains", [haystack, needle]) => VExpr::Contains(boxed(haystack)?, boxed(needle)?),
            ("re_test", [text, CExpr::Const(Value::Str(pattern))]) if crate::expr::re::compile(pattern).is_ok() => {
                VExpr::ReTest(boxed(text)?, intern(pattern))
            }
            ("starts_with", [text, prefix]) => VExpr::StartsWith(boxed(text)?, boxed(prefix)?),
            ("ends_with", [text, suffix]) => VExpr::EndsWith(boxed(text)?, boxed(suffix)?),
            _ => VExpr::Call(f, all(call_args)),
        },
        CExpr::Builtin(b) => match b {
            Builtin::Node => VExpr::Node,
            Builtin::Text => VExpr::Text,
            Builtin::Parent => VExpr::Parent,
            Builtin::Offset => VExpr::Offset,
            Builtin::EndOffset => VExpr::EndOffset,
            Builtin::Index => VExpr::Index,
            Builtin::Line => VExpr::Line,
            other => VExpr::Builtin(*other),
        },
        CExpr::Opt(index) => VExpr::Option(*index),
        CExpr::Dbg(inner, label) => VExpr::Debug(boxed(inner)?, label.clone().into()),
        CExpr::Position(offset) => {
            let shape = g.values.borrow_mut().shape(Position::KEYS.iter().map(|&key| key.into())).ok_or(e)?;
            VExpr::Position(boxed(offset)?, PositionRead::Whole(shape))
        }
        CExpr::Containing(sel) => VExpr::Containing(sel.clone()),
        CExpr::NodeAt(offset) => VExpr::NodeAt(boxed(offset)?),
        CExpr::Token(read, inner, pairs) => {
            let shape = g.values.borrow_mut().shape(["text", "start", "end", "node"].into_iter().map(crate::expr::value::Key::from)).ok_or(e)?;
            VExpr::Token(*read, boxed(inner)?, match pairs {
                Some(pairs) => Some(boxed(pairs)?),
                None => None,
            }, shape)
        }
        CExpr::OwnChild(last, kinds, inner) => VExpr::OwnChild(*last, kinds.clone().into(), boxed(inner)?),
        CExpr::OnAncestor(matcher, inner) => VExpr::OnAncestor(*matcher, boxed(inner)?),
        CExpr::KindName(inner) => VExpr::KindName(boxed(inner)?),
        CExpr::Template(parts) => {
            let parts = all(parts);
            match &*parts {
                [VExpr::Const(V::Str(text))] => VExpr::Const(V::Str(*text)),
                _ => VExpr::Template(parts),
            }
        }
        CExpr::Overlapping(sel, range) => {
            let range = range.as_deref().map(|(from, to)| Box::new((scalar(from, g, args, bound), scalar(to, g, args, bound))));
            return Ok(Lowered::Seq(Seq::Overlapping(sel.clone(), range)));
        }
        CExpr::Descendants(sel) => return Ok(Lowered::Seq(Seq::Descendants(sel.clone()))),
        CExpr::DescendantsOf(sel, receiver) => return Ok(Lowered::Seq(Seq::DescendantsOf(sel.clone(), boxed(receiver)?))),
        CExpr::Walk(roots, param, body) => {
            let inner = bind_params(args, *param, 1, bound);
            let next = seq(body, g, &inner, bound + 1);
            return Ok(Lowered::Seq(Seq::Walk(boxed_seq(roots)?, Box::new(next), bound)));
        }
        CExpr::Field(label) => VExpr::Field(*label),
        CExpr::OnField(label, inner) => VExpr::OnField(*label, boxed(inner)?),
        CExpr::OnParent(inner) => VExpr::OnParent(boxed(inner)?),
        CExpr::FieldAttr(label, a) => VExpr::OnField(*label, Box::new(VExpr::Attr(*a))),
        CExpr::ParentField(label) => VExpr::OnParent(Box::new(VExpr::Field(*label))),
        CExpr::Coalesce(a, b) => VExpr::Coalesce(boxed(a)?, boxed(b)?),
        CExpr::Nullish(a, b) => VExpr::Nullish(boxed(a)?, boxed(b)?),
        CExpr::NonEmpty(value) => VExpr::NonEmpty(boxed(value)?),
        // A rule's `let`: its own slot in the rule's session.
        CExpr::Local(i) if (*i as usize) < g.locals.len() => VExpr::Local(*i),
        // Inlined only where that evaluates exactly what the call would
        // ([`inlinable`]): inlining a body that reads a parameter twice
        // copies the argument into every use, nested calls multiplying it.
        CExpr::UserCall(i, call_args) => {
            let f = g.functions.get(*i as usize).ok_or(e)?;
            let body = f.body.get().ok_or(e)?;
            let arity = u16::try_from(f.arity).map_err(|_| e)?;
            if call_args.len() == f.arity && inlinable(body, arity) {
                let lowered: Vec<Lowered> =
                    call_args.iter().map(|arg| lower_in(arg, g, args, bound)).collect::<Result<_, _>>()?;
                let inner = Scope { functions: g.functions, locals: &[], values: g.values };
                // A body that is a list view stays a call: inlined, it would
                // escape the depth check.
                match lower_in(body, &inner, &lowered, bound) {
                    Ok(Lowered::V(v)) => return Ok(Lowered::V(VExpr::Inlined(*i, Box::new(v), all(call_args)))),
                    Err(e) => return Err(e),
                    Ok(_) => {}
                }
            }
            let begun = g.values.borrow_mut().begin_function(*i);
            if begun {
                let start = g.values.borrow().lowering_errors.len();
                let params: Vec<Lowered> = (0..arity).map(|p| Lowered::V(VExpr::Bound(p))).collect();
                let lowered = scalar(body, &Scope { functions: g.functions, locals: &[], values: g.values }, &params, arity);
                let mut values = g.values.borrow_mut();
                if values.lowering_errors.len() > start {
                    values.reject_function(*i, &f.name, start);
                } else {
                    values.set_function(*i, lowered);
                }
            } else {
                let mut values = g.values.borrow_mut();
                if let Some(error) = values.function_error(*i).map(str::to_owned) {
                    values.lowering_errors.push(error);
                }
            }
            VExpr::CallFn(*i, all(call_args))
        }
        _ => return Err(e),
    }))
}

/// What evaluation needs from its surroundings.
pub trait Host {
    fn tree(&self) -> &Tree;
    fn grammar(&self) -> &Grammar;
    fn source(&self) -> &str;
    fn lines(&self) -> &crate::line_index::LineIndex;
    /// An attribute on a node through the VM; `None` gives up on the VM.
    fn attr(&self, node: u32, attr: u16) -> Option<V>;
    #[cfg(feature = "work")]
    fn census_attr(&self, attr: u16) -> String { attr.to_string() }
    /// A native fact read on a node, when its value is one the VM holds.
    fn fact(&self, node: u32, fact: usize, of: FactOf) -> Option<V>;
    fn fact_call(&self, _node: u32, _fact: usize, _args: Vec<Value<'static>>) -> Option<V> { None }
    fn facts_available(&self) -> bool { true }
    fn local(&self, _node: u32, _local: u16) -> Option<V> { None }
    fn values(&self) -> &Values;
    fn file_vm(&self) -> Option<&FileVm> { None }
    /// A built-in variable on a node.
    fn builtin(&self, _node: u32, _builtin: Builtin) -> Option<Value<'_>> { None }
    fn query(&self, _node: u32, _subject: &crate::names::Value, _quantifier: dx_ir::ops::Quantifier, _mask: u64) -> Option<bool> { None }
    fn query_function(&self, _node: u32, _query: dx_ir::expr::QueryId, _args: &[Value<'static>]) -> Option<Value<'static>> { None }
    fn query_handle(&self, _handle: crate::names::question::Handle, _query: dx_ir::expr::HandleId, _args: &[Value<'static>]) -> Option<Value<'static>> { None }
    /// What a query function is, for census labels.
    fn query_spec(&self, _query: dx_ir::expr::QueryId) -> Option<&'static dx_ir::expr::QuerySpec> { None }
    fn option(&self, _index: usize) -> Option<Value<'_>> { None }
    fn debug(&self, _node: u32, _label: &str, _value: &Value) {}
    /// `position(offset)`.
    fn position(&self, _offset: f64) -> Option<Position> { None }
    /// `overlapping(sel)` from a node, over the node or clamped offsets.
    fn overlapping(&self, _node: u32, _sel: &NodeSel, _range: Option<(f64, f64)>) -> Option<Vec<u32>> { None }
    /// `containing(sel)` from a node.
    fn containing(&self, _node: u32, _sel: &NodeSel) -> Option<Option<u32>> { None }
    /// `descendants(sel)` under `node`, in source order.
    fn descendants<'s>(&'s self, node: u32, sel: &NodeSel) -> impl Iterator<Item = u32> + 's {
        sel.descendants(self.tree(), node)
    }
    /// The file's language, for `is .lang`.
    fn lang(&self) -> usize { 0 }
    /// The front end's code tokens for `token(...)`; none without one.
    fn tokens(&self) -> Option<std::rc::Rc<crate::grammar::frontend::Tokens>> { None }
    /// Whether `text` passes a pattern test ([`CExpr::Test`]/[`CExpr::TestDfa`]).
    fn pattern(&self, _test: &CExpr, _text: &str) -> Option<bool> { None }
    /// `--profile` counters, when collected.
    fn profile(&self) -> Option<&dx_core::profile::Profile> { None }
}

/// The handle a rule value carries, if it is one: the opaque record the
/// semantic layer's handle form reads a value subject through.
fn handle_of(value: &Value<'_>) -> Option<crate::names::question::Handle> {
    let Value::Record(fields) = value else { return None };
    let [(key, Value::Num(number))] = &fields[..] else { return None };
    if &**key != "value_handle" { return None }
    crate::names::question::Handle::from_number(*number)
}

/// `DXLINT_VM_STATS`: count delegated runs per site.
pub fn stats() -> bool {
    static STATS: OnceLock<bool> = OnceLock::new();
    *STATS.get_or_init(|| std::env::var_os("DXLINT_VM_STATS").is_some_and(|value| !value.is_empty()))
}

fn parent_layer(tree: &Tree, node: u32) -> Option<u32> {
    let mut p = tree.parent(node);
    while let Some(id) = p.filter(|&id| tree.is_text(id)) {
        p = tree.parent(id);
    }
    p
}

#[inline]
fn is_a(g: &Grammar, m: u32, kinds: &[u32]) -> bool {
    if m == ROOT || m == TEXT { return false }
    match kinds {
        [k] => g.is_a(m, *k),
        _ => kinds.iter().any(|&k| g.is_a(m, k)),
    }
}

/// An evaluated value and the scratch holding its temporary payloads.
pub struct Evaluated {
    pub value: V,
    scratch: values::Arena,
}

fn with_view<R>(h: &impl Host, scratch: &values::Arena, run: impl FnOnce(&values::View<'_>) -> R) -> R {
    let file = h.file_vm().map(|vm| vm.values.borrow());
    let empty = values::Arena::default();
    run(&values::View { config: h.values(), scratch, file: file.as_deref().unwrap_or(&empty) })
}

impl Evaluated {
    #[cfg(test)]
    pub fn truthy(&self, h: &impl Host) -> bool {
        match self.value {
            V::List(_) | V::Record(..) | V::Text(_) => with_view(h, &self.scratch, |view| view.truthy(self.value, h.tree())),
            scalar => scalar.truthy(h.tree()),
        }
    }
    pub fn value<'s>(&self, h: &impl Host, source: &'s str) -> Value<'s> {
        with_view(h, &self.scratch, |view| view.value(self.value, h.tree(), source))
    }
    pub fn persist(self, file: &FileVm) -> Option<V> {
        match self.value {
            V::List(handle) | V::Record(_, handle) if handle.is_scratch() => {
                file.packing(self.scratch.try_promote(self.value, &mut file.values.borrow_mut()))
            }
            V::Text(handle) if handle & values::SCRATCH_TEXT != 0 => file.packing(self.scratch.try_promote(self.value, &mut file.values.borrow_mut())),
            value => Some(value),
        }
    }
}

struct Runtime<'h, H> {
    host: &'h H,
    /// The rule's node, where its `let`s are read.
    home: u32,
    locals: &'h [VExpr],
    calls: std::cell::Cell<u32>,
    watch: std::cell::Cell<Option<(V, &'static str)>>,
    watch_hit: std::cell::Cell<bool>,
    spare: Option<Box<Spare>>,
}

#[derive(Clone)]
enum LocalSlot {
    Unset,
    Busy,
    Failed(Box<str>),
    Ready(V),
}

/// One rule run on one node: its conditions share evaluation scratch and
/// each lowered `let`, computed at most once. Its buffers come from (and
/// return to) the file's pool, so runs allocate only while they grow.
pub struct Session<'h, H: Host> {
    runtime: Runtime<'h, H>,
}

/// A finished run's buffers, kept by the file for the next run.
#[derive(Default)]
pub(crate) struct Spare {
    scratch: std::cell::RefCell<values::Arena>,
    local_values: std::cell::RefCell<Vec<LocalSlot>>,
    frames: std::cell::RefCell<Vec<Vec<V>>>,
    frame: std::cell::RefCell<Vec<V>>,
}

impl<'h, H: Host> Session<'h, H> {
    pub fn new(host: &'h H, node: u32, locals: &'h [VExpr]) -> Self {
        let spare = host.file_vm().and_then(|vm| vm.spare.borrow_mut().pop()).unwrap_or_default();
        Session { runtime: Runtime::with_spare(host, node, locals, spare) }
    }

    /// `e` on the rule's node with the rule's `each` item (if any) in frame
    /// slot 0.
    fn run(&self, e: &VExpr, item: Option<V>) -> Option<V> {
        if let Some(vm) = self.runtime.host.file_vm() { vm.clear_error(); }
        let mut f = self.runtime.spare().frame.borrow_mut();
        f.clear();
        if let Some(item) = item { f.push(item); }
        ev(&self.runtime, self.runtime.home, e, &mut f)
    }

    /// Whether `e` holds on the rule's node, with the rule's `each` item (if
    /// any) in frame slot 0.
    pub fn holds(&self, e: &VExpr, item: Option<V>) -> Option<bool> {
        let v = self.run(e, item)?;
        Some(self.runtime.truthy(v))
    }

    /// Whether `e` holds on `node`, for one session serving many nodes
    /// (name conditions): its scratch is cleared after each.
    pub fn holds_on(&self, node: u32, e: &VExpr) -> Option<bool> {
        if let Some(vm) = self.runtime.host.file_vm() { vm.clear_error(); }
        let spare = self.runtime.spare();
        let held = {
            let mut f = spare.frame.borrow_mut();
            f.clear();
            ev(&self.runtime, node, e, &mut f).map(|v| self.runtime.truthy(v))
        };
        let mut scratch = spare.scratch.borrow_mut();
        if !scratch.is_empty() { scratch.clear(); }
        held
    }

    /// Evaluates attribute `attr` on `node` directly without entering `ev_inner`.
    pub fn attr_on(&self, node: u32, attr: u16) -> Option<V> {
        if let Some(vm) = self.runtime.host.file_vm() { vm.clear_error(); }
        self.runtime.host.attr(node, attr)
    }

    #[inline]
    pub fn truthy_on(&self, v: V) -> bool {
        self.runtime.truthy(v)
    }

    #[inline]
    pub fn equal_on(&self, a: V, b: V) -> bool {
        self.runtime.equal(a, b)
    }

    pub fn value_on(&self, node: u32, e: &VExpr, item: Option<u32>) -> Option<Value<'static>> {
        if let Some(vm) = self.runtime.host.file_vm() { vm.clear_error(); }
        let spare = self.runtime.spare();
        let value = {
            let mut frame = spare.frame.borrow_mut();
            frame.clear();
            if let Some(item) = item { frame.push(V::Node(item)); }
            ev(&self.runtime, node, e, &mut frame).map(|value| self.runtime.unpack(value).into_owned())
        };
        let mut scratch = spare.scratch.borrow_mut();
        if !scratch.is_empty() { scratch.clear(); }
        value
    }

    /// `e`'s value on the rule's node.
    pub fn value(&self, e: &VExpr, item: Option<V>) -> Option<Value<'_>> {
        let v = self.run(e, item)?;
        Some(self.runtime.unpack(v))
    }

    fn import_item(&self, item: &Value) -> Option<V> {
        if let Some(vm) = self.runtime.host.file_vm() { vm.clear_error(); }
        self.runtime.pack(item)
    }

    pub fn holds_with(&self, e: &VExpr, item: &Value) -> Option<bool> {
        self.holds(e, Some(self.import_item(item)?))
    }

    /// Evaluates `e` with `item` while watching whether `key` of `item` (or
    /// `item` itself via reflection/unpack/equality) is read. Returns `Err(())`
    /// when `key` was needed so the caller can populate it lazily and re-run.
    pub fn holds_with_watch(&self, e: &VExpr, item: &Value, key: &'static str) -> Result<Option<bool>, ()> {
        let Some(v) = self.import_item(item) else { return Ok(None) };
        self.runtime.watch_hit.set(false);
        self.runtime.watch.set(Some((v, key)));
        let held = self.holds(e, Some(v));
        self.runtime.watch.set(None);
        if self.runtime.watch_hit.replace(false) {
            if let Some(vm) = self.runtime.host.file_vm() { vm.clear_error(); }
            return Err(());
        }
        Ok(held)
    }

    pub fn value_with(&self, e: &VExpr, item: &Value) -> Option<Value<'_>> {
        self.value(e, Some(self.import_item(item)?))
    }

    /// The items of the rule's `each` list.
    pub fn items(&self, e: &VExpr) -> Option<Vec<V>> {
        let v = self.run(e, None)?;
        Some(self.runtime.items(v))
    }

    pub fn error(&self) -> String {
        self.runtime.host.file_vm().map_or_else(|| "expression evaluation failed".into(), FileVm::error)
    }

}

impl<H: Host> Drop for Session<'_, H> {
    fn drop(&mut self) {
        let Some(vm) = self.runtime.host.file_vm() else { return };
        let Some(mut spare) = self.runtime.spare.take() else { return };
        let scratch = spare.scratch.get_mut();
        if !scratch.is_empty() { scratch.clear(); }
        let locals = spare.local_values.get_mut();
        if !locals.is_empty() { locals.clear(); }
        vm.spare.borrow_mut().push(spare);
    }
}

impl<H> std::ops::Deref for Runtime<'_, H> {
    type Target = H;
    fn deref(&self) -> &H { self.host }
}

impl<'h, H: Host> Runtime<'h, H> {
    fn fail<T>(&self, error: String) -> Option<T> {
        if let Some(vm) = self.host.file_vm() { vm.fail(error); }
        None
    }

    fn result<T>(&self, result: Result<T, String>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => self.fail(error),
        }
    }

    #[inline(always)]
    fn spare(&self) -> &Spare {
        self.spare.as_deref().expect("live runtime spare")
    }

    #[inline(always)]
    fn scratch(&self) -> &std::cell::RefCell<values::Arena> {
        &self.spare().scratch
    }

    fn with_spare(host: &'h H, home: u32, locals: &'h [VExpr], spare: Box<Spare>) -> Self {
        Runtime {
            host,
            home,
            locals,
            calls: Default::default(),
            watch: Default::default(),
            watch_hit: Default::default(),
            spare: Some(spare),
        }
    }

    fn new(host: &'h H, home: u32, locals: &'h [VExpr]) -> Self {
        Self::with_spare(host, home, locals, Box::default())
    }

    /// `fn` `i` on `args`, bounded by [`MAX_CALL_DEPTH`].
    fn call(&self, node: u32, i: u32, args: &[VExpr], f: &mut Vec<V>) -> Option<V> {
        if let Some(vm) = self.host.file_vm() { vm.note_function(i) }
        let body = self.values().function(i)?;
        let spare = self.spare();
        let mut frame = spare.frames.borrow_mut().pop().unwrap_or_default();
        frame.clear();
        let mut result = None;
        let mut ok = true;
        for arg in args {
            match ev(self, node, arg, f) {
                Some(v) => frame.push(v),
                None => { ok = false; break; }
            }
        }
        if ok {
            if self.calls.get() >= MAX_CALL_DEPTH {
                result = self.fail(format!("`{}` calls itself too deeply", self.grammar().functions[i as usize].name));
            } else {
                self.calls.set(self.calls.get() + 1);
                let timed = self.host.profile().and_then(|profile| profile.begin_function(i as usize));
                result = ev(self, node, body, &mut frame);
                drop(timed);
                self.calls.set(self.calls.get() - 1);
            }
        }
        spare.frames.borrow_mut().push(frame);
        result
    }

    /// A rule `let`, computed on first read.
    fn local(&self, local: u16) -> Option<V> {
        let at = local as usize;
        let body = self.locals.get(at)?;
        let spare = self.spare();
        {
            let mut slots = spare.local_values.borrow_mut();
            if slots.is_empty() {
                slots.resize(self.locals.len(), LocalSlot::Unset);
            }
            match &slots[at] {
                LocalSlot::Ready(v) => return Some(*v),
                LocalSlot::Busy => return self.fail("a rule's `let` depends on itself".into()),
                LocalSlot::Failed(error) => return self.fail(error.to_string()),
                LocalSlot::Unset => {}
            }
        }
        spare.local_values.borrow_mut()[at] = LocalSlot::Busy;
        let mut frame = spare.frames.borrow_mut().pop().unwrap_or_default();
        frame.clear();
        let v = ev(self, self.home, body, &mut frame);
        spare.frames.borrow_mut().push(frame);
        spare.local_values.borrow_mut()[at] = v.map_or_else(|| LocalSlot::Failed(
            self.host.file_vm().map_or_else(|| "expression evaluation failed".into(), FileVm::error).into()
        ), LocalSlot::Ready);
        v
    }

    #[inline]
    fn truthy(&self, value: V) -> bool {
        match value {
            V::List(_) | V::Record(..) | V::Text(_) => self.truthy_arena(value),
            scalar => scalar.truthy(self.tree()),
        }
    }
    #[cold]
    #[inline(never)]
    fn truthy_arena(&self, value: V) -> bool {
        with_view(self.host, &self.scratch().borrow(), |view| view.truthy(value, self.tree()))
    }
    #[inline]
    fn equal(&self, a: V, b: V) -> bool {
        match (a, b) {
            (V::List(_) | V::Record(..) | V::Text(_), _) | (_, V::List(_) | V::Record(..) | V::Text(_)) => {
                self.equal_arena(a, b)
            }
            (a, b) => a.loose_eq(b, self.tree(), self.source()),
        }
    }
    #[cold]
    #[inline(never)]
    fn note_watched(&self, value: V) {
        let Some((target, _)) = self.watch.get() else { return };
        if self.watch_hit.get() { return; }
        if value == target {
            self.watch_hit.set(true);
            return;
        }
        if matches!(value, V::List(_) | V::Record(..)) {
            with_view(self.host, &self.scratch().borrow(), |view| {
                if view.contains(value, target) {
                    self.watch_hit.set(true);
                }
            });
        }
    }

    #[cold]
    #[inline(never)]
    fn equal_arena(&self, a: V, b: V) -> bool {
        if self.watch.get().is_some() {
            self.note_watched(a);
            self.note_watched(b);
        }
        with_view(self.host, &self.scratch().borrow(), |view| view.equal(a, b, self.tree(), self.source()))
    }
    /// A hash values [`Self::equal`] calls equal share.
    fn fingerprint(&self, value: V) -> u64 {
        match value {
            V::List(_) | V::Record(..) | V::Text(_) => {
                if self.watch.get().is_some() {
                    self.note_watched(value);
                }
                with_view(self.host, &self.scratch().borrow(), |view| view.fingerprint(value, self.tree(), self.source()))
            }
            scalar => scalar.fingerprint(self.tree(), self.source()),
        }
    }
    fn num(&self, value: V) -> Option<f64> {
        let result = match value {
            V::Text(_) => self.with_text(value, |text| text.trim().parse().ok()),
            scalar => scalar.num(self.tree(), self.source()),
        };
        if result.is_none() {
            return self.result(self.unpack(value).num());
        }
        result
    }
    fn with_text<R>(&self, value: V, run: impl FnOnce(&str) -> Option<R>) -> Option<R> {
        match value {
            V::Text(_) => with_view(self.host, &self.scratch().borrow(), |view| run(view.text(value, self.tree(), self.source())?)),
            V::Null | V::Bool(_) | V::Num(_) => run(&scalar_text(value)),
            V::List(_) | V::Record(..) => run(&self.unpack(value).text()),
            scalar => run(scalar.text(self.tree(), self.source())?),
        }
    }
    fn text_pair<R>(&self, a: V, b: V, run: impl FnOnce(&str, &str) -> R) -> Option<R> {
        if matches!(a, V::List(_) | V::Record(..)) || matches!(b, V::List(_) | V::Record(..)) {
            return Some(run(&self.unpack(a).text(), &self.unpack(b).text()));
        }
        if matches!(a, V::Null | V::Bool(_) | V::Num(_)) {
            let a = scalar_text(a);
            return self.with_text(b, |b| Some(run(&a, b)));
        }
        if matches!(b, V::Null | V::Bool(_) | V::Num(_)) {
            let b = scalar_text(b);
            return self.with_text(a, |a| Some(run(a, &b)));
        }
        if !matches!(a, V::Text(_)) && !matches!(b, V::Text(_)) {
            return Some(run(a.text(self.tree(), self.source())?, b.text(self.tree(), self.source())?));
        }
        with_view(self.host, &self.scratch().borrow(), |view| {
            Some(run(view.text(a, self.tree(), self.source())?, view.text(b, self.tree(), self.source())?))
        })
    }
    fn key(&self, value: V, key: &str) -> V {
        let V::Record(shape, handle) = value else { return V::Null };
        if let Some((target, watch_key)) = self.watch.get() {
            if value == target && key == watch_key {
                self.watch_hit.set(true);
            }
        }
        let config = self.values();
        let Some(at) = config.shape_keys(shape).iter().position(|k| &**k == key) else { return V::Null };
        match handle.region() {
            values::Region::Config => config.constants.item(handle, at),
            values::Region::Scratch => self.scratch().borrow().item(handle, at),
            values::Region::File => self.host.file_vm().map_or(V::Null, |vm| vm.values.borrow().item(handle, at)),
        }
    }
    fn list(&self, items: &[V]) -> Option<V> {
        Some(V::List(self.allocate(items)?))
    }
    fn allocate(&self, items: &[V]) -> Option<values::Handle> {
        self.result(self.scratch().borrow_mut().try_allocate(values::Region::Scratch, items).map_err(|error| error.to_string()))
    }
    /// A value for shared value functions.
    fn unpack(&self, value: V) -> Value<'_> {
        match value {
            V::List(_) | V::Record(..) | V::Text(_) => {
                if self.watch.get().is_some() {
                    self.note_watched(value);
                }
                with_view(self.host, &self.scratch().borrow(), |view| view.value(value, self.tree(), self.source()))
            }
            scalar => scalar.value(self.tree(), self.source()),
        }
    }
    /// Packs a value into evaluation scratch.
    fn pack(&self, value: &Value) -> Option<V> {
        self.result(self.values().try_value_into(value, &mut self.scratch().borrow_mut(), values::Region::Scratch, self.source()).map_err(|error| error.to_string()))
    }
    fn items(&self, value: V) -> Vec<V> {
        match value {
            V::Null => Vec::new(),
            V::List(handle) => with_view(self.host, &self.scratch().borrow(), |view| {
                (0..view.len(handle)).map(|at| view.item(handle, at)).collect()
            }),
            value => vec![value],
        }
    }
    fn project(&self, value: V, mut on: impl FnMut(V) -> Option<V>) -> Option<V> {
        if matches!(value, V::List(_)) {
            let items = self.items(value);
            if items.iter().any(|v| matches!(v, V::Node(_))) {
                return self.list(&items.into_iter().map(on).collect::<Option<Vec<_>>>()?);
            }
        }
        on(value)
    }
}

/// Fast-path boolean evaluation for common condition shapes (`Attr`, `!Attr`,
/// `Attr == Const`, `Field == Const`, `InField`, `Is`, `FieldPresent`, `Const`)
/// without creating a [`Session`] or entering `ev_inner`. Returns `None` when
/// `e` needs a full [`Session`].
#[inline]
pub fn holds_fast<H: Host>(h: &H, node: u32, e: &VExpr) -> Option<Option<bool>> {
    let truthy = |v: V| -> bool {
        match v {
            V::List(_) | V::Record(..) | V::Text(_) => with_view(h, &values::Arena::default(), |view| view.truthy(v, h.tree())),
            scalar => scalar.truthy(h.tree()),
        }
    };
    let equal = |a: V, b: V| -> bool {
        match (a, b) {
            (V::List(_) | V::Record(..) | V::Text(_), _) | (_, V::List(_) | V::Record(..) | V::Text(_)) => {
                with_view(h, &values::Arena::default(), |view| view.equal(a, b, h.tree(), h.source()))
            }
            (a, b) => a.loose_eq(b, h.tree(), h.source()),
        }
    };
    match e {
        VExpr::Const(k) => Some(Some(truthy(*k))),
        VExpr::Attr(attr) => {
            if let Some(vm) = h.file_vm() { vm.clear_error(); }
            Some(h.attr(node, *attr).map(truthy))
        }
        VExpr::Not(inner) => match &**inner {
            VExpr::Attr(attr) => {
                if let Some(vm) = h.file_vm() { vm.clear_error(); }
                Some(h.attr(node, *attr).map(|v| !truthy(v)))
            }
            VExpr::FieldPresent(label) => Some(Some(matches!(h.tree().field_one(node, *label), FieldOne::None))),
            _ => None,
        },
        VExpr::FieldPresent(label) => Some(Some(!matches!(h.tree().field_one(node, *label), FieldOne::None))),
        VExpr::Binary(op @ (BinOp::Eq | BinOp::Ne), a, b) => match (&**a, &**b) {
            (VExpr::Attr(attr), VExpr::Const(k)) | (VExpr::Const(k), VExpr::Attr(attr)) => {
                if let Some(vm) = h.file_vm() { vm.clear_error(); }
                Some(h.attr(node, *attr).map(|v| {
                    let eq = equal(v, *k);
                    if matches!(op, BinOp::Eq) { eq } else { !eq }
                }))
            }
            (VExpr::Field(label), VExpr::Const(k)) | (VExpr::Const(k), VExpr::Field(label)) => {
                match h.tree().field_one(node, *label) {
                    FieldOne::None => {
                        let eq = equal(V::Null, *k);
                        Some(Some(if matches!(op, BinOp::Eq) { eq } else { !eq }))
                    }
                    FieldOne::One(one) => {
                        let eq = equal(V::Node(one), *k);
                        Some(Some(if matches!(op, BinOp::Eq) { eq } else { !eq }))
                    }
                    FieldOne::Many => None,
                }
            }
            _ => None,
        },
        VExpr::InField(kinds, label) => {
            let tree = h.tree();
            let g = h.grammar();
            Some(Some(
                tree.label(node) == Some(*label)
                    && tree.owner(node).is_some_and(|o| is_a(g, tree.node(o).matcher, kinds)),
            ))
        }
        VExpr::InFields(fields) => {
            let tree = h.tree();
            let g = h.grammar();
            Some(Some(tree.label(node).is_some_and(|label| {
                let found = if fields.len() <= 4 {
                    fields.iter().find(|(l, _)| *l == label)
                } else {
                    fields.binary_search_by_key(&label, |(l, _)| *l).ok().map(|idx| &fields[idx])
                };
                found.is_some_and(|(_, kinds)| tree.owner(node).is_some_and(|o| is_a(g, tree.node(o).matcher, kinds)))
            })))
        }
        VExpr::Is { parent, kinds } => {
            let tree = h.tree();
            let subject = if *parent { parent_layer(tree, node) } else { Some(node) };
            Some(Some(subject.is_some_and(|n| is_a(h.grammar(), tree.node(n).matcher, kinds))))
        }
        _ => None,
    }
}

pub fn eval(h: &impl Host, node: u32, e: &VExpr) -> Option<Evaluated> {
    let runtime = Runtime::new(h, node, &[]);
    let value = ev(&runtime, node, e, &mut Vec::new())?;
    Some(Evaluated { value, scratch: runtime.spare.expect("live runtime spare").scratch.into_inner() })
}

/// Evaluates `e` on `node` using `file`'s pooled session buffers and promotes
/// any compound result into `file`'s arena before returning the buffers.
pub fn eval_persist(h: &impl Host, node: u32, e: &VExpr, file: &FileVm) -> Option<V> {
    let session = Session::new(h, node, &[]);
    let spare = session.runtime.spare();
    let value = {
        let mut f = spare.frame.borrow_mut();
        f.clear();
        ev(&session.runtime, node, e, &mut f)?
    };
    match value {
        V::List(handle) | V::Record(_, handle) if handle.region() == values::Region::Scratch => {
            file.packing(spare.scratch.borrow().try_promote(value, &mut file.values.borrow_mut()))
        }
        V::Text(handle) if handle & values::SCRATCH_TEXT != 0 => {
            file.packing(spare.scratch.borrow().try_promote(value, &mut file.values.borrow_mut()))
        }
        value => Some(value),
    }
}

/// Calls `each` with the items of `s` until it returns `false`; whether
/// it ran to the end. `None`: the VM gives up.
fn walk_seq<H: Host>(h: &Runtime<'_, H>, node: u32, s: &Seq, f: &mut Vec<V>, each: &mut dyn FnMut(V, &mut Vec<V>) -> Option<bool>) -> Option<bool> {
    let tree = h.tree();
    match s {
        Seq::Value(value) => return walk_value(h, ev(h, node, value, f)?, f, each),
        Seq::Nodes { children: true, item, .. } => {
            for edge in tree.children(node) {
                let v = ev(h, edge.node, item, f)?;
                if !each(v, f)? {
                    return Some(false);
                }
            }
        }
        Seq::Nodes { label, item, .. } => {
            let nodes = tree.fields(node, *label);
            // One node reads as its value: a null there is no item.
            if let [one] = nodes.as_slice() {
                let v = ev(h, *one, item, f)?;
                return walk_value(h, v, f, each);
            }
            for n in nodes {
                let v = ev(h, n, item, f)?;
                if !each(v, f)? {
                    return Some(false);
                }
            }
        }
        Seq::Stage(stage, of, body, bind) => {
            let mut index = 0.0;
            // `take_while`: still taking; `skip_while`: still skipping.
            let mut open = true;
            let mut keys: Vec<V> = Vec::new();
            return walk_seq(h, node, of, f, &mut |v, f| {
                let at = index;
                index += 1.0;
                match stage {
                    SeqStage::Map => {
                        let mapped = call_bound(h, node, body, f, *bind, v, at)?;
                        each(mapped, f)
                    }
                    SeqStage::Filter => if h.truthy(call_bound(h, node, body, f, *bind, v, at)?) { each(v, f) } else { Some(true) },
                    SeqStage::TakeWhile => {
                        open = open && h.truthy(call_bound(h, node, body, f, *bind, v, at)?);
                        if open { each(v, f) } else { Some(true) }
                    }
                    SeqStage::SkipWhile => {
                        open = open && h.truthy(call_bound(h, node, body, f, *bind, v, at)?);
                        if open { Some(true) } else { each(v, f) }
                    }
                    SeqStage::UniqueBy => {
                        let key = call_bound(h, node, body, f, *bind, v, at)?;
                        if keys.iter().any(|&k| h.equal(k, key)) { return Some(true); }
                        keys.push(key);
                        each(v, f)
                    }
                }
            });
        }
        // Equal keys keep their original order.
        Seq::SortBy(of, body, bind) => {
            let mut keyed: Vec<(Value<'static>, V)> = Vec::new();
            let mut index = 0.0;
            walk_seq(h, node, of, f, &mut |v, f| {
                let key = call_bound(h, node, body, f, *bind, v, index)?;
                index += 1.0;
                keyed.push((h.unpack(key).into_static(), v));
                Some(true)
            })?;
            keyed.sort_by(|(a, _), (b, _)| a.compare(b));
            for (_, v) in keyed {
                if !each(v, f)? {
                    return Some(false);
                }
            }
        }
        // Consumers run with this stage's slots unbound (they may share slot
        // numbers with outer bindings), so each item's results are gathered
        // inside the binding and handed on after it.
        Seq::FlatMap(of, body, bind) => {
            let mut index = 0.0;
            let mut items = Vec::new();
            return walk_seq(h, node, of, f, &mut |v, f| {
                let values = [v, V::Num(index)];
                index += 1.0;
                items.clear();
                with_bound(f, bind.slot, &values[..bind.width()], |f| walk_seq(h, node, body, f, &mut |item, _| { items.push(item); Some(true) }))?;
                for &item in &items {
                    if !each(item, f)? { return Some(false) }
                }
                Some(true)
            });
        }
        Seq::Zip(of, other, body, slot) => {
            let mut others = Vec::new();
            walk_seq(h, node, other, f, &mut |v, _| { others.push(v); Some(true) })?;
            let mut index = 0;
            return walk_seq(h, node, of, f, &mut |v, f| {
                // Unpaired items still evaluate, so their errors propagate.
                let Some(&b) = others.get(index) else { return Some(true) };
                index += 1;
                let paired = with_bound(f, *slot, &[v, b], |f| ev(h, node, body, f))?;
                each(paired, f)
            });
        }
        Seq::Take(of, n) | Seq::Drop(of, n) => {
            let n = h.num(ev(h, node, n, f)?)?;
            let name = if matches!(s, Seq::Take(..)) { "take" } else { "drop" };
            let n = h.result(whole(n).ok_or_else(|| format!("{name}: expected a whole non-negative number, got {n}")))?;
            let take = matches!(s, Seq::Take(..));
            let mut seen = 0;
            return walk_seq(h, node, of, f, &mut |v, f| {
                seen += 1;
                if (seen <= n) == take { each(v, f) } else { Some(true) }
            });
        }
        Seq::Concat(a, b) => {
            if !walk_seq(h, node, a, f, &mut *each)? {
                return Some(false);
            }
            return walk_seq(h, node, b, f, each);
        }
        Seq::Reverse(of) => {
            let mut items = Vec::new();
            walk_seq(h, node, of, f, &mut |v, _| { items.push(v); Some(true) })?;
            for v in items.into_iter().rev() {
                if !each(v, f)? {
                    return Some(false);
                }
            }
        }
        Seq::Unique(of) => {
            let mut seen: crate::fx_hash::FxHashMap<u64, Vec<V>> = crate::fx_hash::FxHashMap::default();
            return walk_seq(h, node, of, f, &mut |v, f| {
                let bucket = seen.entry(h.fingerprint(v)).or_default();
                if bucket.iter().any(|&s| h.equal(s, v)) { return Some(true); }
                bucket.push(v);
                each(v, f)
            });
        }
        Seq::Let(value, slot, body) => {
            let v = ev(h, node, value, f)?;
            let mut items = Vec::new();
            with_bound(f, *slot, &[v], |f| walk_seq(h, node, body, f, &mut |item, _| { items.push(item); Some(true) }))?;
            for item in items {
                if !each(item, f)? { return Some(false) }
            }
        }
        Seq::Overlapping(sel, range) => {
            let range = match range.as_deref() {
                Some((from, to)) => {
                    let from = h.num(ev(h, node, from, f)?)?;
                    Some((from, h.num(ev(h, node, to, f)?)?))
                }
                None => None,
            };
            for id in h.overlapping(node, sel, range)? {
                if !each(V::Node(id), f)? {
                    return Some(false);
                }
            }
        }
        Seq::Descendants(sel) => {
            for id in h.descendants(node, sel) {
                if !each(V::Node(id), f)? {
                    return Some(false);
                }
            }
        }
        Seq::DescendantsOf(sel, receiver) => {
            if let V::Node(root) = ev(h, node, receiver, f)? {
                for id in h.descendants(root, sel) {
                    if !each(V::Node(id), f)? {
                        return Some(false);
                    }
                }
            }
        }
        // Each reached item is used before the walk goes past it, so a
        // consumer that has its answer (`any`, `first`...) stops the walk.
        Seq::Walk(roots, next, slot) => {
            let mut queue = std::collections::VecDeque::new();
            walk_seq(h, node, roots, f, &mut |v, _| { queue.push_back(v); Some(true) })?;
            let mut seen_nodes = crate::fx_hash::FxHashSet::default();
            // Values by fingerprint: a walk of record states (an enum's 841
            // members) compares each only with the few sharing its print.
            let mut seen_values: crate::fx_hash::FxHashMap<u64, Vec<V>> = crate::fx_hash::FxHashMap::default();
            while let Some(v) = queue.pop_front() {
                let fresh = match v {
                    V::Null => false,
                    V::Node(id) => seen_nodes.insert(id),
                    _ => {
                        let bucket = seen_values.entry(h.fingerprint(v)).or_default();
                        if bucket.iter().any(|&s| h.equal(s, v)) { false } else { bucket.push(v); true }
                    }
                };
                if !fresh {
                    continue;
                }
                if !each(v, f)? {
                    return Some(false);
                }
                with_bound(f, *slot, &[v], |f| walk_seq(h, node, next, f, &mut |more, _| { queue.push_back(more); Some(true) }))?;
            }
        }
    }
    Some(true)
}

fn walk_value<H: Host>(h: &Runtime<'_, H>, value: V, f: &mut Vec<V>, each: &mut dyn FnMut(V, &mut Vec<V>) -> Option<bool>) -> Option<bool> {
    match value {
        V::Null => Some(true),
        V::List(handle) => {
            let len = with_view(h.host, &h.scratch().borrow(), |view| view.len(handle));
            for at in 0..len {
                let value = with_view(h.host, &h.scratch().borrow(), |view| view.item(handle, at));
                if !each(value, f)? { return Some(false); }
            }
            Some(true)
        }
        scalar => each(scalar, f),
    }
}

/// Runs `run` with `values` in the frame from `slot`, restoring what those
/// slots held before.
fn with_bound<R>(f: &mut Vec<V>, slot: u16, values: &[V], run: impl FnOnce(&mut Vec<V>) -> R) -> R {
    let at = slot as usize;
    let end = at + values.len();
    if f.len() < end {
        f.resize(end, V::Null);
    }
    let mut saved = [V::Null; 2];
    saved[..values.len()].copy_from_slice(&f[at..end]);
    f[at..end].copy_from_slice(values);
    let result = run(f);
    f[at..end].copy_from_slice(&saved[..values.len()]);
    result
}

/// A stage lambda on one item (and its index, when the lambda takes one).
fn call_bound<H: Host>(h: &Runtime<'_, H>, node: u32, body: &VExpr, f: &mut Vec<V>, bind: Binder, item: V, index: f64) -> Option<V> {
    let values = [item, V::Num(index)];
    with_bound(f, bind.slot, &values[..bind.width()], |f| ev(h, node, body, f))
}

/// A count argument (`take`, `drop`): a whole non-negative number.
fn whole(n: f64) -> Option<usize> {
    (n.is_finite() && n >= 0.0 && n.fract() == 0.0).then_some(n as usize)
}

/// A scalar's text, as [`Value`]'s `Display` writes it.
fn scalar_text(value: V) -> String {
    match value {
        V::Bool(b) => b.to_string(),
        V::Num(n) => Value::Num(n).to_string(),
        _ => String::new(),
    }
}

/// Value functions on a list argument, read in the arena instead of copied
/// out (same results as the `FUNCTIONS` entries); `None`: not handled here.
fn list_call<H: Host>(h: &Runtime<'_, H>, name: &str, args: &[V]) -> Option<Option<V>> {
    let &[V::List(handle), ..] = args else { return None };
    let len = with_view(h.host, &h.scratch().borrow(), |view| view.len(handle));
    Some(match (name, args) {
        ("len", [_]) => Some(V::Num(len as f64)),
        ("compact", [_]) => {
            let items: Vec<V> = with_view(h.host, &h.scratch().borrow(), |view| (0..len).map(|at| view.item(handle, at)).collect());
            let kept: Vec<V> = items.into_iter().filter(|&item| match item {
                V::Null => false,
                V::Bool(_) | V::Num(_) | V::Record(..) => true,
                other => !h.unpack(other).text_is_empty(),
            }).collect();
            h.list(&kept)
        }
        ("slice", [_, from, rest @ ..]) if rest.len() <= 1 => (|| {
            let resolve = |i: f64| if i < 0.0 { len.saturating_sub((-i) as usize) } else { (i as usize).min(len) };
            let from = resolve(h.num(*from)?);
            let to = match rest { [to] => resolve(h.num(*to)?), _ => len }.max(from);
            let items: Vec<V> = with_view(h.host, &h.scratch().borrow(), |view| (from..to).map(|at| view.item(handle, at)).collect());
            h.list(&items)
        })(),
        ("index_of", [_, needle]) => {
            let items: Vec<V> = with_view(h.host, &h.scratch().borrow(), |view| (0..len).map(|at| view.item(handle, at)).collect());
            Some(V::Num(items.iter().position(|&item| h.equal(item, *needle)).map_or(-1.0, |at| at as f64)))
        }
        _ => return None,
    })
}

/// One expression on one node. Every nested expression is a call here, so
/// this holds only the common scalar forms: an arm needing lists, closures
/// or text would grow every call's frame. The rest is [`ev_rare`].
#[inline(always)]
fn ev<H: Host>(h: &Runtime<'_, H>, node: u32, e: &VExpr, f: &mut Vec<V>) -> Option<V> {
    // Over a third of all evaluations are these leaves: no call for them.
    match e {
        VExpr::Const(v) => { #[cfg(feature = "work")] crate::work::vm(); Some(*v) }
        VExpr::Bound(slot) => { #[cfg(feature = "work")] crate::work::vm(); f.get(*slot as usize).copied() }
        VExpr::Node => { #[cfg(feature = "work")] crate::work::vm(); Some(V::Node(node)) }
        _ => ev_inner(h, node, e, f),
    }
}

fn ev_inner<H: Host>(h: &Runtime<'_, H>, mut node: u32, mut e: &VExpr, f: &mut Vec<V>) -> Option<V> {
    let tree = h.tree();
    let base_len = f.len();
    let result = loop {
        #[cfg(feature = "work")]
        crate::work::vm();
        #[cfg(feature = "work")]
        let _site = crate::work::site(e as *const VExpr as usize, || census_label(e, h.host, 3));
        break Some(match e {
            VExpr::Const(v) => *v,
            VExpr::Bound(slot) => match f.get(*slot as usize) { Some(&v) => v, None => break None },
            VExpr::Local(local) if node == h.home => match h.local(*local) { Some(v) => v, None => break None },
            VExpr::Attr(a) => match h.attr(node, *a) { Some(v) => v, None => break None },
            VExpr::ParentAttr(a) => match parent_layer(tree, node) {
                Some(p) => match h.attr(p, *a) { Some(v) => v, None => break None },
                None => V::Null,
            },
            VExpr::Fact { fact, of } => match h.fact(node, *fact, *of) { Some(v) => v, None => break None },
            VExpr::Inlined(i, body, _) if h.calls.get() < MAX_CALL_DEPTH => {
                if let Some(vm) = h.host.file_vm() { vm.note_function(*i) }
                e = body;
                continue;
            }
            VExpr::Inlined(i, _, args) => {
                for arg in args.iter() { if ev(h, node, arg, f).is_none() { break } }
                break h.fail(format!("`{}` calls itself too deeply", h.grammar().functions[*i as usize].name));
            }
            VExpr::CallFn(i, args) => match h.call(node, *i, args, f) { Some(v) => v, None => break None },
            VExpr::Is { parent, kinds } => {
                let subject = if *parent { parent_layer(tree, node) } else { Some(node) };
                V::Bool(subject.is_some_and(|n| is_a(h.grammar(), tree.node(n).matcher, kinds)))
            }
            VExpr::InField(kinds, label) => V::Bool(
                tree.label(node) == Some(*label) && tree.owner(node).is_some_and(|o| is_a(h.grammar(), tree.node(o).matcher, kinds)),
            ),
            VExpr::InFields(fields) => V::Bool(tree.label(node).is_some_and(|label| {
                let found = if fields.len() <= 4 {
                    fields.iter().find(|(l, _)| *l == label)
                } else {
                    fields.binary_search_by_key(&label, |(l, _)| *l).ok().map(|idx| &fields[idx])
                };
                found.is_some_and(|(_, kinds)| tree.owner(node).is_some_and(|o| is_a(h.grammar(), tree.node(o).matcher, kinds)))
            })),
            VExpr::FieldPresent(label) => V::Bool(tree.field_one(node, *label) != FieldOne::None),
            VExpr::FieldCount(label) => {
                let mut count = 0u32;
                tree.visit_fields(node, *label, &mut |_| {
                    count += 1;
                    true
                });
                V::Num(f64::from(count))
            }
            VExpr::Field(label) => match tree.field_one(node, *label) {
                FieldOne::None => V::Null,
                FieldOne::One(one) => V::Node(one),
                FieldOne::Many => match ev_rare(h, node, e, f) { Some(v) => v, None => break None },
            },
            VExpr::OnField(label, inner) => match tree.field_one(node, *label) {
                FieldOne::None => V::Null,
                FieldOne::One(one) => { node = one; e = inner; continue; }
                FieldOne::Many => match ev_rare(h, node, e, f) { Some(v) => v, None => break None },
            },
            VExpr::OnParent(inner) => match parent_layer(tree, node) {
                Some(p) => { node = p; e = inner; continue; }
                None => V::Null,
            },
            VExpr::OnSibling(after, inner) => match tree.field_sibling(node, *after) {
                Some(sibling) => { node = sibling; e = inner; continue; }
                None => V::Null,
            },
            VExpr::OnAncestor(matcher, inner) => match tree.ancestor(h.grammar(), node, *matcher) {
                Some(ancestor) => { node = ancestor; e = inner; continue; }
                None => V::Null,
            },
            VExpr::IsValue(subject, kinds) => match ev(h, node, subject, f) {
                Some(V::Node(id)) => V::Bool(is_a(h.grammar(), tree.node(id).matcher, kinds)),
                Some(value) => V::Bool(match value_kind(h, value) { Some(k) => k.is_some_and(|matcher| is_a(h.grammar(), matcher, kinds)), None => break None }),
                None => break None,
            },
            VExpr::Let(value, slot, body) => {
                let Some(v) = ev(h, node, value, f) else { break None };
                let at = *slot as usize;
                if at >= f.len() {
                    if at == f.len() {
                        f.push(v);
                    } else {
                        f.resize(at + 1, V::Null);
                        f[at] = v;
                    }
                    e = body;
                    continue;
                }
                match with_bound(f, *slot, &[v], |f| ev(h, node, body, f)) { Some(v) => v, None => break None }
            }
            VExpr::Not(inner) => match ev(h, node, inner, f) { Some(v) => V::Bool(!h.truthy(v)), None => break None },
            VExpr::Neg(inner) => match ev(h, node, inner, f).and_then(|v| h.num(v)) { Some(n) => V::Num(-n), None => break None },
            VExpr::If(c, a, b) => {
                let Some(cv) = ev(h, node, c, f) else { break None };
                e = if h.truthy(cv) { a } else { b };
                continue;
            }
            VExpr::Binary(op, a, b) => {
                let Some(a) = ev(h, node, a, f) else { break None };
                match op {
                    BinOp::And => V::Bool(if h.truthy(a) { match ev(h, node, b, f) { Some(bv) => h.truthy(bv), None => break None } } else { false }),
                    BinOp::Or => V::Bool(if h.truthy(a) { true } else { match ev(h, node, b, f) { Some(bv) => h.truthy(bv), None => break None } }),
                    BinOp::Eq => {
                        let Some(b) = ev(h, node, b, f) else { break None };
                        V::Bool(h.equal(a, b))
                    }
                    BinOp::Ne => {
                        let Some(b) = ev(h, node, b, f) else { break None };
                        V::Bool(!h.equal(a, b))
                    }
                    _ => {
                        let Some(b) = ev(h, node, b, f) else { break None };
                        match binary_rest(h, *op, a, b) { Some(v) => v, None => break None }
                    }
                }
            }
            VExpr::IsNull(value) => match ev(h, node, value, f) { Some(v) => V::Bool(v == V::Null), None => break None },
            VExpr::NonEmpty(value) => match ev(h, node, value, f) {
                Some(V::Str(text)) if text.text().is_empty() => V::Null,
                Some(V::Node(id) | V::Source(id)) if tree.node(id).end == tree.node(id).start => V::Null,
                Some(v @ (V::List(_) | V::Record(..) | V::Text(_))) if !h.truthy(v) => V::Null,
                Some(v) => v,
                None => break None,
            },
            VExpr::Coalesce(a, b) => match ev(h, node, a, f) {
                Some(v @ V::Node(_)) => v,
                Some(_) => { e = b; continue; }
                None => break None,
            },
            VExpr::Nullish(a, b) => match ev(h, node, a, f) {
                Some(V::Null) => { e = b; continue; }
                Some(value) => value,
                None => break None,
            },
            VExpr::Key(base, key) => match ev(h, node, base, f) { Some(v) => h.key(v, key), None => break None },
            VExpr::Member(base, key, part) if &**key != "nodes" => match ev(h, node, base, f) {
                Some(V::Node(id)) => match part {
                    Some(part) => { node = id; e = part; continue; }
                    None => V::Null,
                },
                Some(V::Null) => V::Null,
                Some(value @ V::List(_)) => match h.project(value, |v| match v {
                    V::Node(id) => match part { Some(part) => ev(h, id, part, f), None => Some(V::Null) },
                    v => Some(h.key(v, key)),
                }) { Some(v) => v, None => break None },
                Some(value) => h.key(value, key),
                None => break None,
            },
            VExpr::Trait(subject, path, quantifier, mask) => match ev(h, node, subject, f) {
                Some(V::Node(target)) => match h.query(target, path, *quantifier, *mask) { Some(b) => V::Bool(b), None => break None },
                Some(_) => V::Null,
                None => break None,
            },
            VExpr::Node => V::Node(node),
            VExpr::Text => V::Source(node),
            VExpr::Parent => parent_layer(tree, node).map_or(V::Null, V::Node),
            VExpr::Offset => V::Num(f64::from(tree.node(node).start)),
            VExpr::EndOffset => V::Num(f64::from(tree.node(node).end)),
            _ => match ev_rare(h, node, e, f) { Some(v) => v, None => break None },
        });
    };
    if f.len() > base_len { f.truncate(base_len); }
    result
}

/// The kind a non-node value names: by its text, or a record's `kind`.
#[inline(never)]
fn value_kind<H: Host>(h: &Runtime<'_, H>, value: V) -> Option<Option<u32>> {
    Some(match value {
        V::Source(_) | V::Str(_) | V::Text(_) => h.with_text(value, |text| Some(h.grammar().matcher(text)))?,
        V::Record(..) => h.with_text(h.key(value, "kind"), |text| Some(h.grammar().matcher(text))).flatten(),
        _ => None,
    })
}

/// [`ev`]'s `Binary` past `and`/`or`/`==`/`!=`: orderings, arithmetic, joins.
#[inline(never)]
fn binary_rest<H: Host>(h: &Runtime<'_, H>, op: BinOp, a: V, b: V) -> Option<V> {
    let order = || h.unpack(a).compare(&h.unpack(b));
    Some(match op {
        BinOp::Lt => V::Bool(order().is_lt()),
        BinOp::Le => V::Bool(order().is_le()),
        BinOp::Gt => V::Bool(order().is_gt()),
        BinOp::Ge => V::Bool(order().is_ge()),
        BinOp::Add => V::Num(h.num(a)? + h.num(b)?),
        BinOp::Sub => V::Num(h.num(a)? - h.num(b)?),
        BinOp::Rem => {
            let divisor = h.num(b)?;
            if divisor == 0.0 {
                return h.fail("remainder by zero".into());
            }
            V::Num(h.num(a)? % divisor)
        }
        BinOp::Mul if !matches!((a, b), (V::Node(_) | V::Source(_) | V::Str(_) | V::Text(_), V::Num(_)) | (V::Num(_), V::Node(_) | V::Source(_) | V::Str(_) | V::Text(_))) => {
            V::Num(h.num(a)? * h.num(b)?)
        }
        BinOp::Join if matches!(a, V::List(_)) || matches!(b, V::List(_)) => return h.fail(crate::expr::JOINED_LIST.into()),
        BinOp::Concat => {
            let mut items = h.items(a);
            items.extend(h.items(b));
            h.list(&items)?
        }
        _ => {
            let result = h.result(crate::expr::binary(op, h.unpack(a), h.unpack(b)))?;
            h.pack(&result)?
        }
    })
}

/// The forms [`ev`] hands over: whatever builds lists, records or text,
/// walks sequences, or calls out.
#[inline(never)]
fn ev_rare<H: Host>(h: &Runtime<'_, H>, node: u32, e: &VExpr, f: &mut Vec<V>) -> Option<V> {
    let tree = h.tree();
    let source = h.source();
    macro_rules! eval {
        ($node:expr, $e:expr) => {
            ev(h, $node, $e, f)
        };
    }
    Some(match e {
        VExpr::List(items) => {
            if items.len() <= 8 {
                let mut stack = [V::Null; 8];
                for (slot, item) in stack.iter_mut().zip(items.iter()) {
                    *slot = ev(h, node, item, f)?;
                }
                h.list(&stack[..items.len()])?
            } else {
                let items = items.iter().map(|item| ev(h, node, item, f)).collect::<Option<Vec<_>>>()?;
                h.list(&items)?
            }
        }
        VExpr::Record(shape, entries) => {
            if entries.len() <= 8 {
                let mut stack = [V::Null; 8];
                for (slot, entry) in stack.iter_mut().zip(entries.iter()) {
                    *slot = ev(h, node, entry, f)?;
                }
                V::Record(*shape, h.allocate(&stack[..entries.len()])?)
            } else {
                let items = entries.iter().map(|entry| ev(h, node, entry, f)).collect::<Option<Vec<_>>>()?;
                V::Record(*shape, h.allocate(&items)?)
            }
        }
        VExpr::Collect(sequence) => {
            let mut items = Vec::new();
            walk_seq(h, node, sequence, f, &mut |v, _| { items.push(v); Some(true) })?;
            h.list(&items)?
        }
        VExpr::FactCall { fact, args, receiver } => {
            if !h.facts_available() { return Some(V::Null); }
            let target = match receiver {
                Some(receiver) => match eval!(node, receiver)? {
                    V::Node(id) => id,
                    _ => return Some(V::Null),
                },
                None => node,
            };
            let args = args.iter().map(|arg| eval!(node, arg).map(|v| h.unpack(v).into_static())).collect::<Option<Vec<_>>>()?;
            h.fact_call(target, *fact, args)?
        }
        VExpr::FieldElse(label, inner) => {
            if tree.field_one(node, *label) == FieldOne::None {
                eval!(node, inner)?
            } else {
                ev(h, node, &VExpr::Field(*label), f)?
            }
        }
        VExpr::GroupBy { of, key, bind, shape } => {
            let mut input = Vec::new();
            walk_seq(h, node, of, f, &mut |item, _| { input.push(item); Some(true) })?;
            let mut groups: Vec<(V, Vec<V>)> = Vec::new();
            for (index, item) in input.into_iter().enumerate() {
                let value = call_bound(h, node, key, f, *bind, item, index as f64)?;
                match groups.iter_mut().find(|(key, _)| h.equal(*key, value)) {
                    Some((_, items)) => items.push(item),
                    None => groups.push((value, vec![item])),
                }
            }
            let mut records = Vec::with_capacity(groups.len());
            for (key, items) in groups {
                let items = h.list(&items)?;
                records.push(V::Record(*shape, h.allocate(&[key, items])?));
            }
            h.list(&records)?
        }
        VExpr::Partition { of, test, bind, shape } => {
            let mut input = Vec::new();
            walk_seq(h, node, of, f, &mut |item, _| { input.push(item); Some(true) })?;
            let (mut yes, mut no) = (Vec::new(), Vec::new());
            for (index, item) in input.into_iter().enumerate() {
                let value = call_bound(h, node, test, f, *bind, item, index as f64)?;
                if h.truthy(value) { yes.push(item); } else { no.push(item); }
            }
            let yes = h.list(&yes)?;
            let no = h.list(&no)?;
            V::Record(*shape, h.allocate(&[yes, no])?)
        }
        // `ev_inner` reads every member but `nodes` itself.
        VExpr::Member(base, key, _) => match eval!(node, base)? {
            V::Node(id) => h.list(&[V::Node(id)])?,
            V::Null => h.list(&[])?,
            value => h.project(value, |value| Some(match value {
                V::Node(id) => V::Node(id),
                value => h.key(value, key),
            }))?,
        },
        VExpr::Path(base, keys, parts) => {
            let base = eval!(node, base)?;
            h.project(base, |mut value| {
                for (at, key) in keys.iter().enumerate() {
                    value = match value {
                        V::Node(_) if &**key == "node" => value,
                        V::Node(id) => return match &parts[at] { Some(part) => ev(h, id, part, f), None => Some(V::Null) },
                        value => h.key(value, key),
                    };
                }
                Some(value)
            })?
        }
        VExpr::Index => tree.field_index(node).map_or(V::Null, |index| V::Num(index as f64)),
        VExpr::Line => V::Num((h.lines().line_of(tree.node(node).start as usize) + 1) as f64),
        VExpr::Local(local) => {
            h.host.local(node, *local)?
        }
        VExpr::QueryCall(id, handle, items) => {
            let Some((subject, items)) = items.split_first() else { return Some(V::Null) };
            let subject = eval!(node, subject)?;
            let mut stack_args = [const { Value::Null }; 4];
            let mut heap_args;
            let args: &[Value<'static>] = if items.len() <= stack_args.len() {
                for (slot, item) in stack_args.iter_mut().zip(items.iter()) {
                    *slot = h.unpack(eval!(node, item)?).into_owned();
                }
                &stack_args[..items.len()]
            } else {
                heap_args = Vec::with_capacity(items.len());
                for item in items {
                    heap_args.push(h.unpack(eval!(node, item)?).into_owned());
                }
                &heap_args
            };
            let value = match subject {
                V::Node(target) => h.query_function(target, *id, args)?,
                other => {
                    let Some(handle_id) = handle else { return Some(V::Null) };
                    let Some(handle) = handle_of(&h.unpack(other)) else { return Some(V::Null) };
                    h.query_handle(handle, *handle_id, args)?
                }
            };
            let shared = match &value {
                Value::List(items) => std::sync::Arc::strong_count(items) > 1,
                Value::Record(entries) => std::sync::Arc::strong_count(entries) > 1,
                _ => false,
            };
            match h.file_vm().filter(|_| shared) {
                Some(file) => file.shared_query(&value, h.values(), h.source())?,
                None => h.pack(&value)?,
            }
        }
        VExpr::IsTests(subject, tests) => {
            let value = eval!(node, subject)?;
            let id = match value { V::Node(id) => Some(id), _ => None };
            let g = h.grammar();
            // Non-node values (tokens) carry a kind: their text, or a
            // record's `kind`.
            let tagged = match value {
                V::Source(_) | V::Str(_) | V::Text(_) => h.with_text(value, |text| Some(g.matcher(text))).flatten(),
                V::Record(..) => h.with_text(h.key(value, "kind"), |text| Some(g.matcher(text))).flatten(),
                _ => None,
            };
            V::Bool(tests.iter().any(|test| match (test, id) {
                (IsTest::Lang(lang), _) => *lang == h.lang(),
                (IsTest::Kind(ids), None) => tagged.is_some_and(|m| is_a(g, m, ids)),
                (_, None) => false,
                (IsTest::Kind(ids), Some(id)) => is_a(g, tree.node(id).matcher, ids),
                (IsTest::Field(ids, label), Some(id)) => {
                    tree.label(id) == Some(*label) && tree.owner(id).is_some_and(|o| is_a(g, tree.node(o).matcher, ids))
                }
                (IsTest::Layer(layer), Some(id)) => tree.layer_of(id) == Some(*layer),
            }))
        }
        VExpr::Pattern(value, test) => {
            let value = eval!(node, value)?;
            let text = h.unpack(value).text().into_owned();
            V::Bool(h.pattern(test, &text)?)
        }
        VExpr::Ancestor(matcher, field) => match tree.ancestor(h.grammar(), node, *matcher) {
            None => V::Null,
            Some(ancestor) => match field {
                None => V::Node(ancestor),
                Some(label) => match tree.fields(ancestor, *label).as_slice() {
                    [] => V::Null,
                    [one] => V::Node(*one),
                    many => h.list(&many.iter().map(|&id| V::Node(id)).collect::<Vec<_>>())?,
                },
            },
        },
        VExpr::ReTest(text, pattern) => {
            let run = |hay: &str| h.result(crate::expr::re::test(&[Value::from(hay), Value::from(pattern.text())])
                .map_err(|error| format!("re_test: {error}"))).map(|value| value.truthy());
            V::Bool(h.with_text(eval!(node, text)?, run)?)
        }
        VExpr::Count(s) => {
            if let Seq::Descendants(sel) = &**s {
                return Some(V::Num(h.descendants(node, sel).count() as f64));
            }
            let mut n = 0.0;
            walk_seq(h, node, s, f, &mut |_, _| { n += 1.0; Some(true) })?;
            V::Num(n)
        }
        VExpr::Sum(s) => {
            let mut total = 0.0;
            walk_seq(h, node, s, f, &mut |v, _| { total += h.num(v)?; Some(true) })?;
            V::Num(total)
        }
        VExpr::First(s) => {
            if let Seq::Descendants(sel) = &**s {
                return Some(h.descendants(node, sel).next().map_or(V::Null, V::Node));
            }
            let mut first = None;
            walk_seq(h, node, s, f, &mut |v, _| { first.get_or_insert(v); Some(false) })?;
            first.unwrap_or(V::Null)
        }
        VExpr::Last(s) => {
            let mut last = V::Null;
            walk_seq(h, node, s, f, &mut |v, _| { last = v; Some(true) })?;
            last
        }
        VExpr::Each(kind, s, test, bind) => {
            if let (EachKind::Any, Seq::Descendants(sel)) = (*kind, &**s) {
                for (at, id) in h.descendants(node, sel).enumerate() {
                    if h.truthy(call_bound(h, node, test, f, *bind, V::Node(id), at as f64)?) {
                        return Some(V::Bool(true));
                    }
                }
                return Some(V::Bool(false));
            }
            if *kind == EachKind::FindLast {
                let mut items = Vec::new();
                walk_seq(h, node, s, f, &mut |v, _| { items.push(v); Some(true) })?;
                let mut found = V::Null;
                for at in (0..items.len()).rev() {
                    if h.truthy(call_bound(h, node, test, f, *bind, items[at], at as f64)?) { found = items[at]; break; }
                }
                found
            } else {
                // Items are tested as they come; the first deciding one ends
                // the sequence (later items are never computed).
                let mut at = 0usize;
                let mut decided = None;
                walk_seq(h, node, s, f, &mut |v, f| {
                    // A stage that keeps going after a stop must not undo the answer.
                    if decided.is_some() { return Some(false) }
                    let holds = h.truthy(call_bound(h, node, test, f, *bind, v, at as f64)?);
                    at += 1;
                    decided = match kind {
                        EachKind::Any if holds => Some(V::Bool(true)),
                        EachKind::All if !holds => Some(V::Bool(false)),
                        EachKind::Find if holds => Some(v),
                        _ => None,
                    };
                    Some(decided.is_none())
                })?;
                decided.unwrap_or(match kind {
                    EachKind::All => V::Bool(true),
                    EachKind::Any => V::Bool(false),
                    _ => V::Null,
                })
            }
        }
        VExpr::Fold { of, init, body, slot, states } => {
            let mut state = match init {
                Some(init) => Some(eval!(node, init)?),
                None => None,
            };
            let mut seen = Vec::new();
            walk_seq(h, node, of, f, &mut |v, f| {
                let next = match state {
                    None => v,
                    Some(acc) => with_bound(f, *slot, &[acc, v], |f| ev(h, node, body, f))?,
                };
                if *states { seen.push(next) }
                state = Some(next);
                Some(true)
            })?;
            if *states { h.list(&seen)? } else { state.unwrap_or(V::Null) }
        }
        VExpr::Pick { max, of, key, bind } => {
            let mut best: Option<(V, V)> = None;
            let mut index = 0.0;
            walk_seq(h, node, of, f, &mut |v, f| {
                let k = call_bound(h, node, key, f, *bind, v, index)?;
                index += 1.0;
                if best.is_none_or(|(b, _)| {
                    let order = h.unpack(k).compare(&h.unpack(b));
                    if *max { order.is_gt() } else { order.is_lt() }
                }) {
                    best = Some((k, v));
                }
                Some(true)
            })?;
            best.map_or(V::Null, |(_, v)| v)
        }
        // A field holding several nodes (`ev` reads none or one).
        VExpr::Field(label) => h.list(&tree.fields(node, *label).into_iter().map(V::Node).collect::<Vec<_>>())?,
        VExpr::OnField(label, inner) => {
            let items = tree.fields(node, *label).into_iter().map(|id| ev(h, id, inner, f)).collect::<Option<Vec<_>>>()?;
            h.list(&items)?
        }
        VExpr::Contains(haystack, needle) => {
            let (haystack, needle) = (eval!(node, haystack)?, eval!(node, needle)?);
            V::Bool(match haystack {
                V::List(handle) => with_view(h.host, &h.scratch().borrow(), |view| {
                    (0..view.len(handle)).any(|at| view.equal(view.item(handle, at), needle, tree, source))
                }),
                value => h.text_pair(value, needle, |text, needle| text.contains(needle))?,
            })
        }
        VExpr::StartsWith(text, prefix) => {
            let (text, prefix) = (eval!(node, text)?, eval!(node, prefix)?);
            V::Bool(h.text_pair(text, prefix, |text, prefix| text.starts_with(prefix))?)
        }
        VExpr::EndsWith(text, suffix) => {
            let (text, suffix) = (eval!(node, text)?, eval!(node, suffix)?);
            V::Bool(h.text_pair(text, suffix, |text, suffix| text.ends_with(suffix))?)
        }
        VExpr::Hoisted(inner) => {
            let Some(file) = h.file_vm() else { return eval!(node, inner) };
            let key = std::ptr::from_ref(e) as usize;
            if let Some(&known) = file.hoisted.borrow().get(&key) { return Some(known) }
            let value = eval_persist(h.host, node, inner, file)?;
            file.hoisted.borrow_mut().insert(key, value);
            value
        }
        VExpr::Call(function, items) => {
            let mut args = [V::Null; 3];
            let direct = items.len() <= args.len();
            if direct {
                for (slot, item) in args.iter_mut().zip(items.iter()) {
                    *slot = eval!(node, item)?;
                }
                // List arguments stay in the arena.
                if let Some(result) = list_call(h, function.name, &args[..items.len()]) {
                    return result;
                }
            }
            let mut values = Vec::with_capacity(items.len());
            for (at, item) in items.iter().enumerate() {
                let v = if direct { args[at] } else { eval!(node, item)? };
                values.push(h.unpack(v));
            }
            let result = h.result((function.call)(&values).map_err(|error| format!("{}: {error}", function.name)))?;
            h.pack(&result)?
        }
        VExpr::Builtin(builtin) => {
            let value = h.builtin(node, *builtin)?;
            h.pack(&value)?
        }
        VExpr::Option(index) => h.pack(&h.option(*index)?)?,
        VExpr::Debug(inner, label) => {
            let value = eval!(node, inner)?;
            h.debug(node, label, &h.unpack(value));
            value
        }
        VExpr::Position(offset, read) => {
            let at = h.position(h.num(eval!(node, offset)?)?)?;
            match read {
                PositionRead::Key(key) => V::Num(at.get(usize::from(*key)) as f64),
                PositionRead::Whole(shape) => {
                    let items: Vec<V> = (0..Position::KEYS.len()).map(|key| V::Num(at.get(key) as f64)).collect();
                    V::Record(*shape, h.allocate(&items)?)
                }
            }
        }
        VExpr::Get(record, key) => {
            let record = eval!(node, record)?;
            let key = eval!(node, key)?;
            match (record, key) {
                (V::List(handle), V::Num(at)) => with_view(h.host, &h.scratch().borrow(), |view| {
                    (at >= 0.0 && at.fract() == 0.0 && (at as usize) < view.len(handle)).then(|| view.item(handle, at as usize))
                }).unwrap_or(V::Null),
                _ => {
                    let key = h.unpack(key).text().into_owned();
                    h.key(record, &key)
                }
            }
        }
        VExpr::Containing(sel) => h.containing(node, sel)?.map_or(V::Null, V::Node),
        VExpr::NodeAt(offset) => match eval!(node, offset)? {
            V::Null => V::Null,
            at => {
                let at = (h.num(at)?.max(0.0) as usize).min(source.len()) as u32;
                tree.innermost_at(h.grammar(), at, u32::MAX).filter(|&id| !tree.is_root(id)).map_or(V::Null, V::Node)
            }
        },
        VExpr::Token(read, inner, pairs, shape) => {
            use crate::expr::TokenRead;
            let V::Node(id) = eval!(node, inner)? else { return Some(V::Null) };
            let pairs = match pairs {
                Some(pairs) => Some(eval!(node, pairs)?),
                None => None,
            };
            let Some(tokens) = h.host.tokens() else { return Some(V::Null) };
            let (start, end) = (tree.node(id).start, tree.node(id).end);
            let text = |(from, to): (u32, u32)| source.get(from as usize..to as usize).unwrap_or("");
            let record = |index: usize| {
                let span = tokens.0[index];
                let exact = tree.innermost_at(h.grammar(), span.0, u32::MAX)
                    .filter(|&found| !tree.is_root(found) && tree.node(found).start == span.0 && tree.node(found).end == span.1);
                let items = [
                    h.pack(&Value::from(text(span)))?,
                    V::Num(f64::from(span.0)),
                    V::Num(f64::from(span.1)),
                    exact.map_or(V::Null, V::Node),
                ];
                Some(V::Record(*shape, h.allocate(&items)?))
            };
            let found = match read {
                TokenRead::First => tokens.after(start).filter(|&i| tokens.0[i].1 <= end),
                TokenRead::Last => tokens.before(end).filter(|&i| tokens.0[i].0 >= start),
                TokenRead::Before => tokens.before(start),
                TokenRead::After => tokens.after(end),
                TokenRead::List => {
                    let texts: Vec<Value> = tokens.within(start, end).iter().map(|&span| Value::from(text(span))).collect();
                    return h.pack(&Value::list(texts));
                }
                TokenRead::Pair => {
                    let pairs = h.unpack(pairs?);
                    let Value::List(pairs) = &pairs else { return Some(V::Null) };
                    let pairs: Vec<(String, String)> = pairs.iter().filter_map(|pair| match pair {
                        Value::List(ends) if ends.len() == 2 => Some((ends[0].text().into_owned(), ends[1].text().into_owned())),
                        _ => None,
                    }).collect();
                    let pairs: Vec<(&str, &str)> = pairs.iter().map(|(open, close)| (open.as_str(), close.as_str())).collect();
                    let opener = tokens.after(start).filter(|&i| tokens.0[i].0 == start);
                    let closer = tokens.before(end).filter(|&i| tokens.0[i].1 == end);
                    opener.and_then(|i| tokens.partner(i, source, &pairs))
                        .or_else(|| closer.and_then(|i| tokens.partner(i, source, &pairs)))
                }
            };
            match found {
                Some(index) => record(index)?,
                None => V::Null,
            }
        }
        VExpr::OwnChild(last, kinds, inner) => {
            let fits = |edge: &&crate::grammar::Edge| kinds.iter().any(|&k| h.grammar().is_a(tree.node(edge.node).matcher, k));
            let children = tree.children(node);
            let child = if *last { children.iter().rev().find(fits) } else { children.iter().find(fits) };
            match child {
                Some(edge) => eval!(edge.node, inner)?,
                None => V::Null,
            }
        }
        VExpr::KindName(inner) => match eval!(node, inner)? {
            V::Node(id) => match tree.node(id).matcher {
                crate::grammar::ROOT => h.pack(&Value::from(format!(".{}", h.grammar().langs[h.host.lang()].name)))?,
                crate::grammar::TEXT => V::Null,
                m => V::Str(intern(&h.grammar().matchers[m as usize].name)),
            },
            _ => V::Null,
        },
        VExpr::Template(parts) => {
            let mut text = String::new();
            for part in parts.iter() {
                let v = eval!(node, part)?;
                text.push_str(&h.unpack(v).text());
            }
            h.pack(&Value::from(text))?
        }
        VExpr::Const(_) | VExpr::Bound(_) | VExpr::Attr(_) | VExpr::ParentAttr(_) | VExpr::Fact { .. } | VExpr::Inlined(..) | VExpr::Is { .. }
        | VExpr::InField(..) | VExpr::InFields(_) | VExpr::FieldPresent(_) | VExpr::FieldCount(_) | VExpr::OnParent(_) | VExpr::OnSibling(..)
        | VExpr::OnAncestor(..) | VExpr::IsValue(..) | VExpr::Let(..) | VExpr::Not(_) | VExpr::Neg(_) | VExpr::If(..) | VExpr::Binary(..) | VExpr::IsNull(_)
        | VExpr::NonEmpty(_) | VExpr::Coalesce(..) | VExpr::Nullish(..) | VExpr::Node | VExpr::Text | VExpr::Parent
        | VExpr::Offset | VExpr::EndOffset | VExpr::Key(..) | VExpr::Trait(..) | VExpr::CallFn(..) => unreachable!("ev evaluates these itself"),
    })
}

/// A set of matchers, as a bitset over matcher ids (ROOT and TEXT are never
/// members: they hold no attributes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KindSet(Vec<u64>);

impl KindSet {
    pub fn empty(matchers: usize) -> Self {
        KindSet(vec![0; matchers.div_ceil(64)])
    }

    pub fn all(matchers: usize) -> Self {
        let mut set = Self::empty(matchers);
        for k in 0..matchers as u32 {
            set.insert(k);
        }
        set
    }

    /// Adds `k`; whether it was new. Ids outside the set (ROOT, TEXT) are ignored.
    pub fn insert(&mut self, k: u32) -> bool {
        let Some(word) = self.0.get_mut(k as usize / 64) else { return false };
        let bit = 1u64 << (k % 64);
        let new = *word & bit == 0;
        *word |= bit;
        new
    }

    pub fn contains(&self, k: u32) -> bool {
        self.0.get(k as usize / 64).is_some_and(|word| word >> (k % 64) & 1 == 1)
    }

    pub fn extend(&mut self, other: &KindSet) {
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a |= b;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|&w| w == 0)
    }

    /// The kinds in this set and not in `other`.
    pub fn without(&self, other: &KindSet) -> KindSet {
        KindSet(self.0.iter().enumerate().map(|(i, &word)| word & !other.0.get(i).copied().unwrap_or(0)).collect())
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().enumerate().flat_map(|(i, &word)| {
            let mut rest = word;
            std::iter::from_fn(move || {
                if rest == 0 { return None }
                let bit = rest.trailing_zeros();
                rest &= rest - 1;
                Some((i * 64) as u32 + bit)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::functions;

    #[test]
    fn record_and_list_values_preserve_keys_paths_and_container_semantics() {
        use crate::grammar::{Edge, Node};
        struct TestHost {
            tree: Tree,
            lines: crate::line_index::LineIndex,
            values: Values,
        }
        impl Host for TestHost {
            fn tree(&self) -> &Tree { &self.tree }
            fn grammar(&self) -> &Grammar { panic!("no grammar queries") }
            fn source(&self) -> &str { "x" }
            fn lines(&self) -> &crate::line_index::LineIndex { &self.lines }
            fn attr(&self, _: u32, _: u16) -> Option<V> { None }
            fn fact(&self, _: u32, _: usize, _: FactOf) -> Option<V> { None }
            fn values(&self) -> &Values { &self.values }
        }
        let mut host = TestHost {
            tree: Tree::from_native(vec![
                Node { matcher: TEXT, start: 0, end: 1, children: vec![] },
                Node { matcher: ROOT, start: 0, end: 1, children: vec![Edge { node: 0, label: 0 }] },
                Node { matcher: TEXT, start: 0, end: 1, children: vec![] },
                Node { matcher: TEXT, start: 0, end: 1, children: vec![] },
                Node { matcher: ROOT, start: 0, end: 1, children: vec![Edge { node: 2, label: 0 }, Edge { node: 3, label: 0 }] },
                Node { matcher: TEXT, start: 0, end: 0, children: vec![] },
                Node { matcher: ROOT, start: 0, end: 0, children: vec![Edge { node: 5, label: 0 }] },
            ], 1),
            lines: crate::line_index::LineIndex::new("x"),
            values: Values::default(),
        };
        let num = |n| CExpr::Const(Value::Num(n));
        let record = || CExpr::Record(vec![
            ("size".into(), num(3.0)),
            ("size".into(), num(9.0)),
            ("owner".into(), CExpr::Builtin(Builtin::Node)),
        ]);
        let call = |name, value| CExpr::Call(functions::lookup(name).expect("registered"), vec![value]);
        let list = || CExpr::Const(Value::list(vec![Value::Num(2.0), Value::Num(5.0)]));
        let empty_record = || CExpr::Const(Value::record(Vec::new()));
        let regex = |value| CExpr::Call(functions::lookup("re_test").expect("registered"), vec![value, CExpr::Const(Value::from("."))]);
        for (expression, expected) in [
            (call("count", CExpr::List(vec![CExpr::Builtin(Builtin::Node), record()])), V::Num(2.0)),
            (call("sum", CExpr::Member(Box::new(CExpr::List(vec![CExpr::Builtin(Builtin::Node), record()])),
                "size".into(), Some(Box::new(CExpr::Builtin(Builtin::Line))))), V::Num(4.0)),
            (call("count", call("compact", CExpr::List(vec![
                CExpr::Const(Value::Null), CExpr::Const(Value::from("")), CExpr::List(vec![CExpr::Const(Value::from(""))]),
                num(0.0), CExpr::Const(Value::Bool(false)), record(),
            ]))), V::Num(3.0)),
            (CExpr::Key(Box::new(record()), "size".into()), V::Num(3.0)),
            (CExpr::Key(Box::new(record()), "absent".into()), V::Null),
            (CExpr::Member(Box::new(record()), "size".into(), None), V::Num(3.0)),
            (CExpr::Path(Box::new(record()), vec!["owner".into(), "line".into()],
                vec![None, Some(CExpr::Builtin(Builtin::Line))]), V::Num(1.0)),
            (call("count", CExpr::If(Box::new(CExpr::Const(Value::Bool(true))), Box::new(list()), Box::new(empty_record()))), V::Num(2.0)),
            (CExpr::Member(Box::new(list()), "size".into(), None), V::Null),
            (CExpr::Not(Box::new(empty_record())), V::Bool(true)),
            (CExpr::NonEmpty(Box::new(empty_record())), V::Null),
            (regex(CExpr::Const(Value::Null)), V::Bool(false)),
            (regex(CExpr::Const(Value::Bool(true))), V::Bool(true)),
            (regex(num(4.0)), V::Bool(true)),
            (regex(list()), V::Bool(true)),
            (regex(record()), V::Bool(true)),
            (CExpr::Binary(BinOp::Eq, Box::new(list()), Box::new(CExpr::Const(Value::list(vec![
                Value::from("2"), Value::Num(5.0),
            ])))), V::Bool(true)),
            (CExpr::Binary(BinOp::Eq,
                Box::new(CExpr::Const(Value::record(vec![("a".into(), Value::Num(1.0)), ("b".into(), Value::Bool(true))]))),
                Box::new(CExpr::Const(Value::record(vec![("b".into(), Value::Bool(true)), ("a".into(), Value::from("1"))])))),
                V::Bool(true)),
        ] {
            let lowered = lower(&expression, &[], &mut host.values);
            assert_eq!(eval(&host, 0, &lowered).map(|v| v.value), Some(expected), "{expression:?}");
        }
        let projection = call("count", CExpr::OnField(0, Box::new(list())));
        let lowered = lower(&projection, &[], &mut host.values);
        assert_eq!(eval(&host, 1, &lowered).map(|v| v.value), Some(V::Num(2.0)), "one field's list is the sequence, not one nested item");
        assert_eq!(eval(&host, 4, &lowered).map(|v| v.value), Some(V::Num(2.0)), "multiple fields keep nested lists");
        let children = call("count", CExpr::Relative(Relative::Children, Box::new(list())));
        let lowered = lower(&children, &[], &mut host.values);
        assert_eq!(eval(&host, 4, &lowered).map(|v| v.value), Some(V::Num(2.0)), "children keep nested lists");
        let fallback = CExpr::Binary(BinOp::Rem, Box::new(num(1.0)), Box::new(num(0.0)));
        let invalid = lower(&fallback, &[], &mut host.values);
        let field_else = lower(&CExpr::FieldElse(0, Box::new(fallback)), &[], &mut host.values);
        // Fields are nodes; their source is "x" (or empty).
        let texts = |node| match eval(&host, node, &field_else).unwrap().value(&host, "x") {
            Value::List(items) => items.iter().map(|item| item.text().into_owned()).collect::<Vec<_>>(),
            one => vec![one.text().into_owned()],
        };
        assert_eq!((texts(1), texts(4), texts(6)), (vec!["x".to_owned()], vec!["x".to_owned(), "x".to_owned()], vec![String::new()]));
        let missing = lower(&CExpr::FieldElse(99, Box::new(num(9.0))), &[], &mut host.values);
        assert_eq!(eval(&host, 1, &missing).unwrap().value(&host, "x"), Value::Num(9.0));
        let composite = lower(&record(), &[], &mut host.values);
        let file = FileVm::default();
        let escaped = eval(&host, 0, &composite).unwrap().persist(&file).unwrap();
        let file_bytes = file.values.borrow().bytes();
        for _ in 0..100 {
            let evaluated = eval(&host, 0, &composite).unwrap();
            assert!(evaluated.truthy(&host));
            assert!(evaluated.scratch.bytes() > 0);
        }
        assert_eq!(file.values.borrow().bytes(), file_bytes, "discarded evaluations must not retain payloads");
        let scratch = values::Arena::default();
        let persistent = file.values.borrow();
        let view = values::View { config: &host.values, scratch: &scratch, file: &persistent };
        let V::Record(shape, handle) = escaped else { panic!("record"); };
        assert_eq!(view.key(shape, handle, "size"), V::Num(3.0));
        let owned_list = lower(&CExpr::List(vec![CExpr::Builtin(Builtin::Text)]), &[], &mut host.values);
        let target = lower_condition(&CExpr::List(vec![CExpr::Builtin(Builtin::Text), CExpr::Param(0)]), &[], &[], &mut host.values, true);
        let session = Session::new(&host, 0, &[]);
        assert_eq!(session.value_on(0, &target, Some(5)), Some(Value::list(vec![Value::from("x"), Value::Node(5, "".into())])));
        let first = session.value_on(0, &owned_list, None).expect("owned result");
        assert_eq!(session.value_on(0, &invalid, None), None);
        assert_eq!(session.value_on(5, &owned_list, None), Some(Value::list(vec![Value::from("")])));
        assert_eq!(first, Value::list(vec![Value::from("x")]));
        let enabled = VExpr::Key(Box::new(VExpr::Bound(0)), "enabled".into());
        let context = |enabled| Value::record(vec![
            ("enabled".into(), Value::Bool(enabled)),
            ("conditions".into(), Value::list(vec![Value::from("module")])),
        ]);
        assert_eq!(session.holds_with(&enabled, &context(false)), Some(false));
        assert_eq!(session.holds_with(&enabled, &context(true)), Some(true));
        let conditions = VExpr::Key(Box::new(VExpr::Bound(0)), "conditions".into());
        assert_eq!(session.value_with(&conditions, &context(true)), Some(Value::list(vec![Value::from("module")])));
    }

    #[test]
    fn holds_fast_agrees_with_the_vm_wherever_it_answers() {
        use crate::grammar::{Edge, Node};
        struct TestHost { tree: Tree, lines: crate::line_index::LineIndex, attrs: Vec<V> }
        impl Host for TestHost {
            fn tree(&self) -> &Tree { &self.tree }
            fn grammar(&self) -> &Grammar { panic!("no grammar queries") }
            fn source(&self) -> &str { "1" }
            fn lines(&self) -> &crate::line_index::LineIndex { &self.lines }
            fn attr(&self, _: u32, attr: u16) -> Option<V> { self.attrs.get(usize::from(attr)).copied() }
            fn fact(&self, _: u32, _: usize, _: FactOf) -> Option<V> { None }
            fn values(&self) -> &Values {
                static VALUES: OnceLock<Values> = OnceLock::new();
                VALUES.get_or_init(Values::default)
            }
        }
        let text = |s| V::Str(dx_ir::vm::intern(s));
        let constants = [V::Null, V::Bool(true), V::Bool(false), V::Num(1.0), V::Num(0.0), text("1"), text("true"), text("")];
        let host = TestHost {
            // Node 1 has one field (node 0, text "1"); node 0 has none.
            tree: Tree::from_native(vec![
                Node { matcher: TEXT, start: 0, end: 1, children: vec![] },
                Node { matcher: ROOT, start: 0, end: 1, children: vec![Edge { node: 0, label: 0 }] },
            ], 1),
            lines: crate::line_index::LineIndex::new("1"),
            attrs: constants.iter().copied().chain([V::Node(0)]).collect(),
        };
        let attrs = (0..host.attrs.len() as u16).map(VExpr::Attr);
        let mut shapes: Vec<VExpr> = constants.iter().map(|&k| VExpr::Const(k)).collect();
        shapes.extend([VExpr::FieldPresent(0), VExpr::Not(Box::new(VExpr::FieldPresent(0))), VExpr::FieldPresent(1)]);
        for attr in attrs {
            shapes.push(attr.clone());
            shapes.push(VExpr::Not(Box::new(attr.clone())));
            for &k in &constants {
                for op in [BinOp::Eq, BinOp::Ne] {
                    shapes.push(VExpr::Binary(op, Box::new(attr.clone()), Box::new(VExpr::Const(k))));
                    shapes.push(VExpr::Binary(op, Box::new(VExpr::Const(k)), Box::new(attr.clone())));
                }
            }
        }
        for &k in &constants {
            for op in [BinOp::Eq, BinOp::Ne] {
                shapes.push(VExpr::Binary(op, Box::new(VExpr::Field(0)), Box::new(VExpr::Const(k))));
            }
        }
        let mut answered = 0;
        for node in [0, 1] {
            for shape in &shapes {
                let Some(fast) = holds_fast(&host, node, shape) else { continue };
                answered += 1;
                assert_eq!(fast, Session::new(&host, node, &[]).holds_on(node, shape), "node {node}: {shape:?}");
            }
        }
        assert!(answered > shapes.len(), "holds_fast answered only {answered} shapes");
    }

    #[test]
    fn grouping_preserves_loose_keys_and_first_seen_order() {
        use crate::grammar::Node;
        struct TestHost { tree: Tree, lines: crate::line_index::LineIndex, values: Values }
        impl Host for TestHost {
            fn tree(&self) -> &Tree { &self.tree }
            fn grammar(&self) -> &Grammar { panic!("no grammar queries") }
            fn source(&self) -> &str { "" }
            fn lines(&self) -> &crate::line_index::LineIndex { &self.lines }
            fn attr(&self, _: u32, _: u16) -> Option<V> { None }
            fn fact(&self, _: u32, _: usize, _: FactOf) -> Option<V> { None }
            fn values(&self) -> &Values { &self.values }
        }
        let mut host = TestHost {
            tree: Tree::from_native(vec![Node { matcher: ROOT, start: 0, end: 0, children: vec![] }], 0),
            lines: crate::line_index::LineIndex::new(""), values: Values::default(),
        };
        let record = |value| Value::record(vec![("a".into(), value)]);
        let input = vec![Value::Num(2.0), record(Value::Num(1.0)), Value::from("2"), record(Value::from("1")), Value::Num(3.0)];
        let expression = CExpr::Each(Box::new(crate::expr::pipeline::Stage {
            kind: Each::GroupBy, depth: 0, arity: 1, input: CExpr::Const(Value::list(input.clone())),
            args: vec![], body: CExpr::Param(0),
        }));
        let expression = lower(&expression, &[], &mut host.values);
        let result = eval(&host, 0, &expression).expect("grouped").value(&host, "");
        let group = |key, items| Value::record(vec![("key".into(), key), ("items".into(), Value::list(items))]);
        assert_eq!(result, Value::list(vec![
            group(input[0].clone(), vec![input[0].clone(), input[2].clone()]),
            group(input[1].clone(), vec![input[1].clone(), input[3].clone()]),
            group(input[4].clone(), vec![input[4].clone()]),
        ]));
    }

    #[test]
    fn position_and_remainder_reads_preserve_boundaries_and_failure() {
        use crate::grammar::{Edge, Node};
        struct TestHost {
            tree: Tree,
            lines: crate::line_index::LineIndex,
        }
        impl Host for TestHost {
            fn tree(&self) -> &Tree { &self.tree }
            fn grammar(&self) -> &Grammar { panic!("no grammar queries") }
            fn source(&self) -> &str { "a\r\n\u{3b2}\nc" }
            fn lines(&self) -> &crate::line_index::LineIndex { &self.lines }
            fn attr(&self, _: u32, _: u16) -> Option<V> { None }
            fn fact(&self, _: u32, _: usize, _: FactOf) -> Option<V> { None }
            fn values(&self) -> &Values {
                static VALUES: OnceLock<Values> = OnceLock::new();
                VALUES.get_or_init(Values::default)
            }
        }
        let leaf = |start, end| Node { matcher: TEXT, start, end, children: vec![] };
        let host = TestHost { lines: crate::line_index::LineIndex::new("a\r\n\u{3b2}\nc"), tree: Tree::from_native(vec![
            leaf(0, 1), leaf(3, 5), leaf(6, 7), leaf(7, 7),
            Node { matcher: ROOT, start: 0, end: 7, children: vec![
                Edge { node: 0, label: 7 }, Edge { node: 1, label: 8 },
                Edge { node: 2, label: 7 }, Edge { node: 3, label: u16::MAX },
                Edge { node: 0, label: 7 },
            ] },
        ], 4) };
        let run = |node, expression: CExpr| eval(&host, node, &lower(&expression, &[], &mut Values::default())).map(|v| v.value);
        for (node, index, line) in [(0, 0.0, 1.0), (1, 0.0, 2.0), (2, 2.0, 3.0)] {
            assert_eq!(run(node, CExpr::Builtin(Builtin::Index)), Some(V::Num(index)));
            assert_eq!(run(node, CExpr::Builtin(Builtin::Line)), Some(V::Num(line)));
        }
        assert_eq!(run(4, CExpr::Builtin(Builtin::Index)), Some(V::Null));
        let sibling = |relative| CExpr::Relative(relative, Box::new(CExpr::Builtin(Builtin::Line)));
        assert_eq!(run(0, sibling(Relative::Previous)), Some(V::Null));
        assert_eq!(run(0, sibling(Relative::Next)), Some(V::Num(1.0)));
        assert_eq!(run(2, sibling(Relative::Previous)), Some(V::Num(1.0)));
        assert_eq!(run(3, sibling(Relative::Next)), Some(V::Null));
        let remainder = |a, b| CExpr::Binary(BinOp::Rem, Box::new(CExpr::Const(a)), Box::new(CExpr::Const(b)));
        assert_eq!(run(0, remainder(Value::from("-5"), Value::Num(2.0))), Some(V::Num(-1.0)));
        assert_eq!(run(0, remainder(Value::Num(1.0), Value::Num(0.0))), None);
        assert_eq!(run(0, remainder(Value::from("invalid"), Value::Num(2.0))), None);
        assert_eq!(run(0, CExpr::Binary(BinOp::And, Box::new(CExpr::Const(Value::Bool(false))),
            Box::new(remainder(Value::Num(1.0), Value::Num(0.0))))), Some(V::Bool(false)));
    }

    #[test]
    fn holds_with_watch_detects_direct_computed_and_reflection_reads() {
        use crate::grammar::Node;
        struct TestHost {
            tree: Tree,
            lines: crate::line_index::LineIndex,
            values: Values,
        }
        impl Host for TestHost {
            fn tree(&self) -> &Tree { &self.tree }
            fn grammar(&self) -> &Grammar { panic!("no grammar queries") }
            fn source(&self) -> &str { "" }
            fn lines(&self) -> &crate::line_index::LineIndex { &self.lines }
            fn attr(&self, _: u32, _: u16) -> Option<V> { None }
            fn fact(&self, _: u32, _: usize, _: FactOf) -> Option<V> { None }
            fn values(&self) -> &Values { &self.values }
        }
        let mut values = Values::default();
        let config_only = lower_condition(
            &CExpr::Binary(
                BinOp::Eq,
                Box::new(CExpr::Key(Box::new(CExpr::Key(Box::new(CExpr::Param(0)), "config".into())), "module".into())),
                Box::new(CExpr::Const(Value::from("esnext"))),
            ),
            &[],
            &[],
            &mut values,
            true,
        );
        let direct_pkg = lower_condition(
            &CExpr::Key(Box::new(CExpr::Param(0)), "package".into()),
            &[],
            &[],
            &mut values,
            true,
        );
        let computed_pkg = lower_condition(
            &CExpr::Call(
                crate::expr::functions::lookup("get").expect("registered"),
                vec![
                    CExpr::Param(0),
                    CExpr::Template(vec![CExpr::Const(Value::from("pack")), CExpr::Const(Value::from("age"))]),
                ],
            ),
            &[],
            &[],
            &mut values,
            true,
        );
        let keys_reflect = lower_condition(
            &CExpr::Call(crate::expr::functions::lookup("keys").expect("registered"), vec![CExpr::Param(0)]),
            &[],
            &[],
            &mut values,
            true,
        );
        let short_circuit = lower_condition(
            &CExpr::Binary(
                BinOp::And,
                Box::new(CExpr::Const(Value::Bool(false))),
                Box::new(CExpr::Key(Box::new(CExpr::Param(0)), "package".into())),
            ),
            &[],
            &[],
            &mut values,
            true,
        );
        let host = TestHost {
            lines: crate::line_index::LineIndex::new(""),
            tree: Tree::from_native(vec![Node { matcher: ROOT, start: 0, end: 0, children: vec![] }], 0),
            values,
        };
        let base = Value::record(vec![
            ("config".into(), Value::record(vec![("module".into(), Value::from("esnext"))])),
            ("package".into(), Value::Null),
        ]);
        let session = Session::new(&host, 0, &[]);
        assert_eq!(session.holds_with_watch(&config_only, &base, "package"), Ok(Some(true)));
        assert_eq!(session.holds_with_watch(&short_circuit, &base, "package"), Ok(Some(false)));
        assert_eq!(session.holds_with_watch(&direct_pkg, &base, "package"), Err(()));
        assert_eq!(session.holds_with_watch(&computed_pkg, &base, "package"), Err(()));
        assert_eq!(session.holds_with_watch(&keys_reflect, &base, "package"), Err(()));
    }
}
