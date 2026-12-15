//! Command line interface.

mod conformance;
mod eval;
mod fixtures;
mod helpers;
mod host;
mod info;
mod lint;
mod map;
#[cfg(windows)]
mod node_step;
mod render;
mod search;
mod suggest;
mod workbench;
mod writes;

#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};

use crate::config::source::{normalize_path, Disk};
use crate::config;
use crate::engine::symbols::Symbols;
use crate::engine::{build_for, Linter, Purpose};
use crate::engine::reads;

#[derive(serde::Deserialize)]
struct SourceRecord {
    path: PathBuf,
    text: String,
}

/// Owns invocation overlays, including restoration on malformed input.
#[derive(Default)]
struct Sources {
    files: Vec<(u64, PathBuf)>,
    previous: Vec<(PathBuf, Option<Arc<str>>)>,
}

impl Sources {
    fn from_records(records: impl IntoIterator<Item = SourceRecord>, cwd: &Path) -> Result<Self, String> {
        let mut sources = Self::default();
        let mut seen = HashSet::new();
        for record in records {
            sources.add(record, cwd, &mut seen)?;
        }
        Ok(sources)
    }

    fn add(&mut self, record: SourceRecord, cwd: &Path, seen: &mut HashSet<PathBuf>) -> Result<(), String> {
        if record.path.as_os_str().is_empty() {
            return Err("source path is empty".into());
        }
        let path = normalize_path(&cwd.join(&record.path));
        if !seen.insert(path.clone()) {
            return Err(format!("duplicate source path: {}", record.path.display()));
        }
        self.previous.push((path.clone(), reads::buffer(&path)));
        self.files.push((record.text.len() as u64, path.clone()));
        reads::set_buffer(&path, &record.text);
        Ok(())
    }

    fn load(path: &Path, cwd: &Path, input: impl Read) -> Result<Self, String> {
        if path == Path::new("-") {
            Self::read(BufReader::new(input), cwd)
        } else {
            let file = std::fs::File::open(cwd.join(path)).map_err(|error| format!("{}: {error}", path.display()))?;
            Self::read(BufReader::new(file), cwd)
        }
    }

    fn read(reader: impl BufRead, cwd: &Path) -> Result<Self, String> {
        let mut sources = Self::default();
        let mut seen = HashSet::new();
        for (index, line) in reader.lines().enumerate() {
            let parse = || -> Result<(), String> {
                let line = line.map_err(|error| error.to_string())?;
                let record: SourceRecord = serde_json::from_str(&line).map_err(|error| error.to_string())?;
                sources.add(record, cwd, &mut seen)
            };
            parse().map_err(|error| format!("sources line {}: {error}", index + 1))?;
        }
        Ok(sources)
    }
}

impl Drop for Sources {
    fn drop(&mut self) {
        for (path, previous) in &self.previous {
            match previous {
                Some(text) => reads::set_buffer(path, text),
                None => reads::drop_buffer(path),
            }
        }
    }
}

struct Output<'a> {
    cwd: &'a Path,
    stdout: &'a mut dyn Write,
    stderr: &'a mut dyn Write,
}

impl Output<'_> {
    fn out(&mut self, args: std::fmt::Arguments<'_>) {
        writeln!(self.stdout, "{args}").expect("write stdout");
    }

    fn err(&mut self, args: std::fmt::Arguments<'_>) {
        writeln!(self.stderr, "{args}").expect("write stderr");
    }
}

#[derive(Parser)]
#[command(name = "dxlint", version, about = "Extremely fast linting with rules written in .dx", subcommand_precedence_over_arg = true)]
pub struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    lint: LintArgs,
    #[command(flatten)]
    config: ConfigArg,
}

#[derive(clap::Args, Clone)]
pub struct ConfigArg {
    /// Config file standing in for its folder's `.dx` (default: each path's nearest `.dx`)
    #[arg(short, long, global = true)]
    pub config: Option<PathBuf>,
}

#[derive(clap::Args)]
pub struct LintArgs {
    /// Files or directories to lint (default: the project root)
    pub paths: Vec<PathBuf>,
    /// JSONL source records ({path,text}); `-` reads stdin instead of a file
    #[arg(long, global = true, value_name = "FILE|-")]
    pub sources: Option<PathBuf>,
    /// Limit lint workers and parallel rule groups (default: available CPUs)
    #[arg(long)]
    pub jobs: Option<std::num::NonZeroUsize>,
    /// Apply fixes in place
    #[arg(long)]
    pub fix: bool,
    /// Emit one read-only fix pass per file (requires --format jsonl; excludes --fix)
    #[arg(long)]
    pub fix_preview: bool,
    /// Output format
    #[arg(long, value_enum, default_value_t = Format::Human)]
    pub format: Format,
    /// Print timing and throughput
    #[arg(long)]
    pub stats: bool,
    /// Every SECONDS, print how many files are done to stderr (for callers
    /// that see output only at the end)
    #[arg(long, value_name = "SECONDS")]
    pub progress: Option<std::num::NonZeroU64>,
    /// Report which matchers and rules cost the most time (implies --no-cache)
    #[arg(long)]
    pub profile: bool,
    /// Lint every file, without reading or writing `.dxcache`
    #[arg(long)]
    pub no_cache: bool,
    /// Steps one type question may take before giving up (default 100000).
    /// A diagnostic ruler: with --profile, questions over it show as cut.
    /// Results depend on it, so it implies --no-cache.
    #[arg(long, value_name = "STEPS")]
    pub semantic_budget: Option<std::num::NonZeroU32>,
    /// In a Workbench agent's shell: lint the disk, not the agent's arc view
    /// (files other threads claim, as at HEAD)
    #[arg(long)]
    pub no_workbench_view: bool,
    /// With --fix in a Workbench agent's shell: fix only files the agent
    /// claims (or Git ignores); others are left as they are
    #[arg(long)]
    pub claimed: bool,
    /// With --fix in a Workbench agent's shell: fix only files nobody claims
    /// (or Git ignores), claiming them; with --claimed, both
    #[arg(long)]
    pub unclaimed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Format {
    /// Readable, grouped by file, sorted
    Human,
    /// One JSON object per diagnostic, streamed as files finish
    Jsonl,
}

#[derive(Subcommand)]
enum Command {
    /// What files map to through their `transform`s: printed, or served over
    /// stdio to build tools (dxlint's protocol, or a `--protocol` adapter)
    Map(map::MapArgs),
    /// Check on-disk rule scenarios (default: fixtures/)
    Fixtures {
        paths: Vec<PathBuf>,
        /// Replace expected outputs with the current results
        #[arg(long)]
        bless: bool,
        /// Scenarios checked at once
        #[arg(long, default_value_t = std::num::NonZeroUsize::MIN)]
        jobs: std::num::NonZeroUsize,
    },
    /// Check the configuration without linting anything
    Check,
    /// List rules with their severity, options and messages
    Rules {
        /// Instead, one JSON line per enabled rule: its defining file and
        /// every config file its compiled checks read (`std/...dx` for
        /// library files)
        #[arg(long)]
        dependencies: bool,
        /// With --dependencies: these configs in one process, each preceded
        /// by a `{"config": <path>, "ok": <bool>}` line (its rule lines
        /// follow when ok)
        #[arg(long, num_args = 1.., requires = "dependencies")]
        configs: Vec<PathBuf>,
    },
    /// Explain a name from the configuration: a rule, layer, field,
    /// attribute, macro, group, option, builtin, fact, function or keyword,
    /// with where it is defined and used
    Describe {
        /// The name (`no-console`, `ts_call`, `callee`, `type_flags`, `group`)
        name: String,
    },
    /// Print the layer tree dxlint builds for a file (for writing matchers)
    Tree {
        file: PathBuf,
        /// Show every node, including nested brackets and escapes
        #[arg(long)]
        all: bool,
        /// Explain one position (`12:5`): the layers covering it, and what
        /// every candidate matcher does there
        #[arg(long, value_name = "LINE:COL")]
        at: Option<String>,
    },
    /// Evaluate an expression on every node of a layer, with the project's
    /// config (attributes, facts and macros included)
    Eval {
        /// Target, as in `in <target> rule`: `ts_call`, `ts_call.callee`, `a, b`
        target: String,
        /// The expression (`type`, `callee.resolved`, `len(text) > 80`)
        expr: String,
        /// Files to evaluate in
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// List files' suggestions (fixes `--fix` never applies), or apply one
    /// in each file. Files whose cached lint still holds are answered from
    /// `.dxcache`
    Suggest {
        #[arg(required = true)]
        files: Vec<PathBuf>,
        /// Only problems covering this position (`12:5`; one file only)
        #[arg(long, value_name = "LINE:COL")]
        at: Option<String>,
        /// Only this rule's problems; a file the cache can't answer runs
        /// only this rule
        #[arg(long)]
        rule: Option<String>,
        /// Apply suggestion N (as listed) of each file's one matching problem
        #[arg(long, value_name = "N")]
        apply: Option<usize>,
        /// With --apply: fill the suggestion's placeholders with this name
        #[arg(long)]
        name: Option<String>,
    },
    /// Search what the config's `index` rules file, as its `search` items
    /// say, reading the words as the config's `dxlint_search` protocol does
    /// (std: as loosely as it can, `reg it bran`, `it wt > 7`); with no
    /// query, list the searches. Answers from what lints kept in
    /// `.dxcache`, reading again only files whose length or time changed
    Search {
        /// Words; `!word` (or `-word` after `--`) leaves out what `word` matches
        query: Vec<String>,
        /// Show at most this many matches (0: all)
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// List the functions available in rule expressions
    Functions,
    /// Lint isolated packed projects from JSONL requests on stdin
    Conformance,
    /// Run the language server on stdio
    Lsp,
    /// Run a `server` the config declares, relaying it with an editor on stdio
    Host {
        /// The server's name
        server: String,
        /// The library (`std/`, `rules/`) to read, when not beside the executable
        #[arg(long)]
        library: Option<PathBuf>,
    },
}

thread_local! {
    /// This thread serves a single invocation ([`run_process`]); callers of
    /// [`run`] that invoke it again (tests) keep library parses for reuse.
    static ONE_INVOCATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// This invocation builds one configuration: when nothing else runs on the
/// thread afterwards, library imports parse in place instead of being kept.
fn building_one_config() {
    if ONE_INVOCATION.with(std::cell::Cell::get) { crate::config::build_one_config() }
}

/// A whole `dxlint` process around [`run`] on the real stdio: the
/// semantic budget lever, the sampler, a worker-sized stack and the
/// end-of-run reports. The binary and the test binary (`npm run check`)
/// both run this.
pub fn run_process(args: Vec<OsString>, color: anstream::ColorChoice) -> u8 {
    #[cfg(feature = "work")]
    crate::work::start();
    if let Some(units) = std::env::var("DXLINT_SEMANTIC_BUDGET").ok().and_then(|units| units.parse().ok()) {
        crate::names::question::Budget::set_per_question(units);
    }
    let code = {
        // The sampler reports when it drops, before the levers do.
        let _sampler = crate::sampler::start_from_env();
        // A file linted on this thread (fixtures, the language server's
        // loop) asks questions as deep as a lint worker's, and the process
        // main thread's stack is far smaller.
        let worker = std::thread::Builder::new().stack_size(crate::engine::WORKER_STACK).spawn(move || {
            ONE_INVOCATION.with(|one| one.set(true));
            let cwd = std::env::current_dir().unwrap_or_default();
            run(args, &cwd, std::io::stdin(), anstream::AutoStream::new(std::io::stdout(), color), anstream::AutoStream::new(std::io::stderr(), color))
        }).expect("main thread");
        worker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    };
    crate::levers::report();
    #[cfg(feature = "work")]
    crate::work::report();
    code
}

/// What `--version` names: the release of the package holding the library
/// (npm sets it at publish, after the binaries are built), else the crate's.
/// Looked up before the arguments are read, so it doesn't settle the library
/// (`host --library` names it after).
fn release_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        let release = crate::config::std_lib::found()
            .and_then(|root| crate::engine::reads::read_unrecorded(&root.join("package.json")).0)
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|json| json.get("version")?.as_str().map(str::to_owned));
        release.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned())
    })
}

/// `DXLINT_OVERLAY=<file>=<text file>`, pairs split like `PATH`: each
/// `<file>` reads as holding `<text file>`'s text, never written, so an edit
/// can be timed on a live project, by every command (lint, rules, tree,
/// map, search). A cache saves as if the file held it.
fn overlay_from_env(cwd: &Path) {
    let Some(spec) = std::env::var_os("DXLINT_OVERLAY") else { return };
    for pair in std::env::split_paths(&spec) {
        let pair = pair.to_string_lossy().into_owned();
        let Some((file, text_file)) = pair.split_once('=') else { continue };
        if let (Some(text), _) = reads::read_unrecorded(&normalize_path(&cwd.join(text_file))) {
            reads::set_buffer(&normalize_path(&cwd.join(file)), &text);
        }
    }
}

/// Runs one invocation without changing the process directory or exiting.
/// Writers receive terminal style sequences; the host chooses colour policy.
pub fn run<I, T, R, W, E>(args: I, cwd: &Path, input: R, mut stdout: W, mut stderr: E) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
    R: Read + Send + 'static,
    W: Write + Send + 'static,
    E: Write,
{
    use clap::{CommandFactory, FromArgMatches};
    let parsed = Cli::command().version(release_version()).try_get_matches_from(args)
        .and_then(|matches| Cli::from_arg_matches(&matches));
    let cli = match parsed {
        Ok(cli) => cli,
        Err(error) => {
            let writer: &mut dyn Write = if error.use_stderr() { &mut stderr } else { &mut stdout };
            write!(writer, "{}", error.render().ansi()).expect("write arguments");
            return error.exit_code() as u8;
        }
    };
    if cli.lint.fix_preview && (cli.lint.format != Format::Jsonl || cli.lint.fix) {
        let mut output = Output { cwd, stdout: &mut stdout, stderr: &mut stderr };
        render::error(&mut output, "--fix-preview requires --format jsonl and cannot be combined with --fix");
        return 2;
    }
    if (cli.lint.claimed || cli.lint.unclaimed) && !(cli.lint.fix && workbench::active()) {
        let mut output = Output { cwd, stdout: &mut stdout, stderr: &mut stderr };
        render::error(&mut output, "--claimed and --unclaimed choose which files --fix writes in a Workbench agent's shell");
        return 2;
    }
    // Clap global arguments cannot reference root-only conflict IDs.
    if cli.lint.sources.is_some() && (!cli.lint.paths.is_empty() || cli.lint.fix) {
        let mut output = Output { cwd, stdout: &mut stdout, stderr: &mut stderr };
        render::error(&mut output, "--sources cannot be combined with positional lint paths or --fix");
        return 2;
    }
    if matches!(&cli.command, Some(Command::Lsp)) {
        if cli.lint.sources.is_some() {
            let mut output = Output { cwd, stdout: &mut stdout, stderr: &mut stderr };
            render::error(&mut output, "--sources cannot be combined with lsp");
            return 2;
        }
        return crate::lsp::run(input, stdout, &mut stderr);
    }
    if let Some(Command::Host { server, library }) = &cli.command {
        if let Some(library) = library {
            if !crate::config::std_lib::use_root(library.clone()) {
                let _ = writeln!(stderr, "dxlint host: the library was settled before `--library` could name it");
            }
        }
        return host::run(cwd, server, input, stdout, &mut stderr);
    }
    overlay_from_env(cwd);
    if let Some(Command::Map(args)) = &cli.command {
        if cli.lint.sources.is_some() || !cli.lint.paths.is_empty() || cli.lint.fix || cli.lint.fix_preview
            || cli.lint.jobs.is_some() || cli.lint.semantic_budget.is_some()
            || cli.lint.format != Format::Human {
            let mut output = Output { cwd, stdout: &mut stdout, stderr: &mut stderr };
            render::error(&mut output, "map accepts only --config, --protocol, --no-cache, --stats, --profile and file paths");
            return 2;
        }
        // Read beside the first config, as lint does.
        let view = (workbench::active() && !cli.lint.no_workbench_view).then(|| workbench::start(cwd.to_path_buf()));
        let options = map::Options { cache: !cli.lint.no_cache, stats: cli.lint.stats, profile: cli.lint.profile, view };
        // Serving, stdout carries only protocol messages.
        if args.paths.is_empty() {
            let mut no_output = std::io::sink();
            let mut output = Output { cwd, stdout: &mut no_output, stderr: &mut stderr };
            return map::run(&mut output, args, &cli.config, options, &mut std::io::BufReader::new(input), &mut stdout);
        }
        let mut output = Output { cwd, stdout: &mut stdout, stderr: &mut stderr };
        return map::run(&mut output, args, &cli.config, options, &mut std::io::BufReader::new(std::io::empty()), &mut std::io::sink());
    }
    let mut output = Output { cwd, stdout: &mut stdout, stderr: &mut stderr };
    if matches!(&cli.command, Some(Command::Conformance)) {
        if cli.lint.sources.is_some() || !cli.lint.paths.is_empty() || cli.lint.fix || cli.lint.fix_preview
            || cli.lint.jobs.is_some() || cli.lint.stats || cli.lint.profile || cli.lint.no_cache || cli.lint.semantic_budget.is_some()
            || cli.lint.format != Format::Human {
            render::error(&mut output, "conformance accepts only --config; lint options are fixed by the worker protocol");
            return 2;
        }
        return conformance::run(&mut output, &cli.config, input);
    }
    let sources = match cli.lint.sources.as_ref().map(|path| Sources::load(path, cwd, input)).transpose() {
        Ok(sources) => sources,
        Err(error) => {
            render::error(&mut output, &error);
            return 2;
        }
    };
    let config = &cli.config;
    // Lint reads the view itself (beside its config loads); fixture runs read
    // only their scenarios.
    if !matches!(cli.command, None | Some(Command::Fixtures { .. }) | Some(Command::Functions)) {
        if let Err(code) = tool_view(&mut output, &cli.lint) { return code }
    }
    match cli.command {
        Some(Command::Fixtures { paths, bless, jobs }) => fixtures::run(&mut output, &paths, bless, jobs.get()),
        None => lint::run(&mut output, cli.lint, config, sources.as_ref()),
        Some(Command::Check) => {
            // `check --fix`: only the config's own older forms, no lint.
            if cli.lint.fix {
                if let Some(path) = config_path(output.cwd, config) {
                    fix_config(&mut output, &path, &path.parent().map(Path::to_path_buf).unwrap_or_default());
                }
            }
            match load(&mut output, config) {
                Ok(Project { config_ok: true, .. }) => {
                    output.err(format_args!("config ok"));
                    0
                }
                Ok(_) => 2,
                Err(code) => code,
            }
        }
        Some(Command::Rules { dependencies: true, configs }) if !configs.is_empty() => {
            let mut failed = false;
            for path in configs {
                let loaded = load(&mut output, &ConfigArg { config: Some(path.clone()) });
                let ok = matches!(&loaded, Ok(Project { config_ok: true, .. }));
                let quoted = serde_json::to_string(&path.to_string_lossy()).expect("path as json");
                output.out(format_args!("{{\"config\":{quoted},\"ok\":{ok}}}"));
                match loaded {
                    Ok(p) if ok => { failed |= info::rule_dependencies(&mut output, &p.linter, p.symbols.as_deref().expect("tooling symbols")) != 0 }
                    _ => failed = true,
                }
            }
            if failed { 2 } else { 0 }
        }
        Some(Command::Rules { dependencies, .. }) => match load(&mut output, config) {
            Ok(Project { config_ok: false, .. }) if dependencies => 2,
            Ok(p) if dependencies => info::rule_dependencies(&mut output, &p.linter, p.symbols.as_deref().expect("tooling symbols")),
            Ok(p) => info::rules(&mut output, &p.linter),
            Err(code) => code,
        },
        Some(Command::Describe { name }) => match load(&mut output, config) {
            Ok(p) => info::describe(&mut output, p.symbols.as_deref().expect("tooling symbols"), &name),
            Err(code) => code,
        },
        Some(Command::Tree { file, all, at }) => match load(&mut output, config) {
            Ok(p) => match at {
                Some(at) => info::explain(&mut output, &p.linter, &file, &at),
                None => info::tree(&mut output, &p.linter, &file, all),
            },
            Err(code) => code,
        },
        Some(Command::Eval { target, expr, files }) => eval::run(&mut output, config, &target, &expr, &files),
        Some(Command::Suggest { files, at, rule, apply, name }) => match load_for_lint(&mut output, config) {
            Ok(p) => suggest::run(&mut output, &p.linter, &suggest::Request {
                files: &files, at: at.as_deref(), rule: rule.as_deref(), apply, name: name.as_deref(),
                cache: !cli.lint.no_cache, stats: cli.lint.stats,
            }),
            Err(code) => code,
        },
        Some(Command::Search { query, limit }) => search::run(&mut output, config, &search::Request {
            query: &query.join(" "), limit, jsonl: cli.lint.format == Format::Jsonl, cache: !cli.lint.no_cache, stats: cli.lint.stats,
        }),
        Some(Command::Functions) => info::functions(&mut output),
        Some(Command::Conformance) => unreachable!("conformance owns its input"),
        Some(Command::Map(_)) => unreachable!("map owns its streams"),
        Some(Command::Lsp | Command::Host { .. }) => unreachable!("they own their streams"),
    }
}

/// In a Workbench agent's shell, tools read the arc view as lint does. One
/// that can't be read stops the tool (exit 2): a mapper or config check
/// answering from other threads' unfinished files would mislead its caller.
fn tool_view(output: &mut Output<'_>, lint: &LintArgs) -> Result<(), u8> {
    if !workbench::active() || lint.no_workbench_view { return Ok(()) }
    workbench::apply_now(output.cwd).map_err(|error| {
        render::error(output, &format!("workbench view not applied ({error})"));
        2
    })
}

/// A built linter, and whether its config had no errors.
pub struct Project {
    pub linter: Linter,
    pub symbols: Option<std::sync::Arc<Symbols>>,
    /// `false` when config errors were printed: the linter still runs with
    /// every part that built, but the command should fail in the end.
    pub config_ok: bool,
    /// Reading the config with its imports, then building the linter.
    pub load_time: std::time::Duration,
    /// The part of `load_time` spent lexing.
    pub lex_time: std::time::Duration,
    pub build_time: std::time::Duration,
    pub build_phases: Vec<(&'static str, std::time::Duration)>,
    /// A lint build compiled this run, to keep for the next
    /// ([`crate::engine::kept_build`]).
    pub kept: Option<crate::engine::kept_build::Pending>,
}

/// Loads and builds the linter, printing any config errors. Only a
/// missing config is fatal: a broken one lints with what still works.
fn load(output: &mut Output<'_>, arg: &ConfigArg) -> Result<Project, u8> {
    load_with(output, arg, None, Purpose::Tooling)
}

fn load_for_lint(output: &mut Output<'_>, arg: &ConfigArg) -> Result<Project, u8> {
    load_with(output, arg, None, Purpose::Lint)
}

/// The config a run on `dir` loads: the `--config` file (standing in for
/// its folder's `.dx`), else the one `dir`'s nearest `.dx` loads with
/// ([`config::loader`]); with the configs between them that may fold in.
fn root_config(arg: &ConfigArg, cwd: &Path, dir: &Path) -> Option<(PathBuf, Vec<PathBuf>)> {
    match &arg.config {
        Some(p) => {
            let config = normalize_path(&cwd.join(p));
            let between = config::below(&config, dir);
            Some((config, between))
        }
        None => config::find(dir).map(|nearest| config::loader(&nearest, &Disk)),
    }
}

/// The config the current directory loads ([`root_config`]), the configs
/// between folded in, as linting does. `extra`: see [`config::load_tree`].
fn load_with(output: &mut Output<'_>, arg: &ConfigArg, extra: Option<(&str, &str)>, purpose: Purpose) -> Result<Project, u8> {
    let Some((path, between)) = root_config(arg, output.cwd, output.cwd) else {
        render::error(output, &config::not_found_message());
        return Err(2);
    };
    load_tree_with(output, &path, |_| between, extra, purpose).map(|(project, _)| project)
}

fn load_from_with(output: &mut Output<'_>, path: &Path, purpose: Purpose) -> Result<Project, u8> {
    load_tree_with(output, path, |_| Vec::new(), None, purpose).map(|(project, _)| project)
}

/// [`load_from_with`], folding the nested configs below it that fold
/// ([`config::load_tree`]); also returns the folded ones.
fn load_tree_with(
    output: &mut Output<'_>,
    path: &Path,
    nested: impl FnOnce(&crate::path_globs::PathGlobs) -> Vec<PathBuf>,
    extra: Option<(&str, &str)>,
    purpose: Purpose,
) -> Result<(Project, Vec<PathBuf>), u8> {
    let root = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let started = std::time::Instant::now();
    // A lint build kept from the last run: used while its sources, and the
    // nested configs found with its ignores, read as they did.
    let keeps = purpose == Purpose::Lint && extra.is_none();
    let (nested, looked): (Box<dyn FnOnce(&crate::path_globs::PathGlobs) -> Vec<PathBuf> + '_>, _) = match keeps.then(|| crate::engine::kept_build::candidate(path, &Disk)).flatten() {
        Some(candidate) => {
            let found = nested(candidate.ignores());
            if let Some((built, folded)) = candidate.built(&root, &found, &Disk) {
                let load_time = started.elapsed();
                return project(output, built, load_time, std::time::Duration::ZERO, std::time::Duration::ZERO, None).map(|project| (project, folded));
            }
            // The same sources: the same ignores found these.
            (Box::new(move |_| found), Some(std::cell::RefCell::default()))
        }
        None => (Box::new(nested), keeps.then(std::cell::RefCell::default)),
    };
    config::lexer::take_lexing_time();
    let (loaded, folded) = config::load_tree(path, |ignores| {
        let found = nested(ignores);
        if let Some(looked) = &looked { *looked.borrow_mut() = Some((ignores.clone(), found.clone())) }
        found
    }, extra, &Disk);
    let load_time = started.elapsed();
    let lex_time = config::lexer::take_lexing_time();
    let built_at = std::time::Instant::now();
    let built = build_for(loaded, root, purpose);
    let build_time = built_at.elapsed();
    let kept = looked.and_then(|looked| looked.into_inner())
        .and_then(|(ignores, found)| crate::engine::kept_build::pending(&built, path.to_path_buf(), ignores, found, folded.clone()));
    project(output, built, load_time, lex_time, build_time, kept).map(|project| (project, folded))
}

/// The config file `arg` names, else the nearest one above `cwd`.
fn config_path(cwd: &Path, arg: &ConfigArg) -> Option<PathBuf> {
    root_config(arg, cwd, cwd).map(|(path, _)| path)
}

/// `--fix` on a config written in an older form: writes the edits its
/// errors carry ([`config::error::ConfigError::fix`]) into its `.dx` files
/// (library ones too), reading it again after each pass, since fixing one
/// form can reveal the next; a pass changing nothing ends it.
fn fix_config(output: &mut Output<'_>, path: &Path, root: &Path) {
    const PASSES: usize = 8;
    for _ in 0..PASSES {
        let (loaded, _) = config::load_tree(path, |_| Vec::new(), None, &Disk);
        let macro_joins = loaded.config.macro_joins.clone();
        let in_macro = |span: Option<config::source::Span>| span.is_some_and(|span| macro_joins.iter().any(|join| join.file == span.file
            && (join.start >= span.start && join.end <= span.end || span.start >= join.start && span.end <= join.end)));
        // Tooling builds every item, used or not: all of them migrate.
        let built = build_for(loaded, root.to_path_buf(), Purpose::Tooling);
        // Two fixes for the same text (a join both in a comma slot and of
        // lists): the later stage's, which knows more, wins.
        let mut fixes: Vec<&config::error::ConfigError> = Vec::new();
        for error in built.errors.iter().filter(|error| !error.fix.is_empty() && !in_macro(error.span)) {
            fixes.retain(|earlier| earlier.span != error.span);
            fixes.push(error);
        }
        let mut by_file: std::collections::BTreeMap<u32, Vec<(u32, u32, String)>> = std::collections::BTreeMap::new();
        for (span, text) in fixes.iter().flat_map(|error| &error.fix) {
            let edits = by_file.entry(span.file.0).or_default();
            let edit = (span.start, span.end, text.clone());
            if !edits.contains(&edit) { edits.push(edit) }
        }
        // Library texts are read once per process: after editing one, the
        // next pass needs a fresh run.
        let mut library = false;
        let changes: Vec<writes::Change> = by_file.into_iter().filter_map(|(file, edits)| {
            let source = built.sources.get(config::source::FileId(file));
            let path = match &source.path {
                Some(path) => path.clone(),
                None => {
                    library = true;
                    config::std_lib::path_of(&source.name)?
                }
            };
            Some(writes::Change { path, moved: None, text: config_edited(&source.text, edits) })
        }).collect();
        if changes.is_empty() {
            return;
        }
        match writes::commit(root, &changes) {
            Ok(refused) if refused.is_empty() && library => {
                render::note(output, &format!("fixed older `.dx` forms in {} file(s), library ones among them: run again for what they reveal", changes.len()));
                return;
            }
            Ok(refused) if refused.is_empty() => render::note(output, &format!("fixed older `.dx` forms in {} file(s)", changes.len())),
            Ok(refused) => {
                for r in refused { render::error(output, &format!("{}: {}", r.path.display(), r.why)) }
                return;
            }
            Err(why) => {
                render::error(output, &why);
                return;
            }
        }
    }
}

/// `text` with `edits` (`start`, `end`, replacement) applied; an edit
/// overlapping an earlier one waits for the next pass.
fn config_edited(text: &str, mut edits: Vec<(u32, u32, String)>) -> String {
    edits.sort_by_key(|&(start, end, _)| (start, end));
    let mut out = String::with_capacity(text.len());
    let mut at = 0usize;
    for (start, end, replacement) in edits {
        let (start, end) = (start as usize, end as usize);
        if start < at || end > text.len() || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        out.push_str(&text[at..start]);
        out.push_str(&replacement);
        at = end;
    }
    out.push_str(&text[at..]);
    out
}

/// Builds a read config, printing its errors.
fn build_project(output: &mut Output<'_>, loaded: config::Loaded, root: PathBuf, purpose: Purpose, load_time: std::time::Duration, lex_time: std::time::Duration) -> Result<Project, u8> {
    let started = std::time::Instant::now();
    let built = build_for(loaded, root, purpose);
    project(output, built, load_time, lex_time, started.elapsed(), None)
}

/// A built config's project, its errors printed.
fn project(output: &mut Output<'_>, built: crate::engine::Built, load_time: std::time::Duration, lex_time: std::time::Duration,
    build_time: std::time::Duration, kept: Option<crate::engine::kept_build::Pending>) -> Result<Project, u8> {
    let config_ok = built.errors.is_empty();
    if !config_ok {
        render::config_errors(output, &built.errors, &built.sources);
    }
    match built.linter {
        Some(linter) => Ok(Project { linter, symbols: built.symbols, config_ok, load_time, lex_time, build_time, build_phases: built.phases, kept }),
        None => Err(2),
    }
}
