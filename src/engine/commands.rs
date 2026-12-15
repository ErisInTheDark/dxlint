//! Programs the root config declares (`command name "program args"`), which
//! rules run through `command_output`. A run's output is kept with the
//! inputs it reported, and holds while their text on disk does: a lint
//! records those inputs as reads, so caches and relints follow them like
//! any file a lint read.
//!
//! Output protocol: leading `dxlint-input <path>` lines name what the run
//! read (relative to the root), `dxlint-env <name>` lines the environment
//! variables whose values it depends on; the rest of stdout is the payload. A
//! non-zero exit, output that is not UTF-8, or going [`QUIET_LIMIT`] without
//! printing one of those lines is an error.
//! A dxlint the program runs reports to [`reads::COMMAND_REPORT`] by itself:
//! the files it read join the run's inputs, and its build keeps the run from
//! outliving it.
//! A program that could not start or went quiet is this machine's failure,
//! not the program's answer: the next process runs it again.
//! A `batch` command runs once, without arguments, for every argument list:
//! its payload holds a section per list, each starting with a
//! `dxlint-payload <args>` (or `dxlint-error <args>`, the rest being why)
//! line.
//!
//! A whole-project lint starts kept runs whose inputs changed as it begins
//! ([`Commands::prefetch`]), so they overlap the lint instead of waiting for
//! the first file that asks.
//! A language server runs commands off its lint threads ([`Commands::run_in_background`]):
//! until a run finishes, its answer is pending, and the lints that asked
//! read a marker that changes when it finishes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::fx_hash::FxHashMap;

use super::reads;

/// How long a run may go without progress ([`is_progress`]) before it
/// counts as hung: a batch gets this long per section, however many.
const QUIET_LIMIT: Duration = Duration::from_secs(60);
const INPUT_PREFIX: &str = "dxlint-input ";
const ENV_PREFIX: &str = "dxlint-env ";
const PAYLOAD_PREFIX: &str = "dxlint-payload ";
const ERROR_PREFIX: &str = "dxlint-error ";
/// Lines of stderr an error keeps.
const STDERR_TAIL: usize = 8;

/// What a rule gets for a command and its arguments.
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Ready(Arc<str>),
    Failed(Arc<str>),
    /// Running in the background; the lint is redone when it finishes.
    Pending,
    /// This host runs no commands (an untrusted workspace).
    Disabled,
    Unknown,
}

type Key = (String, Vec<String>);

/// A finished run: the payload or error, each reported input's text hash on
/// disk, and each reported variable's ([`reads::env_hash`]).
struct Run {
    result: Result<Arc<str>, Arc<str>>,
    inputs: Vec<(PathBuf, u64)>,
    env: Vec<(String, u64)>,
    /// The build of the dxlint that ran inside it ([`reads::Report`]).
    dxlint: Option<u64>,
}

impl Run {
    /// Whether what it read still reads the same.
    fn holds(&self, file_holds: impl Fn(&Path, u64) -> bool) -> bool {
        self.inputs.iter().all(|(path, hash)| file_holds(path, *hash)) && self.env.iter().all(|(name, hash)| reads::env_hash(name) == *hash)
    }
}

enum Slot {
    Done(Arc<Run>),
    Running,
}

/// A successful run as saved between processes; inputs relative to the root.
pub struct KeptRun {
    pub name: String,
    pub argv: Vec<String>,
    pub args: Vec<String>,
    pub payload: Arc<str>,
    pub inputs: Vec<(String, u64)>,
    pub env: Vec<(String, u64)>,
    pub dxlint: Option<u64>,
}

/// Called with a finished background run's marker path.
type Finished = dyn Fn(PathBuf) + Send + Sync;

/// Replacements stop here: files all waiting on one run would otherwise each
/// cost a thread, and the run ends anyway.
const MAX_LANES_PER_JOB: usize = 8;

/// A run on the asking thread: waiters wake when it ends, and a run that never
/// got its result (a panic) gives way to the next asker.
struct Claim<'c> {
    commands: &'c Commands,
    key: &'c Key,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut runs = self.commands.runs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(runs.get(self.key), Some(Slot::Running)) { runs.remove(self.key); }
        drop(runs);
        self.commands.finished.notify_all();
    }
}

/// A worker pool's size against how many of its workers sit waiting for a
/// command: those aren't working, so others may take their place.
#[derive(Default)]
pub struct Lanes {
    counts: Mutex<LaneCounts>,
    changed: Condvar,
}

#[derive(Default)]
struct LaneCounts {
    workers: usize,
    blocked: usize,
}

impl LaneCounts {
    fn working(&self) -> usize {
        self.workers.saturating_sub(self.blocked)
    }

    fn wants_worker(&self, jobs: usize) -> bool {
        self.working() < jobs && self.workers < jobs * MAX_LANES_PER_JOB
    }
}

/// While alive, one worker counts as waiting.
pub struct Blocked<'l>(&'l Lanes);

impl Drop for Blocked<'_> {
    fn drop(&mut self) {
        self.0.counts.lock().expect("lanes").blocked -= 1;
        self.0.changed.notify_all();
    }
}

impl Lanes {
    fn block(&self) -> Blocked<'_> {
        self.counts.lock().expect("lanes").blocked += 1;
        self.changed.notify_all();
        Blocked(self)
    }

    /// One more worker is starting.
    fn enter(&self) {
        self.counts.lock().expect("lanes").workers += 1;
    }

    /// A worker ended, however it ended.
    pub fn left(&self) {
        self.counts.lock().unwrap_or_else(std::sync::PoisonError::into_inner).workers -= 1;
        self.changed.notify_all();
    }

    /// Whether more than `jobs` workers work: one may end after its file.
    pub fn surplus(&self, jobs: usize) -> bool {
        self.counts.lock().expect("lanes").working() > jobs
    }

    /// Starts workers until `more_work` says none could help and all ended,
    /// keeping `jobs` of them working.
    pub fn supervise(&self, jobs: usize, more_work: impl Fn() -> bool, mut start: impl FnMut()) {
        loop {
            let counts = self.counts.lock().expect("lanes");
            if more_work() && counts.wants_worker(jobs) {
                drop(counts);
                self.enter();
                start();
                continue;
            }
            if !more_work() && counts.workers == 0 { return }
            drop(self.changed.wait(counts).expect("lanes"));
        }
    }
}

/// A command as the root config declares it.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Declared {
    pub argv: Vec<String>,
    pub batch: bool,
    /// `reads "path"...`: a program that knows no `dxlint-input` lines: all
    /// its stdout is the payload, these files (from the root) its inputs, and
    /// any output, stderr's too, counts as progress.
    pub reads: Vec<String>,
}

#[derive(Default)]
pub struct Commands {
    root: PathBuf,
    declared: FxHashMap<String, Declared>,
    runs: Mutex<FxHashMap<Key, Slot>>,
    /// Signals a finished run to those waiting for it.
    finished: Condvar,
    pub lanes: Lanes,
    mode: Mutex<Mode>,
    /// Each run this process made: its command and how long it took.
    times: Mutex<Vec<(String, Duration)>>,
}

/// Runs [`Commands::prefetch`] started; [`Prefetch::wait`] before keeping
/// runs, so a save keeps theirs.
#[must_use]
pub struct Prefetch(Vec<std::thread::JoinHandle<()>>);

impl Prefetch {
    pub fn wait(self) {
        for thread in self.0 { let _ = thread.join(); }
    }
}

#[derive(Default)]
enum Mode {
    /// Runs on the asking thread (the CLI).
    #[default]
    Inline,
    Background(Arc<Finished>),
    Disabled,
}

impl Commands {
    pub fn new(root: PathBuf, declared: impl IntoIterator<Item = (String, Declared)>) -> Commands {
        Commands { root, declared: declared.into_iter().collect(), ..Default::default() }
    }

    /// From now on, runs happen off the asking thread; `finished` gets the
    /// marker path of each finished run, to relint what read it.
    pub fn run_in_background(&self, finished: Arc<Finished>) {
        *self.mode.lock().expect("command mode") = Mode::Background(finished);
    }

    /// Whether the config declares any command (whose output no file stamp
    /// can vouch for).
    pub fn declares_any(&self) -> bool {
        !self.declared.is_empty()
    }

    /// The commands as declared, for a build kept between runs.
    pub fn declared(&self) -> Vec<(String, Declared)> {
        self.declared.iter().map(|(name, declared)| (name.clone(), declared.clone())).collect()
    }

    pub fn disable(&self) {
        *self.mode.lock().expect("command mode") = Mode::Disabled;
    }

    /// Forgets failed runs (a failure reports no inputs to wait on), and in
    /// the background has the lints that saw them asked again.
    pub fn forget_failures(&self) {
        let mut failed = Vec::new();
        self.runs.lock().expect("command runs").retain(|key, slot| {
            let keep = !matches!(slot, Slot::Done(run) if run.result.is_err());
            if !keep { failed.push(self.marker(key)) }
            keep
        });
        let Mode::Background(finished) = &*self.mode.lock().expect("command mode") else { return };
        for marker in failed {
            reads::set_buffer(&marker, "retrying");
            finished(marker);
        }
    }

    /// The finished runs worth keeping past this process: their outputs
    /// depend on their command and inputs (and the build of a dxlint that ran
    /// inside them), not on this dxlint or its rules.
    pub fn kept_runs(&self) -> Vec<KeptRun> {
        let runs = self.runs.lock().expect("command runs");
        runs.iter().filter_map(|((name, args), slot)| {
            let Slot::Done(run) = slot else { return None };
            // dxlints of different builds ran inside it: no later one is both.
            if run.dxlint == Some(reads::MISSING) { return None }
            let payload = run.result.as_ref().ok()?.clone();
            let argv = self.declared.get(name)?.argv.clone();
            let inputs = run.inputs.iter().map(|(path, hash)| {
                (path.strip_prefix(&self.root).unwrap_or(path).to_string_lossy().replace('\\', "/"), *hash)
            }).collect();
            Some(KeptRun { name: name.clone(), argv, args: args.clone(), payload, inputs, env: run.env.clone(), dxlint: run.dxlint })
        }).collect()
    }

    /// Takes back runs a previous process kept, for commands still declared
    /// alike, but none a dxlint of another build ran inside. Each holds only
    /// while its inputs do, as any finished run.
    pub fn restore(&self, kept: Vec<KeptRun>) {
        let mut runs = self.runs.lock().expect("command runs");
        for run in kept {
            if self.declared.get(&run.name).is_none_or(|declared| declared.argv != run.argv) { continue }
            if run.dxlint.is_some_and(|build| build != reads::build_hash()) { continue }
            let inputs = run.inputs.into_iter().map(|(path, hash)| (crate::config::source::normalize_path(&self.root.join(path)), hash)).collect();
            runs.entry((run.name, run.args)).or_insert_with(|| Slot::Done(Arc::new(Run { result: Ok(run.payload), inputs, env: run.env, dxlint: run.dxlint })));
        }
    }

    /// Starts again, each on its own thread, the kept runs whose inputs
    /// changed and whose marker `asked` says a saved result read: the lints
    /// that ask wait on them instead of starting them late in the run.
    pub fn prefetch(self: &Arc<Self>, asked: impl Fn(&Path) -> bool) -> Prefetch {
        self.prefetch_checking(asked, |path, hash| reads::disk_hash(path) == hash)
    }

    /// [`Self::prefetch`], using `holds` to test whether each recorded input
    /// still matches its saved hash (e.g. via a run's unchanged-directory
    /// stamps or memoized file hashes).
    pub fn prefetch_checking(self: &Arc<Self>, asked: impl Fn(&Path) -> bool, holds: impl Fn(&Path, u64) -> bool) -> Prefetch {
        if !matches!(*self.mode.lock().expect("command mode"), Mode::Inline) { return Prefetch(Vec::new()) }
        let mut runs = self.runs.lock().expect("command runs");
        let stale: Vec<Key> = runs.iter().filter_map(|(key, slot)| match slot {
            Slot::Done(run) if !run.holds(&holds) && asked(&self.marker(key)) => Some(key.clone()),
            _ => None,
        }).collect();
        let mut threads = Vec::new();
        for key in stale {
            if !self.declared.contains_key(&key.0) { continue }
            runs.insert(key.clone(), Slot::Running);
            let commands = self.clone();
            threads.push(std::thread::spawn(move || {
                let claim = Claim { commands: &commands, key: &key };
                let run = Arc::new(commands.run(&key.0, &commands.declared[&key.0], &key.1, None));
                commands.runs.lock().expect("command runs").insert(key.clone(), Slot::Done(run));
                drop(claim);
            }));
        }
        Prefetch(threads)
    }

    /// The files the finished run answering `name` with `args` read: what it
    /// reported, or what the command declares it `reads` (a failed run
    /// reports nothing, yet one of those changing may fix it).
    pub fn inputs(&self, name: &str, args: &[String]) -> Vec<PathBuf> {
        let Some(declared) = self.declared.get(name) else { return Vec::new() };
        let args = if declared.batch { &[][..] } else { args };
        let reported = match self.runs.lock().expect("command runs").get(&(name.to_owned(), args.to_vec())) {
            Some(Slot::Done(run)) => run.inputs.iter().map(|(path, _)| path.clone()).collect(),
            _ => Vec::new(),
        };
        if !reported.is_empty() { return reported }
        declared.reads.iter().map(|path| crate::config::source::normalize_path(&self.root.join(path))).collect()
    }

    /// Each run this process made, with how long it took.
    pub fn run_times(&self) -> Vec<(String, Duration)> {
        self.times.lock().expect("command times").clone()
    }

    /// `name`'s output for `args`, recording what it depends on.
    pub fn answer(self: &Arc<Self>, name: &str, args: &[String]) -> Answer {
        self.answer_telling(name, args, &[], None)
    }

    /// [`Self::answer`], telling `news` each line a run it makes here prints
    /// on stderr (what a slow program says it is on). `reads`: more files a
    /// command declaring `reads` reruns for, named where it is asked.
    pub fn answer_telling(self: &Arc<Self>, name: &str, args: &[String], reads: &[String], news: Option<News>) -> Answer {
        self.answer_with(name, args, reads, news, false)
    }

    /// [`Self::answer_telling`] run to the end here even where runs go to the
    /// background (the language server): for work outside lints, which can
    /// wait for it.
    pub fn answer_waiting(self: &Arc<Self>, name: &str, args: &[String], reads: &[String]) -> Answer {
        self.answer_with(name, args, reads, None, true)
    }

    fn answer_with(self: &Arc<Self>, name: &str, args: &[String], reads: &[String], news: Option<News>, wait: bool) -> Answer {
        let _timed = super::timing::enter(super::timing::Phase::Commands);
        let Some(declared) = self.declared.get(name) else {
            return Answer::Failed(format!("no command `{name}` in the root config").into());
        };
        let widened;
        let declared = if reads.is_empty() || declared.reads.is_empty() { declared } else {
            widened = Declared { argv: declared.argv.clone(), batch: declared.batch, reads: declared.reads.iter().chain(reads).cloned().collect() };
            &widened
        };
        if !declared.batch { return self.run_answer(name, declared, args, news, wait) }
        match self.run_answer(name, declared, &[], news, wait) {
            Answer::Ready(payload) => section(&payload, &args.join(" "))
                .unwrap_or_else(|| Answer::Failed(format!("`{name}` printed no section for `{}`", args.join(" ")).into())),
            other => other,
        }
    }

    /// The run of `declared` plus `args` (named `name`), recording what it
    /// depends on.
    fn run_answer(self: &Arc<Self>, name: &str, declared: &Declared, args: &[String], news: Option<News>, wait: bool) -> Answer {
        let key: Key = (name.to_owned(), args.to_vec());
        let marker = self.marker(&key);
        let mode = match &*self.mode.lock().expect("command mode") {
            Mode::Inline => None,
            Mode::Background(_) if wait => None,
            Mode::Background(finished) => Some(finished.clone()),
            Mode::Disabled => return Answer::Disabled,
        };
        let mut runs = self.runs.lock().expect("command runs");
        loop {
            match runs.get(&key) {
                Some(Slot::Done(run)) if run.holds(|path, hash| reads::disk_hash(path) == hash) => {
                    let run = run.clone();
                    drop(runs);
                    return self.recorded(&run, &marker, mode.is_none());
                }
                Some(Slot::Running) if mode.is_none() => {
                    let _blocked = self.lanes.block();
                    runs = self.finished.wait(runs).expect("command runs");
                }
                _ => break,
            }
        }
        match mode {
            None => {
                runs.insert(key.clone(), Slot::Running);
                drop(runs);
                let claim = Claim { commands: self, key: &key };
                let run = {
                    let _blocked = self.lanes.block();
                    Arc::new(self.run(name, declared, args, news))
                };
                self.runs.lock().expect("command runs").insert(key.clone(), Slot::Done(run.clone()));
                drop(claim);
                self.recorded(&run, &marker, true)
            }
            Some(finished) => {
                // The lint reads the marker as it is now; the run changes it.
                reads::read(&marker);
                if !matches!(runs.get(&key), Some(Slot::Running)) {
                    runs.insert(key.clone(), Slot::Running);
                    let commands = self.clone();
                    std::thread::spawn(move || {
                        let declared = &commands.declared[&key.0];
                        let run = Arc::new(commands.run(&key.0, declared, &key.1, None));
                        let done = format!("{:?}", run.result.as_ref().map(|payload| reads::hash_bytes(payload.as_bytes())));
                        commands.runs.lock().expect("command runs").insert(key, Slot::Done(run));
                        reads::set_buffer(&marker, &done);
                        finished(marker);
                    });
                }
                Answer::Pending
            }
        }
    }

    /// A virtual file standing for a command run, read by lints waiting
    /// for it.
    fn marker(&self, (name, args): &Key) -> PathBuf {
        let mut marker = self.root.join(".dxlint-commands").join(name);
        for arg in args { marker.push(arg.replace(['/', '\\', ':'], "_")) }
        marker
    }

    /// `run`'s answer, after recording its inputs (and the marker) as reads.
    /// A failure reports no inputs, so inline (where nothing changes the
    /// marker) it adds a read that never holds again: the next process runs
    /// the command afresh.
    fn recorded(&self, run: &Run, marker: &Path, inline: bool) -> Answer {
        reads::read(marker);
        for (path, _) in &run.inputs { reads::read(path); }
        for (name, hash) in &run.env {
            reads::note(reads::Dep::Env(Arc::new(reads::EnvRead { root: reads::dep_path(&self.root), name: name.as_str().into(), hash: *hash })));
        }
        if let (Err(error), true) = (&run.result, inline) {
            reads::note(reads::Dep::Text(reads::dep_path(marker), reads::hash_bytes(error.as_bytes())));
        }
        match &run.result {
            Ok(payload) => Answer::Ready(payload.clone()),
            Err(error) => Answer::Failed(error.clone()),
        }
    }

    fn run(&self, name: &str, declared: &Declared, args: &[String], news: Option<News>) -> Run {
        let started = Instant::now();
        let report_path = report_path();
        let output = execute(&self.root, &declared.argv, args, !declared.reads.is_empty(), news, &report_path);
        let report = reads::take_report(&report_path);
        self.times.lock().expect("command times").push((name.to_owned(), started.elapsed()));
        match output {
            Ok(stdout) => {
                let Reported { inputs, env, payload } = if declared.reads.is_empty() {
                    split_output(&stdout)
                } else {
                    Reported { inputs: declared.reads.iter().map(String::as_str).collect(), env: Vec::new(), payload: stdout.as_str() }
                };
                let mut inputs: Vec<PathBuf> = inputs.into_iter().map(|path| crate::config::source::normalize_path(&self.root.join(path)))
                    .chain(report.inputs.iter().map(|path| crate::config::source::normalize_path(path)))
                    .collect();
                inputs.sort();
                inputs.dedup();
                // What this run read, this process read through it: a command
                // running this dxlint learns of it too.
                for path in &inputs { reads::report_input(path) }
                let inputs = inputs.into_iter().map(|path| {
                    let hash = reads::disk_hash(&path);
                    (path, hash)
                }).collect();
                let env = env.into_iter().map(|name| (name.to_owned(), reads::env_hash(name))).collect();
                Run { result: Ok(payload.into()), inputs, env, dxlint: report.build }
            }
            Err(why) => Run { result: Err(why.into()), inputs: Vec::new(), env: Vec::new(), dxlint: report.build },
        }
    }
}

/// A batch payload's section for `args`: its text, or the error it gives.
fn section(payload: &str, args: &str) -> Option<Answer> {
    let mut found: Option<(bool, String)> = None;
    for line in payload.split_inclusive('\n') {
        let header = line.trim_end_matches(['\r', '\n']);
        let starts = header.strip_prefix(PAYLOAD_PREFIX).map(|of| (true, of)).or_else(|| header.strip_prefix(ERROR_PREFIX).map(|of| (false, of)));
        match (starts, &mut found) {
            (Some(_), Some(_)) => break,
            (Some((ok, of)), None) if of == args => found = Some((ok, String::new())),
            (Some(_), None) => {}
            (None, Some((_, text))) => text.push_str(line),
            (None, None) => {}
        }
    }
    found.map(|(ok, text)| if ok { Answer::Ready(text.into()) } else { Answer::Failed(text.trim_end().to_owned().into()) })
}

/// What a run's leading lines say it read, and the payload after them.
#[derive(Debug, PartialEq)]
struct Reported<'a> {
    inputs: Vec<&'a str>,
    env: Vec<&'a str>,
    payload: &'a str,
}

fn split_output(stdout: &str) -> Reported<'_> {
    let mut reported = Reported { inputs: Vec::new(), env: Vec::new(), payload: stdout };
    loop {
        let rest = reported.payload;
        let (list, line) = if let Some(line) = rest.strip_prefix(INPUT_PREFIX) { (&mut reported.inputs, line) }
            else if let Some(line) = rest.strip_prefix(ENV_PREFIX) { (&mut reported.env, line) }
            else { return reported };
        let (name, after) = line.split_once('\n').unwrap_or((line, ""));
        list.push(name.trim_end_matches('\r'));
        reported.payload = after;
    }
}

/// Told each stderr line of a run as it arrives.
pub type News = Arc<dyn Fn(&str) + Send + Sync>;

/// Whether a stdout line shows a run moving on: it names an input or starts
/// a section.
fn is_progress(line: &[u8]) -> bool {
    [INPUT_PREFIX, ENV_PREFIX, PAYLOAD_PREFIX, ERROR_PREFIX].iter().any(|prefix| line.starts_with(prefix.as_bytes()))
}

/// All of `stdout`, calling `each` with each line as it arrives and whether
/// it counts as progress (every line does, when `any_line`).
fn read_output(stdout: impl std::io::Read, any_line: bool, mut each: impl FnMut(&[u8], bool)) -> std::io::Result<Vec<u8>> {
    use std::io::BufRead;
    let mut stdout = std::io::BufReader::new(stdout);
    let mut bytes = Vec::new();
    loop {
        let start = bytes.len();
        if stdout.read_until(b'\n', &mut bytes)? == 0 { return Ok(bytes) }
        let line = &bytes[start..];
        each(line, any_line || is_progress(line));
    }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Where one run's [`reads::COMMAND_REPORT`] goes: the system's temporary
/// folder, never the project, read and removed when the run ends.
fn report_path() -> PathBuf {
    static RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let run = RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("dxlint-report-{}-{run}", std::process::id()))
}

/// Runs `argv` plus `args` in `root` with no stdin, killed after
/// [`QUIET_LIMIT`] without progress (any output line, stderr's too, when
/// `any_output`, each stderr one also told to `news`); a dxlint inside it
/// reports to `report`. Stdout, or why it failed.
fn execute(root: &Path, argv: &[String], args: &[String], any_output: bool, news: Option<News>, report: &Path) -> Result<String, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    let (program, fixed) = argv.split_first().ok_or_else(|| "empty command".to_owned())?;
    let mut command = std::process::Command::new(program);
    command.args(fixed).args(args).current_dir(root).env(reads::COMMAND_REPORT, report)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    // An editor runs dxlint without a console: a console program it starts
    // would open a window of its own.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    let mut child = command.spawn().map_err(|e| format!("cannot run `{program}`: {e}"))?;
    let stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let started = Instant::now();
    let moved_ms = Arc::new(AtomicU64::new(0));
    let out = {
        let moved_ms = moved_ms.clone();
        std::thread::spawn(move || read_output(stdout, any_output, |_, counts| if counts { moved_ms.store(elapsed_ms(started), Ordering::Relaxed) }))
    };
    let err = {
        let moved_ms = moved_ms.clone();
        std::thread::spawn(move || {
            let bytes = read_output(&mut stderr, any_output, |line, counts| {
                if counts { moved_ms.store(elapsed_ms(started), Ordering::Relaxed) }
                let line = String::from_utf8_lossy(line);
                if let (Some(news), false) = (&news, line.trim().is_empty()) { news(line.trim()) }
            }).unwrap_or_default();
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? { break status }
        if Duration::from_millis(elapsed_ms(started).saturating_sub(moved_ms.load(Ordering::Relaxed))) > QUIET_LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            let progress = if any_output { "any output" } else { "a `dxlint-input`, `dxlint-payload` or `dxlint-error` line" };
            return Err(format!("`{program}` went {} s without progress ({progress})", QUIET_LIMIT.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = out.join().map_err(|_| "stdout reader panicked".to_owned())?.map_err(|e| e.to_string())?;
    let stderr = err.join().unwrap_or_default();
    if !status.success() {
        let lines: Vec<&str> = stderr.lines().collect();
        let tail = lines[lines.len().saturating_sub(STDERR_TAIL)..].join("\n");
        return Err(format!("`{program}` failed ({status}){}{tail}", if tail.is_empty() { "" } else { ":\n" }));
    }
    String::from_utf8(stdout).map_err(|_| format!("`{program}` printed output that is not UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_splits_into_reported_inputs_and_payload() {
        assert_eq!(split_output("dxlint-input a.ts\r\ndxlint-env SCOPE\ndxlint-input b/c.ts\nline 1\ndxlint-input not-an-input\n"),
            Reported { inputs: vec!["a.ts", "b/c.ts"], env: vec!["SCOPE"], payload: "line 1\ndxlint-input not-an-input\n" });
        assert_eq!(split_output("payload only"), Reported { inputs: vec![], env: vec![], payload: "payload only" });
    }

    #[test]
    fn batch_payloads_answer_each_argument_list_from_its_own_section() {
        let payload = "dxlint-payload a 1\nx\r\ny\ndxlint-error b\nunknown version b\ndxlint-payload c\n";
        assert_eq!(section(payload, "a 1"), Some(Answer::Ready("x\r\ny\n".into())));
        assert_eq!(section(payload, "b"), Some(Answer::Failed("unknown version b".into())));
        assert_eq!(section(payload, "c"), Some(Answer::Ready("".into())));
        assert_eq!(section(payload, "d"), None);
    }

    #[test]
    fn a_running_command_keeps_no_other_command_waiting() {
        let dir = crate::config::source::normalize_path(&std::env::temp_dir().join("dxlint-commands-lock-test"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let node = |code: &str| Declared { argv: vec!["node".to_owned(), "-e".to_owned(), code.to_owned()], batch: false, reads: Vec::new() };
        let waits = "const fs = require('fs'); fs.writeFileSync('started', ''); const start = Date.now(); while (!fs.existsSync('token')) { if (Date.now() - start > 20000) process.exit(3); Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 20); } process.stdout.write('ok')";
        let commands = Arc::new(Commands::new(dir.clone(), [("waits".to_owned(), node(waits)), ("writes".to_owned(), node("require('fs').writeFileSync('token', '')"))]));
        let running = commands.clone();
        let asked = std::thread::spawn(move || running.answer("waits", &[]));
        while !dir.join("started").exists() { std::thread::yield_now() }
        assert_eq!(commands.answer("writes", &[]), Answer::Ready("".into()));
        assert_eq!(asked.join().expect("no panic"), Answer::Ready("ok".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wants_worker(lanes: &Lanes, jobs: usize) -> bool {
        lanes.counts.lock().expect("lanes").wants_worker(jobs)
    }

    #[test]
    fn supervised_workers_are_replaced_while_blocked_and_leave_after() {
        let lanes = Lanes::default();
        lanes.enter();
        assert!(!wants_worker(&lanes, 1));
        assert!(!lanes.surplus(1));
        let blocked = lanes.block();
        assert!(wants_worker(&lanes, 1));
        lanes.enter();
        assert!(!wants_worker(&lanes, 1));
        drop(blocked);
        assert!(lanes.surplus(1));
        lanes.left();
        assert!(!lanes.surplus(1));
    }

    #[test]
    fn replacements_stop_at_the_cap() {
        let lanes = Lanes::default();
        let blocked: Vec<_> = (0..MAX_LANES_PER_JOB).map(|_| { lanes.enter(); lanes.block() }).collect();
        assert!(!wants_worker(&lanes, 1));
        drop(blocked);
    }

    #[test]
    fn runs_again_only_when_a_reported_input_changes_and_failures_say_why() {
        let dir = crate::config::source::normalize_path(&std::env::temp_dir().join("dxlint-commands-test"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("input.txt"), "a").expect("input");
        let script = "const fs = require('fs'); fs.appendFileSync('runs.txt', 'x'); process.stdout.write('dxlint-input input.txt\\n' + fs.readFileSync('input.txt', 'utf8'))";
        let node = |code: &str| Declared { argv: vec!["node".to_owned(), "-e".to_owned(), code.to_owned()], batch: false, reads: Vec::new() };
        let commands = Arc::new(Commands::new(dir.clone(), [("read".to_owned(), node(script)), ("fail".to_owned(), node("console.error('boom'); process.exit(3)"))]));
        let runs = || std::fs::read_to_string(dir.join("runs.txt")).map_or(0, |runs| runs.len());
        assert_eq!(commands.answer("read", &[]), Answer::Ready("a".into()));
        assert_eq!(commands.answer("read", &[]), Answer::Ready("a".into()));
        assert_eq!(runs(), 1);
        std::fs::write(dir.join("input.txt"), "b").expect("input");
        assert_eq!(commands.answer("read", &[]), Answer::Ready("b".into()));
        assert_eq!(runs(), 2);
        assert!(matches!(commands.answer("fail", &[]), Answer::Failed(why) if why.contains("boom")));
        assert!(matches!(commands.answer("nope", &[]), Answer::Failed(why) if why.contains("no command `nope`")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_tells_each_line_it_prints_on_stderr_and_never_its_stdout() {
        let dir = crate::config::source::normalize_path(&std::env::temp_dir().join("dxlint-commands-news-test"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let script = "console.error('Updating index'); console.error(''); console.error('  building 2/3 serde  '); process.stdout.write('result')";
        let declared = Declared { argv: vec!["node".to_owned(), "-e".to_owned(), script.to_owned()], batch: false, reads: Vec::new() };
        let commands = Arc::new(Commands::new(dir.clone(), [("say".to_owned(), declared)]));
        let told = Arc::new(Mutex::new(Vec::new()));
        let news: News = { let told = told.clone(); Arc::new(move |line: &str| told.lock().expect("told").push(line.to_owned())) };
        assert!(matches!(commands.answer_telling("say", &[], &[], Some(news)), Answer::Ready(_)));
        assert_eq!(*told.lock().expect("told"), ["Updating index", "building 2/3 serde"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_program_without_input_lines_answers_with_all_its_output_and_reruns_when_a_read_file_changes() {
        let dir = crate::config::source::normalize_path(&std::env::temp_dir().join("dxlint-commands-reads-test"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("lock.txt"), "a").expect("input");
        let script = "const fs = require('fs'); fs.appendFileSync('runs.txt', 'x'); console.error('working'); process.stdout.write('dxlint-input not-an-input\\n' + fs.readFileSync('lock.txt', 'utf8'))";
        let declared = Declared { argv: vec!["node".to_owned(), "-e".to_owned(), script.to_owned()], batch: false, reads: vec!["lock.txt".to_owned()] };
        let commands = Arc::new(Commands::new(dir.clone(), [("meta".to_owned(), declared)]));
        let runs = || std::fs::read_to_string(dir.join("runs.txt")).map_or(0, |runs| runs.len());
        assert_eq!(commands.answer("meta", &[]), Answer::Ready("dxlint-input not-an-input\na".into()));
        assert_eq!(commands.answer("meta", &[]), Answer::Ready("dxlint-input not-an-input\na".into()));
        assert_eq!(runs(), 1);
        std::fs::write(dir.join("lock.txt"), "b").expect("input");
        assert_eq!(commands.answer("meta", &[]), Answer::Ready("dxlint-input not-an-input\nb".into()));
        assert_eq!(runs(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefetch_reruns_only_stale_runs_a_saved_result_read_and_askers_take_them() {
        let dir = crate::config::source::normalize_path(&std::env::temp_dir().join("dxlint-commands-prefetch-test"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("input.txt"), "a").expect("input");
        let script = "const fs = require('fs'); fs.appendFileSync('runs.txt', 'x'); process.stdout.write('dxlint-input input.txt\\n' + fs.readFileSync('input.txt', 'utf8'))";
        let process = || Arc::new(Commands::new(dir.clone(), [("read".to_owned(), Declared { argv: vec!["node".to_owned(), "-e".to_owned(), script.to_owned()], batch: false, reads: Vec::new() })]));
        let runs = || std::fs::read_to_string(dir.join("runs.txt")).map_or(0, |runs| runs.len());
        let first = process();
        assert_eq!(first.answer("read", &[]), Answer::Ready("a".into()));
        let kept = first.kept_runs();
        std::fs::write(dir.join("input.txt"), "b").expect("input");

        let next = process();
        next.restore(kept);
        next.prefetch(|_| false).wait();
        assert_eq!(runs(), 1, "no saved result read its marker: nothing to start");
        let prefetch = next.prefetch(|marker| marker.ends_with("read"));
        assert_eq!(next.answer("read", &[]), Answer::Ready("b".into()), "the asker waits for the prefetched run");
        prefetch.wait();
        assert_eq!(runs(), 2);
        next.prefetch(|_| true).wait();
        assert_eq!(runs(), 2, "a run whose inputs hold isn't started again");
        assert_eq!(next.run_times().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A dxlint inside a run (standing in: a script writing its report)
    /// makes what it read the run's inputs, and its build part of the answer.
    #[test]
    fn a_dxlint_inside_a_run_reports_its_reads_and_build() {
        let dir = crate::config::source::normalize_path(&std::env::temp_dir().join("dxlint-commands-nested-test"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("nested.txt"), "a").expect("input");
        let nested = |name: &str, build: u64| (name.to_owned(), Declared { argv: vec!["node".to_owned(), "-e".to_owned(), format!(
            "const fs = require('fs'); fs.appendFileSync('runs-{name}', 'x'); \
             fs.appendFileSync(process.env.{COMMAND_REPORT}, 'dxlint {build:x}\\n' + require('path').resolve('nested.txt') + '\\n'); \
             process.stdout.write(fs.readFileSync('nested.txt', 'utf8'))", COMMAND_REPORT = reads::COMMAND_REPORT)], batch: false, reads: Vec::new() });
        let process = || Arc::new(Commands::new(dir.clone(), [nested("same", reads::build_hash()), nested("other", reads::build_hash() ^ 1)]));
        let runs = |name: &str| std::fs::read_to_string(dir.join(format!("runs-{name}"))).map_or(0, |runs| runs.len());
        let first = process();
        assert_eq!(first.answer("same", &[]), Answer::Ready("a".into()));
        assert_eq!(first.answer("same", &[]), Answer::Ready("a".into()));
        assert_eq!(runs("same"), 1);
        std::fs::write(dir.join("nested.txt"), "b").expect("input");
        assert_eq!(first.answer("same", &[]), Answer::Ready("b".into()), "a file the nested dxlint read changed");
        assert_eq!(runs("same"), 2);
        assert_eq!(first.answer("other", &[]), Answer::Ready("b".into()));
        let next = process();
        next.restore(first.kept_runs());
        next.answer("same", &[]);
        next.answer("other", &[]);
        assert_eq!((runs("same"), runs("other")), (2, 2), "only the run another dxlint build answered runs again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_saw_a_run_fail_never_holds_in_a_later_process() {
        let dir = crate::config::source::normalize_path(&std::env::temp_dir().join("dxlint-commands-failure-test"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("input.txt"), "a").expect("input");
        let declared = |argv: &[&str]| Declared { argv: argv.iter().map(|&word| word.to_owned()).collect(), batch: false, reads: Vec::new() };
        let commands = Arc::new(Commands::new(dir.clone(), [
            ("read".to_owned(), declared(&["node", "-e", "process.stdout.write('dxlint-input input.txt\\nok')"])),
            ("refuses".to_owned(), declared(&["node", "-e", "process.exit(3)"])),
            ("missing".to_owned(), declared(&["dxlint-test-no-such-program"])),
        ]));
        let answer = |name: &str| {
            let (answer, reads) = reads::track(|| commands.answer(name, &[]));
            (answer, reads.holds(&mut |dep| dep.holds(), &mut |_| true))
        };
        assert_eq!(answer("read"), (Answer::Ready("ok".into()), true));
        // A failure reports no inputs: only running again tells when its cause is fixed.
        assert!(matches!(answer("refuses"), (Answer::Failed(_), false)), "a later process runs a failed program again");
        assert!(matches!(answer("missing"), (Answer::Failed(why), false) if why.contains("cannot run")), "a later process tries again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inputs_and_sections_are_progress_and_output_stays_whole() {
        let stdout = "dxlint-input a.ts\r\ndxlint-payload 1\nline\ndxlint-error 2\nwhy\ndxlint-payload 3";
        let mut progress = 0;
        let bytes = read_output(stdout.as_bytes(), false, |_, counts| if counts { progress += 1 }).expect("read");
        assert_eq!((progress, bytes.as_slice()), (4, stdout.as_bytes()));
        let mut lines = 0;
        read_output(stdout.as_bytes(), true, |_, counts| if counts { lines += 1 }).expect("read");
        assert_eq!(lines, 6, "a program declaring what it reads makes progress with any line");
    }
}
