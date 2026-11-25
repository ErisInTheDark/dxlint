//! dxlint types -> LSP JSON.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::config::ast::Severity;
use crate::config::error::ConfigError;
use crate::config::source::SourceMap;
use crate::engine::highlight::Highlight;
use crate::engine::{Diagnostic, Edit, Fix, Linter};
use crate::line_index::LineIndex;

pub fn range(text: &str, lines: &LineIndex, start: usize, end: usize) -> Value {
    let (sl, sc) = lines.to_utf16(text, start);
    let (el, ec) = lines.to_utf16(text, end);
    json!({ "start": { "line": sl, "character": sc }, "end": { "line": el, "character": ec } })
}

/// Highlights (in text order) as LSP semantic token data: five numbers a
/// token (line and start relative to the previous token, length, index in
/// the advertised legend, no modifiers), in UTF-16 units, split at line
/// ends (a token never spans lines).
pub fn semantic_tokens(text: &str, found: &[Highlight]) -> Value {
    let lines = LineIndex::new(text);
    let mut indexes: HashMap<&str, Option<u32>> = HashMap::new();
    let mut data: Vec<u32> = Vec::with_capacity(found.len() * 5);
    let (mut last_line, mut last_start) = (0, 0);
    for h in found {
        let Some(index) = *indexes.entry(&h.token_type).or_insert_with(|| crate::engine::highlight::legend_index(&h.token_type)) else { continue };
        let mut from = h.start;
        while from < h.end {
            let line_end = text[from..h.end].find('\n').map_or(h.end, |at| from + at);
            let to = if text[..line_end].ends_with('\r') { line_end - 1 } else { line_end };
            let ((line, character), (_, end)) = (lines.to_utf16(text, from), lines.to_utf16(text, to.max(from)));
            if end > character {
                let start = if line == last_line { character - last_start } else { character };
                data.extend([line - last_line, start, end - character, index, 0]);
                (last_line, last_start) = (line, character);
            }
            from = line_end + 1;
        }
    }
    json!({ "data": data })
}

fn severity(s: Severity) -> u8 {
    match s {
        Severity::Error => 1,
        Severity::Warn => 2,
        Severity::Info => 3,
        Severity::Hint | Severity::Off => 4,
    }
}

pub fn text_edits(text: &str, lines: &LineIndex, edits: &[Edit]) -> Value {
    Value::Array(edits.iter().map(|e| json!({ "range": range(text, lines, e.start, e.end), "newText": e.text })).collect())
}

/// `edits` of the file at `uri`, which then moves to `moves_to`: a rename
/// goes after the edits, so they apply to the file where it is.
pub fn workspace_edit(uri: &str, edits: &Value, moves_to: Option<&str>) -> Value {
    match moves_to {
        None => json!({ "changes": { uri: edits } }),
        Some(to) => json!({ "documentChanges": [
            { "textDocument": { "uri": uri, "version": null }, "edits": edits },
            { "kind": "rename", "oldUri": uri, "newUri": to },
        ] }),
    }
}

/// Which text a diagnostic's fixes were made for ([`diagnostic`]'s `data.text`).
pub fn text_stamp(text: &str) -> String {
    format!("{:x}", crate::engine::reads::hash_bytes(text.as_bytes()))
}

/// Fixes travel inside `data`, so code actions need no server-side state;
/// `data.text` says which text they fit, as editors move a diagnostic's range
/// on edits but never its data.
fn diagnostic(text: &str, lines: &LineIndex, stamp: &mut Option<String>, d: &Diagnostic) -> Value {
    let mut v = json!({
        "range": range(text, lines, d.start, d.end),
        "severity": severity(d.severity),
        "code": d.rule,
        "source": "dxlint",
        "message": d.message,
    });
    if let Some(fix) = &d.fix {
        v["data"]["fix"] = text_edits(text, lines, &fix.edits);
        if let Some(at) = rename_at(text, lines, fix) {
            v["data"]["rename"] = at;
        }
        if let Some(to) = &fix.moved {
            v["data"]["moveTo"] = Value::String(super::uri::from_path(to));
        }
    }
    if !d.suggestions.is_empty() {
        v["data"]["suggestions"] = Value::Array(d.suggestions.iter().map(|s| {
            let mut suggestion = json!({ "title": s.title, "edits": text_edits(text, lines, &s.fix.edits) });
            if let Some(at) = rename_at(text, lines, &s.fix) {
                suggestion["rename"] = at;
            }
            if let Some(to) = &s.fix.moved {
                suggestion["moveTo"] = Value::String(super::uri::from_path(to));
            }
            suggestion
        }).collect());
    }
    if !v["data"].is_null() {
        v["data"]["text"] = Value::String(stamp.get_or_insert_with(|| text_stamp(text)).clone());
    }
    v
}

/// Where the fix's first placeholder starts once the fix is applied: the
/// position an editor renames from.
fn rename_at(text: &str, lines: &LineIndex, fix: &Fix) -> Option<Value> {
    let at = fix.placeholders.iter().map(|range| range.start).min()?;
    let (line, character) = position_after(text, lines, &fix.edits, at);
    Some(json!({ "line": line, "character": character }))
}

/// The UTF-16 position of `at`, an offset in `text` after `edits` (sorted,
/// non-overlapping). Only the text from the first edit's line up to `at` is
/// rebuilt.
fn position_after(text: &str, lines: &LineIndex, edits: &[Edit], at: usize) -> (u32, u32) {
    let Some(first) = edits.first().filter(|first| first.start < at) else { return lines.to_utf16(text, at) };
    let line = lines.line_of(first.start);
    let line_start = lines.line_start(line);
    let mut rebuilt = String::from(&text[line_start..first.start]);
    let mut pos = first.start;
    let wanted = at - line_start;
    for edit in edits {
        if rebuilt.len() >= wanted { break; }
        rebuilt.push_str(&text[pos..edit.start]);
        rebuilt.push_str(&edit.text);
        pos = edit.end;
    }
    if rebuilt.len() < wanted {
        rebuilt.push_str(&text[pos..(pos + wanted - rebuilt.len()).min(text.len())]);
    }
    rebuilt.truncate(wanted.min(rebuilt.len()));
    let newlines = rebuilt.matches('\n').count();
    let column = &rebuilt[rebuilt.rfind('\n').map_or(0, |i| i + 1)..];
    ((line + newlines) as u32, column.encode_utf16().count() as u32)
}

/// Diagnostics of one file; each rule code links to where the rule is
/// defined.
pub fn diagnostics(text: &str, diags: &[Diagnostic], linter: &Linter) -> Value {
    let lines = LineIndex::new(text);
    let mut links: HashMap<&str, Option<String>> = HashMap::new();
    let mut stamp = None;
    Value::Array(
        diags
            .iter()
            .map(|d| {
                let mut v = diagnostic(text, &lines, &mut stamp, d);
                if let Some(href) = links.entry(&d.rule).or_insert_with(|| rule_link(linter, &d.rule)) {
                    v["codeDescription"] = json!({ "href": href });
                }
                v
            })
            .collect(),
    )
}

/// `file:///rules.dx#L12`: where a rule is defined.
fn rule_link(linter: &Linter, rule: &str) -> Option<String> {
    let r = linter.rules.iter().find(|r| r.name == rule)?;
    let f = linter.sources.get(r.span.file);
    let path = super::config_docs::source_path(f)?;
    Some(format!("{}#L{}", super::uri::from_path(&path), f.lines().line_of(r.span.start as usize) + 1))
}

/// LSP diagnostic severities.
pub const ERROR: u8 = 1;
pub const INFORMATION: u8 = 3;

/// A config error (or notice, by `severity`) in its file; `uri_of` names
/// the files of related spans.
pub fn config_error(sources: &SourceMap, e: &ConfigError, severity: u8, uri_of: &dyn Fn(crate::config::source::FileId) -> Option<String>) -> Value {
    let span_range = |span: crate::config::source::Span| {
        let f = sources.get(span.file);
        range(&f.text, f.lines(), span.start as usize, span.end as usize)
    };
    let range = match e.span {
        Some(span) => span_range(span),
        None => json!({ "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } }),
    };
    let mut message = e.message.clone();
    for note in &e.notes {
        message.push_str("\nnote: ");
        message.push_str(note);
    }
    let mut v = json!({ "range": range, "severity": severity, "source": "dxlint", "code": "config", "message": message });
    let related: Vec<Value> = e
        .related
        .iter()
        .filter_map(|(span, label)| {
            Some(json!({ "location": { "uri": uri_of(span.file)?, "range": span_range(*span) }, "message": label }))
        })
        .collect();
    if !related.is_empty() {
        v["relatedInformation"] = Value::Array(related);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_after_a_fix_match_the_fixed_text() {
        let text = "x\n\tif (a && b) {\n\t\tgo(\"é\");\n\t}\n";
        let edits = [
            Edit { start: 3, end: 3, text: "const ok = a && b;\n\t".into() },
            Edit { start: 7, end: 13, text: "ok".into() },
            Edit { start: 23, end: 25, text: "ü\nü".into() },
        ];
        let fix = Fix { range: 3..25, edits: edits.to_vec(), ..Fix::default() };
        let after = fix.apply(text);
        let after_lines = LineIndex::new(&after);
        let lines = LineIndex::new(text);
        for at in (0..=after.len()).filter(|&at| after.is_char_boundary(at)) {
            assert_eq!(position_after(text, &lines, &edits, at), after_lines.to_utf16(&after, at), "offset {at}");
        }
    }
}

/// Replaces the whole document with `new_text`.
pub fn whole_document_edit(old: &str, new_text: &str) -> Value {
    let lines = LineIndex::new(old);
    json!({ "range": range(old, &lines, 0, old.len()), "newText": new_text })
}
