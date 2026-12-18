//! `dxlint map`: a project's `transform`s over stdio, one long-lived process
//! (configs load once, files map in milliseconds), or `dxlint map <files>`
//! to print what files map to. The protocol it speaks is dxlint's own
//! (`initialize`, `map`), or a `protocol` declared in `.dx` (`--protocol`),
//! such as std's TypeScript content mapper: adapters translate the neutral
//! mapping ([`crate::engine::transform::Mapped`]) into what a tool wants.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;

use super::{build_project, ConfigArg, Output, Project};
use crate::config::{self, source::{normalize_path, Disk}};
use crate::engine::cache::MappedCache;
use crate::engine::reads::{stamp_unrecorded, Stamp};
use crate::engine::Purpose;
use crate::engine::transform::Mapped;
use crate::expr::Value;
use crate::lsp::transport;

/// How `dxlint map` runs, from the command line.
pub struct Options {
    /// Keep mappings in `.dxcache` (`--no-cache` turns it off).
    pub cache: bool,
    /// `--stats`: where the time went, on stderr at exit.
    pub stats: bool,
    /// `--profile`: transforms, `let`s and `fn`s by time, on stderr at exit;
    /// maps everything afresh, as lint's does.
    pub profile: bool,
    /// The Workbench arc view, being read.
    pub view: Option<std::thread::JoinHandle<Result<super::workbench::View, String>>>,
}

const PROTOCOL_VERSION: u64 = 1;

#[derive(clap::Args)]
pub struct MapArgs {
    /// Print what these files map to instead of serving requests
    pub paths: Vec<PathBuf>,
    /// Serve the `protocol` a `.dx` file declares (`.ts/content-mapper`, a
    /// std module, or a path) instead of dxlint's own
    #[arg(long, value_name = "MODULE|FILE")]
    pub protocol: Option<String>,
}

/// Reads configs as files ask for them, builds one only when a file's
/// mapping isn't kept in its `.dxcache`, and maps files with them.
struct Server {
    cwd: PathBuf,
    /// `--config`: one config for every path.
    config: Option<PathBuf>,
    cache: bool,
    configs: HashMap<PathBuf, Config>,
    stats: Option<Stats>,
    profile: bool,
    /// Reads as the Workbench view, kept current as other threads claim.
    view: bool,
}

#[derive(Default)]
struct Stats {
    view: Duration,
    /// Times the view was read again after another thread's lease.
    refreshes: usize,
    reads: (usize, Duration),
    builds: (usize, Duration),
    files: usize,
    hits: usize,
    /// Files no transform's `requires` let through: never parsed.
    gated: usize,
    mapping: Duration,
}

/// A config as read, built when a file first needs it.
struct Config {
    root: PathBuf,
    /// Each config file's stamp when read: one server outlives edits to them.
    sources: Vec<(PathBuf, Stamp)>,
    state: State,
    cache: Option<MappedCache>,
    profile: bool,
}

enum State {
    Read(config::Loaded),
    Built(Project),
    /// It has errors, printed when it was built and kept as plain text for
    /// protocol clients: a partial config would pass text through unmapped.
    Failed(String),
}

impl Config {
    fn current(&self) -> bool {
        self.sources.iter().all(|(path, stamp)| stamp_unrecorded(path) == *stamp)
    }

    /// `path` as its cache entry names it.
    fn rel(&self, path: &Path) -> String {
        path.strip_prefix(&self.root).unwrap_or(path).to_string_lossy().replace('\\', "/")
    }

    fn project(&mut self, cwd: &Path, stats: &mut Option<Stats>) -> Result<&Project, String> {
        if matches!(self.state, State::Read(_)) {
            let State::Read(loaded) = std::mem::replace(&mut self.state, State::Failed(String::new())) else { unreachable!() };
            let started = Instant::now();
            let (mut stdout, mut stderr) = (std::io::sink(), anstream::StripStream::new(Vec::new()));
            let mut output = Output { cwd, stdout: &mut stdout, stderr: &mut stderr };
            let built = build_project(&mut output, loaded, self.root.clone(), Purpose::Map, Duration::ZERO, Duration::ZERO);
            if let Some(stats) = stats { stats.builds.0 += 1; stats.builds.1 += started.elapsed() }
            let printed = String::from_utf8_lossy(&stderr.into_inner()).trim_end().to_owned();
            if !printed.is_empty() { eprintln!("{printed}") }
            self.state = match built.and_then(|project| if project.config_ok { Ok(project) } else { Err(2) }) {
                Ok(mut project) => {
                    if self.profile { project.linter.enable_profile() }
                    State::Built(project)
                }
                Err(_) => State::Failed(printed),
            };
        }
        match &self.state {
            State::Built(project) => Ok(project),
            State::Failed(errors) => {
                let failed = format!("the `.dx` config in {} does not load", self.root.display());
                Err(if errors.is_empty() { failed } else { format!("{failed}\n{errors}") })
            }
            State::Read(_) => unreachable!("built above"),
        }
    }
}

impl Server {
    fn new(cwd: PathBuf, config: Option<PathBuf>, options: &Options) -> Server {
        Server {
            cwd, config, cache: options.cache && !options.profile, configs: HashMap::new(),
            stats: options.stats.then(Stats::default), profile: options.profile, view: false,
        }
    }

    /// The config `path` (a file or directory) falls under; for a file under
    /// none (a dependency's source a project's files import), the one the
    /// mapper started in.
    fn config_of(&self, path: &Path) -> Option<PathBuf> {
        if let Some(config) = &self.config { return Some(config.clone()) }
        let path = normalize_path(&self.cwd.join(path));
        let directory = if path.is_dir() { path.as_path() } else { path.parent()? };
        config::find(directory).or_else(|| config::find(&self.cwd))
    }

    /// The config `path` falls under, by its key in [`Self::configs`]; read
    /// again when one of its files changed, in the view too: a file another
    /// thread claimed since reads as the view has it.
    fn config(&mut self, path: &Path) -> Result<PathBuf, String> {
        if self.view {
            let started = Instant::now();
            let refreshed = super::workbench::refresh(&self.cwd).map_err(|error| format!("workbench view not refreshed ({error})"))?;
            if let Some(stats) = &mut self.stats { stats.view += started.elapsed(); stats.refreshes += usize::from(refreshed) }
        }
        let config = self.config_of(path).ok_or_else(|| format!("no `.dx` config for {}", path.display()))?;
        if self.configs.get(&config).is_some_and(|read| !read.current()) {
            self.configs.remove(&config);
        }
        if !self.configs.contains_key(&config) {
            let read = self.read(&config);
            self.configs.insert(config.clone(), read);
        }
        Ok(config)
    }

    fn read(&mut self, config: &Path) -> Config {
        let started = Instant::now();
        let (path, between) = if self.config.is_some() { (config.to_path_buf(), Vec::new()) } else { config::loader(config, &Disk) };
        let root = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let (loaded, _) = config::load_tree(&path, |_| between, None, &Disk);
        let sources = loaded.sources.files().filter_map(|(_, file)| file.path.clone())
            .map(|path| { let stamp = stamp_unrecorded(&path); (path, stamp) })
            .collect();
        let cache = self.cache.then(|| MappedCache::open(&root, std::sync::Arc::new(crate::engine::MapKeys::new(&loaded.config))));
        let mut read = Config { root, sources, cache, state: State::Read(loaded), profile: self.profile };
        // Errors in reading it show at once, as building prints them.
        if matches!(&read.state, State::Read(loaded) if !loaded.errors.is_empty()) {
            let _ = read.project(&self.cwd, &mut None);
        }
        if let Some(stats) = &mut self.stats { stats.reads.0 += 1; stats.reads.1 += started.elapsed() }
        read
    }

    fn project(&mut self, path: &Path) -> Result<&Project, String> {
        let key = self.config(path)?;
        let Server { cwd, configs, stats, .. } = self;
        configs.get_mut(&key).expect("read config").project(cwd, stats)
    }

    /// Whether `path` has no config, or one that failed to build.
    fn config_failed(&self, path: &Path) -> bool {
        self.config_of(path).is_none_or(|config| self.configs.get(&config).is_some_and(|config| matches!(config.state, State::Failed(_))))
    }

    fn mapped(&mut self, path: &str, text: &str) -> Result<Mapped, String> {
        let path = normalize_path(&self.cwd.join(path));
        let started = Instant::now();
        let mapped = self.config(&path).and_then(|key| {
            let Server { cwd, configs, stats, .. } = self;
            let config = configs.get_mut(&key).expect("read config");
            let rel = config.rel(&path);
            if let Some(hit) = config.cache.as_ref().and_then(|cache| cache.get(&rel, text)) {
                if let Some(stats) = stats { stats.hits += 1 }
                if crate::engine::transform::map_check() { config.project(cwd, stats)?.linter.check_kept(&path, text, &hit) }
                return Ok(hit);
            }
            let made = config.project(cwd, stats)?.linter.mapped_meeting(&path, text);
            if let (true, Some(stats)) = (made.gated, stats.as_mut()) { stats.gated += 1 }
            if let Some(cache) = &mut config.cache { cache.store(&rel, text, &made.mapped, &made.met, &made.evaluated) }
            Ok(made.mapped)
        });
        if let Some(stats) = &mut self.stats { stats.files += 1; stats.mapping += started.elapsed() }
        mapped
    }

    /// Reads the view while reading the config the server will most likely
    /// need first; a config file another thread holds then reads as the
    /// view has it ([`Config::current`] sees its stamp change).
    fn apply_view(&mut self, view: std::thread::JoinHandle<Result<super::workbench::View, String>>) -> Result<(), String> {
        if let Some(config) = self.config_of(&self.cwd.clone()) { let _ = self.config(&config); }
        let started = Instant::now();
        let view = view.join().unwrap_or_else(|_| Err("reading it panicked".into()))?;
        super::workbench::apply(&view);
        self.view = true;
        if let Some(stats) = &mut self.stats { stats.view += started.elapsed() }
        Ok(())
    }
}

impl Drop for Config {
    /// Keeps the mappings made with it, also when a newer read replaces it.
    fn drop(&mut self) {
        if let Some(Err(error)) = self.cache.take().map(MappedCache::save) {
            eprintln!("note: mappings not kept in {}: {error}", self.root.display());
        }
    }
}

impl Drop for Server {
    /// Says where the time went.
    fn drop(&mut self) {
        if self.profile {
            let (mut stdout, mut stderr) = (std::io::sink(), anstream::stderr());
            let mut output = Output { cwd: &self.cwd, stdout: &mut stdout, stderr: &mut stderr };
            for config in self.configs.values() {
                let State::Built(project) = &config.state else { continue };
                output.err(format_args!("dxlint map: profile of {}", config.root.display()));
                super::info::profile(&mut output, &project.linter, super::Format::Human, &Default::default());
            }
        }
        self.configs.clear();
        if let Some(stats) = &self.stats {
            let ms = |time: Duration| time.as_secs_f64() * 1000.0;
            eprintln!(
                "dxlint map: view {:.0} ms ({} refreshes), {} config reads {:.0} ms, {} builds {:.0} ms, {} files {:.0} ms ({} from cache, {} skipped by requires)",
                ms(stats.view), stats.refreshes, stats.reads.0, ms(stats.reads.1), stats.builds.0, ms(stats.builds.1), stats.files, ms(stats.mapping), stats.hits, stats.gated,
            );
        }
    }
}

impl crate::expr::protocol::Host for Server {
    fn map_file(&mut self, path: &str, text: &str) -> Result<Value<'static>, String> {
        Ok(mapped_value(&self.mapped(path, text)?))
    }

    /// Reads the config afresh: a tool asks when a project (re)opens.
    fn config_identity(&mut self, path: &str) -> Result<Value<'static>, String> {
        let Some(config) = self.config_of(Path::new(path)) else { return Ok(Value::from("no config")) };
        self.configs.remove(&config);
        let project = self.project(Path::new(path))?;
        Ok(Value::from(format!("{:x}", project.linter.identity)))
    }

    fn config_files(&mut self, path: &str) -> Result<Value<'static>, String> {
        Ok(Value::list(self.config_of(Path::new(path)).into_iter().map(|config| Value::from(config.display().to_string())).collect()))
    }
}

/// A mapping as protocol methods read it.
fn mapped_value(mapped: &Mapped) -> Value<'static> {
    let span = |range: &std::ops::Range<usize>| Value::record(vec![
        ("offset".into(), Value::from(range.start)),
        ("end_offset".into(), Value::from(range.end)),
    ]);
    Value::record(vec![
        ("text".into(), Value::from(mapped.text.clone())),
        ("pieces".into(), Value::list(mapped.pieces.iter().map(|piece| Value::record(vec![
            ("output".into(), span(&piece.output)),
            ("source".into(), span(&piece.source)),
            ("kind".into(), Value::from(piece.kind.name())),
        ])).collect())),
        ("problems".into(), Value::list(mapped.problems.iter().map(|problem| Value::record(vec![
            ("message".into(), Value::from(problem.message.clone())),
            ("offset".into(), Value::from(problem.start)),
            ("end_offset".into(), Value::from(problem.end)),
        ])).collect())),
    ])
}

pub(super) fn run(output: &mut Output<'_>, args: &MapArgs, config: &ConfigArg, options: Options, input: &mut impl BufRead, out: &mut impl Write) -> u8 {
    let code = map(output, args, config, options, input, out);
    // `DXLINT_HEAP_STATS`: what a long-lived mapper held.
    if let Some(summary) = crate::alloc::heap::summary() {
        output.err(format_args!("dxlint map: {summary}"));
    }
    code
}

fn map(output: &mut Output<'_>, args: &MapArgs, config: &ConfigArg, mut options: Options, input: &mut impl BufRead, out: &mut impl Write) -> u8 {
    let config = config.config.as_ref().map(|path| normalize_path(&output.cwd.join(path)));
    let mut server = Server::new(output.cwd.to_path_buf(), config, &options);
    // A mapper answering from other threads' unfinished files would mislead
    // its caller: one that can't read the view stops (exit 2).
    if let Some(view) = options.view.take() {
        if let Err(error) = server.apply_view(view) {
            super::render::error(output, &format!("workbench view not applied ({error})"));
            return 2;
        }
    }
    if !args.paths.is_empty() {
        return preview(output, &mut server, &args.paths);
    }
    let protocol = match &args.protocol {
        Some(spec) => match declared(output, spec) {
            Ok(protocol) => Some(protocol),
            Err(code) => return code,
        },
        None => None,
    };
    match protocol {
        Some(protocol) => {
            // Its methods map files through this server.
            let _host = crate::expr::protocol::install(Box::new(server));
            serve(output, input, out, |method, params| protocol.answer(method, params))
        }
        None => serve(output, input, out, |method, params| own(&mut server, method, params)),
    }
}

/// Answers each request until input ends.
fn serve(output: &mut Output<'_>, input: &mut impl BufRead, out: &mut impl Write,
    mut answer: impl FnMut(&str, &serde_json::Value) -> Result<serde_json::Value, String>) -> u8
{
    loop {
        let message = match transport::read(input) {
            Ok(Some(message)) => message,
            Ok(None) => return 0,
            Err(error) => {
                output.err(format_args!("dxlint map: {error}"));
                return 1;
            }
        };
        // Notifications want no answer.
        let Some(id) = message.get("id").cloned() else { continue };
        let reply = match answer(message["method"].as_str().unwrap_or(""), &message["params"]) {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": error } }),
        };
        if transport::write(out, &reply).is_err() { return 1 }
    }
}

/// dxlint's own protocol.
fn own(server: &mut Server, method: &str, params: &serde_json::Value) -> Result<serde_json::Value, String> {
    match method {
        "initialize" => Ok(json!({ "protocolVersion": PROTOCOL_VERSION, "positionEncoding": "utf-8" })),
        "map" => {
            let path = params["path"].as_str().ok_or("map without path")?;
            let text = params["text"].as_str().ok_or("map without text")?;
            let mapped = server.mapped(path, text)?;
            let mut result = to_json(&mapped_value(&mapped));
            if params["sourceMap"].as_bool() == Some(true) {
                result["sourceMap"] = serde_json::Value::String(mapped.source_map(path, text));
            }
            Ok(result)
        }
        _ => Err(format!("unknown method `{method}`")),
    }
}

/// A `protocol` declared in `.dx`, and the config holding its methods.
struct Declared {
    linter: crate::engine::Linter,
    methods: Vec<(String, String)>,
}

impl Declared {
    fn answer(&self, method: &str, params: &serde_json::Value) -> Result<serde_json::Value, String> {
        let (_, function) = self.methods.iter().find(|(name, _)| name == method).ok_or_else(|| format!("unknown method `{method}`"))?;
        crate::expr::Ctx::call_static(&self.linter.grammar, function, vec![from_json(params)]).map(|answer| to_json(&answer))
    }
}

/// `.ts/content-mapper` (a std module) or a `.dx` file declaring one `protocol`.
fn declared(output: &mut Output<'_>, spec: &str) -> Result<Declared, u8> {
    let loaded = if spec.starts_with('.') && !spec.starts_with("./") && !spec.starts_with("..") {
        config::load_text("protocol.dx", &format!("import {spec}\n"), &Disk)
    } else {
        config::load_tree(&normalize_path(&output.cwd.join(spec)), |_| Vec::new(), None, &Disk).0
    };
    let protocols = loaded.config.protocols.clone();
    let built = crate::engine::build_for_lint(loaded, output.cwd.to_path_buf());
    if !built.errors.is_empty() {
        super::render::config_errors(output, &built.errors, &built.sources);
        return Err(2);
    }
    let [protocol] = protocols.as_slice() else {
        let names: Vec<&str> = protocols.iter().map(|protocol| protocol.name.text.as_str()).collect();
        super::render::error(output, &format!("`{spec}` must declare one `protocol`, it declares {}", if names.is_empty() { "none".to_owned() } else { names.join(", ") }));
        return Err(2);
    };
    let methods = protocol.methods.iter().map(|(name, function)| (name.text.clone(), function.clone())).collect();
    Ok(Declared { linter: built.linter.ok_or(2u8)?, methods })
}

/// `dxlint map <files>`: each file's mapped text, problems to stderr.
fn preview(output: &mut Output<'_>, server: &mut Server, paths: &[PathBuf]) -> u8 {
    let mut code = 0;
    for path in paths {
        // As the Workbench view has it, when one is applied.
        let text = match crate::engine::reads::read_unrecorded(&normalize_path(&output.cwd.join(path))).0 {
            Some(text) => text.to_string(),
            None => {
                output.err(format_args!("{}: cannot read it", path.display()));
                code = code.max(1);
                continue;
            }
        };
        let mapped = match server.mapped(&path.to_string_lossy(), &text) {
            Ok(mapped) => mapped,
            Err(error) => {
                // The config's own errors were printed as it was built.
                output.err(format_args!("{}: {}", path.display(), error.lines().next().unwrap_or_default()));
                code = code.max(if server.config_failed(path) { 2 } else { 1 });
                continue;
            }
        };
        if paths.len() > 1 { output.out(format_args!("==> {} <==", path.display())) }
        let shown = mapped.text.strip_suffix('\n').unwrap_or(&mapped.text);
        output.out(format_args!("{shown}"));
        let lines = crate::line_index::LineIndex::new(&text);
        for problem in &mapped.problems {
            let (line, column) = lines.line_col(&text, problem.start);
            output.err(format_args!("{}:{}:{}: {}", path.display(), line + 1, column + 1, problem.message));
            code = code.max(1);
        }
    }
    code
}

use crate::expr::json::{from_json, to_json};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::transform::PieceKind;

    const CONFIG: &str = concat!(
        "import .ts\n",
        "lang js \"*.ts\" \"*.wts\"\n",
        "extend parser ts {\n  files \"*.wts\"\n  production class_modifier |= /state/ same_line peek(accessor_next)\n}\n",
        "in ts_class_property let state_word { value modifier.nodes; find (m) m == \"state\" }\n",
        "in ts_class_property transform state-field {\n",
        "  when state_word != null\n",
        "  rewrite {\n",
        "    at { start: state_word.offset, end: key.offset } as \"\"\n",
        "    at { start: end_offset, end: end_offset } as \" get {key} () {{ return this.{mirror(key)}; }} // {str(key)}\"\n",
        "  }\n",
        "}\n",
    );
    const TEXT: &str = "class A {\n\tstate x = 1;\n}\n";

    fn dir(name: &str, config: &str, wts: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dxlint-map-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".dx"), config).unwrap();
        std::fs::write(dir.join("a.wts"), wts).unwrap();
        dir
    }

    fn serve(args: &MapArgs, requests: &[serde_json::Value], cwd: &Path) -> Vec<serde_json::Value> {
        let mut input = Vec::new();
        for request in requests { transport::write(&mut input, request).unwrap() }
        let (mut stdout, mut stderr, mut replies) = (Vec::new(), Vec::new(), Vec::new());
        let mut output = Output { cwd, stdout: &mut stdout, stderr: &mut stderr };
        let options = Options { cache: false, stats: false, profile: false, view: None };
        run(&mut output, args, &ConfigArg { config: None }, options, &mut std::io::BufReader::new(&input[..]), &mut replies);
        let mut reader = std::io::BufReader::new(&replies[..]);
        std::iter::from_fn(|| transport::read(&mut reader).unwrap()).collect()
    }

    fn server(dir: &Path, config: Option<PathBuf>, cache: bool) -> Server {
        Server::new(dir.to_path_buf(), config, &Options { cache, stats: false, profile: false, view: None })
    }

    fn request(id: u64, method: &str, params: serde_json::Value) -> serde_json::Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    /// dxlint's own protocol: the mapped text, each piece pointing at the
    /// original text it came from, and a source map.
    #[test]
    fn the_own_protocol_maps_a_file_into_pieces() {
        let dir = dir("own", CONFIG, TEXT);
        let file = dir.join("a.wts");
        let args = MapArgs { paths: Vec::new(), protocol: None };
        let replies = serve(&args, &[request(1, "map", json!({ "path": file, "text": TEXT, "sourceMap": true }))], &dir);
        let result = &replies[0]["result"];
        assert_eq!(result["problems"], json!([]), "{result}");
        let output = result["text"].as_str().unwrap();
        assert_eq!(output, "class A {\n\tx = 1; get x () { return this.x; } // x\n}\n");
        let mut kinds = Vec::new();
        for piece in result["pieces"].as_array().unwrap() {
            let at = |span: &serde_json::Value| span["offset"].as_u64().unwrap() as usize..span["end_offset"].as_u64().unwrap() as usize;
            assert_eq!(&output[at(&piece["output"])], &TEXT[at(&piece["source"])]);
            kinds.push(piece["kind"].as_str().unwrap().to_owned());
        }
        // `str(key)` drops the node: the comment's `x` is made up.
        assert_eq!(kinds, ["kept", "kept", "copy", "mirror", "kept"]);
        assert!(result["sourceMap"].as_str().unwrap().contains("\"version\":3"));
        std::fs::remove_dir_all(dir).ok();
    }

    /// std's TypeScript adapter: segments split so original spans are
    /// equal or disjoint (TypeScript's rule), verbatim text matching, the
    /// mirror taking part in no feature, and every byte of the output
    /// mapped: made-up text as featureless atoms over the source before it,
    /// so TypeScript always has a place for an error in it, after a word
    /// behind a zero-length marker of the word's end.
    #[test]
    fn the_typescript_adapter_translates_pieces_into_valid_span_maps() {
        let dir = dir("typescript", CONFIG, TEXT);
        let file = dir.join("a.wts");
        let args = MapArgs { paths: Vec::new(), protocol: Some(".ts/content-mapper".into()) };
        let replies = serve(&args, &[
            request(1, "initialize", json!({})),
            request(2, "openProject", json!({ "configFileName": dir.join("tsconfig.json") })),
            request(3, "transform", json!({ "fileName": file, "content": TEXT })),
        ], &dir);
        assert_eq!(replies[0]["result"]["positionEncoding"], "utf-8");
        assert!(replies[1]["result"]["configIdentity"].as_str().is_some_and(|identity| identity != "no config"), "{}", replies[1]);
        let result = &replies[2]["result"];
        let output = result["text"].as_str().unwrap();
        assert_eq!(result["diagnostics"], json!([]), "{result}");
        let segments: Vec<Vec<u64>> = serde_json::from_value(result["mappings"].clone()).unwrap();
        let mut originals: Vec<(u64, u64)> = Vec::new();
        let mut markers = Vec::new();
        let mut covered = 0;
        for segment in &segments {
            let (virtual_start, length, original_start, original_length) = (segment[0] as usize, segment[1] as usize, segment[2] as usize, segment[3] as usize);
            assert_eq!(virtual_start, covered, "every output byte is mapped, in order: {segments:?}");
            covered = virtual_start + length;
            if length == 0 {
                assert_eq!((original_length, segment[4]), (0, 0), "a word-end marker is zero-length verbatim: {segment:?}");
                markers.push(original_start);
                // The made-up byte after it starts nothing, so no segment shares its start.
                covered += 1;
                continue;
            }
            match segment[4] {
                0 => assert_eq!(&output[virtual_start..covered], &TEXT[original_start..original_start + original_length]),
                1 => assert_eq!(segment.get(5), Some(&0), "made-up text maps as a featureless atom: {segment:?}"),
                kind => panic!("kind {kind}: {segment:?}"),
            }
            originals.push((segment[2], segment[2] + segment[3]));
        }
        assert_eq!(covered, output.len());
        // The copied `x` is followed by made-up text: a cursor at its end stays in the word.
        assert_eq!(markers, [TEXT.find("x =").unwrap() + 1], "{segments:?}");
        originals.sort_unstable();
        originals.dedup();
        assert!(originals.windows(2).all(|pair| pair[0].1 <= pair[1].0), "{originals:?}");
        let mirrors: Vec<&Vec<u64>> = segments.iter().filter(|segment| segment[4] == 0 && segment.len() == 6).collect();
        assert_eq!(mirrors.len(), 1);
        assert_eq!(mirrors[0][5], 0);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Made-up text maps onto one source line next to it, never back across
    /// earlier lines: text before the first piece onto its first line, text
    /// after a piece onto that piece's last line.
    #[test]
    fn made_up_text_maps_onto_one_line() {
        let config = concat!(
            "import .ts\n",
            "lang js \"*.ts\" \"*.wts\"\n",
            "in ts_program transform head { rewrite at { start: 0, end: 0 } as \"/*h*/\" }\n",
            "in ts_class_property transform mark { rewrite at { start: offset, end: offset } as \"/*m*/\" }\n",
        );
        let text = "class A {\n\n\ty = 1;\n}\n";
        let dir = dir("one-line", config, text);
        let args = MapArgs { paths: Vec::new(), protocol: Some(".ts/content-mapper".into()) };
        let replies = serve(&args, &[
            request(1, "initialize", json!({})),
            request(2, "openProject", json!({ "configFileName": dir.join("tsconfig.json") })),
            request(3, "transform", json!({ "fileName": dir.join("a.wts"), "content": text })),
        ], &dir);
        let result = &replies[2]["result"];
        let segments: Vec<Vec<u64>> = serde_json::from_value(result["mappings"].clone()).unwrap();
        let atoms: Vec<&str> = segments.iter().filter(|segment| segment[4] == 1)
            .map(|segment| &text[segment[2] as usize..(segment[2] + segment[3]) as usize]).collect();
        assert_eq!(atoms, ["class A {", "\t"], "{result}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// An argument of a made-up call takes no inlay hints where TypeScript
    /// places them (its first character); the rest of it, and the calls
    /// written in it, keep every feature.
    #[test]
    fn arguments_of_made_up_calls_take_no_inlay_hints() {
        let config = concat!(
            "import .ts\n",
            "lang js \"*.ts\" \"*.wts\"\n",
            "in ts_call transform wrap {\n  rewrite {\n    at { start: offset, end: offset } as \"w(\"\n    at { start: end_offset, end: end_offset } as \")\"\n  }\n}\n",
        );
        let text = "f(1);\n";
        let dir = dir("hintless", config, text);
        let args = MapArgs { paths: Vec::new(), protocol: Some(".ts/content-mapper".into()) };
        let replies = serve(&args, &[
            request(1, "initialize", json!({})),
            request(2, "openProject", json!({ "configFileName": dir.join("tsconfig.json") })),
            request(3, "transform", json!({ "fileName": dir.join("a.wts"), "content": text })),
        ], &dir);
        let result = &replies[2]["result"];
        assert_eq!(result["text"], "w(f(1));\n", "{result}");
        let segments: Vec<Vec<u64>> = serde_json::from_value(result["mappings"].clone()).unwrap();
        let verbatim: Vec<(u64, u64, Option<u64>)> = segments.iter().filter(|segment| segment[4] == 0)
            .map(|segment| (segment[2], segment[3], segment.get(5).copied())).collect();
        assert_eq!(verbatim[0], (0, 1, Some(1_044_479)), "`f` starts the argument: {result}");
        assert!(verbatim[1..].iter().all(|&(_, _, features)| features.is_none()), "{result}");
        std::fs::remove_dir_all(dir).ok();

        // `a / b` as `d(a, b)`: the second argument keeps its space; the
        // hint goes on `b`, where TypeScript places it.
        let config = concat!(
            "import .ts\n",
            "lang js \"*.ts\" \"*.wts\"\n",
            "in ts_binary transform divide {\n  rewrite {\n    at { start: offset, end: offset } as \"d(\"\n    at { start: left.end_offset, end: left.end_offset + 2 } as \",\"\n    at { start: end_offset, end: end_offset } as \")\"\n  }\n}\n",
        );
        let text = "a / b;\n";
        let spaced = self::dir("hintless-spaced", config, text);
        let replies = serve(&args, &[
            request(1, "initialize", json!({})),
            request(2, "openProject", json!({ "configFileName": spaced.join("tsconfig.json") })),
            request(3, "transform", json!({ "fileName": spaced.join("a.wts"), "content": text })),
        ], &spaced);
        let result = &replies[2]["result"];
        assert_eq!(result["text"], "d(a, b);\n", "{result}");
        let segments: Vec<Vec<u64>> = serde_json::from_value(result["mappings"].clone()).unwrap();
        let hintless: Vec<&str> = segments.iter().filter(|segment| segment[4] == 0 && segment.get(5) == Some(&1_044_479))
            .map(|segment| &text[segment[2] as usize..(segment[2] + segment[3]) as usize]).collect();
        assert_eq!(hintless, ["a", "b"], "{result}");
        std::fs::remove_dir_all(spaced).ok();
    }

    /// `--config` maps every file with that config, not their nearest one.
    #[test]
    fn an_explicit_config_maps_every_file() {
        let dir = dir("explicit", "import .ts\n", TEXT);
        let other = dir.join("other.dx");
        std::fs::write(&other, CONFIG).unwrap();
        let mut server = server(&dir, Some(other), false);
        let mapped = server.mapped(&dir.join("a.wts").to_string_lossy(), TEXT).unwrap();
        assert!(mapped.text.contains("get x ()"), "{}", mapped.text);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A mapper holds transforms only, yet maps as the whole config would,
    /// and a wrong rule line still fails it.
    #[test]
    fn mapping_builds_transforms_only() {
        let config = format!("{CONFIG}in ts_class_property rule shout warn \"x\" {{ }}\nrule es-no-var\n");
        let dir = dir("transforms-only", &config, TEXT);
        let file = dir.join("a.wts");
        let mut server = server(&dir, None, false);
        let mapped = server.mapped(&file.to_string_lossy(), TEXT).unwrap();
        let full = crate::engine::build(crate::config::load_text(".dx", &config, &Disk), dir.clone()).linter.expect("compiled");
        assert_eq!(mapped.text, full.mapped(&file, TEXT).text);
        let rules = &server.project(&file).unwrap().linter.rules;
        assert!(!rules.is_empty() && rules.iter().all(|rule| matches!(rule.kind, crate::config::ast::RuleKind::Transform)), "{} rules", rules.len());
        std::fs::write(dir.join(".dx"), format!("{config}rule no-such-rule\n")).unwrap();
        assert!(server.mapped(&file.to_string_lossy(), TEXT).is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    /// One long-lived mapper serves many builds: an edited config maps with
    /// its new text on the next request.
    #[test]
    fn an_edited_config_maps_with_its_new_text() {
        let dir = dir("edited", "import .ts\nlang js \"*.ts\" \"*.wts\"\n", TEXT);
        let file = dir.join("a.wts").to_string_lossy().into_owned();
        let mut server = server(&dir, None, false);
        assert_eq!(server.mapped(&file, TEXT).unwrap().text, TEXT);
        std::fs::write(dir.join(".dx"), CONFIG).unwrap();
        assert!(server.mapped(&file, TEXT).unwrap().text.contains("get x ()"));
        std::fs::remove_dir_all(dir).ok();
    }

    /// Mappings kept in `.dxcache` answer a later mapper without building
    /// its config; a changed file or config maps afresh.
    #[test]
    fn a_later_mapper_answers_from_the_cache() {
        let dir = dir("cached", CONFIG, TEXT);
        let file = dir.join("a.wts").to_string_lossy().into_owned();
        let built = |server: &Server| server.configs.values().all(|config| matches!(config.state, State::Built(_)));
        let expected = server(&dir, None, true).mapped(&file, TEXT).unwrap();
        let mut later = server(&dir, None, true);
        assert_eq!(later.mapped(&file, TEXT).unwrap(), expected);
        assert!(!built(&later));
        assert!(later.mapped(&file, "class B {\n\tstate y = 2;\n}\n").unwrap().text.contains("get y ()"));
        assert!(built(&later));
        drop(later);
        std::fs::write(dir.join(".dx"), format!("{CONFIG}rule es-no-var\n")).unwrap();
        let mut edited = server(&dir, None, true);
        assert_eq!(edited.mapped(&file, TEXT).unwrap(), expected);
        assert!(built(&edited));
        drop(edited);
        // A transform's own text is no part of the config's fingerprint.
        std::fs::write(dir.join(".dx"), CONFIG.replace("// {str(key)}", "// edited {str(key)}")).unwrap();
        assert!(server(&dir, None, true).mapped(&file, TEXT).unwrap().text.contains("// edited"));
        std::fs::remove_dir_all(dir).ok();
    }

    /// A parser extension for some files is no part of the fingerprint, yet
    /// a mapping it shaped maps afresh, and tools see a new config identity
    /// for it as for a transform's edit.
    #[test]
    fn mappings_and_identity_follow_parser_extension_and_transform_edits() {
        use crate::expr::protocol::Host;
        let dir = dir("fronts", CONFIG, TEXT);
        let file = dir.join("a.wts").to_string_lossy().into_owned();
        let identity = |server: &mut Server| format!("{:?}", server.config_identity(&file).unwrap());
        let mut first = server(&dir, None, true);
        assert!(first.mapped(&file, TEXT).unwrap().text.contains("get x ()"));
        let before = identity(&mut first);
        drop(first);
        std::fs::write(dir.join(".dx"), CONFIG.replace("/state/", "/stated/")).unwrap();
        let mut extension = server(&dir, None, true);
        assert!(!extension.mapped(&file, TEXT).unwrap().text.contains("get x ()"));
        let after_extension = identity(&mut extension);
        drop(extension);
        std::fs::write(dir.join(".dx"), CONFIG.replace("// {str(key)}", "// edited {str(key)}")).unwrap();
        let after_transform = identity(&mut server(&dir, None, true));
        assert!(before != after_extension && before != after_transform && after_extension != after_transform);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A mapping waits only on the transforms that met a node of its file:
    /// editing another language's transform keeps it, without a build.
    #[test]
    fn a_mapping_outlives_edits_of_transforms_that_never_met_its_file() {
        let config = |ts: &str, q: &str| format!(concat!(
            "import .ts\nlang js \"*.ts\" \"*.wts\"\nlang q \"*.q\"\n",
            "in ts_call transform ts-mark {{\n  rewrite at {{ start: offset, end: offset }} as \"{}\"\n}}\n",
            "in .q transform q-mark {{\n  rewrite at {{ start: 0, end: 0 }} as \"{}\"\n}}\n",
        ), ts, q);
        let dir = dir("met", &config("T", "Q"), "f();\n");
        std::fs::write(dir.join("b.q"), "word\n").unwrap();
        let (wts, q) = (dir.join("a.wts").to_string_lossy().into_owned(), dir.join("b.q").to_string_lossy().into_owned());
        let built = |server: &Server| server.configs.values().all(|config| matches!(config.state, State::Built(_)));
        let mut first = server(&dir, None, true);
        assert_eq!(first.mapped(&wts, "f();\n").unwrap().text, "Tf();\n");
        assert_eq!(first.mapped(&q, "word\n").unwrap().text, "Qword\n");
        drop(first);
        std::fs::write(dir.join(".dx"), config("U", "Q")).unwrap();
        let mut ts_edited = server(&dir, None, true);
        assert_eq!(ts_edited.mapped(&q, "word\n").unwrap().text, "Qword\n");
        assert!(!built(&ts_edited));
        assert_eq!(ts_edited.mapped(&wts, "f();\n").unwrap().text, "Uf();\n");
        drop(ts_edited);
        std::fs::write(dir.join(".dx"), config("U", "R")).unwrap();
        let mut q_edited = server(&dir, None, true);
        assert_eq!(q_edited.mapped(&wts, "f();\n").unwrap().text, "Uf();\n");
        assert!(!built(&q_edited));
        assert_eq!(q_edited.mapped(&q, "word\n").unwrap().text, "Rword\n");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A mapping waits only on the helpers its run evaluated, folded calls
    /// included: editing one its transform reaches but never ran keeps it.
    #[test]
    fn a_mapping_outlives_edits_of_helpers_its_run_never_evaluated() {
        let config = |used: &str, unused: &str, folded: &str| format!(concat!(
            "import .ts\nlang js \"*.ts\" \"*.wts\"\n",
            "fn used(n) = \"{}\"\nfn unused(n) = \"{}\"\nfn folded() = \"{}\"\n",
            "in ts_call transform mark {{\n  rewrite {{\n",
            "    at {{ start: offset, end: offset }} as if text == \"never()\" then unused(text) else used(text)\n",
            "    at {{ start: end_offset, end: end_offset }} as folded()\n  }}\n}}\n",
        ), used, unused, folded);
        let dir = dir("evaluated", &config("U", "N", "F"), "f();\n");
        let wts = dir.join("a.wts").to_string_lossy().into_owned();
        let built = |server: &Server| server.configs.values().all(|config| matches!(config.state, State::Built(_)));
        assert_eq!(server(&dir, None, true).mapped(&wts, "f();\n").unwrap().text, "Uf()F;\n");
        std::fs::write(dir.join(".dx"), config("U", "M", "F")).unwrap();
        let mut unused = server(&dir, None, true);
        assert_eq!(unused.mapped(&wts, "f();\n").unwrap().text, "Uf()F;\n");
        assert!(!built(&unused), "a helper the run never evaluated");
        drop(unused);
        std::fs::write(dir.join(".dx"), config("V", "M", "F")).unwrap();
        assert_eq!(server(&dir, None, true).mapped(&wts, "f();\n").unwrap().text, "Vf()F;\n");
        std::fs::write(dir.join(".dx"), config("V", "M", "G")).unwrap();
        assert_eq!(server(&dir, None, true).mapped(&wts, "f();\n").unwrap().text, "Vf()G;\n", "a call folded at compile time");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A file no transform's `requires` matches maps unchanged without being
    /// parsed: even broken syntax passes through with no problem.
    #[test]
    fn a_file_no_transform_requires_is_never_parsed() {
        let config = "import .ts\nlang js \"*.ts\" \"*.wts\"\nin ts_call transform marked {\n  requires /\\bmark\\b/\n  rewrite at { start: offset, end: offset } as \"M\"\n}\n";
        let dir = dir("requires", config, "");
        let wts = dir.join("a.wts").to_string_lossy().into_owned();
        let mut server = server(&dir, None, false);
        server.stats = Some(Stats::default());
        let broken = "f(;\n";
        let skipped = server.mapped(&wts, broken).unwrap();
        assert_eq!((skipped.text.as_str(), skipped.problems.len()), (broken, 0));
        assert!(!server.mapped(&wts, "f(; // mark\n").unwrap().problems.is_empty());
        assert_eq!(server.mapped(&wts, "f(); // mark\n").unwrap().text, "Mf(); // mark\n");
        // `--stats` counts the file the gate skipped, not the two it let through.
        assert_eq!(server.stats.as_ref().map(|stats| stats.gated), Some(1));
        std::fs::remove_dir_all(dir).ok();
    }

    /// One syntax error leaves the rest of a file mapped: only what does not
    /// parse passes through as written, with a problem where it failed.
    #[test]
    fn a_file_that_does_not_parse_maps_what_does() {
        let dir = dir("unparsed", CONFIG, "");
        let wts = dir.join("a.wts").to_string_lossy().into_owned();
        let text = "class A {\n\tstate x = 1;\n}\nfunction f() {\n\tconst y = ;\n\tg();\n}\nclass B {\n\tstate z = 2;\n\t(;\n\tstate w = 3;\n}\n";
        let mapped = server(&dir, None, false).mapped(&wts, text).unwrap();
        for getter in ["get x ()", "get z ()", "get w ()"] {
            assert!(mapped.text.contains(getter), "{getter}: {}", mapped.text);
        }
        assert!(mapped.text.contains("\tconst y = ;\n\tg();\n") && mapped.text.contains("\t(;\n"), "{}", mapped.text);
        let at: Vec<&str> = mapped.problems.iter().map(|problem| &text[problem.start..]).collect();
        assert_eq!(at.len(), 2, "{:?}", mapped.problems);
        assert!(at[0].starts_with(";\n\tg();") && at[1].starts_with("(;"), "{:?}", mapped.problems);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A transform its own `files` kept off a file can start applying there.
    #[test]
    fn widening_a_transforms_files_maps_afresh() {
        let config = |files: &str| format!(
            "import .ts\nlang js \"*.ts\" \"*.wts\"\nin ts_call transform ts-scoped {{\n  files \"{files}\"\n  rewrite at {{ start: offset, end: offset }} as \"S\"\n}}\n");
        let dir = dir("scoped", &config("other.wts"), "f();\n");
        let wts = dir.join("a.wts").to_string_lossy().into_owned();
        assert_eq!(server(&dir, None, true).mapped(&wts, "f();\n").unwrap().text, "f();\n");
        std::fs::write(dir.join(".dx"), config("*.wts")).unwrap();
        assert_eq!(server(&dir, None, true).mapped(&wts, "f();\n").unwrap().text, "Sf();\n");
        std::fs::remove_dir_all(dir).ok();
    }

    /// A config with errors maps nothing: no raw text passes through.
    #[test]
    fn a_config_with_errors_fails_the_mapping() {
        let dir = dir("broken", "import ../missing/mod.dx\n", TEXT);
        let mut server = server(&dir, None, false);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut output = Output { cwd: &dir, stdout: &mut stdout, stderr: &mut stderr };
        assert_eq!(preview(&mut output, &mut server, &[dir.join("a.wts")]), 2);
        // A protocol client sees why, not only that it failed.
        let error = server.mapped(&dir.join("a.wts").to_string_lossy(), TEXT).unwrap_err();
        assert!(error.contains("missing") && !error.contains('\u{1b}'), "{error}");
        assert_eq!(String::from_utf8_lossy(&stdout), "");
        std::fs::remove_dir_all(dir).ok();
    }

    /// The worked example: everything stays on its line, and every piece
    /// really is the original's text.
    #[test]
    fn state_members_map_keeping_their_lines() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/engine/transform-state");
        let config = std::fs::read_to_string(root.join(".dx")).unwrap();
        let text = std::fs::read_to_string(root.join("item.wts")).unwrap();
        let built = crate::engine::build(crate::config::load_text(".dx", &config, &Disk), root.clone());
        assert!(built.errors.is_empty(), "{:#?}", built.errors);
        let mapped = built.linter.expect("compiled").mapped(&root.join("item.wts"), &text);
        assert_eq!(mapped.problems, Vec::new());
        assert_eq!(mapped.text.lines().count(), text.lines().count());
        for piece in mapped.pieces.iter().filter(|piece| piece.kind != PieceKind::Renamed) {
            assert_eq!(mapped.text[piece.output.clone()], text[piece.source.clone()]);
        }
        // A read of this file's state is a mask; anything further is a guard.
        assert!(mapped.text.contains(r#"own: ["quality", "seed"]"#), "{}", mapped.text);
        assert!(mapped.text.contains("const s1 = this.mainHand?.attack;"), "{}", mapped.text);
        assert!(mapped.text.contains(r#"volatile: ["listed"]"#), "{}", mapped.text);
    }

    /// Text a `fn` builds keeps where its nodes came from: `copy`, `mirror`
    /// and `renamed` mark pieces anywhere, not only in `rewrite` templates.
    #[test]
    fn functions_building_output_keep_their_pieces() {
        let config = concat!(
            "import .ts\n",
            "fn getter(k) = \" get \" copy(k) \"() {{ return this.\" renamed(k, \"$_{k}\") \"; }} // \" mirror(k)\n",
            "in ts_class_property transform t { rewrite at { start: end_offset, end: end_offset } as getter(key) }\n",
        );
        let text = "class A { x = 1; }";
        let dir = dir("pieces", config, "");
        let built = crate::engine::build(crate::config::load_text(".dx", config, &Disk), dir.clone());
        assert!(built.errors.is_empty(), "{:#?}", built.errors);
        let mapped = built.linter.expect("compiled").mapped(&dir.join("a.ts"), text);
        assert_eq!(mapped.text, "class A { x = 1; get x() { return this.$_x; } // x }");
        let x = text.find('x').expect("x");
        let pieces: Vec<(PieceKind, &str)> = mapped.pieces.iter().filter(|p| p.source == (x..x + 1)).map(|p| (p.kind, &mapped.text[p.output.clone()])).collect();
        assert_eq!(pieces, [(PieceKind::Copy, "x"), (PieceKind::Renamed, "$_x"), (PieceKind::Mirror, "x")]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn linting_never_runs_a_transform() {
        let config = "import .ts\nin ts_class_property transform t error \"mapped only\" { }\n";
        let dir = dir("lint", config, "");
        let built = crate::engine::build(crate::config::load_text(".dx", config, &Disk), dir.clone());
        let linter = built.linter.expect("compiled");
        assert!(linter.lint(&dir.join("a.ts"), "class A { x = 1; }").is_empty());
        assert_eq!(linter.mapped(&dir.join("a.ts"), "class A { x = 1; }").problems.len(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Only a full lint judges `dxlint-ignore` names: a mapping config
    /// rarely has the rules a file's ignores name.
    #[test]
    fn mapping_never_judges_ignored_rule_names() {
        let config = "import .ts\nin ts_class_property transform t error \"mapped only\" { }\nin ts_class_property rule r warn \"r\"\n";
        let text = "// dxlint-ignore elsewhere-rule\nlet y = 1;\n";
        let dir = dir("ignore-names", config, "");
        let built = crate::engine::build(crate::config::load_text(".dx", config, &Disk), dir.clone());
        let linter = built.linter.expect("compiled");
        assert_eq!(linter.mapped(&dir.join("a.ts"), text).problems, Vec::new());
        assert!(linter.lint(&dir.join("a.ts"), text).iter().any(|d| d.message.contains("`elsewhere-rule` is no rule")));
        std::fs::remove_dir_all(dir).ok();
    }

    /// A rule repairs with `fix`, a transform maps with `rewrite`; each
    /// word in the other's place is an error, as is a transform's `suggest`.
    #[test]
    fn rules_and_transforms_take_their_own_edit_clause() {
        let errors = |source: &str| crate::config::load_text("t.dx", &format!("import .ts\n{source}\n"), &Disk).errors.len();
        assert_eq!(errors("in ts_call transform t { rewrite as \"\" }"), 0);
        assert_eq!(errors("in ts_call rule r warn \"x\" { fix as \"\" }"), 0);
        assert_ne!(errors("in ts_call transform t { fix as \"\" }"), 0);
        assert_ne!(errors("in ts_call rule r warn \"x\" { rewrite as \"\" }"), 0);
        assert_ne!(errors("in ts_call transform t rewrite as \"\" {\n suggest \"s\" as \"\"\n}"), 0);
    }
}
