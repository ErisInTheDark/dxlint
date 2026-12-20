//! `lens` and `inlay` rules in the editor: each report's parts become code
//! lenses (one per part) or one inlay hint (one label part per part). A part
//! is `{ text, at?, peek? }` (a bare text is one too): `at` one place to
//! jump to, `peek` several, each `{ file, offset, end }`; clicking shows
//! them through the extension's `dxlint.showLocations`. Which line a lens
//! sits on is `.dx`'s: the `dxlint_editor` protocol's `lens/line` method,
//! told the editor's name (std's knows where VS Code draws lenses).
//!
//! `indexed` and `dxlint/search` read what `index` rules filed in each
//! file's latest lint ([`super::scan::Shared::filed`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use super::projects::Linters;
use super::scan::Shared;
use super::{convert, uri};
use crate::engine::Linter;
use crate::line_index::LineIndex;

/// `indexed` for one request: every entry by (index, key), shared via `Arc`
/// across requests until filings change.
struct Index(Arc<super::scan::IndexMap>);

impl crate::expr::protocol::Host for Index {
    fn map_file(&mut self, _path: &str, _text: &str) -> Result<crate::expr::Value<'static>, String> {
        Err("no mappings while an editor asks".to_owned())
    }
    fn config_identity(&mut self, _path: &str) -> Result<crate::expr::Value<'static>, String> {
        Err("no config identity while an editor asks".to_owned())
    }
    fn config_files(&mut self, _path: &str) -> Result<crate::expr::Value<'static>, String> {
        Err("no config files while an editor asks".to_owned())
    }
    fn indexed(&mut self, name: &str, key: &str) -> Result<crate::expr::Value<'static>, String> {
        let entries = self.0.get(&(name.to_owned(), key.to_owned())).map_or(&[][..], Vec::as_slice);
        Ok(crate::expr::json::from_json(&Value::Array(entries.to_vec())))
    }
}

/// The command a click on a part runs: the places it names, peeked from
/// where it was clicked.
const PEEK: &str = "dxlint.showLocations";

/// Installs `linter`'s cached `indexed(...)` protocol host for the current
/// thread until the returned guard drops.
pub(super) fn install_index(shared: &Shared, linters: &Linters, linter: &Arc<Linter>) -> impl Drop {
    crate::expr::protocol::install(Box::new(Index(shared.index_of(linter, linters))))
}

/// `linter`'s `lens` or `inlay` reports of `path`, `indexed` answering
/// from every file of its project.
fn shown_in(shared: &Shared, linters: &Linters, linter: &Arc<Linter>, path: &Path, text: &str, lens: bool) -> Vec<crate::engine::Shown> {
    if !linter.indexes() {
        return linter.shown(path, text, lens);
    }
    let _index = install_index(shared, linters, linter);
    linter.shown(path, text, lens)
}

/// `dxlint/search { query, limit? }`: the searches the configs declare,
/// what the query finds, best first, and `.dx`'s notes on the query.
pub(super) fn compute_search(shared: &Shared, linters: &Linters, query: &str, limit: usize) -> Value {
    let (mut prefixes, mut items, mut errors, mut notes) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut cache: HashMap<PathBuf, Option<(Arc<str>, LineIndex)>> = HashMap::new();
    let filed = shared.filed.lock().expect("lock");
    for linter in linters.all() {
        let files: Vec<crate::engine::search::Filings<'_>> = filed.iter()
            .filter(|(path, _)| linters.for_path(path).is_some_and(|l| std::ptr::eq(&**l, &**linter)))
            .map(|(path, filed)| crate::engine::search::Filings { path, filed })
            .collect();
        let found = match linter.search(query, &files, &linter.root, limit, |path| shared.texts.text_of(path).map(|t| std::borrow::Cow::Owned((*t).to_owned()))) {
            Ok(found) => found,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        prefixes.extend(found.searches);
        notes.extend(found.notes);
        items.extend(found.rows.into_iter().filter_map(|row| {
            let (text, lines) = cached_file(shared, &mut cache, &row.path)?;
            let (start, end) = (row.start.min(text.len()), row.end.min(text.len()));
            Some(json!({ "row": row.shown, "hit": row.hit, "uri": uri::from_path(&row.path), "range": convert::range(text, lines, start, end) }))
        }));
    }
    notes.dedup();
    json!({ "prefixes": prefixes, "items": items, "errors": errors, "notes": notes })
}

pub(super) fn compute_code_lenses(shared: &Shared, linters: &Linters, linter: &Arc<Linter>, path: &Path, u: &str, text: &str, client: &str) -> Value {
    let lines = LineIndex::new(text);
    let last = text.lines().count().saturating_sub(1) as u32;
    let mut cache: HashMap<PathBuf, Option<(Arc<str>, LineIndex)>> = HashMap::new();
    let mut out = Vec::new();
    for shown in shown_in(shared, linters, linter, path, text, true) {
        let (line, _) = lines.to_utf16(text, shown.start);
        let line = lens_line(linter, client, &shown.place, line, last);
        let position = json!({ "line": line, "character": 0 });
        for part in parts(&shown.parts) {
            let places = places_in(shared, &mut cache, part);
            let command = if places.is_empty() {
                json!({ "title": title(part), "command": "" })
            } else {
                json!({ "title": title(part), "command": PEEK, "arguments": [u, position, places] })
            };
            out.push(json!({ "range": { "start": position, "end": position }, "command": command }));
        }
    }
    Value::Array(out)
}

pub(super) fn compute_inlay_hints(shared: &Shared, linters: &Linters, linter: &Arc<Linter>, path: &Path, u: &str, text: &str) -> Value {
    let lines = LineIndex::new(text);
    let mut cache: HashMap<PathBuf, Option<(Arc<str>, LineIndex)>> = HashMap::new();
    let out: Vec<Value> = shown_in(shared, linters, linter, path, text, false).into_iter().map(|shown| {
        let at = if shown.place == "start" { shown.start } else { shown.end };
        let (line, character) = lines.to_utf16(text, at);
        let position = json!({ "line": line, "character": character });
        let label: Vec<Value> = parts(&shown.parts).into_iter().map(|part| {
            let places = places_in(shared, &mut cache, part);
            match places.as_slice() {
                [] => json!({ "value": title(part) }),
                [one] => json!({ "value": title(part), "location": one }),
                _ => json!({ "value": title(part), "command": { "title": title(part), "command": PEEK, "arguments": [u, position, places] } }),
            }
        }).collect();
        json!({ "position": position, "label": label })
    }).collect();
    Value::Array(out)
}

/// The line a lens of `place` (`before`/`after`) its node's `line` goes
/// on, as the config's `dxlint_editor` protocol says for this editor;
/// without one, that line.
fn lens_line(linter: &Linter, client: &str, place: &str, line: u32, last: u32) -> u32 {
    let method = crate::config::ast::Protocol::function_name("dxlint_editor", "lens/line");
    if linter.grammar.function(&method).is_none() { return line }
    let asked = json!({ "client": client, "place": place, "line": line, "last": last });
    crate::expr::Ctx::call_static(&linter.grammar, &method, vec![crate::expr::json::from_json(&asked)])
        .ok().and_then(|answer| answer.num().ok()).map_or(line, |n| (n.max(0.0) as u32).min(last))
}

fn cached_file<'a>(shared: &Shared, cache: &'a mut HashMap<PathBuf, Option<(Arc<str>, LineIndex)>>, path: &Path) -> Option<(&'a str, &'a LineIndex)> {
    let entry = cache.entry(path.to_path_buf()).or_insert_with(|| {
        let text = shared.texts.text_of(path)?;
        let lines = LineIndex::new(&text);
        Some((text, lines))
    });
    entry.as_ref().map(|(text, lines)| (&**text, lines))
}

/// A part's places as LSP locations, in the files' editor text.
fn places_in(shared: &Shared, cache: &mut HashMap<PathBuf, Option<(Arc<str>, LineIndex)>>, part: &Value) -> Vec<Value> {
    let named = part["peek"].as_array().cloned().unwrap_or_else(|| if part["at"].is_object() { vec![part["at"].clone()] } else { Vec::new() });
    named.iter().filter_map(|place| {
        let file = Path::new(place["file"].as_str()?);
        let (text, lines) = cached_file(shared, cache, file)?;
        let start = (place["offset"].as_u64()? as usize).min(text.len());
        let end = place["end"].as_u64().map_or(start, |end| (end as usize).min(text.len()));
        Some(json!({ "uri": uri::from_path(file), "range": convert::range(text, lines, start, end) }))
    }).collect()
}

/// A report's parts: a list, or one value.
fn parts(value: &Value) -> Vec<&Value> {
    match value {
        Value::Array(items) => items.iter().collect(),
        Value::Null => Vec::new(),
        one => vec![one],
    }
}

fn title(part: &Value) -> String {
    match part {
        Value::String(text) => text.clone(),
        _ => part["text"].as_str().map_or_else(|| part.to_string(), str::to_owned),
    }
}
