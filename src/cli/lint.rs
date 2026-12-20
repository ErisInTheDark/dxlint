//! `dxlint [paths]`: walk, lint (and fix) in parallel, report.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use ignore::{WalkBuilder, WalkState};
use serde::Serialize;

use super::workbench::State;
use super::writes::{self, Change, Refused};
use super::{load_for_lint, render, ConfigArg, Format, LintArgs, Output, Project, Sources};
use crate::config::ast::Severity;
use crate::config::source::normalize_path;
use crate::engine::cache::{self, Cache};
use crate::engine::{Diagnostic, Edit, Fix, Linter, LintRun, Moves, Pass};
use crate::line_index::LineIndex;
use crate::engine::reads;
use crate::engine::search::Filed;

/// Files a lint worker lints between trims of its allocator pool.
const TRIM_EVERY: usize = 16;

struct FileResult {
    path: PathBuf,
    text: String,
    /// Byte length of the file (`text.len()`, or disk size when a clean cached
    /// hit skipped reading the file).
    size: usize,
    diags: Vec<Diagnostic>,
    fixed: usize,
    /// `--fix-preview`: the file after one fix pass.
    preview: Option<Pass>,
    /// `--fix` changed the file: written once every file is done.
    unwritten: Option<Unwritten>,
}

/// What a fixed file was before its fixes, until they are written.
struct Unwritten {
    text: String,
    found: Vec<Diagnostic>,
    moved: Option<PathBuf>,
}

impl FileResult {
    /// Back to the file as given: its fixes were not written.
    fn unfixed(&mut self) {
        if let Some(before) = self.unwritten.take() {
            self.size = before.text.len();
            self.text = before.text;
            self.diags = before.found;
            self.fixed = 0;
        }
    }
}

enum Msg {
    File(FileResult),
    Error(PathBuf, String),
}

#[derive(Serialize)]
struct JsonDiag<'a> {
    file: &'a str,
    rule: &'a str,
    severity: Severity,
    message: &'a str,
    message_index: Option<usize>,
    line: usize,
    col: usize,
    end_line: usize,
    end_col: usize,
    fixable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<JsonFix<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    suggestions: Vec<JsonSuggestion<'a>>,
}

#[derive(Serialize)]
struct JsonSuggestion<'a> {
    title: &'a str,
    #[serde(flatten)]
    fix: JsonFix<'a>,
}

#[derive(Serialize)]
struct JsonFixPreview<'a> {
    file: &'a str,
    kind: &'static str,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    moved: Option<String>,
}

#[derive(Serialize)]
struct JsonFix<'a> {
    #[serde(serialize_with = "serialize_edits")]
    edits: &'a [Edit],
    /// Byte ranges in the text with only this fix applied.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    placeholders: &'a [std::ops::Range<usize>],
    /// The file's new path (absolute).
    #[serde(skip_serializing_if = "Option::is_none")]
    moved: Option<String>,
}

impl<'a> JsonFix<'a> {
    fn new(fix: &'a Fix) -> Self {
        JsonFix { edits: &fix.edits, placeholders: &fix.placeholders, moved: fix.moved.as_deref().map(slashed) }
    }
}

fn slashed(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[derive(Serialize)]
struct JsonEdit<'a> {
    start: usize,
    end: usize,
    text: &'a str,
}

fn serialize_edits<S: serde::Serializer>(edits: &[Edit], serializer: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeSeq;
    let mut sequence = serializer.serialize_seq(Some(edits.len()))?;
    for edit in edits {
        sequence.serialize_element(&JsonEdit { start: edit.start, end: edit.end, text: &edit.text })?;
    }
    sequence.end()
}

impl<'a> JsonDiag<'a> {
    fn new(file: &'a str, text: &str, lines: &LineIndex, diagnostic: &'a Diagnostic) -> Self {
        let (line, col) = lines.line_col(text, diagnostic.start);
        let (end_line, end_col) = lines.line_col(text, diagnostic.end);
        Self {
            file,
            rule: &diagnostic.rule,
            severity: diagnostic.severity,
            message: &diagnostic.message,
            message_index: diagnostic.message_index,
            line: line + 1,
            col: col + 1,
            end_line: end_line + 1,
            end_col: end_col + 1,
            fixable: diagnostic.fix.is_some(),
            fix: diagnostic.fix.as_ref().map(JsonFix::new),
            suggestions: diagnostic.suggestions.iter().map(|s| JsonSuggestion { title: &s.title, fix: JsonFix::new(&s.fix) }).collect(),
        }
    }
}

fn display(path: &Path, cwd: &Path) -> String {
    path.strip_prefix(cwd).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

/// `DXLINT_PROFILE_EVERY=<seconds>` with `--profile`: print the busiest
/// semantic queries while the run is still going (for runs that hang).
fn watch_every() -> Option<std::time::Duration> {
    let seconds: u64 = std::env::var("DXLINT_PROFILE_EVERY").ok()?.parse().ok()?;
    (seconds > 0).then(|| std::time::Duration::from_secs(seconds))
}

fn watch(linter: &Linter, profile: &crate::engine::Profile, every: std::time::Duration, working: &std::sync::atomic::AtomicUsize) {
    let attribute = |index: usize| u16::try_from(index).ok()
        .and_then(|index| linter.attrs.definition(index)).map_or_else(|| index.to_string(), |(name, _)| name.to_string());
    let tick = std::time::Duration::from_millis(100);
    let mut waited = std::time::Duration::ZERO;
    while working.load(std::sync::atomic::Ordering::Relaxed) > 0 {
        std::thread::sleep(tick);
        waited += tick;
        if waited >= every {
            waited = std::time::Duration::ZERO;
            eprintln!("{}", crate::engine::profile::watch_line(profile, attribute));
        }
    }
}

/// `--progress`: every `every`, the files done so far, while `running`.
fn progress(every: std::time::Duration, total: usize, done: &std::sync::atomic::AtomicUsize, running: impl Fn() -> bool) {
    let started = std::time::Instant::now();
    let tick = std::time::Duration::from_millis(100);
    let mut waited = std::time::Duration::ZERO;
    while running() {
        std::thread::sleep(tick);
        waited += tick;
        if waited >= every {
            waited = std::time::Duration::ZERO;
            eprintln!("dxlint: {} of {total} files after {} s", done.load(std::sync::atomic::Ordering::Relaxed), started.elapsed().as_secs());
        }
    }
}

/// Items tagged with their place in a sequence, released in that order as
/// soon as each one's predecessors are.
pub(super) fn in_order<T>(tagged: impl IntoIterator<Item = (usize, T)>) -> impl Iterator<Item = T> {
    let mut tagged = tagged.into_iter();
    let mut waiting = std::collections::BTreeMap::new();
    let mut due = 0;
    std::iter::from_fn(move || loop {
        if let Some(item) = waiting.remove(&due) {
            due += 1;
            return Some(item);
        }
        let (index, item) = tagged.next()?;
        waiting.insert(index, item);
    })
}

/// Walks `roots`, leaving out `.git` and every entry `keep` refuses.
pub(super) fn walker(roots: &[PathBuf], jobs: usize, keep: impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static) -> WalkBuilder {
    let mut walker = WalkBuilder::new(&roots[0]);
    for root in &roots[1..] { walker.add(root); }
    walker.hidden(false).threads(jobs).filter_entry(move |entry| entry.file_name() != ".git" && keep(entry));
    walker
}

/// The order to lint `queue` in, by place in it. A run's peak is what has
/// piled up so far plus one file, so one worker takes the giants while little
/// has. Several would hold them all at once, which costs more than the pile.
fn lint_order(queue: &[(u64, PathBuf)], threads: usize) -> Vec<usize> {
    const GIANT: u64 = 256 * 1024;
    let mut order: Vec<usize> = (0..queue.len()).collect();
    if threads == 1 { order.sort_by_key(|&index| queue[index].0 < GIANT) }
    order
}

/// Checks the cache for `path` without linting it: returns `Ok(Msg)` on a hit
/// or read/UTF-8 error, or `Err((rel, text))` when the file needs linting.
fn check_cache(linter: &Linter, run: &LintRun<'_>, cache: &Cache, size: u64, path: &Path) -> Result<Msg, (String, String)> {
    let result = |text: String, diags: Vec<Diagnostic>| {
        let size = text.len();
        FileResult { path: path.to_path_buf(), text, size, diags, fixed: 0, preview: None, unwritten: None }
    };
    let rel = linter.relative(path).to_string_lossy().replace('\\', "/");
    if reads::buffer(path).is_none() {
        let fast = {
            let _timed = crate::engine::timing::enter(crate::engine::timing::Phase::Cache);
            cache.unchanged_hit(linter, &rel, path)
        };
        if let Some(saved) = fast {
            if saved.diags.is_empty() {
                return Ok(Msg::File(FileResult {
                    path: path.to_path_buf(),
                    text: String::new(),
                    size: size as usize,
                    diags: Vec::new(),
                    fixed: 0,
                    preview: None,
                    unwritten: None,
                }));
            }
            return Ok(match std::fs::read(path) {
                Ok(bytes) => match String::from_utf8(bytes) {
                    Ok(text) => Msg::File(result(text, saved.diags)),
                    Err(_) => Msg::File(result(String::new(), Vec::new())),
                },
                Err(e) => Msg::Error(path.to_path_buf(), e.to_string()),
            });
        }
    }
    let text = if let Some(text) = reads::buffer(path) {
        text.to_string()
    } else if let Some(text) = run.cached_text(path) {
        text.to_string()
    } else {
        match std::fs::read(path) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(t) => t,
                Err(_) => return Ok(Msg::File(result(String::new(), Vec::new()))),
            },
            Err(e) => return Ok(Msg::Error(path.to_path_buf(), e.to_string())),
        }
    };
    let saved = {
        let _timed = crate::engine::timing::enter(crate::engine::timing::Phase::Cache);
        cache.result(run, linter, &rel, path, &text)
    };
    if let Some(saved) = saved {
        return Ok(Msg::File(result(text, saved.diags)));
    }
    Err((rel, text))
}

/// Lints a file that missed the cache in [`check_cache`] using its already-read text.
fn lint_miss(run: &LintRun<'_>, cache: &Cache, rel: &str, path: PathBuf, text: String) -> Msg {
    let (linted, reads) = run.lint_tracked(&path, &text);
    cache.store(run.linter(), rel, &text, &linted, reads.into());
    let size = text.len();
    Msg::File(FileResult { path, text, size, diags: linted.diags, fixed: 0, preview: None, unwritten: None })
}

/// What every lint worker shares: the commands' lanes, the queue, where
/// results go and the progress counts.
struct Pool<'p> {
    lanes: &'p crate::engine::commands::Lanes,
    queue: &'p [(u64, PathBuf)],
    tx: &'p mpsc::Sender<(usize, Msg)>,
    working: &'p std::sync::atomic::AtomicUsize,
    done: &'p std::sync::atomic::AtomicUsize,
}

impl Pool<'_> {
    /// Runs `job` for each slot of `0..count` on up to `threads` workers
    /// (one stands aside while another waits on a command), sending each
    /// queue result it gives; `trim` trims a worker's heap now and then.
    fn run(&self, threads: usize, count: usize, trim: bool, job: impl Fn(usize) -> Option<(usize, Msg)> + Sync) {
        use std::sync::atomic::Ordering::Relaxed;
        let next = std::sync::atomic::AtomicUsize::new(0);
        let (next, job) = (&next, &job);
        std::thread::scope(|scope| {
            self.lanes.supervise(threads, || next.load(Relaxed) < count, || {
                self.working.fetch_add(1, Relaxed);
                let tx = self.tx.clone();
                std::thread::Builder::new().stack_size(crate::engine::WORKER_STACK).spawn_scoped(scope, move || {
                    let _lane = Lane(self.lanes);
                    let _pool = crate::alloc::own_pool();
                    for ran in 1usize.. {
                        if self.lanes.surplus(threads) { break }
                        let slot = next.fetch_add(1, Relaxed);
                        if slot >= count { break }
                        if let Some((index, msg)) = job(slot) {
                            if tx.send((index, msg)).is_err() { break }
                            self.done.fetch_add(1, Relaxed);
                            if crate::alloc::heap::files_on() {
                                let (now, peak) = crate::alloc::heap::stretch();
                                eprintln!("heapfile {} {} {}", peak / 1048576, now / 1048576, self.queue[index].1.display());
                            }
                        }
                        // A trim walks every page the pool holds: now and then.
                        if trim && ran % TRIM_EVERY == 0 { crate::alloc::trim() }
                    }
                    self.working.fetch_sub(1, Relaxed);
                }).expect("lint worker thread");
            });
        });
    }
}

/// Lints a whole project's queue while filing its index, each file once:
/// files reading no index first, then each group of files reading the same
/// indexes ("wave"), groups that file what others read first. Before a wave,
/// the indexes it reads are completed by filing them for the files not
/// linted yet (`index` rules only). Returns the index stats: time spent
/// completing, files filed for that, and how many of those afresh.
fn lint_in_waves(pool: &Pool<'_>, linter: &Linter, run: &LintRun<'_>, cache: Option<&Cache>, jobs: usize, threads: usize, needed: &[bool]) -> (std::time::Duration, usize, usize) {
    let queue = pool.queue;
    let mut first = Vec::new();
    let mut by_needs: crate::fx_hash::FxHashMap<Vec<usize>, Vec<usize>> = Default::default();
    for (index, (_, path)) in queue.iter().enumerate() {
        let needs = linter.file_needed_indexes(path, needed);
        if needs.is_empty() { first.push(index) } else { by_needs.entry(needs).or_default().push(index) }
    }
    let mut waves: Vec<(Vec<usize>, Vec<usize>)> = by_needs.into_iter().collect();
    let read: crate::fx_hash::FxHashSet<usize> = waves.iter().flat_map(|(needs, _)| needs.iter().copied()).collect();
    // Whether a wave files an index another wave reads: it goes first, so
    // that index is mostly filed by linting rather than completed.
    let files_for_others = |needs: &[usize], files: &[usize]| -> bool {
        let others: Vec<bool> = (0..linter.rules.len()).map(|i| read.contains(&i) && !needs.contains(&i)).collect();
        others.contains(&true) && files.iter().any(|&index| linter.any_rule_applies(&linter.relative(&queue[index].1), &others))
    };
    let mut keyed: Vec<(bool, (Vec<usize>, Vec<usize>))> = waves.drain(..).map(|wave| (files_for_others(&wave.0, &wave.1), wave)).collect();
    keyed.sort_by(|(a_first, a), (b_first, b)| b_first.cmp(a_first).then_with(|| a.1.len().cmp(&b.1.len())).then_with(|| a.0.cmp(&b.0)));
    let waves: Vec<(Vec<usize>, Vec<usize>)> = keyed.into_iter().map(|(_, wave)| wave).collect();

    fn named<'l>(linter: &'l Linter, mask: impl Fn(usize) -> bool) -> Vec<&'l str> {
        linter.rules.iter().enumerate().filter(|&(i, _)| mask(i)).map(|(_, rule)| rule.name.as_str()).collect()
    }
    let names = |mask: &dyn Fn(usize) -> bool| named(linter, mask);
    let mut completed = vec![false; linter.rules.len()];
    let builder = std::sync::Mutex::new(crate::engine::index_answers::Builder::new(&linter.root));
    let building = || builder.lock().expect("index builder");
    let (mut spent, mut filed, mut afresh) = (std::time::Duration::ZERO, 0usize, 0usize);
    let lint_wave = |files: &[usize], completed: &[bool]| {
        let collecting = names(&|i| needed[i] && !completed[i]);
        let items: Vec<(u64, PathBuf)> = files.iter().map(|&index| queue[index].clone()).collect();
        let order = lint_order(&items, threads);
        pool.run(threads, order.len(), true, |slot| {
            let index = files[order[slot]];
            let (size, path) = &queue[index];
            let (msg, found) = crate::engine::timing::file(|| lint_file(linter, run, cache, *size, path, false, false));
            let kept: Vec<Filed> = found.into_iter().filter(|f| collecting.contains(&f.index.as_str())).collect();
            if !kept.is_empty() { building().add(path, &kept) }
            Some((index, msg))
        });
    };
    lint_wave(&first, &completed);
    for (at, (needs, files)) in waves.iter().enumerate() {
        let missing: Vec<bool> = (0..linter.rules.len()).map(|i| needs.contains(&i) && !completed[i]).collect();
        if missing.contains(&true) {
            let began = Instant::now();
            let unlinted: Vec<PathBuf> = waves[at..].iter().flat_map(|(_, files)| files.iter())
                .map(|&index| queue[index].1.clone())
                .filter(|path| linter.any_rule_applies(&linter.relative(path), &missing))
                .collect();
            filed += unlinted.len();
            let stale: Vec<PathBuf> = match cache {
                Some(cache) => {
                    let filing = names(&|i| missing[i]);
                    unlinted.into_iter().filter(|path| {
                        let rel = linter.relative(path).to_string_lossy().replace('\\', "/");
                        match cache.kept_filing_diags(linter, &rel, path, &filing) {
                            Some(diags) => { building().add_diagnostics(path, diags, &filing); false }
                            None => true,
                        }
                    }).collect()
                }
                None => unlinted,
            };
            afresh += stale.len();
            if !stale.is_empty() {
                let _pool = crate::alloc::own_pool();
                run.set_rule_jobs((jobs / jobs.min(stale.len()).max(1)).max(1));
                linter.file_each_only_in(run, jobs, stale, &missing, |path, _, _, _, found| building().add(&path, &found));
                run.set_rule_jobs((jobs / threads).max(1));
            }
            for (done, &now) in completed.iter_mut().zip(&missing) { *done |= now }
            spent += began.elapsed();
        }
        let index = if at + 1 == waves.len() {
            std::mem::replace(&mut *building(), crate::engine::index_answers::Builder::new(&linter.root)).finish()
        } else {
            building().snapshot_indexes(&names(&|i| needs.contains(&i)))
        };
        linter.set_index(index);
        lint_wave(files, &completed);
    }
    (spent, filed, afresh)
}

/// Lints `path` (or takes its cached result), with the index filings that
/// lint made; a `--fix` run hands back none.
fn lint_file(linter: &Linter, run: &LintRun<'_>, cache: Option<&Cache>, size: u64, path: &Path, fix: bool, preview: bool) -> (Msg, Vec<Filed>) {
    let result = |text: String, diags: Vec<Diagnostic>| {
        let size = text.len();
        FileResult { path: path.to_path_buf(), text, size, diags, fixed: 0, preview: None, unwritten: None }
    };
    let rel = linter.relative(path).to_string_lossy().replace('\\', "/");
    if !fix && !preview && reads::buffer(path).is_none() {
        let fast = {
            let _timed = crate::engine::timing::enter(crate::engine::timing::Phase::Cache);
            cache.and_then(|c| c.unchanged_hit(linter, &rel, path))
        };
        if let Some(saved) = fast {
            if saved.diags.is_empty() {
                return (Msg::File(FileResult {
                    path: path.to_path_buf(),
                    text: String::new(),
                    size: size as usize,
                    diags: Vec::new(),
                    fixed: 0,
                    preview: None,
                    unwritten: None,
                }), saved.filed);
            }
            let msg = match std::fs::read(path) {
                Ok(bytes) => match String::from_utf8(bytes) {
                    Ok(text) => Msg::File(result(text, saved.diags)),
                    Err(_) => Msg::File(result(String::new(), Vec::new())),
                },
                Err(e) => Msg::Error(path.to_path_buf(), e.to_string()),
            };
            return (msg, saved.filed);
        }
    }
    let text = if let Some(text) = reads::buffer(path) {
        text.to_string()
    } else if let Some(text) = run.cached_text(path) {
        text.to_string()
    } else {
        match std::fs::read(path) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(t) => t,
                Err(_) => return (Msg::File(result(String::new(), Vec::new())), Vec::new()),
            },
            Err(e) => return (Msg::Error(path.to_path_buf(), e.to_string()), Vec::new()),
        }
    };
    // With `--fix`, a cached result only saves work when there is nothing
    // to fix.
    let saved = {
        let _timed = crate::engine::timing::enter(crate::engine::timing::Phase::Cache);
        cache.and_then(|c| if fix { c.lookup(linter, &rel, &text) } else { c.result(run, linter, &rel, path, &text) })
    };
    if let Some(saved) = saved {
        if !fix || saved.diags.iter().all(|d| d.fix.is_none()) {
            return (Msg::File(result(text, saved.diags)), if fix { Vec::new() } else { saved.filed });
        }
    }
    if !fix {
        let linted = match cache {
            Some(cache) => {
                let (linted, reads) = run.lint_tracked(path, &text);
                cache.store(run.linter(), &rel, &text, &linted, reads.into());
                linted
            }
            None => run.linted(path, &text),
        };
        let preview = preview.then(|| linter.fix_pass(path, &text, &linted.diags));
        return (Msg::File(FileResult { preview, ..result(text, linted.diags) }), linted.filed);
    }
    let fixed = run.fix(path, &text, Moves::Follow);
    let changed = fixed.applied > 0 && (fixed.text != text || fixed.moved.is_some());
    let unwritten = changed.then(|| Unwritten { text, found: fixed.found, moved: fixed.moved });
    (Msg::File(FileResult { fixed: if changed { fixed.applied } else { 0 }, unwritten, ..result(fixed.text, fixed.remaining) }), Vec::new())
}

/// Writes what `--fix` changed, once every file is done ([`writes::commit`]),
/// and gives the results back for reporting: files whose fixes stay
/// unwritten read as they were given, with the problems found there.
fn write_fixes(output: &mut Output<'_>, root: &Path, args: &LintArgs, mut fixed: Vec<FileResult>, tally: &mut Tally) -> Vec<FileResult> {
    if fixed.is_empty() {
        return fixed;
    }
    let cwd = output.cwd;
    let moved = |r: &FileResult| r.unwritten.as_ref().and_then(|before| before.moved.clone());
    if args.claimed || args.unclaimed {
        let keeps = |state: State| state == State::Ignored || (args.claimed && state == State::Claimed) || (args.unclaimed && state == State::Unclaimed);
        let paths: Vec<PathBuf> = fixed.iter().flat_map(|r| std::iter::once(r.path.clone()).chain(moved(r))).collect();
        let states = match super::workbench::check(root, &paths) {
            Ok(states) => states,
            Err(error) => {
                render::error(output, &format!("fixes not written: {error}"));
                tally.failed = true;
                fixed.iter_mut().for_each(FileResult::unfixed);
                return fixed;
            }
        };
        let mut states = states.into_iter();
        let mut left = Vec::new();
        for r in &mut fixed {
            let source = states.next().flatten();
            let target = if moved(r).is_some() { states.next().flatten() } else { source };
            if !(source.is_some_and(keeps) && target.is_some_and(State::writable)) {
                let why = source.map_or("in a state this dxlint does not know", State::name);
                left.push(format!("{} ({why})", display(&r.path, cwd)));
                r.unfixed();
            }
        }
        if !left.is_empty() {
            render::note(output, &format!("left {} unfixed: {}", plural(left.len(), "file"), left.join(", ")));
        }
    }
    let changes: Vec<Change> = fixed.iter().filter(|r| r.unwritten.is_some()).map(|r| Change { path: r.path.clone(), moved: moved(r), text: r.text.clone() }).collect();
    let (changes, mut refused) = writes::movable(changes);
    match writes::commit(root, &changes) {
        Ok(failed) => refused.extend(failed),
        Err(error) => {
            render::error(output, &format!("fixes not written: {error}"));
            tally.failed = true;
            fixed.iter_mut().for_each(FileResult::unfixed);
            return fixed;
        }
    }
    for Refused { path, why } in &refused {
        render::error(output, &format!("{}: {why}", display(path, cwd)));
        tally.failed = true;
        if let Some(r) = fixed.iter_mut().find(|r| &r.path == path) {
            r.unfixed();
        }
    }
    for r in &mut fixed {
        if let Some(to) = r.unwritten.take().and_then(|before| before.moved) {
            render::note(output, &format!("moved {} to {}", display(&r.path, cwd), display(&to, cwd)));
            r.path = to;
        }
    }
    fixed
}

fn plural(count: usize, word: &str) -> String {
    format!("{count} {word}{}", if count == 1 { "" } else { "s" })
}

pub(super) fn run(output: &mut Output<'_>, args: LintArgs, config: &ConfigArg, sources: Option<&Sources>) -> u8 {
    let _pool = crate::alloc::own_pool();
    let mut stdout = std::io::BufWriter::with_capacity(1 << 16, &mut *output.stdout);
    let mut buffered = Output { cwd: output.cwd, stdout: &mut stdout, stderr: &mut *output.stderr };
    let code = lint(&mut buffered, args, config, sources);
    let _ = buffered.stdout.flush();
    code
}

/// What a run found, summed over every config it linted with.
struct Tally {
    errors: usize,
    warnings: usize,
    other: usize,
    fixable: usize,
    fixed: usize,
    files: usize,
    failed: bool,
    config_ok: bool,
    /// Whether this run's directory listings may be kept for the next run
    /// ([`QuickAsk`]) to vouch for unchanged files, leaving the cache with `left`.
    keep_quick: bool,
    /// Whether this run's printed output may be replayed directly without
    /// opening the cache (false when commands are declared).
    keep_output: bool,
    left: Option<u64>,
}

impl Tally {
    fn new() -> Self {
        Tally { errors: 0, warnings: 0, other: 0, fixable: 0, fixed: 0, files: 0, failed: false, config_ok: true, keep_quick: true, keep_output: true, left: None }
    }

    /// The summary line, and the exit code: a broken config still lints
    /// with what built, but never passes.
    fn finish(&self, output: &mut Output<'_>, format: Format) -> u8 {
        if format == Format::Human {
            if self.fixed > 0 {
                output.out(format_args!("fixed {} problem{}", self.fixed, if self.fixed == 1 { "" } else { "s" }));
            }
            render::summary(output, self.errors, self.warnings, self.other, self.fixable, self.files);
        }
        let _ = output.stdout.flush();
        if !self.config_ok {
            2
        } else if self.failed || self.errors > 0 {
            1
        } else {
            0
        }
    }
}

/// Which files one config lints.
struct Scope<'a> {
    roots: Vec<PathBuf>,
    /// Every path named on the command line: nested projects inside them
    /// are linted by their own config, so skipping them says nothing.
    named: &'a [PathBuf],
    /// The whole project, so the cache forgets files that are gone.
    whole: bool,
    /// The files under `roots`, walked before the config was built.
    walked: Option<Walked>,
    /// The process ends after this, so what the run holds need not be freed.
    exiting: bool,
    /// Directories unchanged since the run that saved the cache.
    unchanged: Option<Arc<cache::Unchanged>>,
}

/// A config to lint with: its named roots (`None`: its whole project), and
/// the nested configs between it and those roots, which fold into it.
struct Configured {
    config: PathBuf,
    roots: Option<Vec<PathBuf>>,
    between: Vec<PathBuf>,
}

/// Each named path is linted with the config that loads its nearest `.dx`
/// (or `--config`, standing in for its folder's): a nested config folding
/// into an ancestor is linted as part of it, so a file gets the same config
/// as in the editor. `None` roots: the whole project of the current
/// directory's config.
fn configs(output: &mut Output<'_>, paths: &[PathBuf], arg: &ConfigArg) -> Result<Vec<Configured>, u8> {
    if paths.is_empty() {
        if let Some(config) = &arg.config {
            return Ok(vec![Configured { config: normalize_path(&output.cwd.join(config)), roots: None, between: Vec::new() }]);
        }
        return match crate::config::find(output.cwd) {
            Some(nearest) => {
                // A folding config's folder is linted as part of the config it folds into.
                let (config, between) = crate::config::loader(&nearest, &crate::config::source::Disk);
                let roots = (config != nearest).then(|| vec![nearest.parent().map(Path::to_path_buf).unwrap_or_default()]);
                Ok(vec![Configured { config, roots, between }])
            }
            None => {
                render::error(output, &crate::config::not_found_message());
                Err(2)
            }
        };
    }
    let mut by_config: std::collections::BTreeMap<PathBuf, (Vec<PathBuf>, Vec<PathBuf>)> = std::collections::BTreeMap::new();
    for path in paths {
        let full = normalize_path(&output.cwd.join(path));
        let dir = if full.is_dir() { full.as_path() } else { full.parent().unwrap_or(&full) };
        let Some((config, between)) = super::root_config(arg, output.cwd, dir) else {
            render::error(output, &format!("{}: {}", path.display(), crate::config::not_found_message()));
            return Err(2);
        };
        let entry = by_config.entry(config).or_default();
        entry.0.push(full);
        for config in between {
            if !entry.1.contains(&config) { entry.1.push(config) }
        }
    }
    Ok(by_config.into_iter().map(|(config, (roots, between))| Configured { config, roots: Some(roots), between }).collect())
}

fn lint(output: &mut Output<'_>, args: LintArgs, config: &ConfigArg, sources: Option<&Sources>) -> u8 {
    let started = Instant::now();
    let started_wall = std::time::SystemTime::now();
    if std::env::var_os("DXLINT_SYNTAX_PHASES").is_some() {
        crate::grammar::syntax::set_phase_profiling(true);
    }
    if sources.is_some() {
        super::building_one_config();
        let mut project = match load_for_lint(output, config) {
            Ok(project) => project,
            Err(code) => return code,
        };
        return prepared(output, args, &mut project, sources, started);
    }
    let configs = match configs(output, &args.paths, config) {
        Ok(configs) => configs,
        Err(code) => return code,
    };
    let named: Vec<PathBuf> = args.paths.iter().map(|p| normalize_path(&output.cwd.join(p))).collect();
    let Some(ask) = QuickAsk::new(output.cwd, &args, &configs, &named, started_wall) else {
        return lint_configs(output, &args, configs, &named, None, started).0;
    };
    let mut listed = Listings::default();
    let unchanged = match ask.replay(output, args.stats, started, &mut listed) {
        Replay::Done(code) => return code,
        Replay::Unchanged(unchanged) => Some(Arc::new(unchanged)),
        Replay::Unknown => None,
    };
    let whole = configs.iter().all(|configured| configured.roots.is_none());
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let (code, left, keep_output) = {
        let mut out = Tee { inner: &mut *output.stdout, kept: &mut stdout };
        let mut err = Tee { inner: &mut *output.stderr, kept: &mut stderr };
        let mut teed = Output { cwd: output.cwd, stdout: &mut out, stderr: &mut err };
        lint_configs(&mut teed, &args, configs, &named, unchanged, started)
    };
    if let Some(left) = left {
        // Timings and progress differ run to run: their output isn't kept.
        let printed = (keep_output && stderr.is_empty() && !args.stats && args.progress.is_none()).then_some((code, stdout, stderr));
        ask.keep(left, whole, printed, listed);
    }
    code
}

/// Directories as a run listed them before it read anything, with whether
/// that listing tells files' lengths and times.
type Listings = crate::fx_hash::FxHashMap<PathBuf, (bool, Vec<reads::Listed>)>;

/// What a run's kept predecessor offers it.
enum Replay {
    /// Its output, printed again: the run's exit code.
    Done(u8),
    /// The directories unchanged since it, vouching for its saved results.
    Unchanged(cache::Unchanged),
    Unknown,
}

/// What a run printed, kept as it goes through.
struct Tee<'a> {
    inner: &'a mut dyn Write,
    kept: &'a mut Vec<u8>,
}

impl Write for Tee<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.kept.extend_from_slice(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// A lint run that may print what an earlier, identical one did, while
/// nothing that run read changed ([`cache::Quick`]): one config, the whole
/// of it read from disk (no Workbench view, no `--sources`), nothing written.
struct QuickAsk {
    root: PathBuf,
    key: u64,
    /// Before anything was read: a file modified since may have been read
    /// before it changed.
    started: std::time::SystemTime,
    /// Single files a run depends on outside its directories: ignore files
    /// and configs above the project, git's global excludes; and their
    /// stamp before the run read them.
    paths: Vec<PathBuf>,
    paths_stamp: u64,
}

impl QuickAsk {
    fn new(cwd: &Path, args: &LintArgs, configs: &[Configured], named: &[PathBuf], started: std::time::SystemTime) -> Option<QuickAsk> {
        let [Configured { config, roots, between }] = configs else { return None };
        let writes = args.fix || args.fix_preview || args.claimed || args.unclaimed;
        let unkept = args.no_cache || args.profile || args.semantic_budget.is_some();
        let overlaid = std::env::var_os("DXLINT_OVERLAY").is_some();
        if writes || unkept || overlaid || (super::workbench::active() && !args.no_workbench_view) { return None }
        let root = config.parent()?.to_path_buf();
        // Diagnostics that only print more leave the results alone.
        const DIAGNOSTICS: [&str; 7] = ["DXLINT_SAMPLE", "DXLINT_HEAP", "DXLINT_QUICK_WHY", "DXLINT_RELINT_WHY", "DXLINT_WORK", "DXLINT_SYNTAX_PHASES", "DXLINT_CACHE_DIR"];
        let mut env: Vec<(String, String)> = std::env::vars()
            .filter(|(name, _)| name.starts_with("DXLINT_") && !DIAGNOSTICS.iter().any(|prefix| name.starts_with(prefix))).collect();
        env.sort_unstable();
        let key = cache::Quick::key(&(cwd, config, roots, between, named, args.format == Format::Jsonl, env));
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from);
        let mut paths: Vec<PathBuf> = root.ancestors().chain(cwd.ancestors())
            .flat_map(|dir| [".gitignore", ".ignore", ".git", ".git/info/exclude"].map(|name| dir.join(name)))
            .chain(root.ancestors().chain(cwd.ancestors()).filter(|dir| *dir != root).map(|dir| dir.join(crate::config::CONFIG_NAME)))
            .chain(home.iter().flat_map(|home| [".gitconfig", ".config/git/ignore", ".config/git/config"].map(|name| home.join(name))))
            .collect();
        paths.sort_unstable();
        paths.dedup();
        let paths_stamp = reads::paths_stamp(&paths);
        Some(QuickAsk { root, key, started, paths, paths_stamp })
    }

    /// Prints the kept run when nothing it consulted changed, else says
    /// which of its directories still list as it left them.
    fn replay(&self, output: &mut Output<'_>, stats: bool, started: Instant, listed: &mut Listings) -> Replay {
        let why = std::env::var_os("DXLINT_QUICK_WHY").is_some();
        let Some(kept) = cache::Quick::read(&self.root).filter(|kept| kept.key == self.key && kept.paths == self.paths) else { return Replay::Unknown };
        // A variable a command read changed: its runs and whatever read them
        // answer again, so neither the output nor the listings vouch.
        if let Some((name, _)) = kept.env.iter().find(|(name, hash)| reads::env_hash(name) != *hash) {
            if why { eprintln!("kept run not replayed: environment variable {name} changed") }
            return Replay::Unknown;
        }
        let consulted = kept.consulted();
        let Some((now, _)) = cache::Quick::listings_now(&consulted, false) else { return Replay::Unknown };
        listed.extend(consulted.into_iter().zip(&now).map(|((dir, read), listing)| (dir, (read, listing.clone()))));
        let paths_changed = self.paths_stamp != kept.paths_stamp;
        if paths_changed && why {
            eprintln!("kept run output not replayed: an ignore file or a config above the project changed");
        }
        let moved = kept.dirs.iter().zip(&now).filter(|((_, _, then), now)| then != *now).count();
        if !paths_changed {
            if let Some((code, stdout, stderr)) = kept.output.as_ref().filter(|_| moved == 0) {
                if output.stdout.write_all(stdout).and_then(|()| output.stderr.write_all(stderr)).is_ok() {
                    let _ = output.stdout.flush();
                    if stats {
                        output.err(format_args!("nothing changed since the last run ({} directories listed): its output again, in {:.1} ms", kept.dirs.len(), started.elapsed().as_secs_f64() * 1000.0));
                    }
                    return Replay::Done(*code);
                }
            }
        }
        if why {
            eprintln!("kept run: {moved} of {} directories changed", kept.dirs.len());
            for ((dir, read, then), now) in kept.dirs.iter().zip(&now).filter(|((_, _, then), now)| then != *now).take(10) {
                let gone = then.iter().find(|entry| !now.contains(entry));
                let came = now.iter().find(|entry| !then.contains(entry));
                eprintln!("  {} (read {read}): was {gone:?}, now {came:?}", dir.display());
            }
        }
        if !kept.whole { return Replay::Unknown }
        let mut unchanged = cache::Unchanged::between(&kept, &now);
        if paths_changed { unchanged = unchanged.with_ignores_changed(); }
        // This run relies on their entries as the kept one did.
        reads::touch_again(&kept.consulted());
        Replay::Unchanged(unchanged)
    }

    /// Keeps this run, stamped by every directory it consulted: as listed
    /// before the run read anything where it was (a change since then shows
    /// next time), else as listed now, unless a file there changed while it
    /// ran.
    fn keep(self, left: u64, whole: bool, output: Option<(u8, Vec<u8>, Vec<u8>)>, mut listed: Listings) {
        let consulted = reads::touched_dirs();
        let why = std::env::var_os("DXLINT_QUICK_WHY").is_some();
        // A listing without lengths and times can't stand for a directory read.
        let before = |(dir, read): &(PathBuf, bool)| listed.get(dir).is_some_and(|(was, _)| *was || !read);
        let fresh: Vec<(PathBuf, bool)> = consulted.iter().filter(|dir| !before(dir)).cloned().collect();
        let Some((now, (newest, file))) = cache::Quick::listings_now(&fresh, true) else {
            if why { eprintln!("run not kept: an entry of a directory it read can't be read") }
            return;
        };
        if newest >= self.started {
            if why { eprintln!("run not kept: {} changed while it ran", file.display()) }
            return;
        }
        let mut now: crate::fx_hash::FxHashMap<PathBuf, Vec<reads::Listed>> = fresh.into_iter().map(|(dir, _)| dir).zip(now).collect();
        let dirs = consulted.into_iter().filter_map(|(dir, read)| match now.remove(&dir) {
            Some(listing) => Some((dir, read, listing)),
            None => listed.remove(&dir).map(|(was, listing)| (dir, was, listing)),
        }).collect();
        let kept = cache::Quick { key: self.key, dirs, paths: self.paths, paths_stamp: self.paths_stamp, env: reads::env_reads(), whole, output };
        // Best effort: without it the next run checks its saved results.
        let _ = kept.save(&self.root, left);
    }
}

fn lint_configs(output: &mut Output<'_>, args: &LintArgs, configs: Vec<Configured>, named: &[PathBuf], unchanged: Option<Arc<cache::Unchanged>>, started: Instant) -> (u8, Option<u64>, bool) {
    if configs.len() == 1 {
        super::building_one_config();
    }
    let jobs = args.jobs.map_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()), |n| n.get());
    // In a Workbench agent's shell, read the arc view while configs load.
    let mut view = (super::workbench::active() && !args.no_workbench_view).then(|| super::workbench::start(output.cwd.to_path_buf()));
    let mut tally = Tally::new();
    let mut remaining = configs.len();
    for Configured { config: path, roots, between } in configs {
        remaining -= 1;
        let whole = roots.is_none();
        let roots = roots.unwrap_or_else(|| vec![path.parent().map(Path::to_path_buf).unwrap_or_default()]);
        // The walk comes between reading and building the config: it skips
        // what the config ignores, and the nested configs it finds may fold
        // into this one, which is then built once with them.
        let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
        if args.fix {
            super::fix_config(output, &path, &base);
        }
        let mut walked = None;
        let nested = |ignores: &crate::path_globs::PathGlobs| {
            let mut found = walk(&roots, jobs, &base, ignores);
            for config in &between {
                if !found.nested.contains(config) { found.nested.push(config.clone()) }
            }
            let nested = found.nested.clone();
            walked = Some(found);
            nested
        };
        let loaded = super::load_tree_with(output, &path, nested, None, crate::engine::Purpose::Lint);
        if let Some(handle) = view.take() {
            match handle.join().unwrap_or_else(|_| Err("reading it panicked".into())) {
                Ok(found) => super::workbench::apply(&found),
                Err(error) => render::error(output, &format!("workbench view not applied ({error}); linting the files on disk")),
            }
        }
        // A config file another thread holds: read it again as the view has it.
        let config_held = loaded.as_ref().is_ok_and(|(project, _)| project.linter.sources.files()
            .any(|(_, file)| file.path.as_deref().is_some_and(super::workbench::holds)));
        let loaded = if config_held {
            let nested = walked.as_ref().map(|w| w.nested.clone()).unwrap_or_default();
            super::load_tree_with(output, &path, |_| nested, None, crate::engine::Purpose::Lint)
        } else {
            loaded
        };
        let (mut project, folded) = match loaded {
            Ok(project) => project,
            Err(_) => {
                tally.config_ok = false;
                continue;
            }
        };
        let walked = walked.map(|walked| Walked { folded, ..walked });
        // The process ends after the last config: freeing all it holds would
        // only be work. Tests go on running in this process.
        let exiting = !cfg!(test) && remaining == 0;
        lint_project(output, args, &mut project, None, Scope { roots, named, whole, walked, exiting, unchanged: unchanged.clone() }, started, &mut tally);
        if exiting { std::mem::forget(project) }
    }
    (tally.finish(output, args.format), tally.left.filter(|_| tally.keep_quick), tally.keep_output)
}

/// A lint worker's place in its pool, given up however the worker ends.
struct Lane<'l>(&'l crate::engine::commands::Lanes);

impl Drop for Lane<'_> {
    fn drop(&mut self) {
        self.0.left();
    }
}

/// What a walk found before any config was built: every file (with its
/// size) and the nested configs, and after loading, which of them folded.
pub(super) struct Walked {
    files: Vec<(u64, PathBuf)>,
    /// Each file's length and modified time as the walk listed it
    /// ([`crate::engine::kept_index::ticks`]).
    pub(super) stamps: crate::fx_hash::FxHashMap<PathBuf, (u64, u64)>,
    pub(super) nested: Vec<PathBuf>,
    pub(super) folded: Vec<PathBuf>,
}

/// The walked files `linter` lints, and the outermost folders skipped as
/// projects of their own.
pub(super) fn lintable(linter: &Linter, walked: Walked, explicit: &[PathBuf]) -> (Vec<(u64, PathBuf)>, Vec<PathBuf>) {
    let Walked { files, nested, folded, .. } = walked;
    // A folder with its own `.dx` below a root is another project, unless
    // that config folded into this one.
    let apart: Vec<&Path> = nested.iter().filter(|c| !folded.contains(c)).filter_map(|c| c.parent()).collect();
    let outermost: Vec<PathBuf> = apart.iter().filter(|dir| !apart.iter().any(|other| other != *dir && dir.starts_with(other))).map(|dir| dir.to_path_buf()).collect();
    let files = files.into_iter().filter(|(_, path)| {
        // Explicitly named files are linted even if ignored by git; files a
        // Workbench view lacks are not there at all.
        !apart.iter().any(|dir| path.starts_with(dir))
            && !matches!(reads::overlaid(&normalize_path(path)), Some(None))
            && (linter.wants(path) || (explicit.iter().any(|e| e == path) && !linter.is_ignored(path)))
    }).collect();
    (files, outermost)
}

/// Every file under `roots`, minus folders the config at `base` ignores
/// (named roots are walked whatever it ignores).
pub(super) fn walk(roots: &[PathBuf], jobs: usize, base: &Path, ignores: &crate::path_globs::PathGlobs) -> Walked {
    let found: std::sync::Mutex<Vec<(u64, u64, PathBuf)>> = std::sync::Mutex::default();
    let (folder, ignores) = (base.to_path_buf(), ignores.clone());
    for root in roots {
        let dir = if root.is_dir() { root } else { root.parent().unwrap_or(root) };
        reads::touch_dir(dir);
        reads::touch_walk_root(dir);
    }
    walker(roots, jobs, move |entry| {
        entry.depth() == 0 || !entry.file_type().is_some_and(|t| t.is_dir())
            || entry.path().strip_prefix(&folder).map_or(true, |rel| !ignores.matches(rel))
    }).build_parallel().run(|| {
        let found = &found;
        Box::new(move |entry| {
            let Ok(entry) = entry else { return WalkState::Continue };
            if entry.file_type().is_some_and(|t| t.is_dir()) { reads::touch_dir(entry.path()) }
            if entry.file_type().is_some_and(|t| t.is_file()) {
                let metadata = entry.metadata().ok();
                let size = metadata.as_ref().map_or(0, std::fs::Metadata::len);
                let modified = metadata.and_then(|m| m.modified().ok()).map_or(0, crate::engine::kept_index::ticks);
                found.lock().expect("file list").push((size, modified, entry.path().to_path_buf()));
            }
            WalkState::Continue
        })
    });
    // Named roots may lie inside each other (`dxlint . sub`): each file once.
    let mut found = found.into_inner().expect("file list");
    found.sort_unstable_by(|a, b| a.2.cmp(&b.2));
    found.dedup_by(|a, b| a.2 == b.2);
    let stamps = found.iter().map(|(size, modified, path)| (path.clone(), (*size, *modified))).collect();
    let files: Vec<(u64, PathBuf)> = found.into_iter().map(|(size, _, path)| (size, path)).collect();
    let mut nested: Vec<PathBuf> = files.iter().map(|(_, path)| path)
        .filter(|path| path.file_name().is_some_and(|n| n == crate::config::CONFIG_NAME) && path.parent().is_some_and(|dir| dir != base && !roots.iter().any(|r| r == dir)))
        .map(|path| normalize_path(path))
        .collect();
    nested.sort();
    Walked { files, stamps, nested, folded: Vec::new() }
}

/// Sets the whole project's index before any lint reads it
/// ([`Linter::set_index`]), so no answer depends on which file is linted
/// first. `project`: a whole-project run's files; a run of some files walks
/// the project for them. A file whose saved lint still holds files what it
/// filed then ([`Cache::kept_filing_diags`]), so the index is what a run
/// without a cache builds; the rest run only their `index` rules in `run`,
/// kept for search. Returns how many files it filed, and how many afresh.
fn index_project(linter: &Linter, run: &LintRun<'_>, cache: Option<&Cache>, jobs: usize, project: Option<Vec<PathBuf>>, filing: &[bool]) -> (usize, usize) {
    if !filing.iter().any(|&on| on) {
        linter.set_index(crate::engine::index_answers::Builder::new(&linter.root).finish());
        return (0, 0);
    }
    let filing_all = linter.rules.iter().enumerate().all(|(i, rule)| !rule.files() || filing[i]);
    let filing_names: Vec<&str> = linter.rules.iter().enumerate().filter(|(i, _)| filing[*i]).map(|(_, rule)| rule.name.as_str()).collect();
    let files = project.unwrap_or_else(|| {
        let walked = walk(std::slice::from_ref(&linter.root), jobs, &linter.root, &crate::path_globs::PathGlobs::default());
        lintable(linter, walked, &[]).0.into_iter().map(|(_, path)| path).collect()
    });
    let files: Vec<PathBuf> = files.into_iter().filter(|path| linter.any_rule_applies(&linter.relative(path), filing)).collect();
    let filed = files.len();
    let mut builder = crate::engine::index_answers::Builder::new(&linter.root);
    let stale: Vec<PathBuf> = match cache {
        None => files,
        Some(cache) => {
            let chunk = files.len().div_ceil(jobs.max(1)).max(1);
            let parts: Vec<(crate::engine::index_answers::Builder<'_>, Vec<PathBuf>)> = std::thread::scope(|s| {
                let filing_names = &filing_names;
                let checks: Vec<_> = files.chunks(chunk).map(|chunk| {
                    std::thread::Builder::new().stack_size(crate::engine::WORKER_STACK).spawn_scoped(s, move || {
                        let _pool = crate::alloc::own_pool();
                        let mut local = crate::engine::index_answers::Builder::new(&linter.root);
                        let mut stale = Vec::new();
                        for path in chunk {
                            let rel = linter.relative(path).to_string_lossy().replace('\\', "/");
                            match cache.kept_filing_diags(linter, &rel, path, filing_names) {
                                Some(diags) => local.add_diagnostics(path, diags, filing_names),
                                None => stale.push(path.clone()),
                            }
                        }
                        (local, stale)
                    }).expect("index check thread")
                }).collect();
                checks.into_iter().map(|check| check.join().expect("index check")).collect()
            });
            let mut stale = Vec::new();
            for (local, chunk_stale) in parts {
                builder.merge(local);
                stale.extend(chunk_stale);
            }
            if index_check() {
                let kept: Vec<PathBuf> = files.into_iter().filter(|path| !stale.contains(path)).collect();
                check_kept_filings(linter, run, cache, jobs, kept, filing, &filing_names);
            }
            stale
        }
    };
    let afresh = stale.len();
    run.set_rule_jobs((jobs / jobs.min(afresh).max(1)).max(1));
    linter.file_each_only_in(run, jobs, stale, filing, |path, rel, content, _, filed| {
        if let Some(cache) = cache.filter(|_| filing_all) { cache.keep_filed(&rel, content, &filed) }
        builder.add(&path, &filed);
    });
    linter.set_index(builder.finish());
    (filed, afresh)
}

/// `DXLINT_INDEX_CHECK=1`: the index pass also files afresh every file whose
/// saved lint answered it, and reports each whose filings differ (a filing
/// that depends on how the run was shaped relints its readers once).
fn index_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DXLINT_INDEX_CHECK").is_some_and(|value| !value.is_empty()))
}

fn check_kept_filings(linter: &Linter, run: &LintRun<'_>, cache: &Cache, jobs: usize, kept: Vec<PathBuf>, filing: &[bool], filing_names: &[&str]) {
    use crate::engine::search::Filed;
    let rows = |filed: &[Filed]| -> Vec<String> {
        let mut rows: Vec<String> = filed.iter().map(|f| {
            let mut keys = f.keys.clone();
            keys.sort();
            format!("{} {}..{} {keys:?} {}", f.index, f.start, f.end, f.label)
        }).collect();
        rows.sort();
        rows
    };
    let saved: crate::fx_hash::FxHashMap<String, Vec<String>> = kept.iter().filter_map(|path| {
        let rel = linter.relative(path).to_string_lossy().replace('\\', "/");
        let diags = cache.kept_filing_diags(linter, &rel, path, filing_names)?;
        let filed: Vec<Filed> = diags.iter().filter(|diag| filing_names.contains(&diag.rule.as_str())).map(Filed::of).collect();
        Some((rel, rows(&filed)))
    }).collect();
    let mut differing = 0usize;
    linter.file_each_only_in(run, jobs, kept, filing, |_, rel, _, _, filed| {
        let rel = rel.replace('\\', "/");
        let (Some(saved), fresh) = (saved.get(&rel), rows(&filed)) else { return };
        if *saved == fresh { return }
        differing += 1;
        let only = |a: &[String], b: &[String]| a.iter().filter(|row| !b.contains(row)).cloned().collect::<Vec<_>>().join("; ");
        eprintln!("index check {rel}: saved only [{}] fresh only [{}]", only(saved, &fresh), only(&fresh, saved));
    });
    eprintln!("index check: {differing} of {} saved filings differ from fresh ones", saved.len());
}

/// One built project over its own root (conformance's packed sources).
pub(super) fn prepared(output: &mut Output<'_>, args: LintArgs, project: &mut Project, sources: Option<&Sources>, started: Instant) -> u8 {
    let mut tally = Tally::new();
    let roots = vec![project.linter.root.clone()];
    lint_project(output, &args, project, sources, Scope { roots, named: &[], whole: true, walked: None, exiting: false, unchanged: None }, started, &mut tally);
    tally.finish(output, args.format)
}

/// The folders a walk skipped for their own `.dx` that nobody named and the
/// config does not ignore.
fn skipped_note(output: &mut Output<'_>, linter: &Linter, skipped: Vec<PathBuf>, named: &[PathBuf]) {
    let mut shown: Vec<String> = skipped.into_iter()
        .filter(|dir| !linter.is_ignored(dir) && !named.iter().any(|path| path.starts_with(dir)))
        .map(|dir| display(&dir, output.cwd))
        .collect();
    if shown.is_empty() {
        return;
    }
    shown.sort();
    let (has, them) = if shown.len() == 1 { ("has", "it") } else { ("each has", "them") };
    render::note(output, &format!("skipped {} ({has} its own .dx; name {them} to lint {them} too)", shown.join(", ")));
}

fn lint_project(output: &mut Output<'_>, args: &LintArgs, project: &mut Project, sources: Option<&Sources>, scope: Scope<'_>, started: Instant, tally: &mut Tally) {
    let Project { linter, config_ok, load_time, lex_time, build_time, build_phases, kept, .. } = project;
    tally.config_ok &= *config_ok;
    // Loading a config leaves far more free than it keeps, on pages lint
    // workers, with pools of their own, would never use.
    crate::alloc::release();
    if args.profile {
        linter.enable_profile();
    }
    if let Some(units) = args.semantic_budget {
        crate::names::question::Budget::set_per_question(units.get());
    }
    // Profiling measures linting, so it never reads results instead; another
    // budget gives other results than cached ones.
    let Scope { roots, named, whole, walked, exiting, unchanged } = scope;
    // Shared with the run, which takes saved module answers as it asks.
    let mut opened = std::time::Duration::ZERO;
    let cache = (!args.no_cache && !args.profile && !args.fix_preview && args.semantic_budget.is_none()).then(|| {
        let kept = kept.take().and_then(|kept| kept.encode(linter, &crate::config::source::Disk));
        let opening = Instant::now();
        let cache = Cache::open(&linter).compacting().vouched(unchanged).keeping_build(kept);
        opened = opening.elapsed();
        std::sync::Arc::new(cache)
    });
    // The index pass's time, files filed and filed afresh (`--stats`).
    let indexing = std::sync::Mutex::new(None::<(std::time::Duration, usize, usize)>);
    let cwd = output.cwd;
    let root = linter.root.clone();
    let jobs = args.jobs.map_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()), |n| n.get());
    // The whole project relints every file that read a stale command run:
    // start those runs now. A lint of some files may ask none of them.
    let prefetch = cache.as_ref().filter(|_| whole && sources.is_none())
        .map(|cache| linter.commands.prefetch_checking(|marker| cache.read_by_saved(marker), |path, hash| cache.text_matches(path, hash)));

    let packed = sources.map(|sources| sources.files.iter().filter(|(_, path)| linter.wants(path)).cloned().collect::<Vec<_>>());

    // Workers send each file's result with its place in the queue; results
    // are reported in queue order, so output never depends on timing.
    let (tx, rx) = mpsc::channel::<(usize, Msg)>();
    let fix = args.fix;
    let format = args.format;
    let mut fired = crate::fx_hash::FxHashMap::<String, u64>::default();
    let mut files = 0usize;
    let mut bytes = 0usize;
    let skipped = std::sync::Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));

    std::thread::scope(|s| {
        let linter = &mut *linter;
        let cache = cache.as_ref();
        let explicit: Vec<PathBuf> = roots.iter().filter(|r| r.is_file()).cloned().collect();
        let skipping = skipped.clone();
        let indexing = &indexing;
        s.spawn(move || {
            let walks = packed.is_none();
            let mut queue = if let Some(queue) = packed {
                queue
            } else {
                let walked = walked.unwrap_or_else(|| walk(&roots, jobs, &linter.root, &crate::path_globs::PathGlobs::default()));
                let (files, mut outermost) = lintable(&linter, walked, &explicit);
                skipping.lock().expect("skipped folders").append(&mut outermost);
                files
            };
            // In path order, a program's files lie together: its answers can
            // go once they are done ([`crate::engine::LintRun::retiring`]).
            queue.sort_unstable_by(|a, b| a.1.cmp(&b.1));
            let threads = jobs.min(queue.len().max(1));
            let order = lint_order(&queue, threads);
            // File and rule workers share one budget, rather than multiplying it.
            linter.set_rule_jobs(jobs / threads);
            linter.set_graph_jobs(jobs);
            let linter = &*linter;
            let preview = args.fix_preview;
            let run = linter.run().retiring().answering_from(cache);
            let needed_filing = linter.needed_indexes_for(&queue);
            let need_index = needed_filing.iter().any(|&on| on);
            let two_phase = cache.filter(|c| !c.is_empty()).filter(|_| !fix && !preview);
            // A whole-project run files the index while it lints
            // ([`lint_in_waves`]); `DXLINT_INDEX_CHECK` needs the separate
            // pass, which checks saved filings.
            let single_pass_index = need_index && whole && walks && !fix && !preview && !(two_phase.is_some() && index_check());
            if need_index && !single_pass_index {
                let began = Instant::now();
                let (filed, afresh) = {
                    let _pool = crate::alloc::own_pool();
                    let project = (whole && walks).then(|| queue.iter().map(|(_, path)| path.clone()).collect());
                    index_project(linter, &run, cache.map(|cache| &**cache), jobs, project, &needed_filing)
                };
                run.set_rule_jobs((jobs / threads).max(1));
                crate::alloc::release();
                *indexing.lock().expect("index stats") = Some((began.elapsed(), filed, afresh));
            }
            let working = std::sync::atomic::AtomicUsize::new(0);
            let done = std::sync::atomic::AtomicUsize::new(0);
            std::thread::scope(|w| {
                if let (Some(every), Some(profile)) = (watch_every(), linter.profile.as_ref()) {
                    let working = &working;
                    w.spawn(move || watch(linter, profile, every, working));
                }
                if let Some(every) = args.progress {
                    let (working, done, total) = (&working, &done, queue.len());
                    w.spawn(move || progress(std::time::Duration::from_secs(every.get()), total, done, || {
                        done.load(std::sync::atomic::Ordering::Relaxed) < total || working.load(std::sync::atomic::Ordering::Relaxed) > 0
                    }));
                }
                // A worker waiting on a command isn't linting: another takes
                // its place until it wakes.
                let lanes = &linter.commands.lanes;
                let pool = Pool { lanes, queue: &queue, tx: &tx, working: &working, done: &done };
                if single_pass_index {
                    let stats = lint_in_waves(&pool, linter, &run, cache.map(|cache| &**cache), jobs, threads, &needed_filing);
                    *indexing.lock().expect("index stats") = Some(stats);
                } else if let Some(cache_ref) = two_phase {
                    // Phase 1: check every file against the cache in parallel so
                    // Phase 2 knows how many files actually missed and can hand
                    // spare cores to per-file rule groups and unit prefetching.
                    working.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let misses: std::sync::Mutex<Vec<(usize, u64, String, PathBuf, String)>> = Default::default();
                    let cache_ref = &**cache_ref;
                    pool.run(threads, queue.len(), false, |index| {
                        let (size, path) = &queue[index];
                        match crate::engine::timing::file(|| check_cache(linter, &run, cache_ref, *size, path)) {
                            Ok(msg) => Some((index, msg)),
                            Err((rel, text)) => {
                                misses.lock().expect("cache misses").push((index, *size, rel, path.clone(), text));
                                None
                            }
                        }
                    });
                    let mut misses = misses.into_inner().expect("cache misses");
                    if !misses.is_empty() {
                        misses.sort_unstable_by_key(|(index, ..)| *index);
                        let miss_threads = jobs.min(misses.len());
                        let rj = (jobs / miss_threads).max(1);
                        linter.set_rule_jobs_live(rj);
                        run.set_rule_jobs(rj);
                        const GIANT: u64 = 256 * 1024;
                        let mut miss_order: Vec<usize> = (0..misses.len()).collect();
                        if miss_threads == 1 {
                            miss_order.sort_by_key(|&i| misses[i].1 < GIANT);
                        }
                        let miss_slots: Vec<std::sync::Mutex<Option<(usize, u64, String, PathBuf, String)>>> =
                            misses.into_iter().map(|m| std::sync::Mutex::new(Some(m))).collect();
                        pool.run(miss_threads, miss_order.len(), true, |slot| {
                            let (index, _size, rel, path, text) = miss_slots[miss_order[slot]].lock().expect("miss slot").take()?;
                            Some((index, crate::engine::timing::file(|| lint_miss(&run, cache_ref, &rel, path, text))))
                        });
                    }
                    working.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                } else {
                    pool.run(threads, order.len(), true, |slot| {
                        let index = order[slot];
                        let (size, path) = &queue[index];
                        Some((index, crate::engine::timing::file(|| lint_file(linter, &run, cache.map(|cache| &**cache), *size, path, fix, preview)).0))
                    });
                }
            });
            drop(tx);
            if let Some(cache) = cache { run.keep_answers_in(cache) }
            if exiting { std::mem::forget(run) }
        });

        let mut results: Vec<FileResult> = Vec::new();
        let mut unwritten: Vec<FileResult> = Vec::new();
        let mut report = |output: &mut Output<'_>, tally: &mut Tally, r: FileResult| {
            files += 1;
            bytes += r.size;
            tally.fixed += r.fixed;
            for d in &r.diags {
                if args.profile && format == Format::Jsonl && d.message_index.is_some() {
                    *fired.entry(d.rule.clone()).or_default() += 1;
                }
                match d.severity {
                    Severity::Error => tally.errors += 1,
                    Severity::Warn => tally.warnings += 1,
                    _ => tally.other += 1,
                }
                tally.fixable += usize::from(d.fix.is_some());
            }
            match format {
                Format::Jsonl => {
                    let name = display(&r.path, cwd);
                    let lines = LineIndex::new(&r.text);
                    for d in &r.diags {
                        let json = JsonDiag::new(&name, &r.text, &lines, d);
                        let _ = writeln!(output.stdout, "{}", serde_json::to_string(&json).unwrap_or_default());
                    }
                    if let Some(pass) = &r.preview {
                        let json = JsonFixPreview { file: &name, kind: "fix-preview", text: pass.text.clone(), moved: pass.moved.as_deref().map(slashed) };
                        let _ = writeln!(output.stdout, "{}", serde_json::to_string(&json).unwrap_or_default());
                    }
                }
                Format::Human if !r.diags.is_empty() => results.push(r),
                Format::Human => {}
            }
        };
        for msg in in_order(rx) {
            match msg {
                Msg::Error(path, e) => {
                    render::error(output, &format!("{}: {e}", display(&path, cwd)));
                    tally.failed = true;
                }
                // Reported once it is known whether its fixes are written.
                Msg::File(r) if r.unwritten.is_some() => unwritten.push(r),
                Msg::File(r) => report(output, tally, r),
            }
        }
        for r in write_fixes(output, &root, args, unwritten, tally) {
            report(output, tally, r);
        }
        let _ = output.stdout.flush();
        // Human output is sorted so runs are reproducible.
        results.sort_by(|a, b| a.path.cmp(&b.path));
        for r in &results {
            render::diagnostics(output, &display(&r.path, cwd), &r.text, &r.diags);
        }
    });

    tally.files += files;
    let skipped = std::mem::take(&mut *skipped.lock().expect("skipped folders"));
    skipped_note(output, linter, skipped, named);
    if args.profile {
        super::info::profile(output, linter, format, &fired);
    }
    let cached = cache.as_deref().map_or(0, Cache::hits);
    let (partly, rules_rerun) = cache.as_deref().map_or((0, 0), Cache::partly);
    // A slow run should say when it started afresh, and why.
    let cold = cache.as_deref().and_then(Cache::cold);
    if let Some(cold) = cold.filter(|cold| **cold != cache::Cold::Missing) {
        render::note(output, &format!("linted without cached results: {cold}"));
    }
    let cold = cold.map(ToString::to_string);
    if let Some(prefetch) = prefetch { prefetch.wait() }
    // Keep directory stamps whenever caching is enabled so unchanged files and
    // deps are vouched for next run; only replay printed output directly when
    // no commands are declared (a command's output can depend on more than the
    // files it names).
    tally.keep_quick &= cache.is_some();
    tally.keep_output &= cache.is_some() && !linter.commands.declares_any();
    if let Some(cache) = cache {
        let file = cache.file_name();
        // The run let go of it when it handed back its answers.
        let cache = std::sync::Arc::into_inner(cache).expect("the run lets go of the cache");
        tally.left = match cache.save_known(whole && sources.is_none()) {
            Ok((cache::Save::Done, left)) => left,
            Ok((cache::Save::Outranked(newer), _)) => { render::note(output, &newer.to_string()); None }
            Err(e) => { render::error(output, &format!("cannot write {file}: {e}")); None }
        };
        // The config read these outside the engine's reads.
        for (_, file) in linter.sources.files() {
            if let Some(dir) = file.path.as_deref().and_then(Path::parent) { reads::touch_dir(dir) }
        }
        if let Some(library) = crate::config::std_lib::root() {
            for dir in ["std", "rules"] { reads::touch_tree(&library.join(dir)) }
        }
    }
    if args.stats {
        let secs = started.elapsed().as_secs_f64();
        let partly = if partly == 0 { String::new() } else { format!(", {partly} partly: {rules_rerun} rule runs") };
        output.err(format_args!(
            "{files} files ({cached} from cache{partly}), {:.1} MiB in {:.1} ms ({:.0} MiB/s)",
            bytes as f64 / 1048576.0,
            secs * 1000.0,
            bytes as f64 / 1048576.0 / secs.max(1e-9)
        ));
        if let Some(cold) = cold { output.err(format_args!("  cache unused: {cold}")) }
        let index = match indexing.into_inner().expect("index stats") {
            Some((took, filed, afresh)) => format!(", index {:.1} ms ({afresh} of {filed} files filed afresh)", took.as_secs_f64() * 1000.0),
            None => String::new(),
        };
        output.err(format_args!("  cache open {:.1} ms{index}", opened.as_secs_f64() * 1000.0));
        output.err(format_args!(
            "  config {:.1} ms (reading {:.1}, building {:.1})",
            (*load_time + *build_time).as_secs_f64() * 1000.0,
            load_time.as_secs_f64() * 1000.0,
            build_time.as_secs_f64() * 1000.0
        ));
        output.err(format_args!("  config reading: lexing {:.1} ms", lex_time.as_secs_f64() * 1000.0));
        let phases: Vec<String> = build_phases.iter().map(|(name, time)| format!("{name} {:.1}", time.as_secs_f64() * 1000.0)).collect();
        output.err(format_args!("  config build phases (ms): {}", phases.join(", ")));
        output.err(format_args!("  {}", crate::engine::timing::summary()));
        let runs = linter.commands.run_times();
        if !runs.is_empty() {
            let runs: Vec<String> = runs.iter().map(|(name, took)| format!("{name} {:.1} s", took.as_secs_f64())).collect();
            output.err(format_args!("  command runs: {}", runs.join(", ")));
        }
        if !linter.scopes.is_empty() {
            output.err(format_args!("  files blocks: {} rule copies for their option values", linter.scopes.copies()));
        }
        if let Some(summary) = crate::alloc::heap::summary() {
            output.err(format_args!("  {summary}"));
        }
        // `DXLINT_SYNTAX_PHASES`: declared parsers' phase times and work counts.
        for total in crate::grammar::syntax::take_phase_totals() {
            output.err(format_args!("  syntax {total:?}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Edit;

    #[test]
    fn results_report_in_queue_order_whatever_order_they_finish_in() {
        let finished = [(2, "c"), (0, "a"), (3, "d"), (1, "b")];
        assert_eq!(in_order(finished).collect::<Vec<_>>(), ["a", "b", "c", "d"]);
    }

    #[test]
    fn json_preserves_every_edit_of_an_atomic_fix() {
        let source = "\u{e9} abc";
        let diagnostic = Diagnostic {
            fix: Some(Fix { range: 0..source.len(), edits: vec![
                Edit { start: 0, end: 2, text: "E".into() },
                Edit { start: 4, end: 4, text: "!".into() },
            ], ..Fix::default() }),
            ..Diagnostic::new("replace".into(), Severity::Warn, "replace".into(), Some(0), 3, source.len())
        };
        let json = serde_json::to_value(JsonDiag::new("test", source, &LineIndex::new(source), &diagnostic)).unwrap();
        let edits = json["fix"]["edits"].as_array().expect("fix edits");
        assert_eq!(edits.len(), 2);
        let mut external = source.to_owned();
        for edit in edits.iter().rev() {
            let start = edit["start"].as_u64().unwrap() as usize;
            let end = edit["end"].as_u64().unwrap() as usize;
            external.replace_range(start..end, edit["text"].as_str().unwrap());
        }
        assert_eq!(external, "E a!bc");
    }
}
