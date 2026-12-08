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
use std::path::Path;

use serde_json::{json, Value};

use super::{convert, uri, Server};
use crate::engine::Linter;
use crate::line_index::LineIndex;

/// `indexed` for one request: every entry by (index, key).
struct Index(HashMap<(String, String), Vec<Value>>);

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

impl Server {
    /// `linter`'s `lens` or `inlay` reports of `path`, `indexed` answering
    /// from every file of its project.
    fn shown_in(&self, linter: &Linter, path: &Path, text: &str, lens: bool) -> Vec<crate::engine::Shown> {
        if !linter.indexes() {
            return linter.shown(path, text, lens);
        }
        let _index = crate::expr::protocol::install(Box::new(Index(self.index_of(linter))));
        linter.shown(path, text, lens)
    }

    /// Every entry `linter`'s `index` rules filed in the files of its
    /// project, as their latest lints left them.
    fn index_of(&self, linter: &Linter) -> HashMap<(String, String), Vec<Value>> {
        let mut out: HashMap<(String, String), Vec<Value>> = HashMap::new();
        for (path, filed) in self.shared.filed.lock().expect("lock").iter() {
            if !self.serves(linter, path) { continue }
            for f in filed.iter() {
                for key in &f.keys {
                    out.entry((f.index.clone(), key.clone())).or_default()
                        .push(json!({ "file": path.to_string_lossy(), "offset": f.start, "end": f.end, "label": f.label }));
                }
            }
        }
        out
    }

    /// `dxlint/search { query, limit? }`: the searches the configs declare,
    /// what the query finds, best first, and `.dx`'s notes on the query.
    pub(super) fn search(&self, params: &Value) -> Value {
        let query = params["query"].as_str().unwrap_or_default();
        let limit = params["limit"].as_u64().map_or(200, |n| n as usize);
        let (mut prefixes, mut items, mut errors, mut notes) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let filed = self.shared.filed.lock().expect("lock");
        for linter in self.projects.linters().all() {
            let files: Vec<crate::engine::search::Filings<'_>> = filed.iter()
                .filter(|(path, _)| self.serves(linter, path))
                .map(|(path, filed)| crate::engine::search::Filings { path, filed })
                .collect();
            let found = match linter.search(query, &files, &linter.root, limit, |path| self.text_of(path)) {
                Ok(found) => found,
                Err(error) => {
                    errors.push(error);
                    continue;
                }
            };
            prefixes.extend(found.searches);
            notes.extend(found.notes);
            items.extend(found.rows.into_iter().filter_map(|row| {
                let text = self.text_of(&row.path)?;
                let lines = LineIndex::new(&text);
                let (start, end) = (row.start.min(text.len()), row.end.min(text.len()));
                Some(json!({ "row": row.shown, "hit": row.hit, "uri": uri::from_path(&row.path), "range": convert::range(&text, &lines, start, end) }))
            }));
        }
        notes.dedup();
        json!({ "prefixes": prefixes, "items": items, "errors": errors, "notes": notes })
    }

    /// Whether `linter` is the one linting `path`.
    fn serves(&self, linter: &Linter, path: &Path) -> bool {
        self.projects.linter_for(path).is_some_and(|l| std::ptr::eq(&**l, linter))
    }

    pub(super) fn code_lenses(&self, params: &Value) -> Value {
        let Some((path, u)) = Self::doc_path(params) else { return json!([]) };
        let Some(linter) = self.projects.linter_for(&path) else { return json!([]) };
        let Some(text) = self.text_of(&path) else { return json!([]) };
        let lines = LineIndex::new(&text);
        let last = text.lines().count().saturating_sub(1) as u32;
        let mut out = Vec::new();
        for shown in self.shown_in(linter, &path, &text, true) {
            let (line, _) = lines.to_utf16(&text, shown.start);
            let line = self.lens_line(linter, &shown.place, line, last);
            let position = json!({ "line": line, "character": 0 });
            for part in parts(&shown.parts) {
                let places = self.places(part);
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

    pub(super) fn inlay_hints(&self, params: &Value) -> Value {
        let Some((path, u)) = Self::doc_path(params) else { return json!([]) };
        let Some(linter) = self.projects.linter_for(&path) else { return json!([]) };
        let Some(text) = self.text_of(&path) else { return json!([]) };
        let lines = LineIndex::new(&text);
        let out: Vec<Value> = self.shown_in(linter, &path, &text, false).into_iter().map(|shown| {
            let at = if shown.place == "start" { shown.start } else { shown.end };
            let (line, character) = lines.to_utf16(&text, at);
            let position = json!({ "line": line, "character": character });
            let label: Vec<Value> = parts(&shown.parts).into_iter().map(|part| {
                let places = self.places(part);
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
    fn lens_line(&self, linter: &Linter, place: &str, line: u32, last: u32) -> u32 {
        let method = crate::config::ast::Protocol::function_name("dxlint_editor", "lens/line");
        if linter.grammar.function(&method).is_none() { return line }
        let asked = json!({ "client": self.client, "place": place, "line": line, "last": last });
        crate::expr::Ctx::call_static(&linter.grammar, &method, vec![crate::expr::json::from_json(&asked)])
            .ok().and_then(|answer| answer.num().ok()).map_or(line, |n| (n.max(0.0) as u32).min(last))
    }

    /// A part's places as LSP locations, in the files' editor text.
    fn places(&self, part: &Value) -> Vec<Value> {
        let named = part["peek"].as_array().cloned().unwrap_or_else(|| if part["at"].is_object() { vec![part["at"].clone()] } else { Vec::new() });
        named.iter().filter_map(|place| {
            let file = Path::new(place["file"].as_str()?);
            let text = self.text_of(file)?;
            let lines = LineIndex::new(&text);
            let start = (place["offset"].as_u64()? as usize).min(text.len());
            let end = place["end"].as_u64().map_or(start, |end| (end as usize).min(text.len()));
            Some(json!({ "uri": uri::from_path(file), "range": convert::range(&text, &lines, start, end) }))
        }).collect()
    }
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
