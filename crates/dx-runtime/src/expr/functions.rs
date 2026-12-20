//! Built-in functions available in formatter expressions. Adding one is a
//! single table entry; `dxlint functions` lists them from here.

use super::case;
use super::value::Value;
use std::borrow::Cow;

pub use dx_ir::functions::Function;

pub fn lookup(name: &str) -> Option<&'static Function> {
    FUNCTIONS.iter().find(|f| f.name == name)
}

pub fn names() -> impl Iterator<Item = &'static str> {
    FUNCTIONS.iter().map(|f| f.name)
}

fn text<'a>(v: &'a Value<'_>) -> Cow<'a, str> {
    v.text()
}

/// How well `pattern` matches `text` as a subsequence, case aside: each
/// matched letter counts, more where it follows the last or starts a word
/// (after a non-letter, or lower to upper case), most for a prefix or the
/// whole text. None when it isn't one; Some(0) for an empty pattern.
pub fn fuzzy_score(pattern: &str, text: &str) -> Option<u32> {
    let wanted: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    if wanted.is_empty() { return Some(0) }
    let chars: Vec<char> = text.chars().collect();
    let (mut at, mut score, mut last) = (0, 0u32, None);
    for (i, &c) in chars.iter().enumerate() {
        if at == wanted.len() { break }
        if !c.to_lowercase().eq(std::iter::once(wanted[at])) { continue }
        score += 1;
        if i > 0 && last == Some(i - 1) { score += 3 }
        if i == 0 || !chars[i - 1].is_alphanumeric() || chars[i - 1].is_lowercase() && c.is_uppercase() { score += 4 }
        last = Some(i);
        at += 1;
    }
    if at < wanted.len() { return None }
    // Abbreviations keep the last letter (`wt`, `qty`).
    if wanted.len() > 1 && last == Some(chars.len() - 1) { score += 2 }
    let lower = text.to_lowercase();
    let pattern: String = wanted.iter().collect();
    Some(score + if lower == pattern { 20 } else if lower.starts_with(&pattern) { 10 } else { 0 })
}

fn count(v: &Value) -> Result<usize, String> {
    let n = v.num()?;
    if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
        return Err(format!("expected a whole non-negative number, got {n}"));
    }
    Ok(n as usize)
}

macro_rules! text_fn {
    ($name:literal, $doc:literal, $f:expr) => {
        Function { name: $name, signature: concat!($name, "(text)"), doc: $doc, min: 1, max: 1, call: |a| {
                let f: fn(&str) -> String = $f;
                Ok(Value::from(f(&a[0].text())))
            },
        }
    };
}

fn trim_with(s: &str, chars: Option<&Value>, start: bool, end: bool) -> String {
    let set: Option<Vec<char>> = chars.map(|c| text(c).chars().collect());
    let pred = |c: char| match &set {
        Some(set) => set.contains(&c),
        None => c.is_whitespace(),
    };
    let s = if start { s.trim_start_matches(pred) } else { s };
    let s = if end { s.trim_end_matches(pred) } else { s };
    s.to_string()
}

fn pad<'s>(a: &[Value<'s>], at_start: bool) -> Result<Value<'s>, String> {
    let s = text(&a[0]);
    let width = count(&a[1])?;
    let fill = a.get(2).map(text).unwrap_or_else(|| " ".into());
    let fill = fill.chars().next().ok_or("pad fill cannot be empty")?;
    let missing = width.saturating_sub(s.chars().count());
    let padding: String = std::iter::repeat_n(fill, missing).collect();
    Ok(Value::from(if at_start { padding + &s } else { s.into_owned() + &padding }))
}

fn slice<'s>(a: &[Value<'s>]) -> Result<Value<'s>, String> {
    let resolve = |i: f64, len: usize| -> usize {
        if i < 0.0 {
            len.saturating_sub((-i) as usize)
        } else {
            (i as usize).min(len)
        }
    };
    match &a[0] {
        Value::List(items) => {
            let len = items.len();
            let from = resolve(a[1].num()?, len);
            let to = a.get(2).map(|v| v.num()).transpose()?.map_or(len, |t| resolve(t, len));
            Ok(Value::List(items.get(from..to.max(from)).unwrap_or_default().into()))
        }
        other => {
            let chars: Vec<char> = text(other).chars().collect();
            let len = chars.len();
            let from = resolve(a[1].num()?, len);
            let to = a.get(2).map(|v| v.num()).transpose()?.map_or(len, |t| resolve(t, len));
            Ok(Value::from(chars[from..to.max(from)].iter().collect::<String>()))
        }
    }
}

/// `byte_slice(text, from, to?)`: by byte offsets (what `offset` and native
/// spans count), not characters; negative counts from the end.
fn byte_slice<'s>(a: &[Value<'s>]) -> Result<Value<'s>, String> {
    let s = a[0].text_unread();
    let len = s.len();
    let resolve = |i: f64| if i < 0.0 { len.saturating_sub((-i) as usize) } else { (i as usize).min(len) };
    let from = resolve(a[1].num()?);
    let to = a.get(2).map(|v| v.num()).transpose()?.map_or(len, resolve).max(from);
    match s.get(from..to) {
        Some(part) => Ok(a[0].text_part(part)),
        None => Err(format!("byte_slice: {from}..{to} is not on character boundaries")),
    }
}

/// `splice(text, origin, edits)`: `text` (starting at byte `origin` of its
/// file) with each `{start, end, text}` edit applied; edits may nest in
/// lists, must lie inside `text` and must not overlap.
fn splice<'s>(a: &[Value<'s>]) -> Result<Value<'s>, String> {
    fn collect<'s>(value: &Value<'s>, into: &mut Vec<Value<'s>>) {
        match value {
            Value::List(items) => items.iter().for_each(|item| collect(item, into)),
            Value::Null => {}
            edit => into.push(edit.clone()),
        }
    }
    let text = a[0].text_unread();
    let origin = a[1].num()?;
    let mut edits = Vec::new();
    collect(&a[2], &mut edits);
    let mut spans = Vec::with_capacity(edits.len());
    for edit in &edits {
        let offset = |key: &str| -> Result<usize, String> {
            let at = edit.key(key).num()? - origin;
            if at < 0.0 || at.fract() != 0.0 || at as usize > text.len() || !text.is_char_boundary(at as usize) {
                return Err(format!("splice: edit {key} {} is not a character boundary inside the text", at + origin));
            }
            Ok(at as usize)
        };
        let (start, end) = (offset("start")?, offset("end")?);
        if end < start {
            return Err(format!("splice: edit ends ({}) before it starts ({})", end as f64 + origin, start as f64 + origin));
        }
        spans.push((start, end, edit.key("text").text().into_owned()));
    }
    spans.sort_by_key(|&(start, end, _)| (start, end));
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (start, end, replacement) in &spans {
        if *start < at {
            return Err(format!("splice: edits overlap at {}", *start as f64 + origin));
        }
        out.push_str(&text[at..*start]);
        out.push_str(replacement);
        at = *end;
    }
    out.push_str(&text[at..]);
    Ok(Value::from(out))
}

fn byte_char<'s>(a: &[Value<'s>]) -> Result<Value<'s>, String> {
    let text = a[0].text_unread();
    let offset = a[1].num()?;
    if !offset.is_finite() || offset < 0.0 || offset.fract() != 0.0 || offset > text.len() as f64 {
        return Err("byte_char: offset must be an integer within text".into());
    }
    let at = offset as usize;
    if !text.is_char_boundary(at) {
        return Err("byte_char: offset is not on a character boundary".into());
    }
    let part = if a.get(2).is_some_and(Value::truthy) {
        let width = text[..at].chars().next_back().map_or(0, char::len_utf8);
        &text[at - width..at]
    } else {
        let width = text[at..].chars().next().map_or(0, char::len_utf8);
        &text[at..at + width]
    };
    Ok(a[0].text_part(part))
}

/// Extended grapheme clusters, approximately: what joins onto the character
/// before it (joiners and what they join, marks, variation selectors,
/// emoji modifiers and tags, the second half of a flag) starts none.
fn grapheme_count(text: &str) -> usize {
    let mut count = 0;
    let mut joined = false;
    let mut flag_half = false;
    for c in text.chars() {
        let v = c as u32;
        let regional = (0x1F1E6..=0x1F1FF).contains(&v);
        let extends = c == '\u{200D}'
            || joined
            || super::text::is_mark(c)
            || (0xFE00..=0xFE0F).contains(&v)
            || (0x1F3FB..=0x1F3FF).contains(&v)
            || (0xE0020..=0xE007F).contains(&v)
            || regional && flag_half;
        joined = c == '\u{200D}';
        flag_half = regional && !flag_half;
        if !extends {
            count += 1;
        }
    }
    count
}

fn fold_num<'s>(a: &[Value<'s>], pick: fn(f64, f64) -> f64) -> Result<Value<'s>, String> {
    let items: Vec<Value<'s>> = if a.len() == 1 { a[0].items() } else { a.to_vec() };
    let mut it = items.iter();
    let first = it.next().ok_or("needs at least one value")?.num()?;
    it.try_fold(first, |acc, v| Ok(pick(acc, v.num()?))).map(Value::Num)
}

pub static FUNCTIONS: &[Function] = &[
    Function {
        name: "re_valid",
        signature: "re_valid(pattern)",
        doc: "can the engine compile this regex pattern (lookaround groups included, as `re_test` takes them)?",
        min: 1,
        max: 1,
        call: |a| Ok(Value::Bool(super::re::valid(&text(&a[0])))),
    },
    Function {
        name: "re_test",
        signature: "re_test(text, pattern)",
        doc: "does the regex match anywhere in the text? Takes flat lookaround groups too (`(?=`, `(?!`, `(?<=`, `(?<!`; a leading `(?i)` holds inside them), with bounded work",
        min: 2,
        max: 2,
        call: super::re::test,
    },
    Function {
        name: "re_find",
        signature: "re_find(text, pattern)",
        doc: "the first regex match (null when none)",
        min: 2,
        max: 2,
        call: super::re::find,
    },
    Function {
        name: "re_count",
        signature: "re_count(text, pattern)",
        doc: "how many times the regex matches",
        min: 2,
        max: 2,
        call: super::re::count,
    },
    Function {
        name: "re_escape",
        signature: "re_escape(text)",
        doc: "text with regex metacharacters escaped, for building patterns",
        min: 1,
        max: 1,
        call: |a| Ok(Value::from(regex_syntax::escape(&a[0].text()))),
    },
    Function {
        name: "re_replace",
        signature: "re_replace(text, pattern, replacement)",
        doc: "replace every regex match; `$1` / `${name}` insert groups",
        min: 3,
        max: 3,
        call: super::re::replace,
    },
    Function {
        name: "len",
        signature: "len(value)",
        doc: "characters in a text, items in a list, or keys in a record",
        min: 1,
        max: 1,
        call: |a| {
            Ok(Value::from(match &a[0] {
                Value::List(l) => l.len(),
                Value::Record(r) => r.len(),
                v => v.text().chars().count(),
            }))
        },
    },
    Function {
        name: "compare_text",
        signature: "compare_text(a, b, natural?, insensitive?)",
        doc: "-1, 0 or 1: text order by UTF-16 unit, as sorting rules compare names (`natural`: `a2` before `a10`; `insensitive`: ignoring case)",
        min: 2,
        max: 4,
        call: |a| {
            let flag = |i: usize| a.get(i).is_some_and(Value::truthy);
            let order = super::text::compare_names(&a[0].text(), &a[1].text(), flag(3), flag(2));
            Ok(Value::Num(order as i8 as f64))
        },
    },
    Function {
        name: "re_matches",
        signature: "re_matches(text, pattern)",
        doc: "every regex match as `{text, offset, end_offset, groups}`: byte offsets, `groups` each numbered group's text (null when unused)",
        min: 2,
        max: 2,
        call: super::re::matches,
    },
    Function {
        name: "map_file",
        signature: "map_file(path, text)",
        doc: "in a `protocol` method: `text` of `path` as its config's transforms map it, `{ text, pieces: [{ output, source, kind }], problems: [{ message, offset, end_offset }] }`; spans are `{ offset, end_offset }` byte ranges, `kind` is `kept`, `copy`, `mirror` or `renamed`",
        min: 2,
        max: 2,
        call: |a| super::protocol::with("map_file", |host| host.map_file(&a[0].text(), &a[1].text())),
    },
    Function {
        name: "config_identity",
        signature: "config_identity(path)",
        doc: "in a `protocol` method: text that changes whenever what `path`'s mappings depend on besides file text does (its config, the dxlint build)",
        min: 1,
        max: 1,
        call: |a| super::protocol::with("config_identity", |host| host.config_identity(&a[0].text())),
    },
    Function {
        name: "config_files",
        signature: "config_files(path)",
        doc: "in a `protocol` method: the config files whose edits change `path`'s mappings",
        min: 1,
        max: 1,
        call: |a| super::protocol::with("config_files", |host| host.config_files(&a[0].text())),
    },
    Function {
        name: "forward",
        signature: "forward(params)",
        doc: "in a `server`'s `protocol` method: the request it answers, with `params`, answered by the server (null on its error)",
        min: 1,
        max: 1,
        call: |a| super::protocol::with("forward", |host| host.forward(a[0].clone().into_owned())),
    },
    Function {
        name: "ask",
        signature: "ask(method, params)",
        doc: "in a `server`'s `protocol` method: another request to the server, its answer (null on its error)",
        min: 2,
        max: 2,
        call: |a| super::protocol::with("ask", |host| host.ask(&a[0].text(), a[1].clone().into_owned())),
    },
    Function {
        name: "command_text",
        signature: "command_text(name, args, reads?)",
        doc: "in a `server`'s `document ... as` expression: what the root config's command `name` prints for `args` (a list of texts), run to the end; null when it fails (the server's output says why). `reads`: more files (paths) a command declaring `reads` runs again for when they change",
        min: 2,
        max: 3,
        call: |a| {
            let texts = |list: &Value<'_>| list.item_slice().iter().map(|item| item.text().into_owned()).collect::<Vec<_>>();
            let reads = a.get(2).map(|reads| texts(reads)).unwrap_or_default();
            super::protocol::with("command_text", |host| host.command_text(&a[0].text(), texts(&a[1]), reads))
        },
    },
    Function {
        name: "list_files",
        signature: "list_files(dir, extension)",
        doc: "in a `server`'s `document(s) ... as` expression: every file under `dir` whose name ends with `.extension`, sorted",
        min: 2,
        max: 2,
        call: |a| super::protocol::with("list_files", |host| host.list_files(&a[0].text(), &a[1].text())),
    },
    Function {
        name: "read_text",
        signature: "read_text(path)",
        doc: "in a `server`'s `document(s) ... as` expression: the text of the file `path` (the editor's, unsaved, when it has it open), or null when there is none",
        min: 1,
        max: 1,
        call: |a| super::protocol::with("read_text", |host| host.read_text(&a[0].text())),
    },
    Function {
        name: "ask_server",
        signature: "ask_server(name, method, params)",
        doc: "in `dxlint host` (a `server`'s documents or protocol): `method` with `params` asked of the config's server `name`, one without `files`, which starts the first time it is asked; its JSON-RPC result",
        min: 3,
        max: 3,
        call: |a| super::protocol::with("ask_server", |host| host.ask_server(&a[0].text(), &a[1].text(), a[2].clone().into_owned())),
    },
    Function {
        name: "document_source",
        signature: "document_source(uri, position)",
        doc: "in a `server`'s `protocol` method: where a position (`{ line, character }`) in a document `documents as` assembled came from, as `{ uri, position }`, or null",
        min: 2,
        max: 2,
        call: |a| super::protocol::with("document_source", |host| host.document_source(&a[0].text(), a[1].clone().into_owned())),
    },
    Function {
        name: "json_parse",
        signature: "json_parse(text)",
        doc: "the value JSON `text` spells (objects as records, arrays as lists); an error when it isn't JSON",
        min: 1,
        max: 1,
        call: |a| serde_json::from_str::<serde_json::Value>(&a[0].text()).map(|json| super::json::from_json(&json)).map_err(|e| format!("not JSON: {e}")),
    },
    Function {
        name: "indexed",
        signature: "indexed(name, key)",
        doc: "what the `index` rule `name` filed under `key` in every project file, as `[{ file, offset, end, label }]` (not in `index` rules themselves)",
        min: 2,
        max: 2,
        call: |a| super::protocol::with("indexed", |host| host.indexed(&a[0].text(), &a[1].text())),
    },
    Function {
        name: "json_text",
        signature: "json_text(value)",
        doc: "`value` as JSON text (records as objects, lists as arrays): what `json_parse` reads back",
        min: 1,
        max: 1,
        call: |a| Ok(Value::from(super::json::to_json(&a[0]).to_string())),
    },
    Function {
        name: "hover_at",
        signature: "hover_at(uri, position)",
        doc: "in a `server`'s `protocol` method: the markdown the config's `hover`s show for file `uri` at `position` (`{ line, character }`), or null",
        min: 2,
        max: 2,
        call: |a| super::protocol::with("hover_at", |host| host.hover_at(&a[0].text(), a[1].clone().into_owned())),
    },
    Function {
        name: "mapped_text",
        signature: "mapped_text(kind, offset, end_offset, text)",
        doc: "what a transform's `rewrite` template turns `{value}` into: `text` marked as a `copy`, `mirror` or `renamed` piece of `value`'s span (written for you; `mirror(node)` and `renamed(node, text)` choose the kind)",
        min: 4,
        max: 4,
        call: |a| Ok(match (&a[1], &a[2]) {
            (Value::Num(start), Value::Num(end)) => {
                let kind = match &*a[0].text() {
                    "mirror" => crate::expr::mapped::PieceKind::Mirror,
                    "renamed" => crate::expr::mapped::PieceKind::Renamed,
                    _ => crate::expr::mapped::PieceKind::Copy,
                };
                Value::from(crate::expr::mapped::copy_mark::mark(kind, *start as usize, *end as usize, &a[3].text()))
            }
            _ => Value::from(a[3].text().into_owned()),
        }),
    },
    Function {
        name: "unmarked",
        signature: "unmarked(text)",
        doc: "text as it prints, without what its `copy`, `mirror` and `renamed` pieces map back to: made-up text (to give a `renamed` piece text that was built from copies)",
        min: 1,
        max: 1,
        call: |a| Ok(Value::from(crate::expr::mapped::copy_mark::strip(&a[0].text()))),
    },
    Function {
        name: "code_of",
        signature: "code_of(text)",
        doc: "the Unicode code point of the text's first character; null for empty text",
        min: 1,
        max: 1,
        call: |a| Ok(a[0].text().chars().next().map_or(Value::Null, |c| Value::from(c as u32 as usize))),
    },
    Function {
        name: "text_from_units",
        signature: "text_from_units(points)",
        doc: "Text from `{value, offset, end_offset}` code points (UTF-16 surrogates pair up; a lone one becomes U+FFFD) as `{text, units, spans}`: each UTF-16 unit and each Unicode scalar with the span it was written at; null past U+10FFFF",
        min: 1,
        max: 1,
        call: |a| {
            let Value::List(points) = &a[0] else { return Ok(Value::Null) };
            let mut written = Vec::with_capacity(points.len());
            for point in points.iter() {
                let (value, start, end) = (point.key("value").num()?, point.key("offset").num()?, point.key("end_offset").num()?);
                if value < 0.0 || value.fract() != 0.0 { return Ok(Value::Null) }
                written.push((value as u32, start as usize..end as usize));
            }
            let Some((units, text, spans)) = super::text::from_code_points(written) else { return Ok(Value::Null) };
            let span = |source: std::ops::Range<usize>| Value::record(vec![
                ("offset".into(), Value::Num(source.start as f64)),
                ("end_offset".into(), Value::Num(source.end as f64)),
            ]);
            Ok(Value::record(vec![
                ("text".into(), Value::from(text)),
                ("spans".into(), Value::list(spans.into_iter().map(span).collect())),
                ("units".into(), Value::list(units.into_iter().map(|unit| Value::record(vec![
                    ("value".into(), Value::Num(f64::from(unit.value))),
                    ("offset".into(), Value::Num(unit.source.start as f64)),
                    ("end_offset".into(), Value::Num(unit.source.end as f64)),
                ])).collect())),
            ]))
        },
    },
    Function {
        name: "utf16_at",
        signature: "utf16_at(text, index)",
        doc: "the UTF-16 unit at `index` as text (a lone surrogate becomes U+FFFD); null when out of range or `index` is not a whole number",
        min: 2,
        max: 2,
        call: |a| {
            let Value::Num(index) = a[1] else { return Ok(Value::Null) };
            if index < 0.0 || index.fract() != 0.0 { return Ok(Value::Null) }
            Ok(a[0].text().encode_utf16().nth(index as usize).map_or(Value::Null, |unit| Value::from(String::from_utf16_lossy(&[unit]))))
        },
    },
    Function {
        name: "parse_number",
        signature: "parse_number(text, radix?)",
        doc: "a number written in `radix` (default 10): decimal notation (sign, digits, fraction, exponent) or whole digits 2..36 exactly, rounded to the nearest double; null otherwise",
        min: 1,
        max: 2,
        call: |a| {
            let radix = match a.get(1) { Some(radix) => radix.num()?, None => 10.0 };
            if radix.fract() != 0.0 || !(2.0..=36.0).contains(&radix) { return Ok(Value::Null) }
            Ok(super::numeric::parse_number(&a[0].text(), radix as u32).map_or(Value::Null, Value::Num))
        },
    },
    Function {
        name: "big_integer",
        signature: "big_integer(digits, radix?)",
        doc: "whole `digits` in `radix` (default 10, 2..36) as exact decimal text; null for other characters",
        min: 1,
        max: 2,
        call: |a| {
            let radix = match a.get(1) { Some(radix) => radix.num()?, None => 10.0 };
            if radix.fract() != 0.0 || !(2.0..=36.0).contains(&radix) { return Ok(Value::Null) }
            Ok(super::numeric::big_integer(&a[0].text(), radix as u32).map_or(Value::Null, Value::from))
        },
    },
    Function {
        name: "compare_integers",
        signature: "compare_integers(a, b)",
        doc: "-1, 0 or 1 ordering two whole numbers written in decimal (an optional `-`), exactly; null for other text",
        min: 2,
        max: 2,
        call: |a| Ok(super::numeric::compare_integers(&a[0].text(), &a[1].text()).map_or(Value::Null, |o| Value::Num(o as i8 as f64))),
    },
    Function {
        name: "number_digits",
        signature: "number_digits(value, precision?)",
        doc: "a positive finite number's significant decimal digits and the exponent of the first, `{digits, exponent}` (`value` = d.ddd × 10^exponent): the shortest that reads back as `value`, or `precision` digits (1..100) rounding exact ties up; null otherwise",
        min: 1,
        max: 2,
        call: |a| {
            let Value::Num(value) = a[0] else { return Ok(Value::Null) };
            let precision = match a.get(1) {
                Some(Value::Num(digits)) if digits.fract() == 0.0 && *digits >= 1.0 => Some(*digits as usize),
                Some(_) => return Ok(Value::Null),
                None => None,
            };
            Ok(match super::numeric::digits(value, precision) {
                Some((digits, exponent)) => Value::record(vec![("digits".into(), Value::from(digits)), ("exponent".into(), Value::Num(f64::from(exponent)))]),
                None => Value::Null,
            })
        },
    },
    Function {
        name: "int32",
        signature: "int32(value)",
        doc: "a number truncated and wrapped into a signed 32-bit integer (0 for NaN and infinities)",
        min: 1,
        max: 1,
        call: |a| Ok(Value::Num(f64::from(super::numeric::int32(a[0].num()?)))),
    },
    Function {
        name: "uint32",
        signature: "uint32(value)",
        doc: "a number truncated and wrapped into an unsigned 32-bit integer (0 for NaN and infinities)",
        min: 1,
        max: 1,
        call: |a| Ok(Value::Num(f64::from(super::numeric::int32(a[0].num()?) as u32))),
    },
    Function {
        name: "bits",
        signature: "bits(operator, a, b?)",
        doc: "32-bit integer bit operations on `int32` values: `and`, `or`, `xor`, `not` (one operand), `shift_left`, `shift_right` (sign-filling) and `shift_right_unsigned` (on the unsigned value) by 0..31; null otherwise",
        min: 2,
        max: 3,
        call: |a| {
            let x = super::numeric::int32(a[1].num()?);
            let y = match a.get(2) { Some(value) => Some(super::numeric::int32(value.num()?)), None => None };
            let shift = y.filter(|y| (0..32).contains(y)).map(|y| y as u32);
            let result = match (&*a[0].text(), y) {
                ("not", None) => Some(f64::from(!x)),
                ("and", Some(y)) => Some(f64::from(x & y)),
                ("or", Some(y)) => Some(f64::from(x | y)),
                ("xor", Some(y)) => Some(f64::from(x ^ y)),
                ("shift_left", Some(_)) => shift.map(|s| f64::from(x.wrapping_shl(s))),
                ("shift_right", Some(_)) => shift.map(|s| f64::from(x >> s)),
                ("shift_right_unsigned", Some(_)) => shift.map(|s| f64::from((x as u32) >> s)),
                _ => None,
            };
            Ok(result.map_or(Value::Null, Value::Num))
        },
    },
    Function {
        name: "float_divide",
        signature: "float_divide(a, b)",
        doc: "IEEE 754 division: `b` 0 gives an infinity or NaN (`divide` gives null)",
        min: 2,
        max: 2,
        call: |a| Ok(Value::Num(a[0].num()? / a[1].num()?)),
    },
    Function {
        name: "pow",
        signature: "pow(base, exponent)",
        doc: "IEEE 754 power (`pow(1, infinity)` is 1, `pow(NaN, 0)` is 1)",
        min: 2,
        max: 2,
        call: |a| Ok(Value::Num(a[0].num()?.powf(a[1].num()?))),
    },
    Function {
        name: "json_string",
        signature: "json_string(text)",
        doc: "Text as a JSON string literal, quotes included (JavaScript `JSON.stringify` of a string)",
        min: 1,
        max: 1,
        call: |a| Ok(Value::from(serde_json::to_string(&*a[0].text()).unwrap_or_default())),
    },
    Function {
        name: "text_units",
        signature: "text_units(text, offset)",
        doc: "Text as `{ spans, units }`: each Unicode scalar's and each UTF-16 unit's byte span from `offset`; units also carry their `value`",
        min: 2,
        max: 2,
        call: |a| {
            let text = a[0].text();
            let base = a[1].num()?;
            let (mut spans, mut units) = (Vec::with_capacity(text.len()), Vec::with_capacity(text.len()));
            for (at, character) in text.char_indices() {
                let (start, end) = (base + at as f64, base + (at + character.len_utf8()) as f64);
                spans.push(Value::record(vec![("offset".into(), Value::Num(start)), ("end_offset".into(), Value::Num(end))]));
                for unit in character.encode_utf16(&mut [0; 2]) {
                    units.push(Value::record(vec![
                        ("value".into(), Value::Num(f64::from(*unit))),
                        ("offset".into(), Value::Num(start)),
                        ("end_offset".into(), Value::Num(end)),
                    ]));
                }
            }
            Ok(Value::record(vec![("spans".into(), Value::list(spans)), ("units".into(), Value::list(units))]))
        },
    },
    Function {
        name: "integer_radix",
        signature: "integer_radix(value, radix)",
        doc: "A whole finite number written in `radix` 2..36 (lowercase digits, exact for every double); null for fractions, infinities and other radixes",
        min: 2,
        max: 2,
        call: |a| Ok(match (&a[0], &a[1]) {
            (Value::Num(value), Value::Num(radix)) if radix.fract() == 0.0 && *radix >= 0.0 && *radix <= 36.0 =>
                super::numeric::integer_radix(*value, *radix as u32).map_or(Value::Null, Value::from),
            _ => Value::Null,
        }),
    },
    Function {
        name: "byte_len",
        signature: "byte_len(text)",
        doc: "bytes in a text's UTF-8: how far it moves an `offset`",
        min: 1,
        max: 1,
        call: |a| Ok(Value::from(a[0].text().len())),
    },
    Function {
        name: "fnv_hash",
        signature: "fnv_hash(text)",
        doc: "FNV-1a 64-bit hash of a text's UTF-8, as 16 lowercase hex digits: the same on every platform and version, so it can be written into files",
        min: 1,
        max: 1,
        call: |a| Ok(Value::from(format!("{:016x}", fnv_1a(a[0].text().as_bytes())))),
    },
    Function {
        name: "utf16_len",
        signature: "utf16_len(text)",
        doc: "UTF-16 units in a text: its length as JavaScript counts it (`😀` is 2)",
        min: 1,
        max: 1,
        call: |a| Ok(Value::from(a[0].text().encode_utf16().count())),
    },
    Function {
        name: "keys",
        signature: "keys(record)",
        doc: "a record's keys, in order",
        min: 1,
        max: 1,
        call: |a| match &a[0] {
            Value::Record(r) => Ok(Value::List(r.iter().map(|(k, _)| Value::from(k.to_string())).collect())),
            Value::Null => Ok(Value::list(Vec::new())),
            v => Err(format!("expected a record, got a {}", v.type_name())),
        },
    },
    Function {
        name: "get",
        signature: "get(record_or_list, key)",
        doc: "a record's value for a computed key, or a list's item at a 0-based index (null when missing)",
        min: 2,
        max: 2,
        call: |a| Ok(match (&a[0], &a[1]) {
            (Value::List(items), Value::Num(at)) if *at >= 0.0 && at.fract() == 0.0 => items.get(*at as usize).cloned().unwrap_or(Value::Null),
            (record, key) => record.key(&key.text()),
        }),
    },
    Function {
        name: "values",
        signature: "values(record)",
        doc: "a record's values, in key order",
        min: 1,
        max: 1,
        call: |a| match &a[0] {
            Value::Record(r) => Ok(Value::List(r.iter().map(|(_, v)| v.clone()).collect())),
            Value::Null => Ok(Value::list(Vec::new())),
            v => Err(format!("expected a record, got a {}", v.type_name())),
        },
    },
    Function {
        name: "placeholder",
        signature: "placeholder(name)",
        doc: "in fix text: a name for the user to choose. Editors start renaming it after the fix; `dxlint suggest --name` fills it in",
        min: 1,
        max: 1,
        call: |a| Ok(Value::from(crate::expr::placeholder::mark(&a[0].text()))),
    },
    text_fn!("lower", "lowercase text", |s| s.to_lowercase()),
    text_fn!("upper", "uppercase text", |s| s.to_uppercase()),
    text_fn!("snake_case", "`fooBar` -> `foo_bar`", case::snake),
    text_fn!("camel_case", "`foo_bar` -> `fooBar`", case::camel),
    text_fn!("pascal_case", "`foo_bar` -> `FooBar`", case::pascal),
    text_fn!("kebab_case", "`fooBar` -> `foo-bar`", case::kebab),
    text_fn!("screaming_case", "`fooBar` -> `FOO_BAR`", case::screaming),
    text_fn!("title_case", "`foo_bar` -> `Foo Bar`", case::title),
    Function {
        name: "trim",
        signature: "trim(text, chars?)",
        doc: "remove whitespace (or the given chars) from both ends",
        min: 1,
        max: 2,
        call: |a| Ok(Value::from(trim_with(&text(&a[0]), a.get(1), true, true))),
    },
    Function {
        name: "trim_start",
        signature: "trim_start(text, chars?)",
        doc: "remove whitespace (or the given chars) from the start",
        min: 1,
        max: 2,
        call: |a| Ok(Value::from(trim_with(&text(&a[0]), a.get(1), true, false))),
    },
    Function {
        name: "trim_end",
        signature: "trim_end(text, chars?)",
        doc: "remove whitespace (or the given chars) from the end",
        min: 1,
        max: 2,
        call: |a| Ok(Value::from(trim_with(&text(&a[0]), a.get(1), false, true))),
    },
    Function {
        name: "replace",
        signature: "replace(text, from, to)",
        doc: "replace every occurrence of `from` with `to`",
        min: 3,
        max: 3,
        call: |a| {
            let from = text(&a[1]);
            if from.is_empty() {
                return Err("replace: `from` cannot be empty".into());
            }
            Ok(Value::from(text(&a[0]).replace(from.as_ref(), &text(&a[2]))))
        },
    },
    Function {
        name: "repeat",
        signature: "repeat(text, n)",
        doc: "the text repeated n times",
        min: 2,
        max: 2,
        call: |a| {
            let n = count(&a[1])?;
            if n > 1_000_000 {
                return Err("repeat: count too large".into());
            }
            Ok(Value::from(text(&a[0]).repeat(n)))
        },
    },
    Function {
        name: "pad_start",
        signature: "pad_start(text, width, fill?)",
        doc: "pad on the left to `width` characters",
        min: 2,
        max: 3,
        call: |a| pad(a, true),
    },
    Function {
        name: "pad_end",
        signature: "pad_end(text, width, fill?)",
        doc: "pad on the right to `width` characters",
        min: 2,
        max: 3,
        call: |a| pad(a, false),
    },
    Function {
        name: "fuzzy",
        signature: "fuzzy(pattern, text)",
        doc: "how well pattern's letters appear in text in order, case aside (more for runs, word starts, a prefix); null when they don't",
        min: 2,
        max: 2,
        call: |a| Ok(fuzzy_score(&a[0].text(), &a[1].text()).map_or(Value::Null, |score| Value::Num(f64::from(score)))),
    },
    Function {
        name: "starts_with",
        signature: "starts_with(text, prefix)",
        doc: "does the text start with prefix?",
        min: 2,
        max: 2,
        call: |a| Ok(Value::Bool(a[0].text().starts_with(&*a[1].text()))),
    },
    Function {
        name: "ends_with",
        signature: "ends_with(text, suffix)",
        doc: "does the text end with suffix?",
        min: 2,
        max: 2,
        call: |a| Ok(Value::Bool(a[0].text().ends_with(&*a[1].text()))),
    },
    Function {
        name: "contains",
        signature: "contains(text_or_list, needle)",
        doc: "substring test for text, membership test for lists",
        min: 2,
        max: 2,
        call: |a| {
            Ok(Value::Bool(match &a[0] {
                Value::List(items) => items.iter().any(|i| i.loose_eq(&a[1])),
                v => v.text().contains(&*a[1].text()),
            }))
        },
    },
    Function {
        name: "index_of",
        signature: "index_of(list, value)",
        doc: "position of the first item equal to value, from 0 (-1 when absent)",
        min: 2,
        max: 2,
        call: |a| Ok(Value::Num(a[0].item_slice().iter().position(|i| i.loose_eq(&a[1])).map_or(-1.0, |i| i as f64))),
    },
    Function {
        name: "split",
        signature: "split(text, sep)",
        doc: "split text into a list",
        min: 2,
        max: 2,
        call: |a| {
            let sep = text(&a[1]);
            let s = a[0].text();
            if sep.is_empty() {
                return Ok(Value::List(s.char_indices().map(|(at, c)| a[0].text_part(&s[at..at + c.len_utf8()])).collect()));
            }
            Ok(Value::List(s.split(sep.as_ref()).map(|part| a[0].text_part(part)).collect()))
        },
    },
    Function {
        name: "lines",
        signature: "lines(text)",
        doc: "split text into lines",
        min: 1,
        max: 1,
        call: |a| {
            let s = a[0].text();
            Ok(Value::List(s.lines().map(|part| a[0].text_part(part)).collect()))
        },
    },
    Function {
        name: "join",
        signature: "join(list, sep?)",
        doc: "join list items with a separator (default none)",
        min: 1,
        max: 2,
        call: |a| {
            let sep = a.get(1).map(text).unwrap_or_default();
            Ok(Value::from(a[0].item_slice().iter().map(text).collect::<Vec<_>>().join(&sep)))
        },
    },
    Function {
        name: "sort",
        signature: "sort(list)",
        doc: "sorted copy of a list",
        min: 1,
        max: 1,
        call: |a| {
            let mut items = a[0].items();
            items.sort_by(|x, y| x.compare(y));
            Ok(Value::list(items))
        },
    },
    Function {
        name: "between",
        signature: "between(sorted_list, low, high)",
        doc: "the items of an ascending list strictly between `low` and `high`, found by binary search",
        min: 3,
        max: 3,
        call: |a| {
            let items = a[0].item_slice();
            let from = items.partition_point(|item| item.compare(&a[1]) != std::cmp::Ordering::Greater);
            let to = items.partition_point(|item| item.compare(&a[2]) == std::cmp::Ordering::Less).max(from);
            Ok(Value::list(items[from..to].to_vec()))
        },
    },
    Function {
        name: "unique",
        signature: "unique(list)",
        doc: "list without repeated items (first one wins)",
        min: 1,
        max: 1,
        call: |a| {
            let items = a[0].item_slice();
            if items.len() <= 8 {
                let mut out: Vec<Value> = Vec::with_capacity(items.len());
                for item in items {
                    if !out.iter().any(|o| o.loose_eq(item)) {
                        out.push(item.clone());
                    }
                }
                return Ok(Value::list(out));
            }
            if items.iter().all(|v| matches!(v, Value::Num(_))) {
                let mut seen = dx_core::fx_hash::FxHashSet::default();
                let mut out: Vec<Value> = Vec::with_capacity(items.len());
                for item in items {
                    let Value::Num(n) = *item else { unreachable!() };
                    let bits = if n == 0.0 { 0.0f64.to_bits() } else { n.to_bits() };
                    if n.is_nan() || seen.insert(bits) {
                        out.push(item.clone());
                    }
                }
                return Ok(Value::list(out));
            }
            if items.iter().all(|v| matches!(v, Value::Str(_))) {
                let mut seen = dx_core::fx_hash::FxHashSet::default();
                let mut out: Vec<Value> = Vec::with_capacity(items.len());
                for item in items {
                    let Value::Str(ref s) = *item else { unreachable!() };
                    if seen.insert(s.read()) {
                        out.push(item.clone());
                    }
                }
                return Ok(Value::list(out));
            }
            if items.iter().all(|v| matches!(v, Value::Node(..))) {
                let mut seen = dx_core::fx_hash::FxHashSet::default();
                let mut out: Vec<Value> = Vec::with_capacity(items.len());
                for item in items {
                    let Value::Node(id, _) = *item else { unreachable!() };
                    if seen.insert(id) {
                        out.push(item.clone());
                    }
                }
                return Ok(Value::list(out));
            }
            let mut out: Vec<Value> = Vec::new();
            for item in items {
                if !out.iter().any(|o| o.loose_eq(item)) {
                    out.push(item.clone());
                }
            }
            Ok(Value::list(out))
        },
    },
    Function {
        name: "reverse",
        signature: "reverse(text_or_list)",
        doc: "reversed text or list",
        min: 1,
        max: 1,
        call: |a| {
            Ok(match &a[0] {
                Value::List(items) => Value::List(items.iter().rev().cloned().collect()),
                v => Value::from(text(v).chars().rev().collect::<String>()),
            })
        },
    },
    Function {
        name: "first",
        signature: "first(list)",
        doc: "first item (null when empty)",
        min: 1,
        max: 1,
        call: |a| Ok(a[0].item_slice().first().cloned().unwrap_or(Value::Null)),
    },
    Function {
        name: "last",
        signature: "last(list)",
        doc: "last item (null when empty)",
        min: 1,
        max: 1,
        call: |a| Ok(a[0].item_slice().last().cloned().unwrap_or(Value::Null)),
    },
    Function {
        name: "count",
        signature: "count(value)",
        doc: "how many items a field matched: 0 for null, 1 for a single value",
        min: 1,
        max: 1,
        call: |a| Ok(Value::from(a[0].item_slice().len())),
    },
    Function {
        name: "zip",
        signature: "zip(a, b)",
        doc: "pairs `[a_i, b_i]` of two lists, as long as the shorter: `zip(xs, slice(xs, 1))` is each item with the next",
        min: 2,
        max: 2,
        call: |a| Ok(Value::list(a[0].item_slice().iter().zip(a[1].item_slice().iter()).map(|(x, y)| Value::list(vec![x.clone(), y.clone()])).collect())),
    },
    Function {
        name: "slice",
        signature: "slice(text_or_list, from, to?)",
        doc: "part of a text (by characters) or list; negative indexes count from the end",
        min: 2,
        max: 3,
        call: slice,
    },
    Function {
        name: "byte_slice",
        signature: "byte_slice(text, from, to?)",
        doc: "part of a text by byte offsets (what `offset`, `end_offset` and native spans count); negative counts from the end; an error off a character boundary",
        min: 2,
        max: 3,
        call: byte_slice,
    },
    Function {
        name: "splice",
        signature: "splice(text, origin, edits)",
        doc: "text (starting at byte `origin` of its file) with `{start, end, text}` edits applied, edits nesting in lists; what `edit node { at ... as ... }` blocks compile to",
        min: 3,
        max: 3,
        call: splice,
    },
    Function {
        name: "byte_char",
        signature: "byte_char(text, offset, before?)",
        doc: "character at a byte boundary, or preceding it when before is true; empty at file edges; errors for invalid offsets",
        min: 2,
        max: 3,
        call: byte_char,
    },
    Function {
        name: "str",
        signature: "str(value)",
        doc: "value as text",
        min: 1,
        max: 1,
        call: |a| Ok(Value::from(text(&a[0]).into_owned())),
    },
    Function {
        name: "num",
        signature: "num(value)",
        doc: "value as a number",
        min: 1,
        max: 1,
        call: |a| a[0].num().map(Value::Num),
    },
    Function {
        name: "nonempty",
        signature: "nonempty(value)",
        doc: "null for empty text, a list or a record; otherwise the value unchanged",
        min: 1,
        max: 1,
        call: |a| Ok(a[0].clone().nonempty()),
    },
    Function {
        name: "take",
        signature: "take(list, n)",
        doc: "the first n items",
        min: 2,
        max: 2,
        call: |a| Ok(Value::list(a[0].item_slice().iter().take(count(&a[1])?).cloned().collect())),
    },
    Function {
        name: "drop",
        signature: "drop(list, n)",
        doc: "items after the first n",
        min: 2,
        max: 2,
        call: |a| Ok(Value::list(a[0].item_slice().iter().skip(count(&a[1])?).cloned().collect())),
    },
    Function {
        name: "flat",
        signature: "flat(list)",
        doc: "flatten one level of lists",
        min: 1,
        max: 1,
        call: |a| Ok(Value::list(a[0].item_slice().iter().flat_map(|item| item.item_slice().iter().cloned()).collect())),
    },
    Function {
        name: "concat",
        signature: "concat(list, other)",
        doc: "append the items of other",
        min: 2,
        max: 2,
        call: |a| Ok(Value::list(a[0].item_slice().iter().chain(a[1].item_slice()).cloned().collect())),
    },
    Function {
        name: "chunk",
        signature: "chunk(list, n)",
        doc: "consecutive groups of n items; includes a shorter final group",
        min: 2,
        max: 2,
        call: |a| {
            let n = count(&a[1])?;
            if n == 0 { return Err("chunk size must be positive".into()); }
            Ok(Value::list(a[0].item_slice().chunks(n).map(|chunk| Value::list(chunk.to_vec())).collect()))
        },
    },
    Function {
        name: "windows",
        signature: "windows(list, n)",
        doc: "overlapping groups of exactly n items",
        min: 2,
        max: 2,
        call: |a| {
            let n = count(&a[1])?;
            if n == 0 { return Err("window size must be positive".into()); }
            Ok(Value::list(a[0].item_slice().windows(n).map(|window| Value::list(window.to_vec())).collect()))
        },
    },
    Function {
        name: "min",
        signature: "min(a, b, ...) or min(list)",
        doc: "smallest number",
        min: 1,
        max: 64,
        call: |a| fold_num(a, f64::min),
    },
    Function {
        name: "max",
        signature: "max(a, b, ...) or max(list)",
        doc: "largest number",
        min: 1,
        max: 64,
        call: |a| fold_num(a, f64::max),
    },
    Function {
        name: "sum",
        signature: "sum(a, b, ...) or sum(list)",
        doc: "total of numbers (0 when there are none)",
        min: 1,
        max: 64,
        call: |a| {
            let items: Vec<Value> = if a.len() == 1 { a[0].items() } else { a.to_vec() };
            items.iter().try_fold(0.0, |acc, v| Ok(acc + v.num()?)).map(Value::Num)
        },
    },
    Function {
        name: "compact",
        signature: "compact(list)",
        doc: "the list without null and empty items (always a list)",
        min: 1,
        max: 1,
        call: |a| Ok(Value::List(a[0].items().into_iter().filter(|v| !v.text_is_empty()).collect())),
    },
    Function {
        name: "any",
        signature: "any(list)",
        doc: "is any item truthy?",
        min: 1,
        max: 1,
        call: |a| Ok(Value::Bool(a[0].item_slice().iter().any(Value::truthy))),
    },
    Function {
        name: "graphemes",
        signature: "graphemes(text)",
        doc: "how many characters a reader sees in `text`: joined emoji (`👨‍👩‍👧‍👦`), flags, modifiers and combining marks count once",
        min: 1,
        max: 1,
        call: |a| Ok(Value::from(grapheme_count(&a[0].text()))),
    },
    Function {
        name: "type_of",
        signature: "type_of(x)",
        doc: "what kind of value `x` is: `null`, `bool`, `num`, `str`, `list` or `record` (`==` treats `\"\"` and `null` alike; this does not)",
        min: 1,
        max: 1,
        call: |a| Ok(Value::from(a[0].type_name())),
    },
    Function {
        name: "abs",
        signature: "abs(n)",
        doc: "absolute value",
        min: 1,
        max: 1,
        call: |a| Ok(Value::Num(a[0].num()?.abs())),
    },
    Function {
        name: "divide",
        signature: "divide(a, b)",
        doc: "a divided by b (`/` starts a regex); null when b is 0",
        min: 2,
        max: 2,
        call: |a| {
            let b = a[1].num()?;
            Ok(if b == 0.0 { Value::Null } else { Value::Num(a[0].num()? / b) })
        },
    },
    Function {
        name: "ceil",
        signature: "ceil(n)",
        doc: "smallest whole number not below n",
        min: 1,
        max: 1,
        call: |a| Ok(Value::Num(a[0].num()?.ceil())),
    },
    Function {
        name: "floor",
        signature: "floor(n)",
        doc: "largest whole number not above n",
        min: 1,
        max: 1,
        call: |a| Ok(Value::Num(a[0].num()?.floor())),
    },
    Function {
        name: "round",
        signature: "round(n)",
        doc: "nearest whole number",
        min: 1,
        max: 1,
        call: |a| Ok(Value::Num(a[0].num()?.round())),
    },
];

/// 64-bit FNV-1a: its published offset basis and prime.
fn fnv_1a(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.iter().fold(OFFSET_BASIS, |hash, &byte| (hash ^ u64::from(byte)).wrapping_mul(PRIME))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, args: &[Value<'static>]) -> Value<'static> {
        (lookup(name).unwrap().call)(args).unwrap()
    }

    #[test]
    fn fnv_hash_matches_the_published_fnv_1a_vectors() {
        // Hashes written into files must never change between versions.
        assert_eq!(call("fnv_hash", &["".into()]), Value::from("cbf29ce484222325"));
        assert_eq!(call("fnv_hash", &["a".into()]), Value::from("af63dc4c8601ec8c"));
        assert_eq!(call("fnv_hash", &["foobar".into()]), Value::from("85944171f73967e8"));
    }

    #[test]
    fn text_helpers() {
        assert_eq!(call("trim_end", &["ab\r\n\n".into(), "\r\n".into()]), Value::from("ab"));
        assert_eq!(call("pad_start", &["7".into(), 3.0.into(), "0".into()]), Value::from("007"));
        assert_eq!(call("slice", &["hello".into(), (-3.0).into()]), Value::from("llo"));
    }

    #[test]
    fn byte_char_reads_both_sides_of_utf8_boundaries() {
        for input in [Value::from("a\u{1f600}b"), Value::from("a\u{1f600}b".to_owned()), Value::Node(7, "a\u{1f600}b".into())] {
            for (at, before, expected) in [(0, false, "a"), (1, false, "\u{1f600}"), (5, false, "b"),
                (6, false, ""), (0, true, ""), (1, true, "a"), (5, true, "\u{1f600}"), (6, true, "b")] {
                assert_eq!(call("byte_char", &[input.clone(), (at as f64).into(), before.into()]), Value::from(expected));
            }
            assert_eq!(call("byte_char", &[input.clone(), 1.0.into()]), Value::from("\u{1f600}"));
            for invalid in [-1.0, 2.0, 7.0, 1.5, f64::NAN, f64::INFINITY] {
                assert!((lookup("byte_char").unwrap().call)(&[input.clone(), invalid.into()]).is_err());
            }
        }
    }

    #[test]
    fn text_parts_preserve_boundaries_coercion_and_output_lifetimes() {
        for input in [Value::from("  a\u{1f600}b  "), Value::from("  a\u{1f600}b  ".to_owned()), Value::Node(7, "  a\u{1f600}b  ".into())] {
            assert_eq!(call("byte_slice", &[input.clone(), 3.0.into(), 7.0.into()]), Value::from("\u{1f600}"));
            assert_eq!(call("byte_slice", &[input.clone(), (-7.0).into(), (-3.0).into()]), Value::from("\u{1f600}"));
            assert_eq!(call("byte_slice", &[input.clone(), 20.0.into(), (-20.0).into()]), Value::from(""));
            assert!((lookup("byte_slice").unwrap().call)(&[input, 4.0.into()]).is_err());
        }
        assert_eq!(call("byte_slice", &[42.0.into(), 0.0.into(), 1.0.into()]), Value::from("4"));
        for owned in [false, true] {
            let text = |s: &'static str| if owned { Value::from(s.to_owned()) } else { Value::from(s) };
            assert_eq!(call("split", &[text("a::b::"), "::".into()]), Value::list(vec!["a".into(), "b".into(), "".into()]));
            assert_eq!(call("split", &[text("a\u{1f600}"), "".into()]), Value::list(vec!["a".into(), "\u{1f600}".into()]));
            assert_eq!(call("split", &[text(""), "".into()]), Value::list(vec![]));
            assert_eq!(call("split", &[text(""), ",".into()]), Value::list(vec!["".into()]));
            assert_eq!(call("lines", &[text("a\r\n\nb\r")]), Value::list(vec!["a".into(), "".into(), "b\r".into()]));
            assert_eq!(call("lines", &[text("a\n")]), Value::list(vec!["a".into()]));
            assert_eq!(call("lines", &[text("")]), Value::list(vec![]));
        }
    }

    #[test]
    fn fuzzy_ranks_word_starts_runs_and_kept_last_letters() {
        let score = |pattern: &str, text: &str| fuzzy_score(pattern, text);
        assert_eq!(score("xz", "weight"), None);
        assert!(score("bran", "Branch") > score("bran", "BrassRing"));
        // An abbreviation's last letter ending the word: `wt` is `weight`, not `worth`.
        assert!(score("wt", "weight") > score("wt", "worth"));
        assert!(score("weight", "weight") > score("weight", "weightMin"));
    }

    #[test]
    fn list_helpers_accept_single_values() {
        assert_eq!(call("join", &["a".into(), ", ".into()]), Value::from("a"));
        let sorted = call("sort", &[Value::list(vec!["b".into(), "a".into()])]);
        assert_eq!(call("join", &[sorted, ",".into()]), Value::from("a,b"));
        assert_eq!(call("count", &[Value::Null]), Value::from(0usize));
        assert_eq!(call("max", &[Value::list(vec![1.0.into(), 5.0.into()])]), Value::from(5.0));
    }

    #[test]
    fn between_keeps_items_strictly_inside_the_bounds() {
        let sorted = Value::list(vec![1.0.into(), 3.0.into(), 3.0.into(), 5.0.into(), 8.0.into()]);
        let nums = |v: Value<'static>| v.item_slice().iter().map(|n| n.num().unwrap()).collect::<Vec<_>>();
        assert_eq!(nums(call("between", &[sorted.clone(), 1.0.into(), 8.0.into()])), [3.0, 3.0, 5.0]);
        assert_eq!(nums(call("between", &[sorted.clone(), 3.0.into(), 5.0.into()])), Vec::<f64>::new());
        assert_eq!(nums(call("between", &[sorted, 6.0.into(), 2.0.into()])), Vec::<f64>::new());
    }

    #[test]
    fn zip_pairs_up_to_the_shorter_list() {
        let xs = Value::list(vec!["a".into(), "b".into(), "c".into()]);
        let next = call("slice", &[xs.clone(), 1.0.into()]);
        let pairs = |v: Value<'static>| v.item_slice().iter().map(|p| p.item_slice().iter().map(text).collect::<Vec<_>>().join("")).collect::<Vec<_>>();
        assert_eq!(pairs(call("zip", &[xs, next])), vec!["ab", "bc"]);
        assert_eq!(pairs(call("zip", &[Value::Null, "x".into()])), Vec::<String>::new());
    }
}
