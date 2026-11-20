//! Reading on past what a text cannot parse (recovering runs only): a
//! `recover` list skips the region its item could not read as one error
//! node, then carries on with the next item.

use super::{Context, Item, Lexed, Matched, Run, NO_TOKEN};
use crate::syntax::compile::Terminal;
use crate::syntax::Broken;

fn reads(terminal: &Terminal, lexed: Lexed) -> bool {
    lexed.kind != NO_TOKEN && terminal.word.is_none_or(|word| word == lexed.word) && terminal.tokens.contains(&lexed.kind)
}

impl Run<'_> {
    /// Whether the `recover` list `recovery` ends at `pos`: before one of its
    /// `before` tokens, or at the end of the text.
    pub(super) fn list_ends(&mut self, recovery: u32, pos: u32, context: Context) -> bool {
        let head = self.lex(context.goal, pos);
        head.start as usize >= self.text.len() || self.ends(recovery, head)
    }

    fn ends(&self, recovery: u32, head: Lexed) -> bool {
        self.program.recoveries[recovery as usize].before.iter().any(|terminal| reads(terminal, head))
    }

    /// Skips, from `pos`, what the list's item `inner` could not read: at
    /// least one token, then up to where the list ends or a line the item
    /// can start, outside any bracket the region opened. Brackets the region
    /// left open are given up on at a line starting no deeper than its first
    /// token (a half-typed call) and at a closer of a bracket opened before
    /// it (the list's own `}`). Logs the tokens and the error node over them.
    pub(super) fn skip(&mut self, recovery: u32, inner: usize, pos: u32, context: Context) -> Matched {
        let program = self.program;
        let mark = self.mark();
        let (mut at, mut span, mut column) = (pos, None::<(u32, u32)>, 0);
        // The pairs (by index) the region opened and has not closed.
        let mut open: Vec<usize> = Vec::new();
        loop {
            let lexed = self.lex(context.goal, at);
            if lexed.start as usize >= self.text.len() { break }
            let closes = program.pairs.iter().position(|(_, close)| reads(close, lexed));
            match span {
                None => column = self.column(lexed.start),
                Some(_) => {
                    if (lexed.line_break && self.column(lexed.start) <= column) || closes.is_some_and(|pair| !open.contains(&pair)) { open.clear() }
                    if open.is_empty() && (self.ends(recovery, lexed) || (lexed.line_break && self.starts_at(inner, at, context, lexed))) { break }
                }
            }
            let end = if lexed.kind == NO_TOKEN {
                // Text no token reads: step over one character.
                lexed.start + self.text[lexed.start as usize..].chars().next().map_or(1, char::len_utf8) as u32
            } else {
                match closes.and_then(|pair| open.iter().rposition(|&opened| opened == pair)) {
                    Some(index) => open.truncate(index),
                    None => if let Some(pair) = program.pairs.iter().position(|(opener, _)| reads(opener, lexed)) { open.push(pair) },
                }
                self.scratch.log.push(Item::Token { kind: lexed.kind, start: lexed.start, end: lexed.end, trivia: lexed.trivia(at), emit: None, value: false });
                lexed.end
            };
            span = Some((span.map_or(lexed.start, |(start, _)| start), end));
            at = end;
        }
        let Some((start, end)) = span else { return self.empty(pos) };
        let entry = &program.recoveries[recovery as usize];
        let back = self.scratch.log.back(mark);
        self.scratch.log.push(Item::Emit { kind: entry.kind, start, end, back });
        if let Some(field) = entry.field {
            let back = self.scratch.log.back(mark);
            self.scratch.log.push(Item::Bind { field, back });
        }
        let (offset, expected) = self.scratch.farthest.take_from(start).unwrap_or((start, Vec::new()));
        self.scratch.broken.push(Broken { start, end, offset: offset.min(end), expected });
        Matched { start: Some(start), end, mark, cut: false, fields: entry.field.is_some() }
    }

    /// Characters from the start of `pos`'s line (the parser's `line_break`).
    fn column(&mut self, pos: u32) -> usize {
        let before = &self.text.as_bytes()[..pos as usize];
        let line = match &self.program.line_break_literals {
            Some(literals) => literals.iter().filter_map(|literal| memchr::memmem::rfind(before, literal).map(|at| at + literal.len())).max().unwrap_or(0),
            None => {
                let (mut line, mut at) = (0, 0);
                while let Some((_, end)) = self.program.line_break.find(&mut self.caches.regex.line, before, at) {
                    line = end;
                    at = end.max(at + 1);
                    if at > before.len() { break }
                }
                line
            }
        };
        self.text[line..pos as usize].chars().count()
    }
}
