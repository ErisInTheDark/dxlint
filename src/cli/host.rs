//! `dxlint host <server>`: runs a `server` the root config declares, standing
//! between it and the editor. A request its `protocol` has a method for is
//! answered by that method, which may `forward` it, `ask` the server more and
//! read the config's `hover`s; everything else passes through as it is.
//!
//! The server's `document`s open unsaved after `initialized`. One computed
//! by an expression (`document "path" as ...`) is worked out on a thread of
//! its own while the editor shows progress, then opened; the editor is asked
//! to watch the files the commands it ran read, and a change to one works it
//! out again, the server getting the new text when it differs.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use serde_json::{json, Value as Json};

use crate::config::ast::{DocumentSource, ServerDocument};
use crate::config::source::{normalize_path, Disk};
use crate::config::{self};
use crate::engine::cache::MappedCache;
use crate::engine::commands::Answer;
use crate::engine::Linter;
use crate::expr::json::{from_json, to_json};
use crate::expr::Value;
use crate::line_index::LineIndex;
use crate::lsp::{transport, uri};

/// A message from either side, one side ending, or computed documents.
enum Event {
    Editor(Json),
    Server(Json),
    EditorClosed,
    ServerClosed,
    Documents(Computed),
    /// What a pass is on.
    Progress(Step),
}

/// A step of a pass working out documents, for the status bar: the
/// protocol's `dxlint/progress` method words it (`{ message, percentage }`
/// from the step as a record), else [`Step::plain`] does.
#[derive(Clone, Default)]
struct Step {
    /// `command`, `listing`, `asking` or `document`.
    kind: &'static str,
    /// The command, folder, helper server or document.
    name: String,
    /// Which of `total` (the documents of a listed set; a running count
    /// for listings and asks).
    index: usize,
    total: usize,
    /// How far into the document: part `part` of `parts`.
    part: usize,
    parts: usize,
    /// A command's seconds so far and the last line it printed on stderr.
    elapsed: u64,
    said: String,
}

impl Step {
    fn value(&self) -> Value<'static> {
        from_json(&json!({
            "step": self.kind, "name": self.name, "index": self.index, "total": self.total,
            "part": self.part, "parts": self.parts, "elapsed": self.elapsed, "said": self.said,
        }))
    }

    /// The host's own wording (and percent, when known).
    fn plain(&self) -> (String, Option<u32>) {
        let name = &self.name;
        match self.kind {
            "command" => {
                let said = if self.said.is_empty() { String::new() } else { format!(": {}", self.said) };
                (format!("running `{name}` ({}){said}", elapsed_text(std::time::Duration::from_secs(self.elapsed))), fraction_percent(&self.said))
            }
            "listing" => (format!("listing {name} ({})", self.index), None),
            "asking" => (format!("asking `{name}` ({})", self.index), None),
            _ => (format!("preparing {name} ({} / {})", self.part, self.parts), (self.parts > 0).then(|| (self.part * 100 / self.parts) as u32)),
        }
    }
}

/// How a server's protocol words its steps: its `dxlint/progress` method.
type Wording = Box<dyn Fn(&Step) -> Option<(String, Option<u32>)>>;

/// What working out the computed documents gave: each one's path and text
/// (or why it failed) and where the stretches of assembled ones came from.
/// A pass posts one as each document or set is ready (a slow one doesn't
/// hold back the rest), the last with `finished`.
struct Computed {
    texts: Vec<(String, Result<String, String>)>,
    sources: Vec<(String, Vec<Source>)>,
    /// For a `documents as` line (by index): the files it read.
    read: Option<(usize, HashSet<PathBuf>)>,
    finished: Option<Finished>,
}

/// The editor's open files, by path: the text it has, saved or not.
type Buffers = Arc<std::sync::Mutex<HashMap<PathBuf, String>>>;
type SharedHelpers = Arc<std::sync::Mutex<super::helpers::Helpers>>;

/// How long after an edit to a file a `documents as` line read the line is
/// worked out again: edits in a burst redo it once.
const EDIT_QUIET: std::time::Duration = std::time::Duration::from_millis(300);

/// How often a running command's status says how long it has been going.
const COMMAND_TICK: std::time::Duration = std::time::Duration::from_secs(3);

/// `12s`, `2m 10s`.
fn elapsed_text(elapsed: std::time::Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 { format!("{seconds}s") } else { format!("{}m {}s", seconds / 60, seconds % 60) }
}

/// How far along a line saying `i/n` (or `i / n`) is, in percent.
fn fraction_percent(line: &str) -> Option<u32> {
    let words: Vec<&str> = line.split(|c: char| c.is_whitespace() || c == '(' || c == ')').filter(|w| !w.is_empty()).collect();
    let numbers = |w: &str| w.parse::<u64>().ok();
    words.iter().enumerate().find_map(|(i, word)| {
        let (done, total) = match word.split_once('/') {
            Some((a, b)) if !a.is_empty() && !b.is_empty() => (numbers(a)?, numbers(b)?),
            _ if *word == "/" && i > 0 => (numbers(words[i - 1])?, numbers(words.get(i + 1)?)?),
            _ => return None,
        };
        (total > 0 && done <= total).then(|| u32::try_from(done * 100 / total).unwrap_or(100))
    })
}

/// A file's text as `read_text` sees it: the editor's when it has it open.
fn current_text(buffers: &Buffers, path: &Path) -> Option<String> {
    let path = normalize_path(path);
    let open = buffers.lock().expect("buffers").get(&path).cloned();
    open.or_else(|| crate::engine::reads::read_unrecorded(&path).0.map(|text| text.to_string()))
}

/// Keeps `buffers` at the editor's text for a document notification; the
/// path whose text changed, if any.
fn follow_buffer(buffers: &Buffers, method: &str, params: &Json) -> Option<PathBuf> {
    let path = normalize_path(&uri::to_path(params["textDocument"]["uri"].as_str()?)?);
    let mut buffers = buffers.lock().expect("buffers");
    match method {
        "textDocument/didOpen" => {
            let text = params["textDocument"]["text"].as_str()?.to_owned();
            let saved = crate::engine::reads::read_unrecorded(&path).0;
            let differs = saved.as_deref() != Some(text.as_str());
            buffers.insert(path.clone(), text);
            differs.then_some(path)
        }
        "textDocument/didChange" => {
            let text = buffers.get_mut(&path)?;
            for change in params["contentChanges"].as_array()? {
                let Some(new) = change["text"].as_str() else { continue };
                match change.get("range") {
                    None => *text = new.to_owned(),
                    Some(range) => {
                        let index = LineIndex::new(text);
                        let at = |position: &Json| index.from_utf16(text, position["line"].as_u64().unwrap_or(0) as u32, position["character"].as_u64().unwrap_or(0) as u32);
                        let (start, end) = (at(&range["start"]), at(&range["end"]));
                        text.replace_range(start..end.max(start), new);
                    }
                }
            }
            Some(path)
        }
        "textDocument/didClose" => {
            let text = buffers.remove(&path)?;
            let saved = crate::engine::reads::read_unrecorded(&path).0;
            (saved.as_deref() != Some(text.as_str())).then_some(path)
        }
        _ => None,
    }
}

/// The end of a pass: the files the commands it ran read, whether it worked
/// out every document (else only lines an edit touched), and how long it took.
struct Finished {
    inputs: Vec<PathBuf>,
    whole: bool,
    took: std::time::Duration,
}

/// A stretch of an assembled document mapped from `file`, starting at
/// `source` there.
#[derive(Clone)]
struct Source {
    output: std::ops::Range<usize>,
    file: Arc<Path>,
    source: std::ops::Range<usize>,
    /// Copied text: offsets inside it match one for one.
    aligned: bool,
}

/// The documents assembled from mapped files, by uri: their text, and where
/// each stretch came from.
type Sources = Rc<RefCell<HashMap<String, (String, Vec<Source>)>>>;

/// A document `documents as` lists: `parts` joined, a `{ file }` part being
/// that file as its transforms map it.
/// `progress` hears the document's path and how far it is (part, parts).
fn assemble(linter: &Linter, cache: &mut Option<MappedCache>, root: &Path, document: &Value<'_>, progress: &dyn Fn(&str, usize, usize)) -> Result<(String, String, Vec<Source>), String> {
    fn field<'v>(value: &'v Value<'_>, name: &str) -> Option<&'v Value<'v>> {
        match value {
            Value::Record(entries) => entries.iter().find(|(key, _)| key.to_string() == name).map(|(_, value)| value),
            _ => None,
        }
    }
    let path = field(document, "path").map(|path| path.text().into_owned()).ok_or("a listed document needs a `path`")?;
    let mut text = String::new();
    let mut sources = Vec::new();
    let parts = field(document, "parts").map(|parts| parts.item_slice().to_vec()).unwrap_or_default();
    let total = parts.len();
    for (index, part) in parts.into_iter().enumerate() {
        if index % 25 == 0 { progress(&path, index, total) }
        // `{ text, as, from }`: text mapped as if it were the file `as`, all
        // of it coming from `from` (`{ file, offset }`).
        if let (Some(written), Some(alias)) = (field(&part, "text"), field(&part, "as")) {
            let written = written.text().into_owned();
            let mapped = linter.mapped(&root.join(alias.text().as_ref()), &written);
            let from = field(&part, "from");
            let source = from.and_then(|from| field(from, "file")).map(|file| Arc::<Path>::from(root.join(file.text().as_ref())));
            let offset = match from.and_then(|from| field(from, "offset")) {
                Some(Value::Num(offset)) => *offset as usize,
                _ => 0,
            };
            let at = text.len();
            text.push_str(&mapped.text);
            if let Some(file) = source {
                sources.push(Source { output: at..text.len(), file, source: offset..offset, aligned: false });
            }
            continue;
        }
        let Some(file) = field(&part, "file") else {
            text.push_str(&part.text());
            continue;
        };
        let file: Arc<Path> = Arc::from(PathBuf::from(file.text().into_owned()));
        let Some(source) = crate::engine::reads::read_unrecorded(&file).0 else { continue };
        let rel = file.strip_prefix(root).unwrap_or(&file).to_string_lossy().replace('\\', "/");
        let mapped = match cache.as_ref().and_then(|cache| cache.get(&rel, &source)) {
            Some(hit) => {
                linter.check_kept(&file, &source, &hit);
                hit
            }
            None => {
                let made = linter.mapped_meeting(&file, &source);
                if let Some(cache) = cache { cache.store(&rel, &source, &made.mapped, &made.met, &made.evaluated) }
                made.mapped
            }
        };
        let at = text.len();
        text.push_str(&mapped.text);
        sources.extend(mapped.pieces.iter().map(|piece| Source {
            output: piece.output.start + at..piece.output.end + at,
            file: file.clone(),
            source: piece.source.clone(),
            aligned: matches!(piece.kind, crate::engine::transform::PieceKind::Copy | crate::engine::transform::PieceKind::Kept),
        }));
    }
    Ok((path, text, sources))
}

/// Both sides of the line, as methods reach them while they run.
struct Line {
    to_server: Sender<Json>,
    to_editor: Sender<Json>,
    events: Receiver<Event>,
    /// Where threads of this process post their events.
    wake: Sender<Event>,
    /// What the editor said (or a thread posted) while a method waited on
    /// the server.
    queued: VecDeque<Event>,
    next: u64,
    /// The ids of requests this process sent the editor, whose answers it
    /// keeps from the server.
    ours: HashSet<String>,
    /// Whether a pass working out every document is under way: its steps
    /// show in the status bar (a pass for an edit stays quiet).
    reporting: bool,
    /// The protocol's wording of steps, when it has one.
    wording: Option<Wording>,
    /// The editor's id of the request a method is answering.
    answering: Option<Json>,
    /// Where the running method's time went (`DXLINT_HOST_TIMES`).
    spent: Spent,
}

/// Time a method spent outside its own expression.
#[derive(Default)]
struct Spent {
    asks: u32,
    server: std::time::Duration,
    hover: std::time::Duration,
}

fn is_cancel_of(event: &Event, id: &Json) -> bool {
    matches!(event, Event::Editor(message) if message["method"] == "$/cancelRequest" && message["params"]["id"] == *id)
}

impl Line {
    fn id(&mut self) -> String {
        self.next += 1;
        format!("dxlint-host-{}", self.next)
    }

    /// Reports work on the documents in the editor's status bar.
    fn progress(&mut self, value: Json) {
        if value["kind"] == "begin" {
            let id = self.id();
            self.ours.insert(id.clone());
            let _ = self.to_editor.send(json!({ "jsonrpc": "2.0", "id": id, "method": "window/workDoneProgress/create", "params": { "token": PROGRESS } }));
        }
        let _ = self.to_editor.send(json!({ "jsonrpc": "2.0", "method": "$/progress", "params": { "token": PROGRESS, "value": value } }));
    }

    /// What the pass under way is on. Sent at once, even while a method
    /// waits on the server: a busy server must not freeze the status bar.
    fn report(&mut self, step: &Step) {
        if !self.reporting { return }
        let (message, percentage) = self.wording.as_ref().and_then(|wording| wording(step)).unwrap_or_else(|| step.plain());
        let mut value = json!({ "kind": "report", "message": message });
        if let Some(percentage) = percentage { value["percentage"] = json!(percentage.min(100)) }
        self.progress(value);
    }

    /// Asks the server and waits for its answer (null when it answers with
    /// an error), passing on what else it says meanwhile.
    fn request(&mut self, method: &str, params: Json) -> Result<Json, String> {
        let id = self.id();
        let _ = self.to_server.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let asked = std::time::Instant::now();
        loop {
            let event = self.events.recv();
            match event {
                Ok(Event::Server(message)) if message.get("method").is_none() && message["id"] == id => {
                    self.spent.asks += 1;
                    self.spent.server += asked.elapsed();
                    return Ok(message.get("result").cloned().unwrap_or(Json::Null));
                }
                // The editor gave up on the request this answers: so does
                // the server (its answer then comes back as an error).
                Ok(ref cancel) if self.answering.as_ref().is_some_and(|answering| is_cancel_of(cancel, answering)) => {
                    let _ = self.to_server.send(json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": id } }));
                }
                Ok(Event::Server(message)) => { let _ = self.to_editor.send(message); }
                Ok(Event::Progress(step)) => self.report(&step),
                // The editor answering the server's own request (TypeScript
                // asks `workspace/configuration` before answering ours): it
                // goes through now, or neither side ever answers.
                Ok(Event::Editor(message)) if message.get("method").is_none() && message["id"].as_str().is_none_or(|id| !self.ours.contains(id)) => {
                    let _ = self.to_server.send(message);
                }
                Ok(event @ (Event::Editor(_) | Event::EditorClosed | Event::Documents(_))) => self.queued.push_back(event),
                Ok(Event::ServerClosed) | Err(_) => return Err("the server is gone".to_owned()),
            }
        }
    }
}

/// What a running method's `forward`, `ask` and `hover_at` reach.
struct Hosted {
    line: Rc<RefCell<Line>>,
    linter: Arc<Linter>,
    /// The request the running method answers.
    method: Rc<RefCell<String>>,
    sources: Sources,
    shared: Shared,
}

impl crate::expr::protocol::Host for Hosted {
    fn map_file(&mut self, _: &str, _: &str) -> Result<Value<'static>, String> {
        Err("`map_file` answers in `dxlint map --protocol`".to_owned())
    }

    fn config_identity(&mut self, _: &str) -> Result<Value<'static>, String> {
        Err("`config_identity` answers in `dxlint map --protocol`".to_owned())
    }

    fn config_files(&mut self, _: &str) -> Result<Value<'static>, String> {
        Err("`config_files` answers in `dxlint map --protocol`".to_owned())
    }

    fn forward(&mut self, params: Value<'static>) -> Result<Value<'static>, String> {
        let method = self.method.borrow().clone();
        self.line.borrow_mut().request(&method, to_json(&params)).map(|answer| from_json(&answer))
    }

    fn ask(&mut self, method: &str, params: Value<'static>) -> Result<Value<'static>, String> {
        self.line.borrow_mut().request(method, to_json(&params)).map(|answer| from_json(&answer))
    }

    fn ask_server(&mut self, name: &str, method: &str, params: Value<'static>) -> Result<Value<'static>, String> {
        self.shared.helpers.lock().expect("helpers").ask(name, method, to_json(&params)).map(|answer| from_json(&answer))
    }

    fn hover_at(&mut self, at: &str, position: Value<'static>) -> Result<Value<'static>, String> {
        let position = to_json(&position);
        let Some(path) = uri::to_path(at) else { return Ok(Value::Null) };
        let Some(text) = current_text(&self.shared.buffers, &path) else { return Ok(Value::Null) };
        let line = position["line"].as_u64().unwrap_or(0) as u32;
        let character = position["character"].as_u64().unwrap_or(0) as u32;
        let offset = LineIndex::new(&text).from_utf16(&text, line, character);
        let started = std::time::Instant::now();
        let hover = self.linter.hover(&path, &text, offset);
        self.line.borrow_mut().spent.hover += started.elapsed();
        Ok(hover.map_or(Value::Null, Value::from))
    }

    fn read_text(&mut self, at: &str) -> Result<Value<'static>, String> {
        let path = uri::to_path(at).unwrap_or_else(|| PathBuf::from(at));
        Ok(current_text(&self.shared.buffers, &path).map_or(Value::Null, Value::from))
    }

    fn document_source(&mut self, at: &str, position: Value<'static>) -> Result<Value<'static>, String> {
        let position = to_json(&position);
        let sources = self.sources.borrow();
        let Some((text, from)) = sources.get(at) else { return Ok(Value::Null) };
        let line = position["line"].as_u64().unwrap_or(0) as u32;
        let character = position["character"].as_u64().unwrap_or(0) as u32;
        let offset = LineIndex::new(text).from_utf16(text, line, character);
        // Made-up text belongs to the stretch before it.
        let Some(piece) = from.iter().filter(|piece| piece.output.start <= offset).max_by_key(|piece| piece.output.start) else { return Ok(Value::Null) };
        let Some(source) = crate::engine::reads::read_unrecorded(&piece.file).0 else { return Ok(Value::Null) };
        let at_source = if piece.aligned { (piece.source.start + (offset - piece.output.start)).min(piece.source.end) } else { piece.source.start };
        let (line, character) = LineIndex::new(&source).to_utf16(&source, at_source);
        Ok(from_json(&json!({ "uri": uri::from_path(&piece.file), "position": { "line": line, "character": character } })))
    }
}

/// What a computed document's expression reaches: the root config's
/// commands (run to the end) and helper servers, and files as the editor has
/// them.
struct Computing {
    linter: Arc<Linter>,
    /// The commands it ran, by name and arguments.
    ran: Rc<RefCell<Vec<(String, Vec<String>)>>>,
    /// The files it read.
    read: Rc<RefCell<HashSet<PathBuf>>>,
    root: PathBuf,
    buffers: Buffers,
    helpers: SharedHelpers,
    /// Where it says what it is on, and how many helper asks and folder
    /// listings it made.
    progress: Sender<Event>,
    asked: usize,
    listed: usize,
}

impl crate::expr::protocol::Host for Computing {
    fn map_file(&mut self, _: &str, _: &str) -> Result<Value<'static>, String> {
        Err("`map_file` answers in `dxlint map --protocol`".to_owned())
    }

    fn config_identity(&mut self, _: &str) -> Result<Value<'static>, String> {
        Err("`config_identity` answers in `dxlint map --protocol`".to_owned())
    }

    fn config_files(&mut self, _: &str) -> Result<Value<'static>, String> {
        Err("`config_files` answers in `dxlint map --protocol`".to_owned())
    }

    fn command_text(&mut self, name: &str, args: Vec<String>, reads: Vec<String>) -> Result<Value<'static>, String> {
        // What the program last said on stderr (cargo's `Updating git
        // repository ...`) names the step it is on; a tick every few seconds
        // shows how long it has been going.
        let started = std::time::Instant::now();
        let last: Arc<std::sync::Mutex<String>> = Arc::default();
        let report = {
            let progress = std::sync::Mutex::new(self.progress.clone());
            let (name, last) = (name.to_owned(), last.clone());
            Arc::new(move || {
                let step = Step { kind: "command", name: name.clone(), elapsed: started.elapsed().as_secs(), said: last.lock().expect("last line").clone(), ..Step::default() };
                let _ = progress.lock().expect("progress").send(Event::Progress(step));
            })
        };
        report();
        let news: crate::engine::commands::News = {
            let (last, report) = (last.clone(), report.clone());
            let name = name.to_owned();
            Arc::new(move |line: &str| {
                // The server's output keeps every line, the status the last.
                eprintln!("dxlint host: `{name}`: {line}");
                *last.lock().expect("last line") = line.to_owned();
                report();
            })
        };
        let (stop, stopped) = mpsc::channel::<()>();
        let ticker = std::thread::spawn(move || {
            while stopped.recv_timeout(COMMAND_TICK) == Err(mpsc::RecvTimeoutError::Timeout) { report() }
        });
        let answer = self.linter.commands.answer_telling(name, &args, &reads, Some(news));
        drop(stop);
        let _ = ticker.join();
        self.ran.borrow_mut().push((name.to_owned(), args));
        // A document still opens without the command's part (a project
        // config without its dependencies, say); the output says why.
        let why = match answer {
            Answer::Ready(text) => return Ok(Value::from(text.to_string())),
            Answer::Failed(why) => why.to_string(),
            Answer::Disabled => "commands don't run in an untrusted workspace".to_owned(),
            Answer::Pending | Answer::Unknown => "no answer".to_owned(),
        };
        eprintln!("dxlint host: command `{name}` failed: {why}");
        Ok(Value::Null)
    }

    fn list_files(&mut self, dir: &str, extension: &str) -> Result<Value<'static>, String> {
        fn walk(dir: &Path, suffix: &str, found: &mut Vec<String>) {
            for name in crate::engine::reads::list(dir) {
                let path = dir.join(&name);
                if crate::engine::reads::is_dir(&path) {
                    walk(&path, suffix, found);
                } else if name.ends_with(suffix) {
                    found.push(path.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        self.listed += 1;
        let _ = self.progress.send(Event::Progress(Step { kind: "listing", name: dir.to_owned(), index: self.listed, ..Step::default() }));
        let mut found = Vec::new();
        walk(Path::new(dir), &format!(".{extension}"), &mut found);
        found.sort();
        Ok(Value::list(found.into_iter().map(Value::from).collect()))
    }

    fn read_text(&mut self, path: &str) -> Result<Value<'static>, String> {
        let path = normalize_path(&self.root.join(path));
        let text = current_text(&self.buffers, &path);
        self.read.borrow_mut().insert(path);
        Ok(text.map_or(Value::Null, Value::from))
    }

    fn ask_server(&mut self, name: &str, method: &str, params: Value<'static>) -> Result<Value<'static>, String> {
        self.asked += 1;
        let _ = self.progress.send(Event::Progress(Step { kind: "asking", name: name.to_owned(), index: self.asked, ..Step::default() }));
        self.helpers.lock().expect("helpers").ask(name, method, to_json(&params)).map(|answer| from_json(&answer))
    }
}

/// What opens the config's kept mappings ([`MappedCache`]), so assembled
/// documents map only files that changed.
struct Mappings {
    root: PathBuf,
    keys: Arc<crate::engine::MapKeys>,
}

impl Mappings {
    fn new(root: PathBuf, config: &crate::config::ast::Config) -> Mappings {
        Mappings { root, keys: Arc::new(crate::engine::MapKeys::new(config)) }
    }

    fn open(&self) -> MappedCache {
        MappedCache::open(&self.root, self.keys.clone())
    }
}

/// What a pass reaches besides the config: the editor's buffers and the
/// helper servers.
#[derive(Clone)]
struct Shared {
    buffers: Buffers,
    helpers: SharedHelpers,
}

/// Works out `documents` (the computed ones, by path and `fn`) and `sets`
/// (the `fn`s listing more, by index), and posts the outcome; `whole`: every
/// one of them, not just those an edit touched.
fn compute(linter: Arc<Linter>, mappings: Arc<Mappings>, shared: Shared, documents: Vec<(String, String)>, sets: Vec<(usize, String)>, whole: bool, wake: Sender<Event>) {
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        // A failed run reports no inputs to wait on: each attempt runs it again.
        linter.commands.forget_failures();
        let ran = Rc::new(RefCell::new(Vec::new()));
        let read = Rc::new(RefCell::new(HashSet::new()));
        let post = |texts, sources, read| { let _ = wake.send(Event::Documents(Computed { texts, sources, read, finished: None })); };
        let helpers = shared.helpers.clone();
        {
            let _host = crate::expr::protocol::install(Box::new(Computing {
                linter: linter.clone(), ran: ran.clone(), read: read.clone(), root: mappings.root.clone(), buffers: shared.buffers, helpers: shared.helpers,
                progress: wake.clone(), asked: 0, listed: 0,
            }));
            // Helpers started `run as` an expression: worked out first, as
            // documents may ask them.
            let runs = helpers.lock().expect("helpers").runs();
            let launches: Vec<(String, Result<Json, String>)> = runs.into_iter()
                .map(|function| { let launch = crate::expr::Ctx::call_static(&linter.grammar, &function, Vec::new()).map(|value| to_json(&value)); (function, launch) })
                .collect();
            helpers.lock().expect("helpers").launch(|function| launches.iter().find(|(f, _)| f == function).map_or_else(|| Err("not worked out".to_owned()), |(_, launch)| launch.clone()));
            let texts = documents.into_iter().map(|(path, function)| {
                (path, crate::expr::Ctx::call_static(&linter.grammar, &function, Vec::new()).map(|value| value.text().into_owned()))
            }).collect();
            post(texts, Vec::new(), None);
            let mut cache = (!sets.is_empty()).then(|| mappings.open());
            for (index, function) in sets {
                read.borrow_mut().clear();
                let (mut texts, mut sources) = (Vec::new(), Vec::new());
                match crate::expr::Ctx::call_static(&linter.grammar, &function, Vec::new()) {
                    Ok(listed) => for (at, document) in listed.item_slice().iter().enumerate() {
                        let total = listed.item_slice().len();
                        let progress = |name: &str, part: usize, parts: usize| {
                            let step = Step { kind: "document", name: name.to_owned(), index: at, total, part, parts, ..Step::default() };
                            let _ = wake.send(Event::Progress(step));
                        };
                        match assemble(&linter, &mut cache, &mappings.root, document, &progress) {
                            Ok((path, text, from)) => {
                                sources.push((path.clone(), from));
                                texts.push((path, Ok(text)));
                            }
                            Err(why) => texts.push((String::from("(listed)"), Err(why))),
                        }
                    },
                    Err(why) => texts.push((String::from("(listed)"), Err(why))),
                }
                post(texts, sources, Some((index, std::mem::take(&mut *read.borrow_mut()))));
            }
            if let Some(Err(why)) = cache.map(MappedCache::save) { eprintln!("dxlint host: cannot keep mappings: {why}") }
        }
        let mut inputs: Vec<PathBuf> = ran.borrow().iter().flat_map(|(name, args)| linter.commands.inputs(name, args)).collect();
        inputs.sort();
        inputs.dedup();
        let finished = Finished { inputs, whole, took: started.elapsed() };
        let _ = wake.send(Event::Documents(Computed { texts: Vec::new(), sources: Vec::new(), read: None, finished: Some(finished) }));
    });
}

/// The server's documents: those opened (by path: uri, version, text), the
/// files watched for the computed ones, and whether they are being worked
/// out (`again`: once more after that).
struct Documents<'d> {
    documents: &'d [ServerDocument],
    sets: &'d [(String, String)],
    sources: Sources,
    mappings: Arc<Mappings>,
    root: &'d Path,
    opened: HashMap<String, (String, u64, String)>,
    watched: Vec<PathBuf>,
    computing: bool,
    /// Whether the pass under way works out every document (else only lines
    /// an edit touched).
    whole: bool,
    again: bool,
    /// Whether a document of the pass under way failed.
    failed: bool,
    /// Whether the first pass's `document`s (the server's config) are still
    /// being worked out: the editor's requests wait, as the server can't
    /// answer for its files before it has them.
    awaiting: bool,
    shared: Shared,
    /// The files each `documents as` line (by index) read last time.
    reads: HashMap<usize, HashSet<PathBuf>>,
    /// Lines an edit touched, worked out again at `due`.
    dirty: HashSet<usize>,
    due: Option<std::time::Instant>,
}

impl<'d> Documents<'d> {
    fn new(documents: &'d [ServerDocument], sets: &'d [(String, String)], sources: Sources, mappings: Arc<Mappings>, shared: Shared, root: &'d Path) -> Self {
        Documents {
            documents, sets, sources, mappings, root, opened: HashMap::new(), watched: Vec::new(), computing: false, whole: false, again: false, failed: false,
            awaiting: false, shared, reads: HashMap::new(), dirty: HashSet::new(), due: None,
        }
    }

    /// The editor's text of `path` changed: the lines that read it are worked
    /// out again once edits pause.
    fn edited(&mut self, path: &Path) {
        let touched: Vec<usize> = self.reads.iter().filter(|(_, read)| read.contains(path)).map(|(index, _)| *index).collect();
        if touched.is_empty() { return }
        self.dirty.extend(touched);
        self.due = Some(std::time::Instant::now() + EDIT_QUIET);
    }

    /// Works out the lines edits touched, unless a pass is under way (its
    /// end does it).
    fn flush(&mut self, line: &mut Line, linter: &Arc<Linter>) {
        self.due = None;
        if self.computing || self.dirty.is_empty() { return }
        self.computing = true;
        self.whole = false;
        let sets = std::mem::take(&mut self.dirty).into_iter().filter_map(|index| Some((index, self.sets.get(index)?.0.clone()))).collect();
        compute(linter.clone(), self.mappings.clone(), self.shared.clone(), Vec::new(), sets, false, line.wake.clone());
    }

    /// Where `path` opens, unless a real file is there.
    fn place(&self, path: &str) -> Option<PathBuf> {
        let full = normalize_path(&self.root.join(path));
        (!full.exists()).then_some(full)
    }

    /// Sends the server `text` for `path`: opened first time, changed after.
    /// `DXLINT_HOST_DOCUMENTS=<dir>` also writes each there, to read them.
    fn send(&mut self, line: &Line, path: &str, text: String) {
        let Some(full) = self.place(path) else { return };
        if let Some(dir) = std::env::var_os("DXLINT_HOST_DOCUMENTS") {
            let copy = PathBuf::from(dir).join(path);
            let written = copy.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&copy, &text));
            if let Err(why) = written { eprintln!("dxlint host: cannot write {}: {why}", copy.display()) }
        }
        match self.opened.get_mut(path) {
            Some((_, _, same)) if *same == text => {}
            Some((uri, version, old)) => {
                *version += 1;
                *old = text.clone();
                let _ = line.to_server.send(json!({ "jsonrpc": "2.0", "method": "textDocument/didChange", "params": {
                    "textDocument": { "uri": uri, "version": version }, "contentChanges": [{ "text": text }] } }));
            }
            None => {
                let language = match full.extension().and_then(|e| e.to_str()) {
                    Some("json") => "jsonc",
                    Some("ts" | "mts" | "cts") => "typescript",
                    Some("js" | "mjs" | "cjs") => "javascript",
                    _ => "plaintext",
                };
                let uri = uri::from_path(&full);
                let _ = line.to_server.send(json!({ "jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {
                    "textDocument": { "uri": uri, "languageId": language, "version": 1, "text": text } } }));
                self.opened.insert(path.to_owned(), (uri, 1, text));
            }
        }
    }

    /// The server is ready: fixed documents open, computed ones start.
    fn start(&mut self, line: &mut Line, linter: &Arc<Linter>) {
        for document in self.documents {
            if let DocumentSource::Text(text) = &document.source { self.send(line, &document.path, text.clone()) }
        }
        self.recompute(line, linter);
    }

    fn recompute(&mut self, line: &mut Line, linter: &Arc<Linter>) {
        let computed: Vec<(String, String)> = self.documents.iter().filter_map(|document| match &document.source {
            DocumentSource::Computed { function, .. } => Some((document.path.clone(), function.clone())),
            DocumentSource::Text(_) => None,
        }).collect();
        if computed.is_empty() && self.sets.is_empty() { return }
        if self.computing {
            self.again = true;
            return;
        }
        self.computing = true;
        self.whole = true;
        self.awaiting = !computed.is_empty() && !computed.iter().any(|(path, _)| self.opened.contains_key(path));
        self.dirty.clear();
        let mut paths: Vec<&str> = computed.iter().map(|(path, _)| path.as_str()).collect();
        if !self.sets.is_empty() { paths.push("declarations") }
        line.reporting = true;
        line.progress(json!({ "kind": "begin", "title": "dxlint", "message": format!("preparing {}", paths.join(", ")) }));
        let sets = self.sets.iter().enumerate().map(|(index, (function, _))| (index, function.clone())).collect();
        compute(linter.clone(), self.mappings.clone(), self.shared.clone(), computed, sets, true, line.wake.clone());
    }

    fn computed(&mut self, line: &mut Line, linter: &Arc<Linter>, computed: Computed) {
        // A pass posts its `document`s first.
        self.awaiting = false;
        for (path, text) in computed.texts {
            match text {
                Ok(text) => self.send(line, &path, text),
                Err(why) => {
                    eprintln!("dxlint host: document {path}: {why}");
                    self.failed = true;
                }
            }
        }
        for (path, from) in computed.sources {
            if let Some((uri, _, text)) = self.opened.get(&path) {
                self.sources.borrow_mut().insert(uri.clone(), (text.clone(), from));
            }
        }
        if let Some((index, read)) = computed.read { self.reads.insert(index, read); }
        let Some(finished) = computed.finished else { return };
        self.computing = false;
        if !self.dirty.is_empty() && self.due.is_none() { self.due = Some(std::time::Instant::now()) }
        // A pass for an edit is quiet: it runs as you type.
        if !finished.whole {
            let mut inputs = finished.inputs;
            inputs.retain(|input| !self.watched.contains(input));
            if !inputs.is_empty() {
                self.watched.extend(inputs);
                self.watch(line);
            }
            if std::mem::take(&mut self.again) { self.recompute(line, linter) }
            return;
        }
        eprintln!("dxlint host: documents worked out in {:.1} s", finished.took.as_secs_f64());
        let message = if std::mem::take(&mut self.failed) { "failed (see this server's output)" } else { "ready" };
        line.reporting = false;
        line.progress(json!({ "kind": "end", "message": message }));
        if finished.inputs != self.watched && !finished.inputs.is_empty() {
            self.watched = finished.inputs;
            self.watch(line);
        }
        if std::mem::take(&mut self.again) { self.recompute(line, linter) }
    }

    /// Asks the editor to tell when a file in `watched` changes.
    fn watch(&mut self, line: &mut Line) {
        let id = line.id();
        line.ours.insert(id.clone());
        let watchers: Vec<Json> = self.watched.iter().map(|path| json!({ "globPattern": path.to_string_lossy().replace('\\', "/") })).collect();
        let _ = line.to_editor.send(json!({ "jsonrpc": "2.0", "id": id, "method": "client/registerCapability", "params": { "registrations": [{
            "id": format!("dxlint-host-inputs-{id}"), "method": "workspace/didChangeWatchedFiles", "registerOptions": { "watchers": watchers } }] } }));
    }

    /// Whether an editor's file event names a file the computed documents
    /// read.
    fn touched(&self, params: &Json) -> bool {
        params["changes"].as_array().into_iter().flatten()
            .filter_map(|change| uri::to_path(change["uri"].as_str()?))
            .any(|path| self.watched.iter().any(|watched| normalize_path(&path) == *watched))
    }
}

const PROGRESS: &str = "dxlint-host-documents";

/// The relay itself: answers the editor's messages until a side ends.
/// `methods`: the protocol's (request method, `fn` answering it).
fn relay(linter: Linter, mappings: Mappings, shared: Shared, methods: &[(String, String)], documents: &[ServerDocument], sets: &[(String, String)], root: &Path, line: Line) {
    let linter = Arc::new(linter);
    let mut line = line;
    line.wording = methods.iter().find(|(name, _)| name == "dxlint/progress").map(|(_, function)| {
        let (linter, function) = (linter.clone(), function.clone());
        Box::new(move |step: &Step| {
            let answer = to_json(&crate::expr::Ctx::call_static(&linter.grammar, &function, vec![step.value()]).ok()?);
            let message = answer["message"].as_str()?.to_owned();
            Some((message, answer["percentage"].as_f64().map(|p| p.clamp(0.0, 100.0) as u32)))
        }) as Wording
    });
    let line = Rc::new(RefCell::new(line));
    let times = std::env::var_os("DXLINT_HOST_TIMES").is_some();
    let running = Rc::new(RefCell::new(String::new()));
    let sources: Sources = Rc::default();
    let mut documents = Documents::new(documents, sets, sources.clone(), Arc::new(mappings), shared.clone(), root);
    let mut held: Vec<Json> = Vec::new();
    let _host = crate::expr::protocol::install(Box::new(Hosted { line: line.clone(), linter: linter.clone(), method: running.clone(), sources, shared: shared.clone() }));
    loop {
        // Busy traffic doesn't hold back what edits made due.
        if documents.due.is_some_and(|due| due <= std::time::Instant::now()) {
            documents.flush(&mut line.borrow_mut(), &linter);
        }
        let queued = line.borrow_mut().queued.pop_front();
        let event = match queued {
            Some(event) => event,
            None => {
                let waited = match documents.due {
                    Some(due) => line.borrow().events.recv_timeout(due.saturating_duration_since(std::time::Instant::now())),
                    None => line.borrow().events.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                };
                match waited {
                    Ok(event) => event,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        documents.flush(&mut line.borrow_mut(), &linter);
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        };
        let message = match event {
            Event::Server(message) => {
                let _ = line.borrow().to_editor.send(message);
                continue;
            }
            Event::EditorClosed | Event::ServerClosed => return,
            Event::Documents(computed) => {
                documents.computed(&mut line.borrow_mut(), &linter, computed);
                if !documents.awaiting {
                    let mut line = line.borrow_mut();
                    for message in held.drain(..).rev() { line.queued.push_front(Event::Editor(message)) }
                }
                continue;
            }
            Event::Progress(step) => {
                line.borrow_mut().report(&step);
                continue;
            }
            Event::Editor(message) => message,
        };
        // Until the server has its config, the editor's requests wait; a
        // cancel answers a waiting one.
        if documents.awaiting {
            if message["method"] == "$/cancelRequest" {
                if let Some(at) = held.iter().position(|waiting| waiting["id"] == message["params"]["id"]) {
                    let id = held.remove(at)["id"].clone();
                    let _ = line.borrow().to_editor.send(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32800, "message": "cancelled" } }));
                    continue;
                }
            } else if message.get("id").is_some() && message["method"].is_string() && message["method"] != "shutdown" {
                held.push(message);
                continue;
            }
        }
        // The editor's answer to a request of ours.
        if message.get("method").is_none() && message["id"].as_str().is_some_and(|id| line.borrow_mut().ours.remove(id)) {
            continue;
        }
        let asked = message["method"].as_str().map(str::to_owned);
        let answering = asked.as_deref().and_then(|asked| methods.iter().find(|(name, _)| name == asked));
        match (message.get("id"), answering) {
            (Some(id), Some((name, function))) => {
                // Methods run one at a time: one the editor gave up on while
                // it waited its turn never runs.
                if line.borrow().queued.iter().any(|event| is_cancel_of(event, id)) {
                    if times { eprintln!("dxlint host: {name}: cancelled before it ran") }
                    let _ = line.borrow().to_editor.send(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32800, "message": "cancelled" } }));
                    continue;
                }
                *running.borrow_mut() = name.clone();
                {
                    let mut line = line.borrow_mut();
                    line.answering = Some(id.clone());
                    line.spent = Spent::default();
                }
                let started = std::time::Instant::now();
                let reply = match crate::expr::Ctx::call_static(&linter.grammar, function, vec![from_json(&message["params"])]) {
                    Ok(answer) => json!({ "jsonrpc": "2.0", "id": id, "result": to_json(&answer) }),
                    Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": error } }),
                };
                let mut line = line.borrow_mut();
                line.answering = None;
                if times {
                    let Spent { asks, server, hover } = line.spent;
                    let millis = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
                    eprintln!(
                        "dxlint host: {name} {:.0} ms: server {:.0} ms ({asks} asks), dxlint hover {:.0} ms, {} waiting behind",
                        millis(started.elapsed()), millis(server), millis(hover), line.queued.len(),
                    );
                }
                let _ = line.to_editor.send(reply);
            }
            _ => {
                let touched = asked.as_deref() == Some("workspace/didChangeWatchedFiles") && documents.touched(&message["params"]);
                if let Some(edited) = asked.as_deref().and_then(|method| follow_buffer(&shared.buffers, method, &message["params"])) {
                    documents.edited(&edited);
                }
                let _ = line.borrow().to_server.send(message);
                match asked.as_deref() {
                    Some("initialized") => documents.start(&mut line.borrow_mut(), &linter),
                    _ if touched => documents.recompute(&mut line.borrow_mut(), &linter),
                    _ => {}
                }
            }
        }
    }
}

/// Runs server `name` of the config `cwd` lints with, relaying `input` and
/// `output` (the editor's side) until either side ends.
pub(super) fn run(cwd: &Path, name: &str, input: impl Read + Send + 'static, output: impl Write + Send + 'static, err: &mut impl Write) -> u8 {
    let Some(nearest) = config::find(cwd) else {
        let _ = writeln!(err, "dxlint host: {}", config::not_found_message());
        return 2;
    };
    let (path, between) = config::loader(&nearest, &Disk);
    let root = path.parent().map(Path::to_path_buf).unwrap_or_else(|| cwd.to_path_buf());
    let (loaded, _) = config::load_tree(&path, |_| between, None, &Disk);
    let protocols = loaded.config.protocols.clone();
    let mappings = Mappings::new(root.clone(), &loaded.config);
    let built = crate::engine::build_for_lint(loaded, root.clone());
    // What breaks the config breaks what the server's protocol can do.
    for error in &built.errors {
        let _ = writeln!(err, "dxlint host: config error: {}", error.message);
    }
    let Some(linter) = built.linter else {
        let _ = writeln!(err, "dxlint host: the config does not build");
        return 2;
    };
    let Some(server) = linter.servers.iter().find(|server| server.name.text == name).cloned() else {
        let _ = writeln!(err, "dxlint host: the config declares no server `{name}`");
        return 2;
    };
    let methods: Vec<(String, String)> = match &server.protocol {
        None => Vec::new(),
        Some(wanted) => match protocols.iter().find(|protocol| protocol.name.text == wanted.text) {
            Some(protocol) => protocol.methods.iter().map(|(method, function)| (method.text.clone(), function.clone())).collect(),
            None => {
                let _ = writeln!(err, "dxlint host: server `{name}` names an unknown protocol `{}`", wanted.text);
                return 2;
            }
        },
    };
    let mut child = match super::helpers::spawn(&server.argv, &[], &root) {
        Ok(child) => child,
        Err(error) => {
            let _ = writeln!(err, "dxlint host: cannot run `{}`: {error}", server.argv[0]);
            return 2;
        }
    };
    let shared = Shared { buffers: Buffers::default(), helpers: Arc::new(std::sync::Mutex::new(super::helpers::Helpers::new(root.clone(), &linter.servers))) };
    let (events_tx, events) = mpsc::channel();
    let pump = |events_tx: Sender<Event>, read: Box<dyn Read + Send>, wrap: fn(Json) -> Event, closed: Event| std::thread::spawn(move || {
        let mut read = BufReader::new(read);
        while let Ok(Some(message)) = transport::read(&mut read) {
            if events_tx.send(wrap(message)).is_err() { return }
        }
        let _ = events_tx.send(closed);
    });
    pump(events_tx.clone(), Box::new(input), Event::Editor, Event::EditorClosed);
    pump(events_tx.clone(), Box::new(child.stdout.take().expect("piped")), Event::Server, Event::ServerClosed);
    let write = |out: Box<dyn Write + Send>| {
        let (tx, rx) = mpsc::channel::<Json>();
        std::thread::spawn(move || {
            let mut out = out;
            for message in rx {
                if transport::write(&mut out, &message).is_err() { return }
            }
        });
        tx
    };
    let to_server = write(Box::new(child.stdin.take().expect("piped")));
    let to_editor = write(Box::new(output));
    relay(linter, mappings, shared, &methods, &server.documents, &server.document_sets, &root, Line { to_server, to_editor, events, wake: events_tx, queued: VecDeque::new(), next: 0, ours: HashSet::new(), reporting: false, wording: None, answering: None, spent: Spent::default() });
    let _ = child.kill();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What happens once the documents are open, before the line closes on
    /// the server's next `didChange`.
    enum Change {
        /// A file on disk changes, and the editor says so.
        File(PathBuf, String),
        /// The editor sends this (an edit of an open file).
        Edit(Json),
    }

    /// A relay over channels, with a server answering as `answer` does; the
    /// editor sends `editor`, then, after the documents are worked out, a
    /// change to `changed` (if any). Returns what each side was sent.
    fn relayed(root: &Path, config: &str, editor: Vec<Json>, changed: Option<(&Path, &str)>, answer: fn(&Json) -> Json) -> (Vec<Json>, Vec<Json>) {
        relayed_then(root, config, editor, changed, None, answer)
    }

    /// [`relayed`], the editor sending `then` once the documents are open.
    fn relayed_then(root: &Path, config: &str, editor: Vec<Json>, changed: Option<(&Path, &str)>, then: Option<Json>, answer: fn(&Json) -> Json) -> (Vec<Json>, Vec<Json>) {
        relayed_change(root, config, editor, changed.map(|(path, text)| Change::File(path.to_path_buf(), text.to_owned())), then, answer)
    }

    fn relayed_change(root: &Path, config: &str, editor: Vec<Json>, change: Option<Change>, then: Option<Json>, answer: fn(&Json) -> Json) -> (Vec<Json>, Vec<Json>) {
        let loaded = config::load_text("test.dx", config, &Disk);
        let protocols = loaded.config.protocols.clone();
        let mappings = Mappings::new(root.to_path_buf(), &loaded.config);
        let built = crate::engine::build_for_lint(loaded, root.to_path_buf());
        assert!(built.errors.is_empty(), "{:?}", built.errors.iter().map(|e| e.message.clone()).collect::<Vec<_>>());
        let linter = built.linter.expect("builds");
        let methods: Vec<(String, String)> = protocols.iter().flat_map(|p| p.methods.iter().map(|(m, f)| (m.text.clone(), f.clone()))).collect();
        let documents = linter.servers.first().map(|server| server.documents.clone()).unwrap_or_default();
        let sets = linter.servers.first().map(|server| server.document_sets.clone()).unwrap_or_default();
        let (events_tx, events) = mpsc::channel();
        let (to_server, server_rx) = mpsc::channel::<Json>();
        let (to_editor, editor_rx) = mpsc::channel::<Json>();
        let server_events = events_tx.clone();
        let editor_events = events_tx.clone();
        let changed = change;
        // It answers each request; once the documents are all open (and
        // changed, when a change was asked for), the line closes.
        // Each set lists one document here; the editor's own didOpens aren't
        // the documents'.
        let editors: HashSet<String> = editor.iter().filter(|m| m["method"] == "textDocument/didOpen").filter_map(|m| m["params"]["textDocument"]["uri"].as_str().map(str::to_owned)).collect();
        let opens = documents.len() + sets.len() + editors.len();
        let server = std::thread::spawn(move || {
            let mut then = then;
            let mut seen = Vec::new();
            let (mut opened, mut changes, mut announced) = (0, 0, false);
            for message in server_rx {
                if let (Some(id), Some(_)) = (message.get("id"), message.get("method")) {
                    let _ = server_events.send(Event::Server(json!({ "jsonrpc": "2.0", "id": id, "result": answer(&message) })));
                }
                if message["method"] == "textDocument/didOpen" { opened += 1 }
                // The editor's own edits reach the server too: only the host's count.
                if message["method"] == "textDocument/didChange" && !message["params"]["textDocument"]["uri"].as_str().is_some_and(|uri| editors.contains(uri)) { changes += 1 }
                seen.push(message);
                if opened < opens { continue }
                match &changed {
                    Some(Change::File(path, text)) if !announced => {
                        announced = true;
                        std::fs::write(path, text).expect("change");
                        let _ = editor_events.send(Event::Editor(json!({ "jsonrpc": "2.0", "method": "workspace/didChangeWatchedFiles",
                            "params": { "changes": [{ "uri": uri::from_path(path), "type": 2 }] } })));
                    }
                    Some(Change::Edit(edit)) if !announced => {
                        announced = true;
                        let _ = editor_events.send(Event::Editor(edit.clone()));
                    }
                    Some(_) if changes == 0 => {}
                    _ => {
                        if let Some(then) = then.take() { let _ = editor_events.send(Event::Editor(then)); }
                        let _ = server_events.send(Event::ServerClosed);
                    }
                }
            }
            seen
        });
        for message in editor {
            events_tx.send(Event::Editor(message)).expect("send");
        }
        let shared = Shared { buffers: Buffers::default(), helpers: Arc::new(std::sync::Mutex::new(super::super::helpers::Helpers::new(root.to_path_buf(), &linter.servers))) };
        relay(linter, mappings, shared, &methods, &documents, &sets, root, Line { to_server, to_editor, events, wake: events_tx, queued: VecDeque::new(), next: 0, ours: HashSet::new(), reporting: false, wording: None, answering: None, spent: Spent::default() });
        (editor_rx.try_iter().collect(), server.join().expect("server"))
    }

    fn request(id: u64, method: &str) -> Json {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": { "n": id } })
    }

    fn initialized() -> Json {
        json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} })
    }

    fn scratch(name: &str) -> PathBuf {
        let root = normalize_path(&std::env::temp_dir().join("dxlint-host-tests").join(name));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("dir");
        root
    }

    #[test]
    fn a_counted_line_says_how_far_along() {
        assert_eq!(fraction_percent("building 3/12 serde_derive"), Some(25));
        assert_eq!(fraction_percent("preparing bundle (312 / 1840)"), Some(16));
        assert_eq!(fraction_percent("Updating git repository `https://github.com/a/b`"), None);
        assert_eq!(fraction_percent("5/0 broken"), None);
    }

    #[test]
    fn methods_answer_through_the_server_and_the_rest_passes() {
        let root = scratch("methods");
        let config = r#"
            protocol editor {
              method "a/twice" (params) = { first: forward(params), other: ask("b/other", params) }
            }
            server s {
              run "x"
              files "*"
              document "virtual.json" as "[" "]"
            }
        "#;
        let (editor, server) = relayed(&root, config, vec![request(1, "a/twice"), request(2, "c/plain"), initialized()], None,
            |message| json!(format!("{} {}", message["method"].as_str().unwrap_or(""), message["params"]["n"])));
        let answer = |id: u64| editor.iter().find(|m| m["id"] == id).map(|m| m["result"].clone());
        assert_eq!(answer(1), Some(json!({ "first": "a/twice 1", "other": "b/other 1" })), "{editor:#?}");
        assert_eq!(answer(2), Some(json!("c/plain 2")), "a request without a method passes through");
        let methods: Vec<&str> = server.iter().filter_map(|m| m["method"].as_str()).collect();
        assert_eq!(methods, ["a/twice", "b/other", "c/plain", "initialized", "textDocument/didOpen"], "the document opens after `initialized`");
        assert_eq!(server[4]["params"]["textDocument"]["text"], "[]");
    }

    #[test]
    fn a_method_cancelled_while_it_waits_its_turn_never_runs() {
        let root = scratch("cancelled");
        let config = r#"
            protocol editor {
              method "a/once" (params) = forward(params)
            }
            server s {
              run "x"
              files "*"
              document "virtual.json" as "[" "]"
            }
        "#;
        let cancel = json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": 2 } });
        let (editor, server) = relayed(&root, config, vec![request(1, "a/once"), request(2, "a/once"), cancel, initialized()], None,
            |message| json!(message["params"]["n"]));
        let reply = |id: u64| editor.iter().find(|m| m["id"] == id).cloned();
        assert_eq!(reply(1).map(|m| m["result"].clone()), Some(json!(1)), "{editor:#?}");
        assert_eq!(reply(2).map(|m| m["error"]["code"].clone()), Some(json!(-32800)), "{editor:#?}");
        assert_eq!(server.iter().filter(|m| m["method"] == "a/once").count(), 1, "the cancelled one never reaches the server");
    }

    #[test]
    fn requests_wait_for_the_servers_config_and_a_cancel_answers_a_waiting_one() {
        let root = scratch("waiting");
        let config = r#"
            server s {
              run "x"
              files "*"
              document "virtual.json" as "[" "]"
            }
        "#;
        let cancel = json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": 2 } });
        let (editor, server) = relayed(&root, config, vec![initialized(), request(1, "c/plain"), request(2, "c/plain"), cancel], None,
            |message| json!(message["params"]["n"]));
        let methods: Vec<&str> = server.iter().filter_map(|m| m["method"].as_str()).collect();
        assert_eq!(methods, ["initialized", "textDocument/didOpen", "c/plain"], "{server:#?}");
        assert_eq!(server[2]["id"], 1);
        assert_eq!(editor.iter().find(|m| m["id"] == 2).map(|m| m["error"]["code"].clone()), Some(json!(-32800)), "{editor:#?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn listed_documents_join_mapped_files_and_trace_back_to_them() {
        let root = scratch("listed");
        std::fs::write(root.join("a.t"), "first\nsecond line\n").expect("source");
        let file = root.join("a.t").to_string_lossy().replace('\\', "/");
        let config = format!(r#"
            protocol editor {{
              method "x/source" (params) = document_source(params.uri, params.position)
            }}
            server s {{
              run "x"
              files "*"
              documents as [{{ path: "bundle.txt", parts: ["// head\n", {{ file: "{file}" }}] }}]
            }}
        "#);
        let bundle = uri::from_path(&root.join("bundle.txt"));
        let ask = json!({ "jsonrpc": "2.0", "id": 7, "method": "x/source", "params": { "uri": bundle, "position": { "line": 2, "character": 3 } } });
        let (editor, server) = relayed_then(&root, &config, vec![initialized()], None, Some(ask), |_| Json::Null);
        let opened = server.iter().find(|m| m["method"] == "textDocument/didOpen").expect("opened");
        assert_eq!(opened["params"]["textDocument"]["text"], "// head\nfirst\nsecond line\n");
        let answer = editor.iter().find(|m| m["id"] == 7).map(|m| m["result"].clone());
        assert_eq!(answer, Some(json!({ "uri": uri::from_path(&root.join("a.t")), "position": { "line": 1, "character": 3 } })), "{editor:#?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_listed_text_part_traces_back_to_where_it_came_from() {
        let root = scratch("listed-text");
        std::fs::write(root.join("a.t"), "first\nsecond line\n").expect("source");
        let config = r#"
            protocol editor {
              method "x/source" (params) = document_source(params.uri, params.position)
            }
            server s {
              run "x"
              files "*"
              documents as [{ path: "made.txt", parts: ["// head\n", { text: "made up\n", as: "b.t", from: { file: "a.t", offset: 6 } }] }]
            }
        "#;
        let made = uri::from_path(&root.join("made.txt"));
        let ask = json!({ "jsonrpc": "2.0", "id": 7, "method": "x/source", "params": { "uri": made, "position": { "line": 1, "character": 4 } } });
        let (editor, server) = relayed_then(&root, config, vec![initialized()], None, Some(ask), |_| Json::Null);
        let opened = server.iter().find(|m| m["method"] == "textDocument/didOpen").expect("opened");
        assert_eq!(opened["params"]["textDocument"]["text"], "// head\nmade up\n");
        let answer = editor.iter().find(|m| m["id"] == 7).map(|m| m["result"].clone());
        assert_eq!(answer, Some(json!({ "uri": uri::from_path(&root.join("a.t")), "position": { "line": 1, "character": 0 } })), "{editor:#?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_edit_reworks_only_the_documents_that_read_the_file_with_its_unsaved_text() {
        let root = scratch("edited");
        std::fs::write(root.join("a.t"), "saved").expect("source");
        let config = r#"
            server s {
              run "x"
              files "*"
              documents as [{ path: "copy.txt", parts: [read_text("a.t") ?? ""] }]
              documents as [{ path: "other.txt", parts: ["fixed"] }]
            }
        "#;
        let a = uri::from_path(&root.join("a.t"));
        let open = json!({ "jsonrpc": "2.0", "method": "textDocument/didOpen", "params": { "textDocument": { "uri": a, "languageId": "t", "version": 1, "text": "draft" } } });
        let edit = json!({ "jsonrpc": "2.0", "method": "textDocument/didChange", "params": { "textDocument": { "uri": a, "version": 2 },
            "contentChanges": [{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 5 } }, "text": "edited" }] } });
        let (_, server) = relayed_change(&root, config, vec![open, initialized()], Some(Change::Edit(edit)), None, |_| Json::Null);
        let texts: Vec<(String, String)> = server.iter().filter_map(|m| {
            let uri = m["params"]["textDocument"]["uri"].as_str()?;
            let text = match m["method"].as_str()? {
                "textDocument/didOpen" => m["params"]["textDocument"]["text"].as_str()?,
                "textDocument/didChange" => m["params"]["contentChanges"][0]["text"].as_str()?,
                _ => return None,
            };
            (uri != a).then(|| (uri.rsplit('/').next().unwrap_or(uri).to_owned(), text.to_owned()))
        }).collect();
        assert_eq!(texts, [("copy.txt".to_owned(), "draft".to_owned()), ("other.txt".to_owned(), "fixed".to_owned()), ("copy.txt".to_owned(), "edited".to_owned())], "{server:#?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_computed_document_follows_the_files_its_commands_read() {
        let root = scratch("computed");
        std::fs::write(root.join("lock.txt"), "one").expect("input");
        let config = r#"
            command meta "node -e \"process.stdout.write(require('fs').readFileSync('lock.txt', 'utf8'))\"" reads "lock.txt"
            server s {
              run "x"
              files "*"
              document "made.json" as "{{\"from\": " json_string(command_text("meta", [])) "}}"
            }
        "#;
        let (editor, server) = relayed(&root, config, vec![initialized()], Some((&root.join("lock.txt"), "two")), |_| Json::Null);
        let texts: Vec<String> = server.iter().filter_map(|m| match m["method"].as_str()? {
            "textDocument/didOpen" => m["params"]["textDocument"]["text"].as_str().map(str::to_owned),
            "textDocument/didChange" => m["params"]["contentChanges"][0]["text"].as_str().map(str::to_owned),
            _ => None,
        }).collect();
        assert_eq!(texts, ["{\"from\": \"one\"}", "{\"from\": \"two\"}"], "{server:#?}");
        let registration = editor.iter().find(|m| m["method"] == "client/registerCapability").expect("watch request");
        let watched = &registration["params"]["registrations"][0]["registerOptions"]["watchers"][0]["globPattern"];
        assert!(watched.as_str().is_some_and(|glob| glob.ends_with("lock.txt")), "{registration:#?}");
        assert!(editor.iter().any(|m| m["method"] == "$/progress" && m["params"]["value"]["kind"] == "begin"), "progress shows while it works");
        let _ = std::fs::remove_dir_all(&root);
    }
}
