//! Flat 8-byte stack bytecode compiler and interpreter for [`VExpr`].
//!
//! Compiles compound [`VExpr`] trees once (lazily per config) into a contiguous
//! `Box<[Op]>` executed in a single tight loop over a fixed stack-allocated
//! `[V; 16]` buffer, eliminating `Box<VExpr>` pointer-chasing and recursive
//! Rust call frames on hot rule, attribute, and helper-function paths.

use super::{binary_rest, ev_inner, ev_rare, handle_of, is_a, list_call, parent_layer, value_kind, with_view, Host, Runtime, V, VExpr, MAX_CALL_DEPTH};
use crate::expr::{Builtin, FactOf, IsTest, NodeSel, Value};
use crate::grammar::FieldOne;
use dx_ir::expr::{HandleId, QueryId};
use dx_ir::functions::Function;
use dx_ir::ops::{BinOp, Quantifier};
use dx_ir::semantic::Value as SemanticValue;
use dx_ir::vm::{intern, ConstText};

/// One 8-byte bytecode instruction.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Op {
    // Leaves (+1 stack)
    Null,
    Bool(bool),
    Const(u32),
    Bound(u16),
    Local(u16),
    Node,
    Text,
    Parent,
    Offset,
    EndOffset,
    Index,
    Line,
    Option(u32),
    Builtin(u16),
    Containing(u32),
    Ancestor(u32),
    Attr(u16),
    AttrEq { attr: u16, const_idx: u16 },
    AttrNe { attr: u16, const_idx: u16 },
    ParentAttr(u16),
    Fact(u32),
    Field(u16),
    FieldEq { label: u16, const_idx: u16 },
    FieldNe { label: u16, const_idx: u16 },
    FieldPresent(u16),
    FieldCount(u16),
    Is { parent: bool, kinds: u16 },
    InField { label: u16, kinds: u16 },
    InFields(u16),
    /// Checks `MAX_CALL_DEPTH` and notes function `i` for an inlined call;
    /// overflows delegate to `prog.rare[rare]` for exact error semantics.
    NoteInlined { func: u16, rare: u16 },

    // Unary in-place (top -> top)
    Not,
    Neg,
    IsNull,
    NonEmpty,
    ToBool,
    KindName,
    IsValue(u16),
    IsTests(u32),
    Trait(u32),
    ReTest(u32),
    Key(u16),
    MemberKey(u16),

    // Binary (-1 stack)
    Eq,
    Ne,
    BinRest(BinOp),
    Contains,
    StartsWith,
    EndsWith,

    // Control flow (absolute pc: u32)
    Jump(u32),
    /// Pop top; if falsy, jump to `pc`.
    JumpIfFalse(u32),
    /// Peek top; if falsy, overwrite top with `V::Bool(false)` and jump; else pop.
    AndJump(u32),
    /// Peek top; if truthy, overwrite top with `V::Bool(true)` and jump; else pop.
    OrJump(u32),
    /// Peek top; if `V::Node(_)`, jump; else pop.
    CoalesceJump(u32),
    /// Peek top; if not `V::Null`, jump; else pop.
    NullishJump(u32),

    // Node context switching
    /// On `FieldOne::None`, push `V::Null` and jump to `fail` (after `LeaveNode`).
    /// On `FieldOne::One(one)`, push `node` and set `node = one`.
    /// On `FieldOne::Many`, execute slice `[pc..fail-1]` for each field node,
    /// collect into a `V::List`, push it, and jump to `fail`.
    EnterField { label: u16, fail: u32 },
    EnterParent(u32),
    EnterSibling { after: bool, fail: u32 },
    /// Index into `prog.ancestors: Box<[(u32, u32)]>` `(matcher, fail)`.
    EnterAncestor(u32),
    /// Pops `base`; if `V::Node(id)`, pushes `node` and enters `id`; else
    /// handles record/scalar/list projection and jumps to `fail` (after `LeaveNode`).
    EnterMember { key: u16, fail: u32 },
    /// If `tree.field_one(node, label)` is present, pushes field value and jumps to `done`;
    /// otherwise falls through to the fallback expression.
    FieldElse { label: u16, done: u32 },
    LeaveNode,

    // Frame binding (`Let`)
    Bind(u16),
    Unbind(u16),

    // Calls & constructors
    /// Index into `prog.fn_calls: Box<[(u32, u16)]>` `(func_id, argc)`.
    CallFn(u32),
    /// Index into `prog.builtins_call: Box<[(&'static Function, u16)]>`.
    CallBuiltin(u32),
    /// Index into `prog.queries: Box<[(QueryId, Option<HandleId>, u16)]>`.
    QueryCall(u32),
    MakeList(u16),
    MakeRecord { shape: u16, len: u16 },

    // Direct delegation to `ev_rare` for complex/rare `VExpr` variants.
    Rare(u32),
}

const _: () = assert!(std::mem::size_of::<Op>() == 8);

/// Compiled flat bytecode program for one [`VExpr`].
#[derive(Debug)]
pub struct Program {
    code: Box<[Op]>,
    consts: Box<[V]>,
    kinds: Box<[Box<[u32]>]>,
    in_fields: Box<[Box<[(u16, Box<[u32]>)]>]>,
    facts: Box<[(usize, FactOf)]>,
    keys: Box<[Box<str>]>,
    ancestors: Box<[(u32, u32)]>,
    ancestors_field: Box<[(u32, Option<u16>)]>,
    builtins: Box<[Builtin]>,
    containings: Box<[NodeSel]>,
    is_tests: Box<[Box<[IsTest]>]>,
    traits: Box<[(SemanticValue, Quantifier, u64)]>,
    re_tests: Box<[ConstText]>,
    fn_calls: Box<[(u32, u16)]>,
    builtins_call: Box<[(&'static Function, u16)]>,
    queries: Box<[(QueryId, Option<HandleId>, u16)]>,
    rare: Box<[VExpr]>,
    max_stack: u16,
    max_nodes: u16,
    max_binds: u16,
}

impl Program {
    /// Compiles `expr` to flat bytecode when it benefits from flat execution
    /// (compound expressions); returns `None` for single-node leaves where
    /// direct evaluation has zero overhead.
    pub fn compile(expr: &VExpr) -> Option<Self> {
        match expr {
            VExpr::Const(_) | VExpr::Bound(_) | VExpr::Node | VExpr::Text | VExpr::Parent
            | VExpr::Offset | VExpr::EndOffset | VExpr::Attr(_) | VExpr::ParentAttr(_)
            | VExpr::Field(_) | VExpr::FieldPresent(_) | VExpr::FieldCount(_)
            | VExpr::Is { .. } | VExpr::InField(..) | VExpr::InFields(_)
            | VExpr::Local(_) | VExpr::Fact { .. } => return None,
            _ => {}
        }
        let mut c = Compiler::default();
        if !c.emit_expr(expr) {
            return None;
        }
        if c.code.len() <= 1 && matches!(c.code.first(), Some(Op::Rare(_))) {
            return None;
        }
        Some(Program {
            code: c.code.into_boxed_slice(),
            consts: c.consts.into_boxed_slice(),
            kinds: c.kinds.into_boxed_slice(),
            in_fields: c.in_fields.into_boxed_slice(),
            facts: c.facts.into_boxed_slice(),
            keys: c.keys.into_boxed_slice(),
            ancestors: c.ancestors.into_boxed_slice(),
            ancestors_field: c.ancestors_field.into_boxed_slice(),
            builtins: c.builtins.into_boxed_slice(),
            containings: c.containings.into_boxed_slice(),
            is_tests: c.is_tests.into_boxed_slice(),
            traits: c.traits.into_boxed_slice(),
            re_tests: c.re_tests.into_boxed_slice(),
            fn_calls: c.fn_calls.into_boxed_slice(),
            builtins_call: c.builtins_call.into_boxed_slice(),
            queries: c.queries.into_boxed_slice(),
            rare: c.rare.into_boxed_slice(),
            max_stack: c.max_stack,
            max_nodes: c.max_nodes,
            max_binds: c.max_binds,
        })
    }
}

#[derive(Default)]
struct Compiler {
    code: Vec<Op>,
    consts: Vec<V>,
    kinds: Vec<Box<[u32]>>,
    in_fields: Vec<Box<[(u16, Box<[u32]>)]>>,
    facts: Vec<(usize, FactOf)>,
    keys: Vec<Box<str>>,
    ancestors: Vec<(u32, u32)>,
    ancestors_field: Vec<(u32, Option<u16>)>,
    builtins: Vec<Builtin>,
    containings: Vec<NodeSel>,
    is_tests: Vec<Box<[IsTest]>>,
    traits: Vec<(SemanticValue, Quantifier, u64)>,
    re_tests: Vec<ConstText>,
    fn_calls: Vec<(u32, u16)>,
    builtins_call: Vec<(&'static Function, u16)>,
    queries: Vec<(QueryId, Option<HandleId>, u16)>,
    rare: Vec<VExpr>,
    cur_stack: u16,
    max_stack: u16,
    cur_nodes: u16,
    max_nodes: u16,
    cur_binds: u16,
    max_binds: u16,
}

impl Compiler {
    fn push(&mut self, n: u16) {
        self.cur_stack = self.cur_stack.saturating_add(n);
        if self.cur_stack > self.max_stack {
            self.max_stack = self.cur_stack;
        }
    }

    fn pop(&mut self, n: u16) {
        self.cur_stack = self.cur_stack.saturating_sub(n);
    }

    fn push_node(&mut self) {
        self.cur_nodes = self.cur_nodes.saturating_add(1);
        if self.cur_nodes > self.max_nodes {
            self.max_nodes = self.cur_nodes;
        }
    }

    fn pop_node(&mut self) {
        self.cur_nodes = self.cur_nodes.saturating_sub(1);
    }

    fn push_bind(&mut self) {
        self.cur_binds = self.cur_binds.saturating_add(1);
        if self.cur_binds > self.max_binds {
            self.max_binds = self.cur_binds;
        }
    }

    fn pop_bind(&mut self) {
        self.cur_binds = self.cur_binds.saturating_sub(1);
    }

    fn add_const(&mut self, v: V) -> Option<u32> {
        let idx = u32::try_from(self.consts.len()).ok()?;
        self.consts.push(v);
        Some(idx)
    }

    fn add_kinds(&mut self, kinds: &[u32]) -> Option<u16> {
        let idx = u16::try_from(self.kinds.len()).ok()?;
        self.kinds.push(kinds.into());
        Some(idx)
    }

    fn add_in_fields(&mut self, fields: &[(u16, Box<[u32]>)]) -> Option<u16> {
        let idx = u16::try_from(self.in_fields.len()).ok()?;
        self.in_fields.push(fields.to_vec().into_boxed_slice());
        Some(idx)
    }

    fn add_key(&mut self, key: &str) -> Option<u16> {
        let idx = u16::try_from(self.keys.len()).ok()?;
        self.keys.push(key.into());
        Some(idx)
    }

    fn add_rare(&mut self, expr: &VExpr) -> Option<u32> {
        let idx = u32::try_from(self.rare.len()).ok()?;
        self.rare.push(expr.clone());
        Some(idx)
    }

    fn emit_expr(&mut self, e: &VExpr) -> bool {
        match e {
            VExpr::Const(V::Null) => {
                self.code.push(Op::Null);
                self.push(1);
            }
            VExpr::Const(V::Bool(b)) => {
                self.code.push(Op::Bool(*b));
                self.push(1);
            }
            VExpr::Const(v) => {
                let Some(idx) = self.add_const(*v) else { return false };
                self.code.push(Op::Const(idx));
                self.push(1);
            }
            VExpr::Bound(slot) => {
                self.code.push(Op::Bound(*slot));
                self.push(1);
            }
            VExpr::Local(slot) => {
                self.code.push(Op::Local(*slot));
                self.push(1);
            }
            VExpr::Node => {
                self.code.push(Op::Node);
                self.push(1);
            }
            VExpr::Text => {
                self.code.push(Op::Text);
                self.push(1);
            }
            VExpr::Parent => {
                self.code.push(Op::Parent);
                self.push(1);
            }
            VExpr::Offset => {
                self.code.push(Op::Offset);
                self.push(1);
            }
            VExpr::EndOffset => {
                self.code.push(Op::EndOffset);
                self.push(1);
            }
            VExpr::Attr(a) => {
                self.code.push(Op::Attr(*a));
                self.push(1);
            }
            VExpr::ParentAttr(a) => {
                self.code.push(Op::ParentAttr(*a));
                self.push(1);
            }
            VExpr::Fact { fact, of } => {
                let Ok(idx) = u32::try_from(self.facts.len()) else { return false };
                self.facts.push((*fact, *of));
                self.code.push(Op::Fact(idx));
                self.push(1);
            }
            VExpr::Field(label) => {
                self.code.push(Op::Field(*label));
                self.push(1);
            }
            VExpr::FieldPresent(label) => {
                self.code.push(Op::FieldPresent(*label));
                self.push(1);
            }
            VExpr::FieldCount(label) => {
                self.code.push(Op::FieldCount(*label));
                self.push(1);
            }
            VExpr::Is { parent, kinds } => {
                let Some(idx) = self.add_kinds(kinds) else { return false };
                self.code.push(Op::Is { parent: *parent, kinds: idx });
                self.push(1);
            }
            VExpr::InField(kinds, label) => {
                let Some(idx) = self.add_kinds(kinds) else { return false };
                self.code.push(Op::InField { label: *label, kinds: idx });
                self.push(1);
            }
            VExpr::InFields(fields) => {
                let Some(idx) = self.add_in_fields(fields) else { return false };
                self.code.push(Op::InFields(idx));
                self.push(1);
            }
            VExpr::Inlined(i, body, _) => {
                let Ok(func) = u16::try_from(*i) else { return self.emit_rare(e) };
                let Some(rare) = self.add_rare(e).and_then(|r| u16::try_from(r).ok()) else { return false };
                self.code.push(Op::NoteInlined { func, rare });
                if !self.emit_expr(body) { return false }
            }
            VExpr::Not(inner) => {
                if !self.emit_expr(inner) { return false }
                self.code.push(Op::Not);
            }
            VExpr::Neg(inner) => {
                if !self.emit_expr(inner) { return false }
                self.code.push(Op::Neg);
            }
            VExpr::IsNull(inner) => {
                if !self.emit_expr(inner) { return false }
                self.code.push(Op::IsNull);
            }
            VExpr::NonEmpty(inner) => {
                if !self.emit_expr(inner) { return false }
                self.code.push(Op::NonEmpty);
            }
            VExpr::IsValue(subject, kinds) => {
                if !self.emit_expr(subject) { return false }
                let Some(idx) = self.add_kinds(kinds) else { return false };
                self.code.push(Op::IsValue(idx));
            }
            VExpr::Key(base, key) => {
                if !self.emit_expr(base) { return false }
                let Some(idx) = self.add_key(key) else { return false };
                self.code.push(Op::Key(idx));
            }
            VExpr::Contains(a, b) => {
                if !self.emit_expr(a) || !self.emit_expr(b) { return false }
                self.code.push(Op::Contains);
                self.pop(1);
            }
            VExpr::StartsWith(a, b) => {
                if !self.emit_expr(a) || !self.emit_expr(b) { return false }
                self.code.push(Op::StartsWith);
                self.pop(1);
            }
            VExpr::EndsWith(a, b) => {
                if !self.emit_expr(a) || !self.emit_expr(b) { return false }
                self.code.push(Op::EndsWith);
                self.pop(1);
            }
            VExpr::Binary(op, a, b) => match op {
                BinOp::And => {
                    if !self.emit_expr(a) { return false }
                    let jump_at = self.code.len();
                    self.code.push(Op::AndJump(0));
                    self.pop(1);
                    if !self.emit_expr(b) { return false }
                    self.code.push(Op::ToBool);
                    let end = u32::try_from(self.code.len()).ok();
                    let Some(end) = end else { return false };
                    self.code[jump_at] = Op::AndJump(end);
                }
                BinOp::Or => {
                    if !self.emit_expr(a) { return false }
                    let jump_at = self.code.len();
                    self.code.push(Op::OrJump(0));
                    self.pop(1);
                    if !self.emit_expr(b) { return false }
                    self.code.push(Op::ToBool);
                    let Some(end) = u32::try_from(self.code.len()).ok() else { return false };
                    self.code[jump_at] = Op::OrJump(end);
                }
                BinOp::Eq => {
                    match (&**a, &**b) {
                        (VExpr::Attr(attr), VExpr::Const(k)) | (VExpr::Const(k), VExpr::Attr(attr)) => {
                            if let Some(idx) = self.add_const(*k).and_then(|i| u16::try_from(i).ok()) {
                                self.code.push(Op::AttrEq { attr: *attr, const_idx: idx });
                                self.push(1);
                                return true;
                            }
                        }
                        (VExpr::Field(label), VExpr::Const(k)) | (VExpr::Const(k), VExpr::Field(label)) => {
                            if let Some(idx) = self.add_const(*k).and_then(|i| u16::try_from(i).ok()) {
                                self.code.push(Op::FieldEq { label: *label, const_idx: idx });
                                self.push(1);
                                return true;
                            }
                        }
                        _ => {}
                    }
                    if !self.emit_expr(a) || !self.emit_expr(b) { return false }
                    self.code.push(Op::Eq);
                    self.pop(1);
                }
                BinOp::Ne => {
                    match (&**a, &**b) {
                        (VExpr::Attr(attr), VExpr::Const(k)) | (VExpr::Const(k), VExpr::Attr(attr)) => {
                            if let Some(idx) = self.add_const(*k).and_then(|i| u16::try_from(i).ok()) {
                                self.code.push(Op::AttrNe { attr: *attr, const_idx: idx });
                                self.push(1);
                                return true;
                            }
                        }
                        (VExpr::Field(label), VExpr::Const(k)) | (VExpr::Const(k), VExpr::Field(label)) => {
                            if let Some(idx) = self.add_const(*k).and_then(|i| u16::try_from(i).ok()) {
                                self.code.push(Op::FieldNe { label: *label, const_idx: idx });
                                self.push(1);
                                return true;
                            }
                        }
                        _ => {}
                    }
                    if !self.emit_expr(a) || !self.emit_expr(b) { return false }
                    self.code.push(Op::Ne);
                    self.pop(1);
                }
                other => {
                    if !self.emit_expr(a) || !self.emit_expr(b) { return false }
                    self.code.push(Op::BinRest(*other));
                    self.pop(1);
                }
            },
            VExpr::If(c, a, b) => {
                if !self.emit_expr(c) { return false }
                let jump_false = self.code.len();
                self.code.push(Op::JumpIfFalse(0));
                self.pop(1);
                let depth_before = self.cur_stack;
                if !self.emit_expr(a) { return false }
                let jump_end = self.code.len();
                self.code.push(Op::Jump(0));
                let Some(else_pc) = u32::try_from(self.code.len()).ok() else { return false };
                self.code[jump_false] = Op::JumpIfFalse(else_pc);
                self.cur_stack = depth_before;
                if !self.emit_expr(b) { return false }
                let Some(end_pc) = u32::try_from(self.code.len()).ok() else { return false };
                self.code[jump_end] = Op::Jump(end_pc);
            }
            VExpr::Coalesce(a, b) => {
                if !self.emit_expr(a) { return false }
                let jump_at = self.code.len();
                self.code.push(Op::CoalesceJump(0));
                self.pop(1);
                if !self.emit_expr(b) { return false }
                let Some(end) = u32::try_from(self.code.len()).ok() else { return false };
                self.code[jump_at] = Op::CoalesceJump(end);
            }
            VExpr::Nullish(a, b) => {
                if !self.emit_expr(a) { return false }
                let jump_at = self.code.len();
                self.code.push(Op::NullishJump(0));
                self.pop(1);
                if !self.emit_expr(b) { return false }
                let Some(end) = u32::try_from(self.code.len()).ok() else { return false };
                self.code[jump_at] = Op::NullishJump(end);
            }
            VExpr::OnField(label, inner) => {
                let enter_at = self.code.len();
                self.code.push(Op::EnterField { label: *label, fail: 0 });
                self.push_node();
                if !self.emit_expr(inner) { return false }
                self.code.push(Op::LeaveNode);
                self.pop_node();
                let Some(fail) = u32::try_from(self.code.len()).ok() else { return false };
                self.code[enter_at] = Op::EnterField { label: *label, fail };
            }
            VExpr::OnParent(inner) => {
                let enter_at = self.code.len();
                self.code.push(Op::EnterParent(0));
                self.push_node();
                if !self.emit_expr(inner) { return false }
                self.code.push(Op::LeaveNode);
                self.pop_node();
                let Some(fail) = u32::try_from(self.code.len()).ok() else { return false };
                self.code[enter_at] = Op::EnterParent(fail);
            }
            VExpr::OnSibling(after, inner) => {
                let enter_at = self.code.len();
                self.code.push(Op::EnterSibling { after: *after, fail: 0 });
                self.push_node();
                if !self.emit_expr(inner) { return false }
                self.code.push(Op::LeaveNode);
                self.pop_node();
                let Some(fail) = u32::try_from(self.code.len()).ok() else { return false };
                self.code[enter_at] = Op::EnterSibling { after: *after, fail };
            }
            VExpr::OnAncestor(matcher, inner) => {
                let Ok(idx) = u32::try_from(self.ancestors.len()) else { return false };
                self.ancestors.push((*matcher, 0));
                self.code.push(Op::EnterAncestor(idx));
                self.push_node();
                if !self.emit_expr(inner) { return false }
                self.code.push(Op::LeaveNode);
                self.pop_node();
                let Some(fail) = u32::try_from(self.code.len()).ok() else { return false };
                self.ancestors[idx as usize].1 = fail;
            }
            VExpr::Let(value, slot, body) => {
                if !self.emit_expr(value) { return false }
                self.code.push(Op::Bind(*slot));
                self.pop(1);
                self.push_bind();
                if !self.emit_expr(body) { return false }
                self.code.push(Op::Unbind(*slot));
                self.pop_bind();
            }
            VExpr::CallFn(i, args) => {
                let Ok(argc) = u16::try_from(args.len()) else { return self.emit_rare(e) };
                for arg in args.iter() {
                    if !self.emit_expr(arg) { return false }
                }
                let Ok(idx) = u32::try_from(self.fn_calls.len()) else { return false };
                self.fn_calls.push((*i, argc));
                self.code.push(Op::CallFn(idx));
                self.pop(argc);
                self.push(1);
            }
            VExpr::List(items) if items.len() <= 8 => {
                for item in items.iter() {
                    if !self.emit_expr(item) { return false }
                }
                let len = items.len() as u16;
                self.code.push(Op::MakeList(len));
                self.pop(len);
                self.push(1);
            }
            VExpr::Index => {
                self.code.push(Op::Index);
                self.push(1);
            }
            VExpr::Line => {
                self.code.push(Op::Line);
                self.push(1);
            }
            VExpr::Option(index) => {
                let Ok(idx) = u32::try_from(*index) else { return self.emit_rare(e) };
                self.code.push(Op::Option(idx));
                self.push(1);
            }
            VExpr::Builtin(builtin) => {
                let Ok(idx) = u16::try_from(self.builtins.len()) else { return self.emit_rare(e) };
                self.builtins.push(*builtin);
                self.code.push(Op::Builtin(idx));
                self.push(1);
            }
            VExpr::Containing(sel) => {
                let Ok(idx) = u32::try_from(self.containings.len()) else { return self.emit_rare(e) };
                self.containings.push(sel.clone());
                self.code.push(Op::Containing(idx));
                self.push(1);
            }
            VExpr::Ancestor(matcher, field) => {
                let Ok(idx) = u32::try_from(self.ancestors_field.len()) else { return self.emit_rare(e) };
                self.ancestors_field.push((*matcher, *field));
                self.code.push(Op::Ancestor(idx));
                self.push(1);
            }
            VExpr::KindName(inner) => {
                if !self.emit_expr(inner) { return false }
                self.code.push(Op::KindName);
            }
            VExpr::IsTests(subject, tests) => {
                if !self.emit_expr(subject) { return false }
                let Ok(idx) = u32::try_from(self.is_tests.len()) else { return self.emit_rare(e) };
                self.is_tests.push(tests.clone());
                self.code.push(Op::IsTests(idx));
            }
            VExpr::Trait(subject, path, quantifier, mask) => {
                if !self.emit_expr(subject) { return false }
                let Ok(idx) = u32::try_from(self.traits.len()) else { return self.emit_rare(e) };
                self.traits.push((path.clone(), *quantifier, *mask));
                self.code.push(Op::Trait(idx));
            }
            VExpr::ReTest(text, pattern) => {
                if !self.emit_expr(text) { return false }
                let Ok(idx) = u32::try_from(self.re_tests.len()) else { return self.emit_rare(e) };
                self.re_tests.push(*pattern);
                self.code.push(Op::ReTest(idx));
            }
            VExpr::FieldElse(label, fallback) => {
                let at = self.code.len();
                self.code.push(Op::FieldElse { label: *label, done: 0 });
                if !self.emit_expr(fallback) { return false }
                let Some(done) = u32::try_from(self.code.len()).ok() else { return false };
                self.code[at] = Op::FieldElse { label: *label, done };
            }
            VExpr::Member(base, key, Some(part)) if &**key != "nodes" => {
                let Some(key_idx) = self.add_key(key) else { return self.emit_rare(e) };
                if !self.emit_expr(base) { return false }
                let enter_at = self.code.len();
                self.code.push(Op::EnterMember { key: key_idx, fail: 0 });
                self.pop(1);
                self.push_node();
                if !self.emit_expr(part) { return false }
                self.code.push(Op::LeaveNode);
                self.pop_node();
                let Some(fail) = u32::try_from(self.code.len()).ok() else { return false };
                self.code[enter_at] = Op::EnterMember { key: key_idx, fail };
            }
            VExpr::Member(base, key, None) if &**key != "nodes" => {
                let Some(key_idx) = self.add_key(key) else { return self.emit_rare(e) };
                if !self.emit_expr(base) { return false }
                self.code.push(Op::MemberKey(key_idx));
            }
            VExpr::Call(function, items) if items.len() <= 8 => {
                for item in items.iter() {
                    if !self.emit_expr(item) { return false }
                }
                let Ok(idx) = u32::try_from(self.builtins_call.len()) else { return self.emit_rare(e) };
                let argc = items.len() as u16;
                self.builtins_call.push((*function, argc));
                self.code.push(Op::CallBuiltin(idx));
                self.pop(argc);
                self.push(1);
            }
            VExpr::QueryCall(id, handle, items) if !items.is_empty() && items.len() <= 8 => {
                for item in items.iter() {
                    if !self.emit_expr(item) { return false }
                }
                let Ok(idx) = u32::try_from(self.queries.len()) else { return self.emit_rare(e) };
                let argc = items.len() as u16;
                self.queries.push((*id, *handle, argc));
                self.code.push(Op::QueryCall(idx));
                self.pop(argc);
                self.push(1);
            }
            VExpr::Record(shape, entries) if entries.len() <= 8 => {
                for entry in entries.iter() {
                    if !self.emit_expr(entry) { return false }
                }
                let len = entries.len() as u16;
                self.code.push(Op::MakeRecord { shape: *shape, len });
                self.pop(len);
                self.push(1);
            }
            _ => return self.emit_rare(e),
        }
        true
    }

    fn emit_rare(&mut self, e: &VExpr) -> bool {
        let Some(idx) = self.add_rare(e) else { return false };
        self.code.push(Op::Rare(idx));
        self.push(1);
        true
    }
}

/// Evaluates `prog` on `node` with frame `f`.
#[inline]
pub(crate) fn exec<H: Host>(h: &Runtime<'_, H>, node: u32, prog: &Program, f: &mut Vec<V>) -> Option<V> {
    exec_range(h, node, prog, 0, prog.code.len(), f)
}

#[inline]
fn exec_range<H: Host>(h: &Runtime<'_, H>, mut node: u32, prog: &Program, start: usize, end: usize, f: &mut Vec<V>) -> Option<V> {
    use std::mem::MaybeUninit;
    if prog.max_stack <= 16 && prog.max_nodes <= 8 && prog.max_binds <= 4 {
        let mut stack = [const { MaybeUninit::<V>::uninit() }; 16];
        let mut nodes = [const { MaybeUninit::<u32>::uninit() }; 8];
        let mut binds = [const { MaybeUninit::<(u16, V)>::uninit() }; 4];
        exec_loop(h, &mut node, prog, start, end, f, &mut stack, &mut nodes, &mut binds)
    } else {
        let mut stack = vec![MaybeUninit::<V>::uninit(); usize::from(prog.max_stack).max(1)];
        let mut nodes = vec![MaybeUninit::<u32>::uninit(); usize::from(prog.max_nodes)];
        let mut binds = vec![MaybeUninit::<(u16, V)>::uninit(); usize::from(prog.max_binds)];
        exec_loop(h, &mut node, prog, start, end, f, &mut stack, &mut nodes, &mut binds)
    }
}

#[inline]
fn restore_binds(f: &mut [V], binds: &[std::mem::MaybeUninit<(u16, V)>], bp: usize) {
    for slot in binds[..bp].iter().rev() {
        // SAFETY: `binds[..bp]` were all initialized by `Op::Bind`.
        let (idx, prev) = unsafe { slot.assume_init() };
        f[idx as usize] = prev;
    }
}

fn exec_loop<H: Host>(
    h: &Runtime<'_, H>,
    node_ref: &mut u32,
    prog: &Program,
    start: usize,
    end: usize,
    f: &mut Vec<V>,
    stack: &mut [std::mem::MaybeUninit<V>],
    nodes: &mut [std::mem::MaybeUninit<u32>],
    binds: &mut [std::mem::MaybeUninit<(u16, V)>],
) -> Option<V> {
    let code = &prog.code;
    let tree = h.tree();
    let mut node = *node_ref;
    let mut pc = start;
    let mut sp = 0usize;
    let mut np = 0usize;
    let mut bp = 0usize;

    macro_rules! try_vm {
        ($expr:expr) => {
            match $expr {
                Some(v) => v,
                None => {
                    if bp != 0 { restore_binds(f, binds, bp); }
                    return None;
                }
            }
        };
    }

    macro_rules! push {
        ($v:expr) => {{
            stack[sp].write($v);
            sp += 1;
        }};
    }

    macro_rules! top {
        () => {
            // SAFETY: stack discipline guarantees `sp >= 1` and initialized.
            unsafe { stack[sp - 1].assume_init() }
        };
    }

    macro_rules! set_top {
        ($v:expr) => {{
            stack[sp - 1].write($v);
        }};
    }

    macro_rules! pop {
        () => {{
            sp -= 1;
            // SAFETY: stack discipline guarantees `sp` was initialized.
            unsafe { stack[sp].assume_init() }
        }};
    }

    while pc < end {
        let op = code[pc];
        pc += 1;
        match op {
            Op::Null => push!(V::Null),
            Op::Bool(b) => push!(V::Bool(b)),
            Op::Const(idx) => push!(prog.consts[idx as usize]),
            Op::Bound(slot) => push!(try_vm!(f.get(slot as usize).copied())),
            Op::Local(slot) => {
                let v = if node == h.home { try_vm!(h.local(slot)) } else { try_vm!(h.host.local(node, slot)) };
                push!(v);
            }
            Op::Node => push!(V::Node(node)),
            Op::Text => push!(V::Source(node)),
            Op::Parent => push!(parent_layer(tree, node).map_or(V::Null, V::Node)),
            Op::Offset => push!(V::Num(f64::from(tree.node(node).start))),
            Op::EndOffset => push!(V::Num(f64::from(tree.node(node).end))),
            Op::Index => push!(tree.field_index(node).map_or(V::Null, |index| V::Num(index as f64))),
            Op::Line => push!(V::Num((h.lines().line_of(tree.node(node).start as usize) + 1) as f64)),
            Op::Option(idx) => {
                let v = try_vm!(h.option(idx as usize));
                push!(try_vm!(h.pack(&v)));
            }
            Op::Builtin(idx) => {
                let v = try_vm!(h.builtin(node, prog.builtins[idx as usize]));
                push!(try_vm!(h.pack(&v)));
            }
            Op::Containing(idx) => {
                let found = try_vm!(h.containing(node, &prog.containings[idx as usize]));
                push!(found.map_or(V::Null, V::Node));
            }
            Op::Ancestor(idx) => {
                let (matcher, field) = prog.ancestors_field[idx as usize];
                let v = match tree.ancestor(h.grammar(), node, matcher) {
                    None => V::Null,
                    Some(ancestor) => match field {
                        None => V::Node(ancestor),
                        Some(label) => match tree.field_one(ancestor, label) {
                            FieldOne::None => V::Null,
                            FieldOne::One(one) => V::Node(one),
                            FieldOne::Many => {
                                let fields = tree.fields(ancestor, label);
                                let items: Vec<V> = fields.into_iter().map(V::Node).collect();
                                try_vm!(h.list(&items))
                            }
                        },
                    },
                };
                push!(v);
            }
            Op::Attr(a) => push!(try_vm!(h.attr(node, a))),
            Op::AttrEq { attr, const_idx } => {
                let v = try_vm!(h.attr(node, attr));
                push!(V::Bool(h.equal(v, prog.consts[const_idx as usize])));
            }
            Op::AttrNe { attr, const_idx } => {
                let v = try_vm!(h.attr(node, attr));
                push!(V::Bool(!h.equal(v, prog.consts[const_idx as usize])));
            }
            Op::ParentAttr(a) => {
                let v = match parent_layer(tree, node) {
                    Some(p) => try_vm!(h.attr(p, a)),
                    None => V::Null,
                };
                push!(v);
            }
            Op::Fact(idx) => {
                let (fact, of) = prog.facts[idx as usize];
                push!(try_vm!(h.fact(node, fact, of)));
            }
            Op::Field(label) => {
                let v = match tree.field_one(node, label) {
                    FieldOne::None => V::Null,
                    FieldOne::One(one) => V::Node(one),
                    FieldOne::Many => {
                        let fields = tree.fields(node, label);
                        let items: Vec<V> = fields.into_iter().map(V::Node).collect();
                        try_vm!(h.list(&items))
                    }
                };
                push!(v);
            }
            Op::FieldEq { label, const_idx } => {
                let k = prog.consts[const_idx as usize];
                let eq = match tree.field_one(node, label) {
                    FieldOne::None => h.equal(V::Null, k),
                    FieldOne::One(one) => h.equal(V::Node(one), k),
                    FieldOne::Many => {
                        let fields = tree.fields(node, label);
                        let items: Vec<V> = fields.into_iter().map(V::Node).collect();
                        let list = try_vm!(h.list(&items));
                        h.equal(list, k)
                    }
                };
                push!(V::Bool(eq));
            }
            Op::FieldNe { label, const_idx } => {
                let k = prog.consts[const_idx as usize];
                let eq = match tree.field_one(node, label) {
                    FieldOne::None => h.equal(V::Null, k),
                    FieldOne::One(one) => h.equal(V::Node(one), k),
                    FieldOne::Many => {
                        let fields = tree.fields(node, label);
                        let items: Vec<V> = fields.into_iter().map(V::Node).collect();
                        let list = try_vm!(h.list(&items));
                        h.equal(list, k)
                    }
                };
                push!(V::Bool(!eq));
            }
            Op::FieldPresent(label) => push!(V::Bool(tree.field_one(node, label) != FieldOne::None)),
            Op::FieldCount(label) => {
                let mut count = 0u32;
                tree.visit_fields(node, label, &mut |_| { count += 1; true });
                push!(V::Num(f64::from(count)));
            }
            Op::Is { parent, kinds } => {
                let subject = if parent { parent_layer(tree, node) } else { Some(node) };
                let kinds = &prog.kinds[kinds as usize];
                push!(V::Bool(subject.is_some_and(|n| is_a(h.grammar(), tree.node(n).matcher, kinds))));
            }
            Op::InField { label, kinds } => {
                let kinds = &prog.kinds[kinds as usize];
                push!(V::Bool(
                    tree.label(node) == Some(label)
                        && tree.owner(node).is_some_and(|o| is_a(h.grammar(), tree.node(o).matcher, kinds)),
                ));
            }
            Op::InFields(idx) => {
                let fields = &prog.in_fields[idx as usize];
                push!(V::Bool(tree.label(node).is_some_and(|label| {
                    let found = if fields.len() <= 4 {
                        fields.iter().find(|(l, _)| *l == label)
                    } else {
                        fields.binary_search_by_key(&label, |(l, _)| *l).ok().map(|i| &fields[i])
                    };
                    found.is_some_and(|(_, kinds)| tree.owner(node).is_some_and(|o| is_a(h.grammar(), tree.node(o).matcher, kinds)))
                })));
            }
            Op::NoteInlined { func, rare } => {
                if h.calls.get() < MAX_CALL_DEPTH {
                    if let Some(vm) = h.host.file_vm() { vm.note_function(u32::from(func)) }
                } else {
                    let _ = try_vm!(ev_inner(h, node, &prog.rare[rare as usize], f));
                }
            }
            Op::Not => {
                let v = top!();
                set_top!(V::Bool(!h.truthy(v)));
            }
            Op::Neg => {
                let v = top!();
                set_top!(V::Num(-try_vm!(h.num(v))));
            }
            Op::IsNull => {
                set_top!(V::Bool(top!() == V::Null));
            }
            Op::NonEmpty => {
                let v = top!();
                set_top!(match v {
                    V::Str(text) if text.text().is_empty() => V::Null,
                    V::Node(id) | V::Source(id) if tree.node(id).end == tree.node(id).start => V::Null,
                    v @ (V::List(_) | V::Record(..) | V::Text(_)) if !h.truthy(v) => V::Null,
                    v => v,
                });
            }
            Op::ToBool => {
                let v = top!();
                set_top!(V::Bool(h.truthy(v)));
            }
            Op::KindName => {
                let v = top!();
                set_top!(match v {
                    V::Node(id) => match tree.node(id).matcher {
                        crate::grammar::ROOT => try_vm!(h.pack(&Value::from(format!(".{}", h.grammar().langs[h.host.lang()].name)))),
                        crate::grammar::TEXT => V::Null,
                        m => V::Str(intern(&h.grammar().matchers[m as usize].name)),
                    },
                    _ => V::Null,
                });
            }
            Op::IsValue(idx) => {
                let v = top!();
                let kinds = &prog.kinds[idx as usize];
                set_top!(match v {
                    V::Node(id) => V::Bool(is_a(h.grammar(), tree.node(id).matcher, kinds)),
                    value => V::Bool(try_vm!(value_kind(h, value)).is_some_and(|m| is_a(h.grammar(), m, kinds))),
                });
            }
            Op::IsTests(idx) => {
                let value = top!();
                let tests = &prog.is_tests[idx as usize];
                let id = match value { V::Node(id) => Some(id), _ => None };
                let g = h.grammar();
                let tagged = match value {
                    V::Source(_) | V::Str(_) | V::Text(_) => h.with_text(value, |text| Some(g.matcher(text))).flatten(),
                    V::Record(..) => h.with_text(h.key(value, "kind"), |text| Some(g.matcher(text))).flatten(),
                    _ => None,
                };
                set_top!(V::Bool(tests.iter().any(|test| match (test, id) {
                    (IsTest::Lang(lang), _) => *lang == h.lang(),
                    (IsTest::Kind(ids), None) => tagged.is_some_and(|m| is_a(g, m, ids)),
                    (_, None) => false,
                    (IsTest::Kind(ids), Some(id)) => is_a(g, tree.node(id).matcher, ids),
                    (IsTest::Field(ids, label), Some(id)) => {
                        tree.label(id) == Some(*label) && tree.owner(id).is_some_and(|o| is_a(g, tree.node(o).matcher, ids))
                    }
                    (IsTest::Layer(layer), Some(id)) => tree.layer_of(id) == Some(*layer),
                })));
            }
            Op::Trait(idx) => {
                let v = top!();
                let (ref path, quantifier, mask) = prog.traits[idx as usize];
                set_top!(match v {
                    V::Node(target) => V::Bool(try_vm!(h.query(target, path, quantifier, mask))),
                    _ => V::Null,
                });
            }
            Op::ReTest(idx) => {
                let v = top!();
                let pattern = prog.re_tests[idx as usize];
                let run = |hay: &str| h.result(crate::expr::re::test(&[Value::from(hay), Value::from(pattern.text())])
                    .map_err(|error| format!("re_test: {error}"))).map(|value| value.truthy());
                set_top!(V::Bool(try_vm!(h.with_text(v, run))));
            }
            Op::Key(idx) => {
                let v = top!();
                set_top!(h.key(v, &prog.keys[idx as usize]));
            }
            Op::MemberKey(idx) => {
                let v = top!();
                let key = &prog.keys[idx as usize];
                let res = match v {
                    V::Node(_) => V::Null,
                    V::List(_) => try_vm!(h.project(v, |item| Some(match item {
                        V::Node(_) => V::Null,
                        other => h.key(other, key),
                    }))),
                    other => h.key(other, key),
                };
                set_top!(res);
            }
            Op::Eq => {
                let b = pop!();
                let a = top!();
                set_top!(V::Bool(h.equal(a, b)));
            }
            Op::Ne => {
                let b = pop!();
                let a = top!();
                set_top!(V::Bool(!h.equal(a, b)));
            }
            Op::BinRest(op) => {
                let b = pop!();
                let a = top!();
                set_top!(try_vm!(binary_rest(h, op, a, b)));
            }
            Op::Contains => {
                let needle = pop!();
                let haystack = top!();
                set_top!(V::Bool(match haystack {
                    V::List(handle) => with_view(h.host, &h.scratch().borrow(), |view| {
                        (0..view.len(handle)).any(|at| view.equal(view.item(handle, at), needle, tree, h.source()))
                    }),
                    value => try_vm!(h.text_pair(value, needle, |text, needle| text.contains(needle))),
                }));
            }
            Op::StartsWith => {
                let prefix = pop!();
                let text = top!();
                set_top!(V::Bool(try_vm!(h.text_pair(text, prefix, |t, p| t.starts_with(p)))));
            }
            Op::EndsWith => {
                let suffix = pop!();
                let text = top!();
                set_top!(V::Bool(try_vm!(h.text_pair(text, suffix, |t, s| t.ends_with(s)))));
            }
            Op::Jump(target) => { pc = target as usize; }
            Op::JumpIfFalse(target) => {
                let v = pop!();
                if !h.truthy(v) { pc = target as usize; }
            }
            Op::AndJump(target) => {
                if !h.truthy(top!()) {
                    set_top!(V::Bool(false));
                    pc = target as usize;
                } else {
                    sp -= 1;
                }
            }
            Op::OrJump(target) => {
                if h.truthy(top!()) {
                    set_top!(V::Bool(true));
                    pc = target as usize;
                } else {
                    sp -= 1;
                }
            }
            Op::CoalesceJump(target) => {
                if matches!(top!(), V::Node(_)) {
                    pc = target as usize;
                } else {
                    sp -= 1;
                }
            }
            Op::NullishJump(target) => {
                if top!() != V::Null {
                    pc = target as usize;
                } else {
                    sp -= 1;
                }
            }
            Op::EnterField { label, fail } => match tree.field_one(node, label) {
                FieldOne::None => {
                    push!(V::Null);
                    pc = fail as usize;
                }
                FieldOne::One(one) => {
                    nodes[np].write(node);
                    np += 1;
                    node = one;
                }
                FieldOne::Many => {
                    let body_start = pc;
                    let body_end = (fail as usize) - 1;
                    let children = tree.fields(node, label);
                    let mut items = Vec::with_capacity(children.len());
                    for child in children {
                        items.push(try_vm!(exec_range(h, child, prog, body_start, body_end, f)));
                    }
                    push!(try_vm!(h.list(&items)));
                    pc = fail as usize;
                }
            },
            Op::EnterParent(fail) => match parent_layer(tree, node) {
                Some(p) => {
                    nodes[np].write(node);
                    np += 1;
                    node = p;
                }
                None => {
                    push!(V::Null);
                    pc = fail as usize;
                }
            },
            Op::EnterSibling { after, fail } => match tree.field_sibling(node, after) {
                Some(sibling) => {
                    nodes[np].write(node);
                    np += 1;
                    node = sibling;
                }
                None => {
                    push!(V::Null);
                    pc = fail as usize;
                }
            },
            Op::EnterAncestor(idx) => {
                let (matcher, fail) = prog.ancestors[idx as usize];
                match tree.ancestor(h.grammar(), node, matcher) {
                    Some(ancestor) => {
                        nodes[np].write(node);
                        np += 1;
                        node = ancestor;
                    }
                    None => {
                        push!(V::Null);
                        pc = fail as usize;
                    }
                }
            }
            Op::EnterMember { key, fail } => {
                let base = top!();
                match base {
                    V::Node(id) => {
                        sp -= 1;
                        nodes[np].write(node);
                        np += 1;
                        node = id;
                    }
                    V::List(_) => {
                        let body_start = pc;
                        let body_end = (fail as usize) - 1;
                        let key_str = &prog.keys[key as usize];
                        let projected = try_vm!(h.project(base, |item| match item {
                            V::Node(id) => exec_range(h, id, prog, body_start, body_end, f),
                            other => Some(h.key(other, key_str)),
                        }));
                        set_top!(projected);
                        pc = fail as usize;
                    }
                    other => {
                        set_top!(h.key(other, &prog.keys[key as usize]));
                        pc = fail as usize;
                    }
                }
            }
            Op::FieldElse { label, done } => match tree.field_one(node, label) {
                FieldOne::None => {}
                FieldOne::One(one) => {
                    push!(V::Node(one));
                    pc = done as usize;
                }
                FieldOne::Many => {
                    let fields = tree.fields(node, label);
                    let items: Vec<V> = fields.into_iter().map(V::Node).collect();
                    push!(try_vm!(h.list(&items)));
                    pc = done as usize;
                }
            },
            Op::LeaveNode => {
                np -= 1;
                // SAFETY: `nodes[np]` was initialized by matching `Enter*`.
                node = unsafe { nodes[np].assume_init() };
            }
            Op::Bind(slot) => {
                let v = pop!();
                let at = slot as usize;
                if f.len() <= at { f.resize(at + 1, V::Null); }
                binds[bp].write((slot, f[at]));
                bp += 1;
                f[at] = v;
            }
            Op::Unbind(slot) => {
                bp -= 1;
                // SAFETY: `binds[bp]` was initialized by matching `Bind`.
                let (_, prev) = unsafe { binds[bp].assume_init() };
                f[slot as usize] = prev;
            }
            Op::CallFn(idx) => {
                let (func_id, argc) = prog.fn_calls[idx as usize];
                let argc = argc as usize;
                let base = sp - argc;
                // SAFETY: `stack[base..sp]` were initialized by the preceding `argc` arg emits.
                let args = unsafe { std::slice::from_raw_parts(stack.as_ptr().add(base).cast::<V>(), argc) };
                let res = try_vm!(h.call_values(node, func_id, args));
                sp = base;
                push!(res);
            }
            Op::CallBuiltin(idx) => {
                let (function, argc) = prog.builtins_call[idx as usize];
                let argc = argc as usize;
                let base = sp - argc;
                // SAFETY: `stack[base..sp]` were initialized by the preceding `argc` arg emits.
                let args = unsafe { std::slice::from_raw_parts(stack.as_ptr().add(base).cast::<V>(), argc) };
                let res = if argc <= 3 {
                    if let Some(fast) = list_call(h, function.name, args) {
                        try_vm!(fast)
                    } else {
                        let mut vals = [const { Value::Null }; 3];
                        for (slot, &v) in vals.iter_mut().zip(args.iter()) {
                            *slot = h.unpack(v);
                        }
                        let out = try_vm!(h.result((function.call)(&vals[..argc]).map_err(|error| format!("{}: {error}", function.name))));
                        try_vm!(h.pack(&out))
                    }
                } else {
                    let mut vals = Vec::with_capacity(argc);
                    for &v in args {
                        vals.push(h.unpack(v));
                    }
                    let out = try_vm!(h.result((function.call)(&vals).map_err(|error| format!("{}: {error}", function.name))));
                    try_vm!(h.pack(&out))
                };
                sp = base;
                push!(res);
            }
            Op::QueryCall(idx) => {
                let (id, handle, argc) = prog.queries[idx as usize];
                let argc = argc as usize;
                let base = sp - argc;
                // SAFETY: `stack[base..sp]` were initialized by the preceding `argc` item emits (`argc >= 1`).
                let items = unsafe { std::slice::from_raw_parts(stack.as_ptr().add(base).cast::<V>(), argc) };
                let subject = items[0];
                let rest = &items[1..];
                let mut stack_args = [const { Value::Null }; 4];
                let mut heap_args;
                let args: &[Value<'static>] = if rest.len() <= stack_args.len() {
                    for (slot, &item) in stack_args.iter_mut().zip(rest.iter()) {
                        *slot = h.unpack(item).into_owned();
                    }
                    &stack_args[..rest.len()]
                } else {
                    heap_args = Vec::with_capacity(rest.len());
                    for &item in rest {
                        heap_args.push(h.unpack(item).into_owned());
                    }
                    &heap_args
                };
                let value = match subject {
                    V::Node(target) => try_vm!(h.query_function(target, id, args)),
                    other => {
                        let Some(handle_id) = handle else {
                            sp = base;
                            push!(V::Null);
                            continue;
                        };
                        let Some(handle) = handle_of(&h.unpack(other)) else {
                            sp = base;
                            push!(V::Null);
                            continue;
                        };
                        try_vm!(h.query_handle(handle, handle_id, args))
                    }
                };
                let res = match h.file_vm() {
                    Some(file) => try_vm!(file.shared_query(&value, h.values(), h.source())),
                    None => try_vm!(h.pack(&value)),
                };
                sp = base;
                push!(res);
            }
            Op::MakeList(len) => {
                let len = len as usize;
                let base = sp - len;
                // SAFETY: `stack[base..sp]` were initialized by the preceding `len` item emits.
                let items = unsafe { std::slice::from_raw_parts(stack.as_ptr().add(base).cast::<V>(), len) };
                let res = try_vm!(h.list(items));
                sp = base;
                push!(res);
            }
            Op::MakeRecord { shape, len } => {
                let len = len as usize;
                let base = sp - len;
                // SAFETY: `stack[base..sp]` were initialized by the preceding `len` entry emits.
                let items = unsafe { std::slice::from_raw_parts(stack.as_ptr().add(base).cast::<V>(), len) };
                let res = V::Record(shape, try_vm!(h.allocate(items)));
                sp = base;
                push!(res);
            }
            Op::Rare(idx) => push!(try_vm!(ev_rare(h, node, &prog.rare[idx as usize], f))),
        }
    }
    *node_ref = node;
    Some(top!())
}
