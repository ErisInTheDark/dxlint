//! How a transform's output text relates to the original: piece kinds, and the
//! marks rewrite templates carry around copied text.

use crate::config::ast::{Expr, ExprKind, Name, PipelineStage, PipelineStep};
use crate::config::source::Span;

/// How a piece of the output relates to the original text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PieceKind {
    /// Original text left in place.
    Kept,
    /// A node's text copied by a rewrite (`{node}`): where tools take you
    /// for that node; errors in it map back.
    Copy,
    /// A further copy whose errors map back, but which tools don't take you
    /// to (`{mirror(node)}`).
    Mirror,
    /// Other text naming the same thing (`{renamed(node, text)}`).
    Renamed,
}

impl PieceKind {
    pub fn name(self) -> &'static str {
        match self {
            PieceKind::Kept => "kept",
            PieceKind::Copy => "copy",
            PieceKind::Mirror => "mirror",
            PieceKind::Renamed => "renamed",
        }
    }
}

/// Rewrite text carries each copied node's provenance between Unicode
/// noncharacters (as fix placeholders do) until the engine strips it:
/// `OPEN kind start,end SEP text CLOSE`.
pub mod copy_mark {
    use super::PieceKind;

    pub const OPEN: char = '\u{FDD2}';
    pub const SEP: char = '\u{FDD3}';
    pub const CLOSE: char = '\u{FDD4}';

    pub fn mark(kind: PieceKind, start: usize, end: usize, text: &str) -> String {
        let kind = match kind {
            PieceKind::Mirror => 'm',
            PieceKind::Renamed => 'r',
            _ => 'c',
        };
        format!("{OPEN}{kind}{start},{end}{SEP}{text}{CLOSE}")
    }

    pub fn kind(c: char) -> PieceKind {
        match c {
            'm' => PieceKind::Mirror,
            'r' => PieceKind::Renamed,
            _ => PieceKind::Copy,
        }
    }

    /// `text` as it prints: every marked piece reduced to its text.
    pub fn strip(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(open) = rest.find(OPEN) {
            out.push_str(&rest[..open]);
            let marked = &rest[open + OPEN.len_utf8()..];
            rest = marked.find(SEP).map_or(marked, |sep| &marked[sep + SEP.len_utf8()..]);
        }
        out.push_str(rest);
        out.retain(|c| c != CLOSE);
        out
    }
}

/// The internal function rewrite templates call around each interpolation.
pub const MAPPED_TEXT: &str = "mapped_text";

/// `value` evaluated once, then `mapped_text(kind, value.offset,
/// value.end_offset, text)`: `text` (`value` itself when `None`) marked as a
/// `kind` piece of `value`'s span; made up when `value` is no node.
pub fn marked(kind: PieceKind, value: &Expr, text: Option<Expr>, span: Span) -> Expr {
    let at = |kind: ExprKind| Expr { kind, span };
    let name = |text: &str| Name { text: text.into(), span };
    let bound = || at(ExprKind::Var(vec![name("$mapped")]));
    let span_of = |key: &str| at(ExprKind::Key(Box::new(bound()), name(key)));
    let call = at(ExprKind::Call(name(MAPPED_TEXT), vec![
        at(ExprKind::Str(kind.name().into())), span_of("offset"), span_of("end_offset"), text.unwrap_or_else(bound),
    ]));
    at(ExprKind::Pipeline(vec![
        PipelineStep { label: Some(name("$mapped")), stage: PipelineStage::Value(value.clone()), span },
        PipelineStep { label: None, stage: PipelineStage::Value(call), span },
    ]))
}

/// The function naming a piece kind, with the arguments it takes:
/// `copy(node)`, `mirror(node)`, `renamed(node, text)`.
pub fn piece(name: &str) -> Option<(&'static str, PieceKind, usize)> {
    [("copy", PieceKind::Copy, 1), ("mirror", PieceKind::Mirror, 1), ("renamed", PieceKind::Renamed, 2)].into_iter().find(|(piece, ..)| *piece == name)
}

/// A piece call (`copy(x)`, `mirror(x)`, `renamed(x, text)`) as the marked
/// text it stands for; `None` for any other expression, or the wrong count
/// of arguments.
pub fn piece_call(e: &Expr) -> Option<Expr> {
    let ExprKind::Call(f, args) = &e.kind else { return None };
    let (_, kind, arity) = piece(&f.text)?;
    if args.len() != arity { return None }
    Some(marked(kind, &args[0], (arity > 1).then(|| args[arity - 1].clone()), e.span))
}

#[cfg(test)]
mod tests {
    use super::{copy_mark, PieceKind};

    #[test]
    fn strip_leaves_only_printed_text() {
        let inner = copy_mark::mark(PieceKind::Copy, 4, 5, "T");
        let text = format!("A<{}> & {}", inner, copy_mark::mark(PieceKind::Renamed, 0, 4, &format!("B<{inner}>")));
        assert_eq!(copy_mark::strip(&text), "A<T> & B<T>");
    }
}
