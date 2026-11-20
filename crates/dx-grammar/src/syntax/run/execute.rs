use super::{merge_error, memo, pratt, Answer, Context, Input, Item, Lexed, Matched, Run, Scope, NO_CAPTURE};
use super::descend::item_scope;
use super::failure::{resource, ChoiceFailures};
use crate::syntax::compile::{Action, Dispatch, Op, ScopeRule};
use crate::syntax::compile::instructions::{Instruction, Span};

/// Profile names of instruction kinds, in [`kind_slot`] order.
pub(super) const INSTRUCTION_KINDS: [&str; 17] = [
    "count.enter.match", "count.enter.pattern", "count.enter.call", "count.enter.sequence", "count.enter.choice",
    "count.enter.repeat", "count.enter.flag", "count.enter.look", "count.enter.probe", "count.enter.scope",
    "count.enter.reuse", "count.enter.cut", "count.enter.same_line", "count.enter.same_text", "count.enter.terminator",
    "count.enter.end", "count.enter.pratt",
];

pub(super) fn kind_slot(instruction: &Instruction) -> usize {
    match instruction {
        Instruction::Match { .. } => 0,
        Instruction::Pattern { .. } => 1,
        Instruction::Call { .. } => 2,
        Instruction::Sequence(_) => 3,
        Instruction::Choice { .. } => 4,
        Instruction::Repeat { .. } => 5,
        Instruction::Flag { .. } => 6,
        Instruction::Look { .. } => 7,
        Instruction::Probe { .. } => 8,
        Instruction::Scope { .. } => 9,
        Instruction::Reuse(_) => 10,
        Instruction::Cut => 11,
        Instruction::SameLine => 12,
        Instruction::SameText { .. } => 13,
        Instruction::Terminator { .. } => 14,
        Instruction::End => 15,
        Instruction::Pratt { .. } => 16,
    }
}

#[derive(Default)]
pub(super) struct Storage {
    frames: Vec<Frame>,
}

impl Storage {
    pub(super) fn clear(&mut self) { self.frames.clear(); }
}

struct Frame {
    input: Input,
    state: State,
}

/// What a frame waits for. `mark`s are the log's end when an attempt began:
/// a failed attempt is cut back to it.
enum State {
    Actions(Span),
    Memo(Option<memo::Key>),
    Sequence { items: Span, next: usize, matched: Matched },
    Choice { items: Span, table: usize, selected: usize, failures: ChoiceFailures, cursor: Cursor, mark: u32 },
    Replay { items: Span, next: usize, record: Option<usize>, failures: ChoiceFailures, failure: super::Failure, mark: u32 },
    Repeat { inner: usize, min: u32, max: Option<u32>, count: u32, matched: Matched, mark: u32 },
    /// A `recover` list's item, in a recovering run.
    Recovering { inner: usize, recovery: u32, matched: Matched, mark: u32 },
    Look { negative: bool, mark: u32 },
    ScopeHeader { capture: u16, body: usize },
    ScopeBody(Matched),
    PrefixProbe { source: usize, index: usize, cursor: Cursor, mark: u32 },
    PrefixRight { source: usize, index: usize, operator: Matched },
    Atom(usize),
    RowProbe { source: usize, index: usize, left: Matched, cursor: Cursor, mark: u32 },
    RowRight { source: usize, index: usize, left: Matched, operator: Matched },
}

/// A dispatch's place in its candidate list at one head token. The tried
/// arm's frame keeps it, so a failed arm resumes with the next candidate
/// instead of reading the head and selecting candidates again.
pub(super) struct Cursor {
    head: Lexed,
    list: u32,
    next: usize,
}

impl Cursor {
    pub(super) fn open(run: &mut Run<'_>, dispatch: &Dispatch, goal: u16, pos: u32) -> Self {
        run.scratch.counts.dispatch_reads += 1;
        let head = run.lex(goal, pos);
        let list = dispatch.candidates(head.kind(), head.word);
        Self { head, list, next: 0 }
    }

    /// The next candidate whose arm (`arm(index)`, `None` when ruled out) can
    /// start at `pos`. Dispatched arms skip the start check the head token
    /// already answered, except while diagnosing (failure reports stay as
    /// they were).
    pub(super) fn find(&mut self, run: &mut Run<'_>, dispatch: &Dispatch, pos: u32, context: Context, arm: impl Fn(usize) -> Option<usize>) -> Option<usize> {
        let list = dispatch.list(self.list);
        while let Some(candidate) = list.get(self.next) {
            self.next += 1;
            let Some(expression) = arm(candidate.index) else { continue };
            if (candidate.dispatched && !run.diagnose) || run.starts_at(expression, pos, context, self.head) {
                return Some(candidate.index);
            }
        }
        None
    }
}

enum Next {
    Enter(Input, bool),
    Return(Answer),
}

#[inline(never)]
pub(super) fn evaluate(run: &mut Run<'_>, input: Input) -> Answer {
    let mut frames = std::mem::take(&mut run.scratch.execute.frames);
    let mut next = Next::Enter(input, true);
    let answer = loop {
        if frames.len() >= 32768 { break Err(resource(match &next {
            Next::Enter(input, _) => input.pos,
            Next::Return(Ok(matched)) => matched.end,
            Next::Return(Err(failure)) => failure.offset,
        })); }
        match next {
            Next::Enter(mut input, production) => {
                if !production && !run.diagnose && run.program.instructions.inline[input.expression] {
                    next = Next::Return(inline(run, input));
                    continue;
                }
                run.scratch.counts.instructions += 1;
                if production {
                    match memo::enter(run, input.expression, input.pos, input.context, input.power) {
                        memo::Enter::Return(answer) => { next = Next::Return(answer); continue; }
                        memo::Enter::Body(key) => frames.push(Frame { input, state: State::Memo(key) }),
                    }
                    input.scope = Scope::default();
                    input.captures = NO_CAPTURE;
                }
                let program = run.program;
                let code = &program.instructions.code[input.expression];
                run.scratch.counts.by_instruction[kind_slot(&code.instruction)] += 1;
                if code.actions.len != 0 {
                    frames.push(Frame { input, state: State::Actions(code.actions) });
                }
                let input = own_input(run, input);
                if let Some(answer) = leaf(run, input, code.instruction) {
                    next = Next::Return(answer);
                    continue;
                }
                next = match code.instruction {
                    Instruction::Call { root, power } => Next::Enter(input.child(root, input.pos, power, Scope::default()), true),
                    Instruction::Sequence(items) => {
                        let matched = run.empty(input.pos);
                        if items.len == 0 { Next::Return(Ok(matched)) }
                        else {
                            let scope = item_scope(run, input.scope, matched.mark);
                            frames.push(Frame { input, state: State::Sequence { items, next: 1, matched } });
                            Next::Enter(input.child(program.instructions.operands[items.start], input.pos, input.power, scope), false)
                        }
                    }
                    Instruction::Choice { items, table } => {
                        let mark = run.mark();
                        choice(run, input, items, table, None, ChoiceFailures::new(run), mark, &mut frames)
                    }
                    Instruction::Repeat { inner, recover: Some(recovery), .. } if run.recover => {
                        let matched = run.empty(input.pos);
                        recovering(run, input, inner, recovery, matched, &mut frames)
                    }
                    Instruction::Repeat { inner, min, max, .. } => {
                        let matched = run.empty(input.pos);
                        if max == Some(0) || (min == 0 && !run.possible_start(inner, input.pos, input.context)) {
                            Next::Return(Ok(matched))
                        }
                        else {
                            frames.push(Frame { input, state: State::Repeat { inner, min, max, count: 0, matched, mark: matched.mark } });
                            Next::Enter(input.child(inner, input.pos, input.power, input.scope), false)
                        }
                    }
                    Instruction::Flag { flag, yes, no } => Next::Enter(Input {
                        expression: if input.context.flags & flag != 0 { yes } else { no }, ..input
                    }, false),
                    Instruction::Look { inner, negative } => {
                        frames.push(Frame { input, state: State::Look { negative, mark: run.mark() } });
                        Next::Enter(Input { expression: inner, ..input }, false)
                    }
                    Instruction::Scope { capture, header, body } => {
                        frames.push(Frame { input, state: State::ScopeHeader { capture, body } });
                        Next::Enter(Input { expression: header, ..input }, false)
                    }
                    Instruction::Pratt { source } => prefix(run, input, source, None, &mut frames),
                    _ => unreachable!("leaf instructions answered above"),
                };
            }
            Next::Return(answer) => {
                let Some(frame) = frames.pop() else { break answer; };
                let input = frame.input;
                let program = run.program;
                next = match frame.state {
                    State::Actions(actions) => Next::Return(apply_actions(run, input, actions, answer)),
                    State::Memo(key) => Next::Return(memo::finish(run, key, answer)),
                    State::Sequence { items, next, mut matched } => match answer {
                        Ok(child) => {
                            run.append(&mut matched, child);
                            if next == items.len { Next::Return(Ok(matched)) }
                            else {
                                let scope = item_scope(run, input.scope, matched.mark);
                                let child = input.child(program.instructions.operands[items.start + next], matched.end, input.power, scope);
                                frames.push(Frame { input, state: State::Sequence { items, next: next + 1, matched } });
                                Next::Enter(child, false)
                            }
                        }
                        Err(mut failure) => { failure.committed |= matched.cut; Next::Return(Err(failure)) }
                    },
                    State::Choice { items, table, selected, mut failures, cursor, mark } => match answer {
                        Ok(mut matched) => { failures.clear(run); matched.cut = false; Next::Return(Ok(matched)) }
                        Err(failure) if failure.committed || failure.fatal => { failures.clear(run); Next::Return(Err(failure)) }
                        Err(failure) => {
                            run.truncate(mark);
                            if run.diagnose { failures.push(run, selected, failure); }
                            choice(run, input, items, table, Some(cursor), failures, mark, &mut frames)
                        }
                    },
                    State::Replay { items, next, record, failures, failure, mark } => {
                        let child = match answer { Err(failure) => failure, Ok(_) => unreachable!("excluded FIRST arm cannot match") };
                        run.truncate(mark);
                        if child.fatal { failures.clear(run); Next::Return(Err(child)) }
                        else { replay(run, input, items, next, record, failures, merge_error(failure, child), mark, &mut frames) }
                    }
                    State::Repeat { inner, min, max, count, mut matched, mark } => match answer {
                        Ok(child) if child.end > matched.end => {
                            run.append(&mut matched, child);
                            let count = count + 1;
                            if max.is_some_and(|max| count >= max)
                                || (count >= min && !run.possible_start(inner, matched.end, input.context)) {
                                Next::Return(Ok(matched))
                            }
                            else {
                                let child = input.child(inner, matched.end, input.power, input.scope);
                                frames.push(Frame { input, state: State::Repeat { inner, min, max, count, matched, mark: run.mark() } });
                                Next::Enter(child, false)
                            }
                        }
                        Ok(_) => Next::Return(Err(run.fail(matched.end, "consuming repetition"))),
                        Err(failure) if failure.committed || failure.fatal || count < min => Next::Return(Err(failure)),
                        Err(_) => { run.truncate(mark); Next::Return(Ok(matched)) }
                    },
                    State::Recovering { inner, recovery, mut matched, mark } => match answer {
                        Ok(child) if child.end > matched.end => {
                            run.append(&mut matched, child);
                            recovering(run, input, inner, recovery, matched, &mut frames)
                        }
                        Err(failure) if failure.fatal => Next::Return(Err(failure)),
                        _ => {
                            run.truncate(mark);
                            if run.list_ends(recovery, matched.end, input.context) { Next::Return(Ok(matched)) }
                            else { skipping(run, input, inner, recovery, matched, &mut frames) }
                        }
                    },
                    State::Look { negative, mark } => {
                        run.truncate(mark);
                        Next::Return(look(run, input.pos, negative, answer))
                    }
                    State::ScopeHeader { capture: name, body } => match answer {
                        Ok(mut header) => {
                            let captures = capture(run, input, name, &header);
                            header.fields = false;
                            let child = Input { captures, ..input.child(body, header.end, input.power, input.scope) };
                            frames.push(Frame { input, state: State::ScopeBody(header) });
                            Next::Enter(child, false)
                        }
                        Err(failure) => Next::Return(Err(failure)),
                    },
                    State::ScopeBody(mut header) => Next::Return(match answer {
                        Ok(body) => { run.append(&mut header, body); Ok(header) }
                        Err(mut failure) => { failure.committed |= header.cut; Err(failure) }
                    }),
                    State::PrefixProbe { source, index, cursor, mark } => match answer {
                        Ok(operator) => prefix_operand(run, input, source, index, operator, &mut frames),
                        Err(failure) if failure.committed || failure.fatal => Next::Return(Err(failure)),
                        Err(_) => { run.truncate(mark); prefix(run, input, source, Some(cursor), &mut frames) }
                    },
                    State::PrefixRight { source, index, operator } => match answer {
                        Ok(argument) => {
                            let left = pratt::prefix(run, source, index, operator, argument, input.pos);
                            row(run, input, source, None, left, &mut frames)
                        }
                        Err(mut failure) => { failure.committed |= operator.cut; Next::Return(Err(failure)) }
                    },
                    State::Atom(source) => match answer {
                        Ok(left) => row(run, input, source, None, left, &mut frames),
                        Err(failure) => Next::Return(Err(failure)),
                    },
                    State::RowProbe { source, index, left, cursor, mark } => match answer {
                        Ok(operator) => match row_operand(run, input, source, index, left, operator, &mut frames) {
                            RowNext::Operand(next) => next,
                            RowNext::Folded(left) => row(run, input, source, None, left, &mut frames),
                        },
                        Err(failure) if failure.committed || failure.fatal => Next::Return(Err(failure)),
                        Err(_) => { run.truncate(mark); row(run, input, source, Some(cursor), left, &mut frames) }
                    },
                    State::RowRight { source, index, left, operator } => match answer {
                        Ok(right) => {
                            let left = pratt::fold(run, source, index, left, operator, Some(right), input.pos);
                            row(run, input, source, None, left, &mut frames)
                        }
                        Err(mut failure) => { failure.committed |= operator.cut || left.cut; Next::Return(Err(failure)) }
                    },
                };
            }
        }
    };
    frames.clear();
    run.scratch.execute.frames = frames;
    run.scratch.alternatives.clear();
    answer
}

/// A `recover` list's next step from `matched`: it ends where its list does,
/// tries its item where one can start, and skips what none can read.
fn recovering(run: &mut Run<'_>, input: Input, inner: usize, recovery: u32, matched: Matched, frames: &mut Vec<Frame>) -> Next {
    if run.list_ends(recovery, matched.end, input.context) { return Next::Return(Ok(matched)) }
    if !run.possible_start(inner, matched.end, input.context) { return skipping(run, input, inner, recovery, matched, frames) }
    let child = input.child(inner, matched.end, input.power, input.scope);
    frames.push(Frame { input, state: State::Recovering { inner, recovery, matched, mark: run.mark() } });
    Next::Enter(child, false)
}

/// Skips a region the item could not read, then carries on.
fn skipping(run: &mut Run<'_>, input: Input, inner: usize, recovery: u32, mut matched: Matched, frames: &mut Vec<Frame>) -> Next {
    let region = run.skip(recovery, inner, matched.end, input.context);
    if region.end <= matched.end { return Next::Return(Ok(matched)) }
    run.append(&mut matched, region);
    recovering(run, input, inner, recovery, matched, frames)
}

/// A scope header's values kept as `capture` for the body's `reuse`: logs
/// the capture and answers the captures the body sees.
pub(super) fn capture(run: &mut Run<'_>, input: Input, capture: u16, header: &Matched) -> u32 {
    let start = {
        let super::Scratch { log, builder, .. } = &mut run.scratch;
        builder.first_value_start(&log.items[header.mark as usize..], run.program)
    };
    let item = run.mark();
    let back = run.scratch.log.back(header.mark);
    run.scratch.log.push(Item::Capture { back });
    run.scratch.captures.push((capture, item, start, input.captures));
    (run.scratch.captures.len() - 1) as u32
}

/// A leaf's actions applied to its answer, as its `Actions` frame would.
pub(super) fn apply_actions(run: &mut Run<'_>, input: Input, actions: Span, mut answer: Answer) -> Answer {
    for action in &run.program.instructions.actions[actions.start..actions.end()] {
        match &mut answer {
            Ok(matched) => run.apply(matched, action, input.pos, input.context),
            Err(failure) => match action {
                Action::Try if !failure.fatal => failure.committed = false,
                Action::Choice if !failure.committed && !failure.fatal => {
                    *failure = merge_error(run.fail(input.pos, "alternative"), failure.clone());
                }
                _ => {}
            },
        }
    }
    answer
}

/// A dispatched arm that is one token match, answered in place without arm
/// or action frames. `None` when the arm needs the general path, and always
/// while diagnosing (failure replay records each arm on its frame). A
/// failed arm leaves nothing in the log.
pub(super) fn leaf_arm(run: &mut Run<'_>, input: Input) -> Option<Answer> {
    if run.diagnose || !run.program.instructions.inline[input.expression] { return None }
    let mark = run.mark();
    let answer = inline(run, input);
    if answer.is_err() { run.truncate(mark); }
    Some(answer)
}

/// An [`Instructions::inline`] graph answered in place: the answer entering
/// it would give, with no frames (its depth is bounded). Never while
/// diagnosing: failure replay records each arm on its frame.
pub(super) fn inline(run: &mut Run<'_>, outer: Input) -> Answer {
    let program = run.program;
    let code = &program.instructions.code[outer.expression];
    run.scratch.counts.fused_leaves += 1;
    let input = own_input(run, outer);
    let answer = if let Some(answer) = leaf(run, input, code.instruction) { answer } else { match code.instruction {
        Instruction::Flag { flag, yes, no } => inline(run, Input { expression: if input.context.flags & flag != 0 { yes } else { no }, ..input }),
        Instruction::Look { inner, negative } => {
            let mark = run.mark();
            let answer = inline(run, Input { expression: inner, ..input });
            run.truncate(mark);
            look(run, input.pos, negative, answer)
        }
        Instruction::Sequence(items) => {
            let mut matched = run.empty(input.pos);
            let mut failed = None;
            for &item in &program.instructions.operands[items.start..items.end()] {
                let scope = item_scope(run, input.scope, matched.mark);
                match inline(run, input.child(item, matched.end, input.power, scope)) {
                    Ok(child) => run.append(&mut matched, child),
                    Err(mut failure) => {
                        failure.committed |= matched.cut;
                        failed = Some(failure);
                        break;
                    }
                }
            }
            failed.map_or(Ok(matched), Err)
        }
        Instruction::Choice { items, table } => {
            let dispatch = program.lowered[table].choice.as_ref().expect("choice dispatch");
            let mut cursor = Cursor::open(run, dispatch, input.context.goal, input.pos);
            let mark = run.mark();
            loop {
                let Some(selected) = cursor.find(run, dispatch, input.pos, input.context, |index| Some(program.instructions.operands[items.start + index])) else {
                    break Err(run.fail(input.pos, "alternative"));
                };
                match inline(run, Input { expression: program.instructions.operands[items.start + selected], ..input }) {
                    Ok(mut matched) => { matched.cut = false; break Ok(matched) }
                    Err(failure) if failure.committed || failure.fatal => break Err(failure),
                    Err(_) => run.truncate(mark),
                }
            }
        }
        _ => unreachable!("only in-place instructions are marked inline"),
    } };
    apply_actions(run, outer, code.actions, answer)
}

/// `input` as the instruction it enters sees it: its scope rule, goal,
/// flags and power applied.
pub(super) fn own_input(run: &Run<'_>, mut input: Input) -> Input {
    let code = &run.program.instructions.code[input.expression];
    match code.scope {
        ScopeRule::Keep => {}
        ScopeRule::Empty => { input.scope = Scope::default(); input.captures = NO_CAPTURE; }
        ScopeRule::Private => input.scope = Scope::default(),
    }
    input.context = Context { goal: code.goal.unwrap_or(input.context.goal), flags: (input.context.flags | code.set) & !code.clear };
    input.power = code.power.unwrap_or(input.power);
    input
}

/// A lookahead's answer from its inner answer (whose log is already cut).
pub(super) fn look(run: &mut Run<'_>, pos: u32, negative: bool, answer: Answer) -> Answer {
    match answer {
        Err(failure) if failure.fatal => Err(failure),
        Ok(_) if !negative => Ok(run.empty(pos)),
        Err(failure) if !negative => Err(failure),
        Err(_) => Ok(run.empty(pos)),
        Ok(_) => Err(run.fail(pos, "negative lookahead")),
    }
}

/// The answer of an instruction that enters nothing (tokens, checks,
/// markers), given its own input; `None` for the others.
pub(super) fn leaf(run: &mut Run<'_>, input: Input, instruction: Instruction) -> Option<Answer> {
    let program = run.program;
    Some(match instruction {
        Instruction::Match { terminal, values } => run.terminal(&program.instructions.terminals[terminal], input.pos, input.context, values),
        Instruction::Pattern { predicate, emit, values } => run.token_pattern(predicate, emit, input.pos, input.context, values),
        Instruction::Probe { expression, goal, negative } => {
            let matches = run.probe_matches(super::super::compile::Probe { expression, goal }, input.pos, input.context);
            if matches != negative { Ok(run.empty(input.pos)) }
            else if negative { Err(run.fail(input.pos, "negative lookahead")) }
            else {
                let at = run.lex(goal.unwrap_or(input.context.goal), input.pos).start;
                Err(match &program.expressions[expression] {
                    Op::Token(terminal) => run.fail(at, &terminal.expected),
                    _ => run.fail(at, "matching token pattern"),
                })
            }
        }
        Instruction::Reuse(capture) => {
            let mut at = input.captures;
            let mut found = None;
            while let Some(&(name, item, start, parent)) = run.scratch.captures.get(at as usize) {
                if name == capture { found = Some((item, start)); break }
                at = parent;
            }
            match found {
                Some((item, start)) => {
                    let mark = run.mark();
                    let back = run.scratch.log.back(item);
                    run.scratch.log.push(Item::Reuse { back });
                    Ok(Matched { start, end: input.pos, mark, cut: false, fields: false })
                }
                None => Err(run.fail(input.pos, "private capture")),
            }
        }
        Instruction::Cut => Ok(Matched { cut: true, ..run.empty(input.pos) }),
        Instruction::SameLine => {
            let token = run.lex(input.context.goal, input.pos);
            if token.line_break { Err(run.fail(token.start, "same line")) } else { Ok(run.empty(input.pos)) }
        }
        Instruction::End => {
            let token = run.lex(input.context.goal, input.pos);
            if token.start as usize == run.text.len() { Ok(run.empty(input.pos)) } else { Err(run.fail(token.start, "end of file")) }
        }
        Instruction::SameText { source } => {
            let Op::SameText(left, right, ignore) = &program.expressions[source] else { unreachable!() };
            let left = run.field_path(input.scope, left);
            let right = run.field_path(input.scope, right);
            let equal = left.zip(right).is_some_and(|(left, right)| match ignore {
                Some(predicate) => run.without_pattern(left, *predicate) == run.without_pattern(right, *predicate),
                None => run.text[left.0 as usize..left.1 as usize] == run.text[right.0 as usize..right.1 as usize],
            });
            if equal { Ok(run.empty(input.pos)) } else { Err(run.fail(input.pos, "equal field text")) }
        }
        Instruction::Terminator { source } => {
            let Op::Terminator { explicit, before, newline, eof } = &program.expressions[source] else { unreachable!() };
            match run.terminal(explicit, input.pos, input.context, true) {
                Ok(matched) => Ok(matched),
                Err(failure) if failure.committed || failure.fatal => Err(failure),
                Err(_) => {
                    let token = run.lex(input.context.goal, input.pos);
                    let before = before.iter().any(|terminal| token.kind().is_some_and(|kind|
                        terminal.word.is_none_or(|word| word == token.word) && terminal.tokens.contains(&kind)));
                    if before || (*eof && token.start as usize == run.text.len()) || (*newline && token.line_break) {
                        Ok(run.empty(input.pos))
                    } else { Err(run.fail(token.start, "statement terminator")) }
                }
            }
        }
        Instruction::Call { .. } | Instruction::Sequence(_) | Instruction::Choice { .. } | Instruction::Repeat { .. }
        | Instruction::Flag { .. } | Instruction::Look { .. } | Instruction::Scope { .. } | Instruction::Pratt { .. } => return None,
    })
}

#[allow(clippy::too_many_arguments)]
fn choice(run: &mut Run<'_>, input: Input, items: Span, table: usize, cursor: Option<Cursor>, failures: ChoiceFailures, mark: u32, frames: &mut Vec<Frame>) -> Next {
    let program = run.program;
    let dispatch = program.lowered[table].choice.as_ref().expect("choice dispatch");
    let mut cursor = cursor.unwrap_or_else(|| Cursor::open(run, dispatch, input.context.goal, input.pos));
    loop {
        let Some(selected) = cursor.find(run, dispatch, input.pos, input.context, |index| Some(program.instructions.operands[items.start + index])) else {
            let failure = run.fail(input.pos, "alternative");
            if !run.diagnose { return Next::Return(Err(failure)); }
            return replay(run, input, items, 0, failures.first, failures, failure, mark, frames);
        };
        let arm = Input { expression: program.instructions.operands[items.start + selected], ..input };
        match leaf_arm(run, arm) {
            Some(Ok(mut matched)) => { failures.clear(run); matched.cut = false; return Next::Return(Ok(matched)); }
            Some(Err(failure)) if failure.committed || failure.fatal => { failures.clear(run); return Next::Return(Err(failure)); }
            Some(Err(_)) => {}
            None => {
                frames.push(Frame { input, state: State::Choice { items, table, selected, failures, cursor, mark } });
                return Next::Enter(arm, false);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn replay(run: &mut Run<'_>, input: Input, items: Span, mut next: usize, mut record: Option<usize>, failures: ChoiceFailures, mut failure: super::Failure, mark: u32, frames: &mut Vec<Frame>) -> Next {
    while next < items.len {
        if let Some(id) = record {
            let found = &run.scratch.alternatives[id];
            if found.to == next {
                failure = merge_error(failure, found.failure.clone());
                record = found.next;
                next += 1;
                continue;
            }
        }
        frames.push(Frame { input, state: State::Replay { items, next: next + 1, record, failures, failure, mark } });
        return Next::Enter(Input { expression: run.program.instructions.operands[items.start + next], ..input }, false);
    }
    failures.clear(run);
    Next::Return(Err(failure))
}

fn prefix(run: &mut Run<'_>, input: Input, source: usize, cursor: Option<Cursor>, frames: &mut Vec<Frame>) -> Next {
    let program = run.program;
    let Op::Pratt { atom, prefix, .. } = &program.expressions[source] else { unreachable!() };
    let dispatch = program.lowered[source].prefix.as_ref().expect("prefix dispatch");
    let mut cursor = cursor.unwrap_or_else(|| Cursor::open(run, dispatch, input.context.goal, input.pos));
    loop {
        let Some(index) = cursor.find(run, dispatch, input.pos, input.context, |index| Some(prefix[index].operator)) else {
            frames.push(Frame { input, state: State::Atom(source) });
            return Next::Enter(input.child(*atom, input.pos, 0, input.scope), false);
        };
        let operator = input.child(prefix[index].operator, input.pos, 0, input.scope);
        match leaf_arm(run, operator) {
            Some(Ok(operator)) => return prefix_operand(run, input, source, index, operator, frames),
            Some(Err(failure)) if failure.committed || failure.fatal => return Next::Return(Err(failure)),
            Some(Err(_)) => {}
            None => {
                let mark = run.mark();
                frames.push(Frame { input, state: State::PrefixProbe { source, index, cursor, mark } });
                return Next::Enter(operator, false);
            }
        }
    }
}

/// After a prefix operator: its operand, parsed at the operator's power.
fn prefix_operand(run: &Run<'_>, input: Input, source: usize, index: usize, operator: Matched, frames: &mut Vec<Frame>) -> Next {
    let Op::Pratt { prefix, .. } = &run.program.expressions[source] else { unreachable!() };
    let child = input.child(source, operator.end, prefix[index].power, Scope::default());
    frames.push(Frame { input, state: State::PrefixRight { source, index, operator } });
    Next::Enter(child, true)
}

/// After an operator row matched: its right operand, or the folded postfix
/// result as the next left side.
enum RowNext {
    Operand(Next),
    Folded(Matched),
}

fn row_operand(run: &mut Run<'_>, input: Input, source: usize, index: usize, left: Matched, operator: Matched, frames: &mut Vec<Frame>) -> RowNext {
    let program = run.program;
    let Op::Pratt { rows, .. } = &program.expressions[source] else { unreachable!() };
    let spec = &rows[index];
    if !spec.operand { return RowNext::Folded(pratt::fold(run, source, index, left, operator, None, input.pos)); }
    let power = if spec.right_associative { spec.power } else { spec.power + 1 };
    let child = input.child(source, operator.end, power, Scope::default());
    frames.push(Frame { input, state: State::RowRight { source, index, left, operator } });
    RowNext::Operand(Next::Enter(child, true))
}

fn row(run: &mut Run<'_>, input: Input, source: usize, cursor: Option<Cursor>, mut left: Matched, frames: &mut Vec<Frame>) -> Next {
    let program = run.program;
    let Op::Pratt { rows, .. } = &program.expressions[source] else { unreachable!() };
    let dispatch = program.lowered[source].rows.as_ref().expect("operator dispatch");
    let power = input.power;
    let mut cursor = cursor;
    loop {
        let open = cursor.get_or_insert_with(|| Cursor::open(run, dispatch, input.context.goal, left.end));
        let Some(index) = open.find(run, dispatch, left.end, input.context, |index| (rows[index].power >= power).then_some(rows[index].operator)) else {
            return Next::Return(Ok(left));
        };
        let operator = input.child(rows[index].operator, left.end, 0, input.scope);
        match leaf_arm(run, operator) {
            Some(Ok(operator)) => match row_operand(run, input, source, index, left, operator, frames) {
                RowNext::Operand(next) => return next,
                RowNext::Folded(folded) => { left = folded; cursor = None; }
            },
            Some(Err(failure)) if failure.committed || failure.fatal => return Next::Return(Err(failure)),
            Some(Err(_)) => {}
            None => {
                let cursor = cursor.take().expect("open cursor");
                let mark = run.mark();
                frames.push(Frame { input, state: State::RowProbe { source, index, left, cursor, mark } });
                return Next::Enter(operator, false);
            }
        }
    }
}
