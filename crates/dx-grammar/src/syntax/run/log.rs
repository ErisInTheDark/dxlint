//! The parse as it happens: a postfix log of what the tree will hold,
//! appended in parse order and cut back when an attempt fails. Items that
//! act on earlier ones say how far back their range starts, so a stretch of
//! the log means the same wherever it is copied (memo hits, reuse).
//! The tree is built once, from the log of the successful parse.

use super::{error, Failure};
use crate::syntax::compile::{Op, Prefix, Program, Row};
use crate::syntax::{Registration, TokenSpan, TriviaSpan};
use crate::{Edge, Node};

#[derive(Clone, Copy)]
pub(super) enum Item {
    /// A token read, the trivia before it, and whether it is a value
    /// (a leaf of kind `emit`, or text without one).
    Token { kind: u16, start: u32, end: u32, trivia: Option<(u32, u32, bool)>, emit: Option<u16>, value: bool },
    /// Trivia after the last token.
    Trivia { start: u32, end: u32, line_break: bool },
    /// The values produced since `back` items ago, bound as `field`.
    Bind { field: u16, back: u32 },
    /// A node of `kind` holding the fields bound since `back`; one value.
    Emit { kind: u16, start: u32, end: u32, back: u32 },
    /// The text `start..end` as one value.
    Text { start: u32, end: u32, back: u32 },
    /// No values or fields since `back`.
    Discard { back: u32 },
    /// The fields since `back` stay inside: values remain.
    Clear { back: u32 },
    /// A scope header's values, kept for `reuse` instead of passed on.
    Capture { back: u32 },
    /// The values of the `Capture` `back` items ago.
    Reuse { back: u32 },
    /// A prefix operator node: operator since `operator`, argument since `argument` (both back).
    Prefix { source: u32, index: u16, operator: u32, argument: u32, start: u32, end: u32 },
    /// An operator row node: left since `left`, operator since `operator`, right since `right` (back).
    Fold { source: u32, index: u16, left: u32, operator: u32, right: Option<u32>, start: u32, end: u32 },
}

#[derive(Default)]
pub(super) struct Log {
    pub(super) items: Vec<Item>,
    /// Stretches cut from `items` that memo entries still name.
    pub(super) spill: Vec<Item>,
    /// Memo entries whose stretch is still in `items`, by start: on a cut,
    /// those it reaches move to `spill`.
    pub(super) recent: Vec<(super::memo::Key, u32)>,
}

/// Where a memoised stretch lives.
#[derive(Clone, Copy)]
pub(super) enum Stretch {
    Log { start: u32, end: u32 },
    Spill { start: u32, end: u32 },
}

impl Log {
    pub(super) fn clear(&mut self) {
        self.items.clear();
        self.spill.clear();
        self.recent.clear();
    }

    pub(super) fn len(&self) -> u32 { self.items.len() as u32 }

    /// `back` for an item pushed now acting on everything since `mark`.
    pub(super) fn back(&self, mark: u32) -> u32 { self.len() - mark }

    pub(super) fn push(&mut self, item: Item) { self.items.push(item); }

    /// Drops everything from `mark` on; memo stretches it held move aside.
    pub(super) fn truncate(&mut self, mark: u32, memo: &mut super::MemoTable) {
        if self.items.len() as u32 <= mark { return }
        while let Some(&(key, start)) = self.recent.last() {
            if start < mark { break }
            self.recent.pop();
            if let Some(Some(Ok(entry))) = memo.get_mut(&key) {
                if let Stretch::Log { start, end } = entry.stretch {
                    let moved = self.spill.len() as u32;
                    self.spill.extend_from_slice(&self.items[start as usize..end as usize]);
                    entry.stretch = Stretch::Spill { start: moved, end: moved + (end - start) };
                }
            }
        }
        self.items.truncate(mark as usize);
    }

    /// Copies a memoised stretch to the end of the log.
    pub(super) fn paste(&mut self, stretch: Stretch) {
        match stretch {
            Stretch::Log { start, end } => self.items.extend_from_within(start as usize..end as usize),
            Stretch::Spill { start, end } => self.items.extend_from_slice(&self.spill[start as usize..end as usize]),
        }
    }
}

/// A node being built: its kind (none for text), span and fields.
struct Draft {
    kind: Option<u16>,
    start: u32,
    end: u32,
    /// Its fields' range in [`Builder::owned`].
    fields: (u32, u32),
}

#[derive(Default)]
pub(super) struct Builder {
    drafts: Vec<Draft>,
    /// Every draft's fields, (field, range in `bound`), each draft's together.
    owned: Vec<(u16, u32, u32)>,
    /// Value draft ids of every open segment, in order.
    values: Vec<u32>,
    /// (field, range in `bound`) of every open segment, in order.
    fields: Vec<(u16, u32, u32)>,
    /// Draft ids bound to fields or captured.
    bound: Vec<u32>,
    /// (first item, values length, fields length) per open segment.
    segments: Vec<(u32, u32, u32)>,
    /// (capture item, range in `bound`).
    captures: Vec<(u32, u32, u32)>,
    flattened: Vec<u32>,
    tokens: Vec<TokenSpan>,
    trivia: Vec<TriviaSpan>,
    // Materialising.
    slot: Vec<Option<u32>>,
    reached: Vec<(u32, u32)>,
    kids: Vec<(u16, u32)>,
    node: Vec<Option<u32>>,
    stack: Vec<(u32, u32)>,
    open: Vec<bool>,
    pending: Vec<u32>,
}

impl Builder {
    pub(super) fn clear(&mut self) {
        self.drafts.clear();
        self.owned.clear();
        self.values.clear();
        self.fields.clear();
        self.bound.clear();
        self.segments.clear();
        self.captures.clear();
        self.flattened.clear();
        self.tokens.clear();
        self.trivia.clear();
        self.slot.clear();
        self.reached.clear();
        self.kids.clear();
        self.node.clear();
        self.stack.clear();
        self.open.clear();
        self.pending.clear();
    }

    /// A draft whose fields are the ones owned from `from` on.
    fn draft(&mut self, kind: Option<u16>, start: u32, end: u32, from: usize) -> u32 {
        self.drafts.push(Draft { kind, start, end, fields: (from as u32, self.owned.len() as u32) });
        (self.drafts.len() - 1) as u32
    }

    fn fields_of(&self, draft: &Draft) -> &[(u16, u32, u32)] {
        &self.owned[draft.fields.0 as usize..draft.fields.1 as usize]
    }

    /// Closes the open segments from item `from` on into one: the values
    /// and fields lengths it starts at.
    fn merge(&mut self, from: u32) -> (u32, u32) {
        let mut lengths = (self.values.len() as u32, self.fields.len() as u32);
        while let Some(&(at, values, fields)) = self.segments.last() {
            if at < from { break }
            lengths = (values, fields);
            self.segments.pop();
        }
        lengths
    }

    /// Where the open segments from item `at` on start, without closing them.
    fn split(&self, at: u32) -> (u32, u32) {
        let mut lengths = (self.values.len() as u32, self.fields.len() as u32);
        for &(start, values, fields) in self.segments.iter().rev() {
            if start < at { break }
            lengths = (values, fields);
        }
        lengths
    }

    fn bind(&mut self, field: u16, values: std::ops::Range<usize>) -> (u16, u32, u32) {
        let start = self.bound.len() as u32;
        self.bound.extend_from_slice(&self.values[values]);
        (field, start, self.bound.len() as u32)
    }

    /// The operand values a row folds: with `flatten`, a value of the
    /// row's own kind gives its left operands instead.
    fn operands(&mut self, row: &Row, values: std::ops::Range<usize>) -> (u32, u32) {
        self.flattened.clear();
        for &id in &self.values[values] {
            let draft = &self.drafts[id as usize];
            if row.flatten && draft.kind == Some(row.kind) {
                for &(field, from, to) in &self.owned[draft.fields.0 as usize..draft.fields.1 as usize] {
                    if field == row.left { self.flattened.extend_from_slice(&self.bound[from as usize..to as usize]); }
                }
            } else {
                self.flattened.push(id);
            }
        }
        let start = self.bound.len() as u32;
        self.bound.extend_from_slice(&self.flattened);
        (start, self.bound.len() as u32)
    }

    /// The tree the log describes, and its tokens and trivia.
    pub(super) fn build(&mut self, log: &[Item], program: &Program, text_len: u32, registration: &Registration, nodes: &[dx_pattern::syntax::Node])
        -> Result<(Vec<Node>, u32, Vec<TokenSpan>, Vec<TriviaSpan>), Failure>
    {
        self.clear();
        self.evaluate(log, program)?;
        if self.values.len() != 1 { return Err(error(0, "one root node")) }
        let root = self.values[0];
        if self.drafts[root as usize].kind.is_none() { return Err(error(0, "a declared root node")) }
        self.drafts[root as usize].start = 0;
        self.drafts[root as usize].end = text_len;
        let (tree, root) = self.materialize(root, program, registration, nodes)?;
        Ok((tree, root, std::mem::take(&mut self.tokens), std::mem::take(&mut self.trivia)))
    }

    /// The span `same_text` compares for a field path over a stretch of the
    /// log: the latest binding of the first field, then the earliest of each
    /// nested one, each by its first value. `None` when any step is missing.
    pub(super) fn field_span(&mut self, items: &[Item], program: &Program, path: &[u16]) -> Option<(u32, u32)> {
        self.clear();
        self.evaluate(items, program).ok()?;
        let (first, rest) = path.split_first()?;
        let &(_, from, to) = self.fields.iter().rev().find(|(field, _, _)| field == first)?;
        let mut draft = &self.drafts[*self.bound[from as usize..to as usize].first()? as usize];
        for component in rest {
            let &(_, from, to) = self.fields_of(draft).iter().find(|(field, _, _)| field == component)?;
            draft = &self.drafts[*self.bound[from as usize..to as usize].first()? as usize];
        }
        Some((draft.start, draft.end))
    }

    /// Where the first value of a stretch of the log starts (a capture's,
    /// for `reuse`).
    pub(super) fn first_value_start(&mut self, items: &[Item], program: &Program) -> Option<u32> {
        self.clear();
        self.evaluate(items, program).ok()?;
        let start = self.values.first().map(|&id| self.drafts[id as usize].start);
        self.clear();
        start
    }

    fn evaluate(&mut self, log: &[Item], program: &Program) -> Result<(), Failure> {
        for (at, item) in log.iter().enumerate() {
            let at = at as u32;
            match *item {
                Item::Token { kind, start, end, trivia, emit, value } => {
                    if let Some((start, end, line_break)) = trivia { self.trivia.push(TriviaSpan { start, end, line_break }); }
                    self.tokens.push(TokenSpan { token: kind, start, end });
                    if value {
                        self.segments.push((at, self.values.len() as u32, self.fields.len() as u32));
                        let id = self.draft(emit, start, end, self.owned.len());
                        self.values.push(id);
                    }
                }
                Item::Trivia { start, end, line_break } => self.trivia.push(TriviaSpan { start, end, line_break }),
                Item::Bind { field, back } => {
                    let from = at.saturating_sub(back);
                    let (values, fields) = self.merge(from);
                    let bound = self.bind(field, values as usize..self.values.len());
                    self.fields.push(bound);
                    self.segments.push((from, values, fields));
                }
                Item::Emit { kind, start, end, back } => {
                    let from = at.saturating_sub(back);
                    let (values, fields) = self.merge(from);
                    let own = self.owned.len();
                    self.owned.extend_from_slice(&self.fields[fields as usize..]);
                    self.fields.truncate(fields as usize);
                    self.values.truncate(values as usize);
                    let id = self.draft(Some(kind), start, end, own);
                    self.values.push(id);
                    self.segments.push((from, values, fields));
                }
                Item::Text { start, end, back } => {
                    let from = at.saturating_sub(back);
                    let (values, fields) = self.merge(from);
                    self.values.truncate(values as usize);
                    self.fields.truncate(fields as usize);
                    let id = self.draft(None, start, end, self.owned.len());
                    self.values.push(id);
                    self.segments.push((from, values, fields));
                }
                Item::Discard { back } => {
                    let from = at.saturating_sub(back);
                    let (values, fields) = self.merge(from);
                    self.values.truncate(values as usize);
                    self.fields.truncate(fields as usize);
                    self.segments.push((from, values, fields));
                }
                Item::Clear { back } => {
                    let from = at.saturating_sub(back);
                    let (values, fields) = self.merge(from);
                    self.fields.truncate(fields as usize);
                    self.segments.push((from, values, fields));
                }
                Item::Capture { back } => {
                    let from = at.saturating_sub(back);
                    let (values, fields) = self.merge(from);
                    let start = self.bound.len() as u32;
                    self.bound.extend_from_slice(&self.values[values as usize..]);
                    self.captures.push((at, start, self.bound.len() as u32));
                    self.values.truncate(values as usize);
                    self.fields.truncate(fields as usize);
                    self.segments.push((from, values, fields));
                }
                Item::Reuse { back } => {
                    let capture = at.saturating_sub(back);
                    let &(_, start, end) = self.captures.iter().rev().find(|(item, _, _)| *item == capture)
                        .ok_or_else(|| error(0, "a captured header to reuse"))?;
                    self.segments.push((at, self.values.len() as u32, self.fields.len() as u32));
                    for index in start..end {
                        let id = self.bound[index as usize];
                        self.values.push(id);
                    }
                }
                Item::Prefix { source, index, operator, argument, start, end } => {
                    let Op::Pratt { prefix, .. } = &program.expressions[source as usize] else { unreachable!("prefix of a precedence table") };
                    let prefix: &Prefix = &prefix[index as usize];
                    let (operator_from, argument_from) = (at.saturating_sub(operator), at.saturating_sub(argument));
                    let (argument_values, argument_fields) = self.split(argument_from);
                    let (values, fields) = self.merge(operator_from);
                    let own = self.owned.len();
                    self.owned.extend_from_slice(&self.fields[fields as usize..argument_fields as usize]);
                    if let Some(field) = prefix.operator_field {
                        let bound = self.bind(field, values as usize..argument_values as usize);
                        self.owned.push(bound);
                    }
                    let bound = self.bind(prefix.argument, argument_values as usize..self.values.len());
                    self.owned.push(bound);
                    self.values.truncate(values as usize);
                    self.fields.truncate(fields as usize);
                    let id = self.draft(Some(prefix.kind), start, end, own);
                    self.values.push(id);
                    self.segments.push((operator_from, values, fields));
                }
                Item::Fold { source, index, left, operator, right, start, end } => {
                    let Op::Pratt { rows, .. } = &program.expressions[source as usize] else { unreachable!("row of a precedence table") };
                    let row: &Row = &rows[index as usize];
                    let (left_from, operator_from) = (at.saturating_sub(left), at.saturating_sub(operator));
                    let right_from = right.map(|right| at.saturating_sub(right));
                    let (right_values, right_fields) = match right_from {
                        Some(from) => self.split(from),
                        None => (self.values.len() as u32, self.fields.len() as u32),
                    };
                    let (operator_values, operator_fields) = self.split(operator_from);
                    let (values, fields) = self.merge(left_from);
                    // Operands first: they read drafts' own fields.
                    let left_operands = self.operands(row, values as usize..operator_values as usize);
                    let right_operands = match (row.right, right_from) {
                        (Some(field), Some(_)) => Some((field, self.operands(row, right_values as usize..self.values.len()))),
                        _ => None,
                    };
                    let operator_bound = row.operator_field.map(|field| self.bind(field, operator_values as usize..right_values as usize));
                    let own = self.owned.len();
                    self.owned.push((row.left, left_operands.0, left_operands.1));
                    self.owned.extend_from_slice(&self.fields[operator_fields as usize..right_fields as usize]);
                    self.owned.extend(operator_bound);
                    self.owned.extend(right_operands.map(|(field, (from, to))| (field, from, to)));
                    self.values.truncate(values as usize);
                    self.fields.truncate(fields as usize);
                    let id = self.draft(Some(row.kind), start, end, own);
                    self.values.push(id);
                    self.segments.push((left_from, values, fields));
                }
            }
        }
        Ok(())
    }

    /// The tree under `root`, numbered as the engine expects of every
    /// parser: each node after the nodes under it, children in order.
    fn materialize(&mut self, root: u32, program: &Program, registration: &Registration, nodes: &[dx_pattern::syntax::Node]) -> Result<(Vec<Node>, u32), Failure> {
        let drafts = self.drafts.len();
        self.slot.resize(drafts, None);
        self.node.resize(drafts, None);
        self.open.resize(drafts, false);
        self.pending.push(root);
        while let Some(id) = self.pending.pop() {
            if self.slot[id as usize].is_some() { continue }
            self.slot[id as usize] = Some(self.reached.len() as u32);
            let first = self.kids.len() as u32;
            let draft = &self.drafts[id as usize];
            if let Some(kind) = draft.kind {
                let schema = &program.node_fields[kind as usize];
                for &(field, from, to) in &self.owned[draft.fields.0 as usize..draft.fields.1 as usize] {
                    let local = schema.iter().position(|candidate| *candidate == field)
                        .ok_or_else(|| error(draft.start, format!("field `{}` on `{}`", program.fields[field as usize], nodes[kind as usize].name)))?;
                    let label = registration.labels[kind as usize][local];
                    for &value in &self.bound[from as usize..to as usize] {
                        self.kids.push((label, value));
                        self.pending.push(value);
                    }
                }
            }
            self.reached.push((first, self.kids.len() as u32 - first));
        }
        let mut tree = Vec::with_capacity(self.reached.len());
        self.stack.push((root, 0));
        self.open[root as usize] = true;
        while let Some(&(id, next)) = self.stack.last() {
            let (first, count) = self.reached[self.slot[id as usize].expect("reached draft") as usize];
            if next < count {
                self.stack.last_mut().expect("open draft").1 += 1;
                let child = self.kids[(first + next) as usize].1;
                if self.node[child as usize].is_none() && !self.open[child as usize] {
                    self.open[child as usize] = true;
                    self.stack.push((child, 0));
                }
                continue;
            }
            self.stack.pop();
            let draft = &self.drafts[id as usize];
            let children = self.kids[first as usize..(first + count) as usize].iter()
                .map(|&(label, child)| Edge { label, node: self.node[child as usize].expect("children built first") })
                .collect();
            self.node[id as usize] = Some(tree.len() as u32);
            tree.push(Node {
                matcher: draft.kind.map_or(registration.text_matcher, |kind| registration.matchers[kind as usize]),
                start: draft.start, end: draft.end, children,
            });
        }
        Ok((tree, self.node[root as usize].expect("root built")))
    }
}
