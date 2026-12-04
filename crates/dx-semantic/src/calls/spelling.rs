//! Spelled values (`carries ... spelled`: template literal types): an
//! expected spelled value takes an actual whose texts it can match, the way
//! TypeScript relates a string literal or template literal type to one.
//! Union holes are checked arm by arm, never multiplied out.

use super::accepts::Run;
use crate::question::{Known, Leaf, NodeValue};
use crate::values::Identity;

/// A stretch of the actual value standing where the expected value has a
/// hole: a fixed text, or texts around some of the actual value's holes.
#[derive(Clone, Debug, PartialEq)]
enum Piece {
    Text(String),
    Spelled { texts: Vec<String>, holes: Vec<NodeValue> },
}

impl Run<'_, '_> {
    /// Whether `actual` fits the spelling of `expected`; `None` when
    /// `expected` isn't spelled.
    pub(super) fn spelled(&mut self, expected: Leaf, actual: &[Leaf]) -> Known<Option<bool>> {
        let Known::Yes(carrier) = self.values.carrier(expected) else { return Known::Unknown };
        let Some(carrier) = carrier else { return Known::Yes(None) };
        let Some(texts) = carrier.spelling else { return Known::Yes(None) };
        let Known::Yes(source) = self.source(actual) else { return Known::Unknown };
        match self.matches(&source, &texts, &carrier.arguments) {
            Known::Yes(answer) => Known::Yes(Some(answer)),
            Known::Unknown => Known::Unknown,
        }
    }

    /// The actual arm as a piece: its literal text, its own spelling, or
    /// itself as the one hole of an empty spelling (TypeScript reads `string`
    /// as `${string}`).
    fn source(&self, actual: &[Leaf]) -> Known<Piece> {
        for &leaf in actual {
            match self.values.identity(leaf) {
                Known::Yes(Some(Identity::Value(dx_ir::value::Value::Str(text)))) => return Known::Yes(Piece::Text(text.to_string())),
                Known::Unknown => return Known::Unknown,
                _ => {}
            }
        }
        for &leaf in actual {
            match self.values.carrier(leaf) {
                Known::Yes(Some(carrier)) => if let Some(texts) = carrier.spelling {
                    return Known::Yes(Piece::Spelled { texts: texts.into_iter().map(String::from).collect(), holes: carrier.arguments });
                },
                Known::Unknown => return Known::Unknown,
                Known::Yes(None) => {}
            }
        }
        Known::Yes(Piece::Spelled { texts: vec![String::new(), String::new()], holes: vec![NodeValue::rows(vec![actual.to_vec()])] })
    }

    fn matches(&mut self, source: &Piece, texts: &[Box<str>], holes: &[NodeValue]) -> Known<bool> {
        let Some(_nest) = self.values.question.budget.nest() else { return Known::Unknown };
        let (source_texts, source_holes): (Vec<&str>, &[NodeValue]) = match source {
            Piece::Text(text) => (vec![text.as_str()], &[]),
            Piece::Spelled { texts, holes } => (texts.iter().map(String::as_str).collect(), holes),
        };
        let target: Vec<&str> = texts.iter().map(|text| &**text).collect();
        let Some(pieces) = infer(&source_texts, source_holes, &target) else { return Known::Yes(false) };
        let mut unknown = false;
        for (piece, hole) in pieces.iter().zip(holes) {
            if !self.values.question.budget.step() { return Known::Unknown }
            match self.fits_hole(piece, hole) {
                Known::Yes(false) => return Known::Yes(false),
                Known::Unknown => unknown = true,
                Known::Yes(true) => {}
            }
        }
        if unknown { Known::Unknown } else { Known::Yes(true) }
    }

    /// TypeScript's isValidTypeForTemplateLiteralPlaceholder, per arm of the
    /// hole. A hole holding a formal being inferred takes anything and
    /// captures nothing.
    fn fits_hole(&mut self, piece: &Piece, hole: &NodeValue) -> Known<bool> {
        let NodeValue::Alternatives(rows) = hole else { return Known::Unknown };
        if rows.iter().flatten().any(|&leaf| self.slot(leaf).is_some()) { return Known::Yes(true) }
        let mut unknown = false;
        for row in rows.iter() {
            match self.fits_arm(piece, row) {
                Known::Yes(true) => return Known::Yes(true),
                Known::Unknown => unknown = true,
                Known::Yes(false) => {}
            }
        }
        // A lone actual hole (`${number}` against `${bigint}`) relates to
        // the whole hole: its arms (`number`'s truthy and falsy halves) may
        // split across the hole's.
        if let Piece::Spelled { texts, holes } = piece {
            if let [inner] = holes.as_slice() {
                if texts.iter().all(String::is_empty) {
                    match self.relate(hole, inner) {
                        Known::Yes(true) => return Known::Yes(true),
                        Known::Unknown => unknown = true,
                        Known::Yes(false) => {}
                    }
                }
            }
        }
        if unknown { Known::Unknown } else { Known::Yes(false) }
    }

    fn fits_arm(&mut self, piece: &Piece, row: &[Leaf]) -> Known<bool> {
        let values = self.values;
        for &leaf in row {
            match values.identity(leaf) {
                Known::Yes(Some(Identity::Value(value))) => {
                    let text = match &value {
                        dx_ir::value::Value::Str(_) | dx_ir::value::Value::Num(_) | dx_ir::value::Value::Bool(_) => value.text().into_owned(),
                        _ => return Known::Unknown,
                    };
                    return Known::Yes(matches!(piece, Piece::Text(piece) if *piece == text));
                }
                Known::Unknown => return Known::Unknown,
                _ => {}
            }
        }
        for &leaf in row {
            match values.carrier(leaf) {
                Known::Yes(Some(carrier)) => if let Some(texts) = carrier.spelling {
                    return self.matches(piece, &texts, &carrier.arguments);
                },
                Known::Unknown => return Known::Unknown,
                Known::Yes(None) => {}
            }
        }
        let arm = NodeValue::rows(vec![row.to_vec()]);
        let mut unknown = false;
        for (bit, pattern) in &values.tables.spells {
            match values.always(&arm, *bit) {
                Known::Yes(true) => match (pattern, piece) {
                    (None, _) => return Known::Yes(true),
                    (Some(pattern), Piece::Text(text)) => return Known::Yes(pattern.is_match(text.as_str())),
                    (Some(_), Piece::Spelled { .. }) => break,
                },
                Known::Unknown => unknown = true,
                Known::Yes(false) => {}
            }
        }
        if unknown { Known::Unknown } else { Known::Yes(false) }
    }
}

/// TypeScript's inferFromLiteralPartsToTemplateLiteral: the stretch of the
/// source standing in each hole between the `target` texts, found left to
/// right with each delimiter's first occurrence; `None` when the source
/// can't be spelled that way. One pass, no backtracking (as TypeScript).
fn infer(source_texts: &[&str], source_holes: &[NodeValue], target: &[&str]) -> Option<Vec<Piece>> {
    let last_source = source_texts.len().checked_sub(1)?;
    let last_target = target.len().checked_sub(1)?;
    // No holes: the one text itself (TypeScript makes it a string literal).
    if last_target == 0 { return (source_texts == target).then(Vec::new) }
    let (source_start, source_end) = (source_texts[0], source_texts[last_source]);
    let (target_start, target_end) = (target[0], target[last_target]);
    if last_source == 0 && source_start.len() < target_start.len() + target_end.len()
        || !source_start.starts_with(target_start) || !source_end.ends_with(target_end) {
        return None;
    }
    let remaining_end = &source_end[..source_end.len() - target_end.len()];
    let text = |index: usize| if index < last_source { source_texts[index] } else { remaining_end };
    let mut pieces = Vec::with_capacity(last_target);
    let (mut seg, mut pos) = (0, target_start.len());
    let add = |pieces: &mut Vec<Piece>, seg: &mut usize, pos: &mut usize, s: usize, p: usize| {
        pieces.push(if s == *seg {
            Piece::Text(text(s)[*pos..p].to_owned())
        } else {
            let mut texts = vec![source_texts[*seg][*pos..].to_owned()];
            texts.extend(source_texts[*seg + 1..s].iter().map(|text| (*text).to_owned()));
            texts.push(text(s)[..p].to_owned());
            Piece::Spelled { texts, holes: source_holes[*seg..s].to_vec() }
        });
        *seg = s;
        *pos = p;
    };
    for &delim in &target[1..last_target] {
        if !delim.is_empty() {
            let (mut s, mut p) = (seg, pos);
            loop {
                if let Some(at) = text(s).get(p..).and_then(|rest| rest.find(delim)) {
                    p += at;
                    break;
                }
                s += 1;
                if s == source_texts.len() { return None }
                p = 0;
            }
            add(&mut pieces, &mut seg, &mut pos, s, p);
            pos += delim.len();
        } else if let Some(next) = text(seg)[pos..].chars().next() {
            let (s, p) = (seg, pos + next.len_utf8());
            add(&mut pieces, &mut seg, &mut pos, s, p);
        } else if seg < last_source {
            let s = seg + 1;
            add(&mut pieces, &mut seg, &mut pos, s, 0);
        } else {
            return None;
        }
    }
    add(&mut pieces, &mut seg, &mut pos, last_source, text(last_source).len());
    Some(pieces)
}

#[cfg(test)]
mod tests {
    use super::{infer, Piece};
    use crate::question::NodeValue;

    fn text(text: &str) -> Piece { Piece::Text(text.to_owned()) }

    #[test]
    fn literal_texts_split_at_each_delimiter_first_match() {
        assert_eq!(infer(&["a-b-c"], &[], &["", "-", ""]), Some(vec![text("a"), text("b-c")]));
        assert_eq!(infer(&["ab"], &[], &["", "-", ""]), None);
        assert_eq!(infer(&["1.5"], &[], &["", ""]), Some(vec![text("1.5")]));
        assert_eq!(infer(&["x1"], &[], &["x", ""]), Some(vec![text("1")]));
        assert_eq!(infer(&["x"], &[], &["x", "x"]), None);
        assert_eq!(infer(&["abc"], &[], &["abc"]), Some(Vec::new()));
        assert_eq!(infer(&["abd"], &[], &["abc"]), None);
    }

    #[test]
    fn adjacent_holes_take_one_character_then_the_rest() {
        assert_eq!(infer(&["abc"], &[], &["", "", ""]), Some(vec![text("a"), text("bc")]));
        assert_eq!(infer(&[""], &[], &["", "", ""]), None);
    }

    #[test]
    fn source_holes_stay_holes_in_their_pieces() {
        let holes = [NodeValue::Unknown, NodeValue::Unknown];
        // `${number}-${number}` into `${string}-${string}`: each side one hole.
        let pieces = infer(&["", "-", ""], &holes, &["", "-", ""]).expect("spells");
        assert_eq!(pieces, vec![
            Piece::Spelled { texts: vec![String::new(), String::new()], holes: vec![NodeValue::Unknown] },
            Piece::Spelled { texts: vec![String::new(), String::new()], holes: vec![NodeValue::Unknown] },
        ]);
        // ... into `${number}`: one piece holding both holes and the dash.
        let pieces = infer(&["", "-", ""], &holes, &["", ""]).expect("spells");
        assert_eq!(pieces, vec![Piece::Spelled { texts: vec![String::new(), "-".to_owned(), String::new()], holes: holes.to_vec() }]);
        // A delimiter the source never spells.
        assert_eq!(infer(&["", ""], &holes[..1], &["", "-", ""]), None);
    }
}
