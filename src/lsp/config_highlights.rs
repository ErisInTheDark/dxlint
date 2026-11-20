//! How editors colour `.dx` files: the lexer's tokens, the words the
//! parser gives a meaning, and every name by what it resolves to in the
//! config the file was last built in.

use crate::config::is_keyword;
use crate::config::lexer::{lex, Tk, Token};
use crate::config::source::{FileId, Span};
use crate::engine::highlight::{nest, Highlight};
use crate::engine::symbols::{Kind, Symbols};

/// A built config holding the file, and the file's id in it.
pub struct Built<'a> {
    pub symbols: &'a Symbols,
    pub file: FileId,
}

/// The colours of `text`, a `.dx` file. Names colour by what they resolve
/// to in `built`, followed through the edits made since it was built; the
/// rest colours from the text alone.
pub fn colour(text: &str, built: Option<Built>) -> Vec<Highlight> {
    let mut found = Vec::new();
    tokens(text, 0, text.len(), &mut found);
    if let Some(built) = built {
        names(text, &built, &mut found);
    }
    nest(found)
}

fn push(found: &mut Vec<Highlight>, start: usize, end: usize, scope: &str) {
    found.push(Highlight { start, end, token_type: scope.to_string() });
}

/// `text[from..to]`'s tokens, and the comments between them.
fn tokens(text: &str, from: usize, to: usize, found: &mut Vec<Highlight>) {
    let tokens = lex(FileId(0), &text[from..to], from, &mut Vec::new());
    let mut gap = from;
    // Inside the parameter list of `fn name(...)` or `@macro name(...)`.
    let mut parameters = false;
    for (i, token) in tokens.iter().enumerate() {
        let (start, end) = (token.span.start as usize, token.span.end as usize);
        comment(text, gap, start, found);
        gap = end;
        match token.kind {
            Tk::LParen => parameters = i >= 2 && (tokens[i - 2].is_ident("fn") || tokens[i - 2].is_ident("@macro")) && tokens[i - 1].is(Tk::Ident),
            Tk::RParen => parameters = false,
            _ => {}
        }
        let scope = match token.kind {
            Tk::Ident if parameters => Some("variable.parameter"),
            Tk::Ident => word(text, token, tokens.get(i + 1)),
            Tk::Str => {
                string(text, start, end, found);
                None
            }
            Tk::Regex => Some("string.regexp"),
            Tk::Path => Some("string.quoted"),
            Tk::Num => Some("constant.numeric"),
            Tk::Arrow => Some("storage.type.function.arrow"),
            Tk::LParen | Tk::RParen => Some("meta.brace.round"),
            Tk::LBrack | Tk::RBrack => Some("meta.brace.square"),
            Tk::LBrace | Tk::RBrace => Some("punctuation.definition.block"),
            Tk::Comma | Tk::Colon => Some("punctuation.separator"),
            Tk::Newline => (&*token.text == ";").then_some("punctuation.terminator"),
            Tk::Dot => Some("punctuation.accessor"),
            Tk::Eq => Some("keyword.operator.assignment"),
            Tk::EqEq | Tk::Ne | Tk::Lt | Tk::Le | Tk::Gt | Tk::Ge => Some("keyword.operator.comparison"),
            Tk::AndAnd | Tk::OrOr | Tk::Bang | Tk::Nullish => Some("keyword.operator.logical"),
            Tk::Plus | Tk::Minus | Tk::Star | Tk::Slash | Tk::Percent => Some("keyword.operator.arithmetic"),
            Tk::Question => Some("keyword.operator.optional"),
            Tk::Pipe | Tk::PipeGt | Tk::Amp | Tk::Backslash | Tk::Tilde => Some("keyword.operator"),
            Tk::InvOpen | Tk::InvClose => None,
        };
        if let Some(scope) = scope {
            push(found, start, end, scope);
        }
    }
    comment(text, gap, to, found);
}

/// A `#` comment in the space between two tokens: it runs to the end of
/// the line, where the next token (the line break) starts.
fn comment(text: &str, from: usize, to: usize, found: &mut Vec<Highlight>) {
    if let Some(at) = text[from..to].find('#') {
        push(found, from + at, to, "comment.line");
    }
}

/// What a word is from where it stands: a keyword or constant of the
/// language, a call, a parameter, a key, a type.
fn word(text: &str, token: &Token, next: Option<&Token>) -> Option<&'static str> {
    let word = &*token.text;
    let touching = |kind: Tk| next.is_some_and(|n| n.kind == kind && token.touches(n));
    let types_follow = next.is_none_or(|n| {
        matches!(n.kind, Tk::Pipe | Tk::Eq | Tk::LBrack | Tk::LParen | Tk::RParen | Tk::Newline | Tk::Comma | Tk::RBrace | Tk::Str)
    });
    let key = next.is_some_and(|n| n.kind == Tk::Colon && token.touches(n) && text[n.span.end as usize..].starts_with([' ', '\t']));
    Some(match word {
        "true" | "false" | "null" => "constant.language",
        "off" | "hint" | "info" | "warn" | "error" => "constant.other",
        "if" | "then" | "else" | "when" => "keyword.control.conditional",
        "import" => "keyword.control.import",
        "fn" => "storage.type.function",
        "drop" | "override" | "define" | "default" => "storage.modifier",
        "or" | "is" | "not" | "until" | "like" => "keyword.operator.expression",
        "string" | "number" | "int" | "boolean" | "any" | "regex" | "enum" if types_follow => "support.type.primitive",
        _ if word.starts_with('@') => if is_keyword(word) { "keyword.control" } else { "entity.name.function" },
        _ if touching(Tk::LParen) => "entity.name.function",
        _ if next.is_some_and(|n| n.kind == Tk::Arrow) => "variable.parameter",
        _ if is_keyword(word) => "keyword.other",
        _ if key => "variable.other.property",
        _ => return None,
    })
}

/// A string token: the string, its escapes, and its `{...}` holes coloured
/// as the code they hold.
fn string(text: &str, start: usize, end: usize, found: &mut Vec<Highlight>) {
    push(found, start, end, "string.quoted");
    let bytes = text.as_bytes();
    let mut at = start + if text[start..].starts_with("\"\"\"") { 3 } else { 1 };
    while at < end {
        match bytes[at] {
            b'\\' => {
                let close = if text[at..].starts_with("\\u{") { text[at..end].find('}').map_or(end, |n| at + n + 1) } else { (at + 2).min(end) };
                push(found, at, close, "constant.character.escape");
                at = close;
            }
            b'{' | b'}' if bytes.get(at + 1) == Some(&bytes[at]) => {
                push(found, at, at + 2, "constant.character.escape");
                at += 2;
            }
            b'{' => {
                let Some(close) = hole_end(text, at + 1, end) else { return };
                push(found, at, at + 1, "punctuation.definition.block");
                tokens(text, at + 1, close, found);
                push(found, close, close + 1, "punctuation.definition.block");
                at = close + 1;
            }
            _ => at += 1,
        }
    }
}

/// Where the hole starting at `from` closes: its first `}` outside braces
/// and strings of its own.
fn hole_end(text: &str, from: usize, to: usize) -> Option<usize> {
    let mut depth = 0usize;
    for token in lex(FileId(0), &text[from..to], from, &mut Vec::new()) {
        match token.kind {
            Tk::LBrace => depth += 1,
            Tk::RBrace if depth == 0 => return Some(token.span.start as usize),
            Tk::RBrace => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Every name the built config resolved in this file, where it still is.
fn names(text: &str, built: &Built, found: &mut Vec<Highlight>) {
    let symbols = built.symbols;
    let shift = Shift::between(&symbols.sources.get(built.file).text, text);
    let mut put = |span: Span, kind: Kind| {
        if span.file != built.file {
            return;
        }
        let Some((start, end)) = shift.map(span.start as usize, span.end as usize) else { return };
        // Only spans of a single name: some definitions span their whole item.
        if text.get(start..end).is_some_and(|name| !name.is_empty() && !name.contains(char::is_whitespace)) {
            push(found, start, end, scope_of(kind));
        }
    };
    for &(span, id) in &symbols.uses {
        put(span, symbols.symbols[id].kind);
    }
    for symbol in &symbols.symbols {
        for &span in &symbol.defs {
            put(span, symbol.kind);
        }
    }
}

fn scope_of(kind: Kind) -> &'static str {
    match kind {
        Kind::Rule => "entity.name.tag",
        Kind::Layer | Kind::Group | Kind::Schema => "entity.name.type",
        Kind::Attr | Kind::Field | Kind::Fact => "variable.other.property",
        Kind::Macro | Kind::Function => "entity.name.function",
        Kind::Lang => "entity.name.namespace",
        Kind::Option => "variable.parameter",
        Kind::Local => "variable.other",
        Kind::Builtin | Kind::Relative => "variable.language",
        Kind::Keyword => "keyword.other",
        Kind::File => "string.quoted",
    }
}

/// How positions in the text a config was built from move in the editor's
/// text: the two share a start and an end, and spans in the changed middle
/// are gone.
struct Shift {
    prefix: usize,
    old_tail: usize,
    new_tail: usize,
}

impl Shift {
    fn between(old: &str, new: &str) -> Shift {
        let prefix = old.bytes().zip(new.bytes()).take_while(|(a, b)| a == b).count();
        let room = old.len().min(new.len()) - prefix;
        let suffix = old.bytes().rev().zip(new.bytes().rev()).take(room).take_while(|(a, b)| a == b).count();
        Shift { prefix, old_tail: old.len() - suffix, new_tail: new.len() - suffix }
    }

    fn map(&self, start: usize, end: usize) -> Option<(usize, usize)> {
        if end <= self.prefix {
            Some((start, end))
        } else if start >= self.old_tail {
            Some((start - self.old_tail + self.new_tail, end - self.old_tail + self.new_tail))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Shift;

    /// Names the editor's edits left alone keep their colours where they
    /// went; names inside the edit lose them rather than colour wrong text.
    #[test]
    fn spans_follow_edits_around_them_and_vanish_inside_them() {
        let old = "in bad rule no-bad\nin bad rule big\n";
        let new = "in bad rule no-bad\noops\nin bad rule big\n";
        let shift = Shift::between(old, new);
        assert_eq!(shift.map(3, 6), Some((3, 6)), "before the edit");
        let big = old.rfind("big").expect("big");
        let moved = shift.map(big, big + 3).expect("after the edit");
        assert_eq!(&new[moved.0..moved.1], "big");
        let renamed = Shift::between(old, &old.replace("no-bad", "no-good"));
        assert_eq!(renamed.map(12, 18), None, "inside the edit");
        assert_eq!(Shift::between(old, old).map(12, 18), Some((12, 18)));
    }
}
