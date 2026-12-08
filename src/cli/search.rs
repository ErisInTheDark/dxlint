//! `dxlint search <query>`: what the config's `index` rules filed that a
//! query finds ([`Linter::search`]). It starts as a warm lint does (one
//! walk, the kept compiled config), takes each file whose listing stayed
//! put from `.dxcache`'s kept index ([`KeptIndex`]) without opening it, and
//! reads only the others, running just their `index` rules.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use super::{render, ConfigArg, Output};
use crate::config;
use crate::config::source::{normalize_path, Disk};
use crate::engine::cache;
use crate::engine::kept_index::{Current, KeptIndex, Keeping};
use crate::engine::search::Filings;
use crate::engine::{Filed, Linter, Purpose};

pub struct Request<'a> {
    pub query: &'a str,
    /// At most this many matches; 0 for all.
    pub limit: usize,
    pub jsonl: bool,
    pub cache: bool,
    pub stats: bool,
}

pub fn run(output: &mut Output<'_>, arg: &ConfigArg, request: &Request<'_>) -> u8 {
    let started = Instant::now();
    let (path, between) = match &arg.config {
        Some(p) => (normalize_path(&output.cwd.join(p)), Vec::new()),
        None => match config::find(output.cwd) {
            Some(nearest) => config::loader(&nearest, &Disk),
            None => {
                render::error(output, &config::not_found_message());
                return 2;
            }
        },
    };
    let root = path.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
    let mut walked = None;
    let loaded = super::load_tree_with(output, &path, |ignores| {
        let mut found = super::lint::walk(std::slice::from_ref(&root), 1, &root, ignores);
        for config in &between {
            if !found.nested.contains(config) { found.nested.push(config.clone()) }
        }
        let nested = if arg.config.is_some() { Vec::new() } else { found.nested.clone() };
        walked = Some(found);
        nested
    }, None, Purpose::Lint);
    let Ok((mut project, folded)) = loaded else { return 2 };
    let linter = &project.linter;
    if linter.searches.is_empty() {
        render::error(output, "this config declares no `search` (`search prefix \"title\" from <index rules>`)");
        return 2;
    }
    if request.query.trim().is_empty() {
        for search in &linter.searches {
            let indexes: Vec<&str> = search.indexes.iter().map(|index| index.text.as_str()).collect();
            let default = if search.default { " (default)" } else { "" };
            output.out(format_args!("{}:  {} (from {}){default}", search.prefix.text, search.title, indexes.join(", ")));
        }
        return 0;
    }
    let mut walked = walked.unwrap_or_else(|| super::lint::walk(std::slice::from_ref(&root), 1, &root, &crate::path_globs::PathGlobs::default()));
    walked.folded = folded;
    let stamps = std::mem::take(&mut walked.stamps);
    let files: Vec<PathBuf> = super::lint::lintable(linter, walked, &[]).0.into_iter().map(|(_, path)| path).collect();
    // The searches' data (their commands, kept in `.dxcache`) is worked out
    // beside the index.
    if request.cache { cache::restore_runs(linter) }
    // What the files read again file is kept for the next search.
    let keeping = request.cache.then(|| Keeping::of(linter, cache::index_section(&linter.root).as_deref())).flatten();
    let (kept, read, filed, texts, refiled) = std::thread::scope(|scope| {
        let data = scope.spawn(|| linter.work_out_search_data());
        let index = request.cache.then(|| KeptIndex::read(linter)).flatten();
        let Current { mut filed, kept, stale } = match &index {
            Some(index) => index.current(&linter.root, &files, |path| stamps.get(path).copied()),
            None => Current { stale: files, ..Current::default() },
        };
        let read = stale.len();
        let (texts, refiled) = read_stale(linter, stale, &mut filed);
        if data.join().is_err() { render::error(output, "working out the search data failed") }
        (kept, read, filed, texts, refiled)
    });
    let index = keeping.filter(|_| !refiled.is_empty()).map(|keeping| keeping.section(&linter.root, std::iter::empty(), &refiled));
    // A config this run compiled is kept too, as a lint keeps it.
    let build = request.cache.then(|| project.kept.take()).flatten().and_then(|pending| pending.encode(linter, &Disk));
    if request.cache && (index.is_some() || build.is_some() || !linter.commands.run_times().is_empty()) {
        if let Err(error) = cache::save_search(&linter.root, &linter.commands, index.as_deref(), build.as_deref()) { output.err(format_args!("note: could not keep the search index: {error}")) }
    }
    let filings: Vec<Filings<'_>> = filed.iter().map(|(path, filed)| Filings { path, filed }).collect();
    let text_of = |path: &std::path::Path| texts.get(path).cloned().or_else(|| std::fs::read_to_string(path).ok());
    let found = match linter.search(request.query, &filings, output.cwd, request.limit, text_of) {
        Ok(found) => found,
        Err(error) => {
            render::error(output, &error);
            return 2;
        }
    };
    for note in &found.notes {
        output.err(format_args!("note: {note}"));
    }
    for row in &found.rows {
        if request.jsonl {
            let mut record = row.hit.clone();
            record["row"] = row.shown.clone();
            output.out(format_args!("{record}"));
        } else {
            let part = |key: &str| row.shown[key].as_str().unwrap_or_default().to_owned();
            let line = format!("{}  {}  {}", part("detail"), part("label"), part("description"));
            output.out(format_args!("{}", line.trim()));
        }
    }
    if !request.jsonl && request.limit > 0 && found.rows.len() == request.limit {
        output.err(format_args!("maybe more (--limit 0 shows all)"));
    }
    if request.stats {
        output.err(format_args!("{} files: {kept} from the index, {read} read, in {:.1} ms", kept + read, started.elapsed().as_secs_f64() * 1000.0));
    }
    0
}

/// Runs only the `index` rules of files the kept index can't answer, adding
/// what they file to `filed`. Gives the texts of those filing something (for
/// placing rows) and, by relative path, each file's text hash and filings
/// (for the kept index).
fn read_stale(linter: &Linter, stale: Vec<PathBuf>, filed: &mut Vec<(PathBuf, Vec<Filed>)>) -> (HashMap<PathBuf, String>, HashMap<String, (u64, Vec<Filed>)>) {
    let (mut texts, mut refiled) = (HashMap::new(), HashMap::new());
    if stale.is_empty() { return (texts, refiled) }
    let only: Vec<bool> = linter.rules.iter().map(|rule| rule.files()).collect();
    let run = linter.run();
    for path in stale {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let found = linter.split(run.lint_only(&path, &text, &only)).filed;
        let rel = linter.relative(&path).to_string_lossy().replace('\\', "/");
        refiled.insert(rel, (crate::engine::reads::hash_bytes(text.as_bytes()), found.clone()));
        if !found.is_empty() {
            filed.push((path.clone(), found));
            texts.insert(path, text);
        }
    }
    (texts, refiled)
}
