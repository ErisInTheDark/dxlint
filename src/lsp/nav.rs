//! `textDocument/definition` and `textDocument/references` for source files,
//! answered by the config's `definition` and `references` rules
//! ([`crate::engine::navigation`]) off the request loop. Null: unknown, so
//! a hosted server serving the file answers instead.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use super::projects::Linters;
use super::scan::Shared;
use super::{convert, shown, uri};
use crate::engine::navigation::{Place, Texts};
use crate::engine::Linter;
use crate::line_index::LineIndex;

/// The project's texts as the editor has them.
struct Project<'a> {
    shared: &'a Shared,
    linters: &'a Linters,
    roots: &'a [PathBuf],
}

impl Texts for Project<'_> {
    fn text(&self, path: &Path) -> Option<Arc<str>> {
        self.shared.texts.text_of(path)
    }

    fn holding(&self, linter: &Linter, names: &[String]) -> Option<Vec<PathBuf>> {
        Some(self.shared.texts.holding(self.linters, linter, self.roots, names))
    }
}

/// `places` as LSP locations in the editor's texts.
fn locations(shared: &Shared, places: Vec<Place>) -> Value {
    let mut files: HashMap<PathBuf, Option<(Arc<str>, LineIndex)>> = HashMap::new();
    Value::Array(places.into_iter().filter_map(|place| {
        let (text, lines) = files.entry(place.file.clone()).or_insert_with(|| {
            let text = shared.texts.text_of(&place.file)?;
            let lines = LineIndex::new(&text);
            Some((text, lines))
        }).as_ref()?;
        let start = place.start.min(text.len());
        let end = place.end.min(text.len()).max(start);
        Some(json!({ "uri": uri::from_path(&place.file), "range": convert::range(text, lines, start, end) }))
    }).collect())
}

pub(super) fn compute_definition(shared: &Shared, linters: &Linters, linter: &Arc<Linter>, path: &Path, text: &str, line: u32, character: u32) -> Value {
    let offset = LineIndex::new(text).from_utf16(text, line, character);
    let _index = (linter.indexes() && linter.nav_reads_index()).then(|| shown::install_index(shared, linters, linter));
    let carried = shared.nav_carried(linter);
    let run = linter.run_shared(&carried).serial();
    match linter.definition(&run, path, text, offset) {
        Some(places) => locations(shared, places),
        None => Value::Null,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compute_references(shared: &Shared, linters: &Linters, linter: &Arc<Linter>, roots: &[PathBuf], path: &Path, text: &str, line: u32, character: u32, include_declaration: bool, cancel: &AtomicBool) -> Value {
    let offset = LineIndex::new(text).from_utf16(text, line, character);
    let _index = (linter.indexes() && linter.nav_reads_index()).then(|| shown::install_index(shared, linters, linter));
    let carried = shared.nav_carried(linter);
    let run = linter.run_shared(&carried).serial();
    let project = Project { shared, linters, roots };
    match linter.references(&run, path, text, offset, include_declaration, &project, &|| cancel.load(Ordering::Relaxed)) {
        Some(places) => locations(shared, places),
        None => Value::Null,
    }
}
