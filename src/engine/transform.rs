//! Mapping a file: its `transform`s' rewrites, applied once and strictly.
//! What a linter may skip and retry is a miscompile here, so overlapping
//! rewrites are errors. Everything between rewrites is kept text; inside one,
//! a node's text interpolated into the template is a copy of that node.
//! Language-neutral: protocol adapters (`protocol` items) translate it.

use std::ops::Range;
use std::path::Path;

use super::{Diagnostic, Edit, Linter};
use crate::config::ast::{Expr, ExprKind, FixDef, TemplatePart};

pub use crate::expr::mapped::{copy_mark, PieceKind};

/// The part of `original` that `edit` really changes: text it writes back
/// unchanged at either end is left out.
fn changed(original: &str, edit: &Edit) -> Range<usize> {
    let Some(old) = original.as_bytes().get(edit.start..edit.end) else { return edit.start..edit.end };
    let new = edit.text.as_bytes();
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..].iter().rev().zip(new[prefix..].iter().rev()).take_while(|(a, b)| a == b).count();
    edit.start + prefix..edit.end - suffix
}

/// A stretch of the output that comes from the original; what no piece
/// covers is made up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piece {
    pub output: Range<usize>,
    pub source: Range<usize>,
    pub kind: PieceKind,
}

/// A problem in the original text, by byte range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub message: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mapped {
    pub text: String,
    /// In output order.
    pub pieces: Vec<Piece>,
    pub problems: Vec<Problem>,
}

/// A transform's `rewrite` with every interpolation in its texts marked
/// as a copy of the node it reads (`{mirror(x)}` and `{renamed(x, text)}`
/// choose otherwise); text that is not a node stays made up.
pub fn marked_rewrite(fix: &FixDef) -> FixDef {
    let mut fix = fix.clone();
    for part in &mut fix.parts {
        part.text = marked(&part.text);
    }
    fix
}

fn marked(text: &Expr) -> Expr {
    match &text.kind {
        ExprKind::Template(parts) => Expr {
            kind: ExprKind::Template(parts.iter().map(|part| match part {
                TemplatePart::Expr(e, source) => TemplatePart::Expr(mark_call(e), source.clone()),
                other => other.clone(),
            }).collect()),
            span: text.span,
        },
        ExprKind::Str(_) => text.clone(),
        // Text side by side: each side marks its own interpolations.
        ExprKind::Binary(crate::config::ast::BinOp::Join, a, b) => Expr {
            kind: ExprKind::Binary(crate::config::ast::BinOp::Join, Box::new(marked(a)), Box::new(marked(b))),
            span: text.span,
        },
        _ => mark_call(text),
    }
}

/// An interpolation as marked text: a copy of the node it reads, unless it
/// names another piece kind (`{mirror(x)}`, `{renamed(x, text)}`).
fn mark_call(e: &Expr) -> Expr {
    crate::expr::mapped::piece_call(e).unwrap_or_else(|| crate::expr::mapped::marked(PieceKind::Copy, e, None, e.span))
}

impl Linter {
    /// `text` of `path` as its transforms map it.
    pub fn mapped(&self, path: &Path, text: &str) -> Mapped {
        self.mapped_meeting(path, text).mapped
    }

    /// [`Self::mapped`] with what made it.
    pub fn mapped_meeting(&self, path: &Path, text: &str) -> Made {
        use std::sync::atomic::Ordering;
        let only: Vec<bool> = self.rules.iter().map(|rule| matches!(rule.kind, crate::config::ast::RuleKind::Transform)).collect();
        let meeting = super::Meeting::new(self.rules.len());
        let mapped = apply(text, self.run().lint_meeting(path, text, &only, &meeting));
        let met: Vec<&super::Rule> = self.rules.iter().zip(&meeting.met).filter(|(_, met)| met.load(Ordering::Relaxed)).map(|(rule, _)| rule).collect();
        let (mut functions, attrs) = meeting.noted.into_inner().expect("noted");
        functions.extend(met.iter().flat_map(|rule| rule.folded.iter().copied()));
        let mut evaluated: Vec<u64> = functions.into_iter().filter_map(|id| self.grammar.functions.get(id as usize)).map(|function| crate::config::word_hash(&function.name))
            .chain(attrs.into_iter().map(|attr| crate::config::word_hash(self.attrs.name_of(attr))))
            .collect();
        evaluated.sort_unstable();
        evaluated.dedup();
        Made { mapped, met: met.iter().map(|rule| rule.name.clone()).collect(), evaluated, gated: meeting.gated.load(Ordering::Relaxed) }
    }

    /// With `DXLINT_MAP_CHECK` set, maps `path` afresh and says so when
    /// `kept` (its mapping from `.dxcache`) differs: a key that missed
    /// something a mapping depends on.
    pub fn check_kept(&self, path: &Path, text: &str, kept: &Mapped) {
        if !map_check() { return }
        let fresh = self.mapped(path, text);
        if fresh == *kept { return }
        let at = fresh.text.bytes().zip(kept.text.bytes()).position(|(a, b)| a != b).unwrap_or(fresh.text.len().min(kept.text.len()));
        eprintln!("dxlint: kept mapping of {} differs from a fresh one (output byte {at})", path.display());
    }
}

/// A file's mapping and what made it: only these can have shaped it.
pub struct Made {
    pub mapped: Mapped,
    /// The transforms that met a node of the file.
    pub met: Vec<String>,
    /// The `fn`s and `let`s their run evaluated (or folded), by name
    /// ([`crate::config::word_hash`]), sorted.
    pub evaluated: Vec<u64>,
    /// Text gates skipped the file.
    pub gated: bool,
}

/// `DXLINT_MAP_CHECK`: check every kept mapping used against a fresh one.
pub fn map_check() -> bool {
    static CHECK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CHECK.get_or_init(|| std::env::var_os("DXLINT_MAP_CHECK").is_some_and(|value| !value.is_empty()))
}

fn apply(text: &str, diagnostics: Vec<Diagnostic>) -> Mapped {
    let mut mapped = Mapped::default();
    let mut edits = Vec::new();
    for diagnostic in diagnostics {
        match diagnostic.fix {
            Some(fix) => edits.extend(fix.edits.into_iter().map(|edit| (edit, diagnostic.rule.clone()))),
            None => mapped.problems.push(Problem { message: diagnostic.message, start: diagnostic.start, end: diagnostic.end }),
        }
    }
    // Stable: insertions at one place stay in the order they were made.
    edits.sort_by_key(|(edit, _)| (edit.start, edit.end));
    let mut at = 0;
    let mut last: Option<&str> = None;
    for (edit, rule) in &edits {
        if edit.start < at {
            mapped.problems.push(Problem {
                message: format!("transform `{rule}` edits text `{}` already edits", last.unwrap_or(rule)),
                start: edit.start,
                end: edit.end,
            });
            continue;
        }
        verbatim(&mut mapped, text, at, edit.start);
        rewritten(&mut mapped, text, &edit.text);
        at = edit.end;
        last = Some(rule);
    }
    verbatim(&mut mapped, text, at, text.len());
    mapped
}

fn verbatim(mapped: &mut Mapped, text: &str, from: usize, to: usize) {
    if from == to { return }
    let output = mapped.text.len();
    mapped.pieces.push(Piece { output: output..output + (to - from), source: from..to, kind: PieceKind::Kept });
    mapped.text.push_str(&text[from..to]);
}

/// A rewrite's text, its marked copies recorded as pieces. A copy whose
/// text is not the node's own names it under other text instead.
fn rewritten(mapped: &mut Mapped, original: &str, text: &str) {
    let mut rest = text;
    while let Some(open) = rest.find(copy_mark::OPEN) {
        mapped.text.push_str(&rest[..open]);
        let marked = &rest[open + copy_mark::OPEN.len_utf8()..];
        let (Some(sep), Some(close)) = (marked.find(copy_mark::SEP), marked.find(copy_mark::CLOSE)) else {
            rest = marked;
            continue;
        };
        let mut head = marked[..sep].chars();
        let kind = copy_mark::kind(head.next().unwrap_or('c'));
        let span = head.as_str().split_once(',').and_then(|(start, end)| Some(start.parse::<usize>().ok()?..end.parse::<usize>().ok()?));
        let copied = &marked[sep + copy_mark::SEP.len_utf8()..close];
        let output = mapped.text.len();
        mapped.text.push_str(copied);
        if let Some(source) = span.filter(|span| span.start < span.end && original.get(span.clone()).is_some()) {
            let kind = if kind != PieceKind::Renamed && original[source.clone()] != *copied { PieceKind::Renamed } else { kind };
            mapped.pieces.push(Piece { output: output..mapped.text.len(), source, kind });
        }
        rest = &marked[close + copy_mark::CLOSE.len_utf8()..];
    }
    mapped.text.push_str(rest);
}

impl Mapped {
    /// Whether `edit` of `original` means in the output what it meant to the
    /// rule that wrote it. Cut down to the text it really changes, it must
    /// land on kept text, or inside one copied node: what a transform made up
    /// is made again from the edited text, but text at a copy's edges belongs
    /// to the syntax around the node, which the copy doesn't carry.
    pub fn takes(&self, original: &str, edit: &Edit) -> bool {
        let range = changed(original, edit);
        let kept: Vec<&Range<usize>> = self.pieces.iter().filter(|piece| piece.kind == PieceKind::Kept).map(|piece| &piece.source).collect();
        let holding = |at: usize| kept.get(kept.partition_point(|source| source.end <= at)).filter(|source| source.start <= at);
        let on_kept = if range.is_empty() {
            let at = range.start;
            (at == 0 || holding(at - 1).is_some()) && (at == original.len() || holding(at).is_some())
        } else {
            let mut at = range.start;
            while let Some(source) = holding(at).filter(|_| at < range.end) {
                at = source.end;
            }
            at >= range.end
        };
        on_kept || self.pieces.iter().filter(|piece| matches!(piece.kind, PieceKind::Copy | PieceKind::Mirror)).any(|piece| match range.is_empty() {
            true => piece.source.start < range.start && range.start < piece.source.end,
            false => piece.source.start <= range.start && range.end <= piece.source.end,
        })
    }

    /// A source map (version 3) of the output, back to `original` in `file`:
    /// every piece is a mapping, copies included.
    pub fn source_map(&self, file: &str, original: &str) -> String {
        let columns = OriginalColumns::new(original);
        let mut writer = MapWriter { text: &self.text, mappings: String::with_capacity(self.pieces.len() * 8), at: 0, column: 0, first: true, written_column: 0, line: 0, source_column: 0 };
        for piece in &self.pieces {
            writer.advance(piece.output.start);
            writer.mark(columns.at(piece.source.start));
            // Each output line of a same-text piece starts a mapping too.
            let end = piece.output.end;
            while piece.kind != PieceKind::Renamed {
                let Some(newline) = memchr::memchr(b'\n', &self.text.as_bytes()[writer.at..end]) else { break };
                let line_start = writer.at + newline + 1;
                writer.advance(line_start);
                if line_start < end { writer.mark(columns.at(piece.source.start + (line_start - piece.output.start))) }
            }
            writer.advance(end);
        }
        writer.advance(self.text.len());
        let mut out = Vec::with_capacity(original.len() + writer.mappings.len() + file.len() + 96);
        out.extend_from_slice(b"{\"mappings\":");
        crate::expr::json::write_json_str(&writer.mappings, &mut out);
        out.extend_from_slice(b",\"names\":[],\"sources\":[");
        crate::expr::json::write_json_str(file, &mut out);
        out.extend_from_slice(b"],\"sourcesContent\":[");
        crate::expr::json::write_json_str(original, &mut out);
        out.extend_from_slice(b"],\"version\":3}");
        String::from_utf8(out).expect("valid utf-8 json")
    }
}

/// A source map's `mappings`, written walking the output.
struct MapWriter<'a> {
    text: &'a str,
    mappings: String,
    at: usize,
    column: i64,
    first: bool,
    written_column: i64,
    line: i64,
    source_column: i64,
}

impl MapWriter<'_> {
    fn advance(&mut self, to: usize) {
        let slice = &self.text[self.at..to];
        if slice.is_ascii() {
            let bytes = slice.as_bytes();
            let mut pos = 0;
            while let Some(nl) = memchr::memchr(b'\n', &bytes[pos..]) {
                self.mappings.push(';');
                self.column = 0;
                self.written_column = 0;
                self.first = true;
                pos += nl + 1;
            }
            self.column += (bytes.len() - pos) as i64;
        } else {
            for unit in slice.chars() {
                if unit == '\n' {
                    self.mappings.push(';');
                    self.column = 0;
                    self.written_column = 0;
                    self.first = true;
                } else {
                    self.column += unit.len_utf16() as i64;
                }
            }
        }
        self.at = to;
    }

    fn mark(&mut self, (line, source_column): (i64, i64)) {
        if !std::mem::take(&mut self.first) { self.mappings.push(',') }
        vlq(&mut self.mappings, self.column - self.written_column);
        vlq(&mut self.mappings, 0);
        vlq(&mut self.mappings, line - self.line);
        vlq(&mut self.mappings, source_column - self.source_column);
        (self.written_column, self.line, self.source_column) = (self.column, line, source_column);
    }
}

/// Byte offsets of `original` as (line, UTF-16 column).
struct OriginalColumns<'a> {
    text: &'a str,
    lines: Vec<usize>,
}

impl<'a> OriginalColumns<'a> {
    fn new(text: &'a str) -> Self {
        let lines = std::iter::once(0).chain(memchr::memchr_iter(b'\n', text.as_bytes()).map(|at| at + 1)).collect();
        OriginalColumns { text, lines }
    }

    fn at(&self, offset: usize) -> (i64, i64) {
        let line = self.lines.partition_point(|&start| start <= offset) - 1;
        let prefix = &self.text[self.lines[line]..offset];
        let col = if prefix.is_ascii() { prefix.len() as i64 } else { prefix.chars().map(|c| c.len_utf16() as i64).sum() };
        (line as i64, col)
    }
}

fn vlq(out: &mut String, value: i64) {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut rest = if value < 0 { ((-value) << 1) | 1 } else { value << 1 } as u64;
    loop {
        let mut digit = (rest & 31) as usize;
        rest >>= 5;
        if rest != 0 { digit |= 32 }
        out.push(DIGITS[digit] as char);
        if rest == 0 { break }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ast::Severity;
    use crate::engine::{Edit, Fix};

    fn edit(start: usize, end: usize, text: &str) -> Diagnostic {
        let fix = Fix { range: start..end, edits: vec![Edit { start, end, text: text.into() }], ..Fix::default() };
        Diagnostic { fix: Some(fix), ..Diagnostic::new("t".into(), Severity::Warn, String::new(), Some(0), start, end) }
    }

    #[test]
    fn what_edits_leave_alone_maps_back_exactly() {
        let mapped = apply("state x = 1;", vec![edit(0, 6, ""), edit(12, 12, " get x"), edit(6, 7, "$x")]);
        assert_eq!(mapped.text, "$x = 1; get x");
        assert_eq!(mapped.pieces, vec![Piece { output: 2..7, source: 7..12, kind: PieceKind::Kept }]);
        assert!(mapped.problems.is_empty());
    }

    /// Marked copies become pieces; one whose text is not the node's own
    /// names it instead, and text with no node stays made up.
    #[test]
    fn copies_in_rewrites_map_to_the_node_they_copy() {
        let original = "state x = 1;";
        let getter = format!(" get {} () {{ return {}; }}", copy_mark::mark(PieceKind::Copy, 6, 7, "x"), copy_mark::mark(PieceKind::Mirror, 6, 7, "x"));
        let field = copy_mark::mark(PieceKind::Copy, 6, 7, "$x");
        let mapped = apply(original, vec![edit(0, 7, &field), edit(12, 12, &getter)]);
        assert_eq!(mapped.text, "$x = 1; get x () { return x; }");
        assert_eq!(mapped.pieces, vec![
            Piece { output: 0..2, source: 6..7, kind: PieceKind::Renamed },
            Piece { output: 2..7, source: 7..12, kind: PieceKind::Kept },
            Piece { output: 12..13, source: 6..7, kind: PieceKind::Copy },
            Piece { output: 26..27, source: 6..7, kind: PieceKind::Mirror },
        ]);
    }

    /// Edits land on kept text or inside a copied node; text at a copy's
    /// edges or in made-up text would not mean what the fix meant.
    #[test]
    fn kept_text_and_copied_insides_take_edits() {
        let original = "a; state xy: T[] = 1; b;";
        let key = copy_mark::mark(PieceKind::Copy, 9, 11, "xy");
        let ty = copy_mark::mark(PieceKind::Copy, 13, 16, "T[]");
        // `state xy: T[]` (3..16) rewritten around copies of its key and type; an import inserted at 0.
        let mapped = apply(original, vec![edit(0, 0, "import; "), edit(3, 16, &format!("declare {key}: {ty}; declare ${key}: {ty}"))]);
        let takes = |start: usize, end: usize, text: &str| mapped.takes(original, &Edit { start, end, text: text.into() });
        let len = original.len();
        assert!(takes(0, 1, "A") && takes(0, 0, "x") && takes(len, len, "x"), "around a transform's insertion");
        assert!(takes(17, 20, " = 2") && takes(19, 19, "+"), "inside kept text");
        assert!(!takes(3, 8, "const") && !takes(5, 5, "x"), "inside made-up text");
        assert!(!takes(16, 16, "x") && !takes(3, 3, "x"), "at the edge of rewritten text");
        assert!(!takes(1, 18, "x"), "across rewritten text");
        assert!(takes(13, 16, "Array<T>") && takes(9, 11, "z") && takes(10, 10, "_"), "inside a copied node");
        assert!(!takes(9, 11, "readonly xy") && !takes(9, 11, "xy?"), "at a copied node's edge, however written");
    }

    #[test]
    fn overlapping_edits_are_problems_not_skips() {
        let mapped = apply("abcd", vec![edit(0, 3, "X"), edit(2, 4, "Y")]);
        assert_eq!(mapped.problems.len(), 1);
        assert_eq!((mapped.problems[0].start, mapped.problems[0].end), (2, 4));
    }

    #[test]
    fn a_diagnostic_without_a_fix_is_a_problem() {
        let mapped = apply("ab", vec![Diagnostic::new("t".into(), Severity::Error, "no".into(), Some(0), 0, 1)]);
        assert_eq!(mapped.text, "ab");
        assert_eq!(mapped.problems, vec![Problem { message: "no".into(), start: 0, end: 1 }]);
    }

    #[test]
    fn source_maps_point_each_line_at_its_original() {
        let original = "a\nbc\n";
        let mapped = apply(original, vec![edit(2, 2, "zz\n")]);
        assert_eq!(mapped.text, "a\nzz\nbc\n");
        let map: serde_json::Value = serde_json::from_str(&mapped.source_map("f.wts", original)).unwrap();
        // a: line 0; zz: nothing; bc: line 1.
        assert_eq!(map["mappings"], "AAAA;;AACA;");
        // A copy is a mapping too: `b` copied to the start of the output.
        let mapped = apply(original, vec![edit(0, 0, &copy_mark::mark(PieceKind::Copy, 2, 3, "b"))]);
        let map: serde_json::Value = serde_json::from_str(&mapped.source_map("f.wts", original)).unwrap();
        assert_eq!(map["mappings"], "AACA,CADA;AACA;");
    }
}
