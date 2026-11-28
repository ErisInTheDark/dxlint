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
}

/// What working out the computed documents gave: each one's path and text
/// (or why it failed) and where the stretches of assembled ones came from.
/// A pass posts one as each document or set is ready (a slow one doesn't
/// hold back the rest), the last with `finished`.
struct Computed {
    texts: Vec<(String, Result<String, String>)>,
    sources: Vec<(String, Vec<Source>)>,
    finished: Option<Finished>,
}

/// The end of a pass: the files the commands it ran read, and how long it took.
struct Finished {
    inputs: Vec<PathBuf>,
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
fn assemble(linter: &Linter, cache: &mut Option<MappedCache>, root: &Path, document: &Value<'_>) -> Result<(String, String, Vec<Source>), String> {
    fn field<'v>(value: &'v Value<'_>, name: &str) -> Option<&'v Value<'v>> {
        match value {
            Value::Record(entries) => entries.iter().find(|(key, _)| key.to_string() == name).map(|(_, value)| value),
            _ => None,
        }
    }
    let path = field(document, "path").map(|path| path.text().into_owned()).ok_or("a listed document needs a `path`")?;
    let mut text = String::new();
    let mut sources = Vec::new();
    for part in field(document, "parts").map(|parts| parts.item_slice().to_vec()).unwrap_or_default() {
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
            Some(hit) => hit,
            None => {
                let (mapped, met, _) = linter.mapped_meeting(&file, &source);
                if let Some(cache) = cache { cache.store(&rel, &source, &mapped, &met) }
                mapped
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
}

impl Line {
    fn id(&mut self) -> String {
        self.next += 1;
        format!("dxlint-host-{}", self.next)
    }

    /// Asks the server and waits for its answer (null when it answers with
    /// an error), passing on what else it says meanwhile.
    fn request(&mut self, method: &str, params: Json) -> Result<Json, String> {
        let id = self.id();
        let _ = self.to_server.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            match self.events.recv() {
                Ok(Event::Server(message)) if message.get("method").is_none() && message["id"] == id => {
                    return Ok(message.get("result").cloned().unwrap_or(Json::Null));
                }
                Ok(Event::Server(message)) => { let _ = self.to_editor.send(message); }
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

    fn hover_at(&mut self, at: &str, position: Value<'static>) -> Result<Value<'static>, String> {
        let position = to_json(&position);
        let Some(path) = uri::to_path(at) else { return Ok(Value::Null) };
        let Some(text) = crate::engine::reads::read_unrecorded(&path).0.map(|text| text.to_string()) else { return Ok(Value::Null) };
        let line = position["line"].as_u64().unwrap_or(0) as u32;
        let character = position["character"].as_u64().unwrap_or(0) as u32;
        let offset = LineIndex::new(&text).from_utf16(&text, line, character);
        Ok(self.linter.hover(&path, &text, offset).map_or(Value::Null, Value::from))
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
/// commands, run to the end.
struct Computing {
    linter: Arc<Linter>,
    /// The commands it ran, by name and arguments.
    ran: Rc<RefCell<Vec<(String, Vec<String>)>>>,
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

    fn command_text(&mut self, name: &str, args: Vec<String>) -> Result<Value<'static>, String> {
        let answer = self.linter.commands.answer(name, &args);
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
        let mut found = Vec::new();
        walk(Path::new(dir), &format!(".{extension}"), &mut found);
        found.sort();
        Ok(Value::list(found.into_iter().map(Value::from).collect()))
    }

    fn read_text(&mut self, path: &str) -> Result<Value<'static>, String> {
        Ok(crate::engine::reads::read_unrecorded(Path::new(path)).0.map_or(Value::Null, |text| Value::from(text.to_string())))
    }
}

/// What opens the config's kept mappings ([`MappedCache`]), so assembled
/// documents map only files that changed.
struct Mappings {
    root: PathBuf,
    fingerprint: u64,
    transforms: HashMap<String, crate::engine::TransformState>,
    scoped: Vec<crate::config::ast::ScopedItem>,
}

impl Mappings {
    fn open(&self) -> MappedCache {
        MappedCache::open(&self.root, self.fingerprint, self.transforms.clone(), crate::engine::fronts::Fronts::new(self.scoped.clone()))
    }
}

/// Works out `documents` (the computed ones, by path and `fn`) and `sets`
/// (the `fn`s listing more), and posts the outcome.
fn compute(linter: Arc<Linter>, mappings: Arc<Mappings>, documents: Vec<(String, String)>, sets: Vec<String>, wake: Sender<Event>) {
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        // A failed run reports no inputs to wait on: each attempt runs it again.
        linter.commands.forget_failures();
        let ran = Rc::new(RefCell::new(Vec::new()));
        let post = |texts, sources| { let _ = wake.send(Event::Documents(Computed { texts, sources, finished: None })); };
        {
            let _host = crate::expr::protocol::install(Box::new(Computing { linter: linter.clone(), ran: ran.clone() }));
            let texts = documents.into_iter().map(|(path, function)| {
                (path, crate::expr::Ctx::call_static(&linter.grammar, &function, Vec::new()).map(|value| value.text().into_owned()))
            }).collect();
            post(texts, Vec::new());
            let mut cache = (!sets.is_empty()).then(|| mappings.open());
            for function in sets {
                let (mut texts, mut sources) = (Vec::new(), Vec::new());
                match crate::expr::Ctx::call_static(&linter.grammar, &function, Vec::new()) {
                    Ok(listed) => for document in listed.item_slice() {
                        match assemble(&linter, &mut cache, &mappings.root, document) {
                            Ok((path, text, from)) => {
                                sources.push((path.clone(), from));
                                texts.push((path, Ok(text)));
                            }
                            Err(why) => texts.push((String::from("(listed)"), Err(why))),
                        }
                    },
                    Err(why) => texts.push((String::from("(listed)"), Err(why))),
                }
                post(texts, sources);
            }
            if let Some(Err(why)) = cache.map(MappedCache::save) { eprintln!("dxlint host: cannot keep mappings: {why}") }
        }
        let mut inputs: Vec<PathBuf> = ran.borrow().iter().flat_map(|(name, args)| linter.commands.inputs(name, args)).collect();
        inputs.sort();
        inputs.dedup();
        let _ = wake.send(Event::Documents(Computed { texts: Vec::new(), sources: Vec::new(), finished: Some(Finished { inputs, took: started.elapsed() }) }));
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
    again: bool,
    /// Whether a document of the pass under way failed.
    failed: bool,
    /// The ids of requests this process sent the editor, whose answers it
    /// keeps from the server.
    ours: HashSet<String>,
}

impl<'d> Documents<'d> {
    fn new(documents: &'d [ServerDocument], sets: &'d [(String, String)], sources: Sources, mappings: Arc<Mappings>, root: &'d Path) -> Self {
        Documents { documents, sets, sources, mappings, root, opened: HashMap::new(), watched: Vec::new(), computing: false, again: false, failed: false, ours: HashSet::new() }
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
        let mut paths: Vec<&str> = computed.iter().map(|(path, _)| path.as_str()).collect();
        if !self.sets.is_empty() { paths.push("declarations") }
        self.progress(line, json!({ "kind": "begin", "title": "dxlint", "message": format!("preparing {}", paths.join(", ")) }));
        compute(linter.clone(), self.mappings.clone(), computed, self.sets.iter().map(|(function, _)| function.clone()).collect(), line.wake.clone());
    }

    /// Reports work on the documents in the editor's status bar.
    fn progress(&mut self, line: &mut Line, value: Json) {
        if value["kind"] == "begin" {
            let id = line.id();
            self.ours.insert(id.clone());
            let _ = line.to_editor.send(json!({ "jsonrpc": "2.0", "id": id, "method": "window/workDoneProgress/create", "params": { "token": PROGRESS } }));
        }
        let _ = line.to_editor.send(json!({ "jsonrpc": "2.0", "method": "$/progress", "params": { "token": PROGRESS, "value": value } }));
    }

    fn computed(&mut self, line: &mut Line, linter: &Arc<Linter>, computed: Computed) {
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
        let Some(finished) = computed.finished else { return };
        self.computing = false;
        eprintln!("dxlint host: documents worked out in {:.1} s", finished.took.as_secs_f64());
        let message = if std::mem::take(&mut self.failed) { "failed (see this server's output)" } else { "ready" };
        self.progress(line, json!({ "kind": "end", "message": message }));
        if finished.inputs != self.watched && !finished.inputs.is_empty() {
            self.watched = finished.inputs;
            let id = line.id();
            self.ours.insert(id.clone());
            let watchers: Vec<Json> = self.watched.iter().map(|path| json!({ "globPattern": path.to_string_lossy().replace('\\', "/") })).collect();
            let _ = line.to_editor.send(json!({ "jsonrpc": "2.0", "id": id, "method": "client/registerCapability", "params": { "registrations": [{
                "id": format!("dxlint-host-inputs-{id}"), "method": "workspace/didChangeWatchedFiles", "registerOptions": { "watchers": watchers } }] } }));
        }
        if std::mem::take(&mut self.again) { self.recompute(line, linter) }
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
fn relay(linter: Linter, mappings: Mappings, methods: &[(String, String)], documents: &[ServerDocument], sets: &[(String, String)], root: &Path, line: Line) {
    let linter = Arc::new(linter);
    let line = Rc::new(RefCell::new(line));
    let running = Rc::new(RefCell::new(String::new()));
    let sources: Sources = Rc::default();
    let mut documents = Documents::new(documents, sets, sources.clone(), Arc::new(mappings), root);
    let _host = crate::expr::protocol::install(Box::new(Hosted { line: line.clone(), linter: linter.clone(), method: running.clone(), sources }));
    loop {
        let queued = line.borrow_mut().queued.pop_front();
        let event = match queued {
            Some(event) => event,
            None => match line.borrow().events.recv() {
                Ok(event) => event,
                Err(_) => return,
            },
        };
        let message = match event {
            Event::Server(message) => {
                let _ = line.borrow().to_editor.send(message);
                continue;
            }
            Event::EditorClosed | Event::ServerClosed => return,
            Event::Documents(computed) => {
                documents.computed(&mut line.borrow_mut(), &linter, computed);
                continue;
            }
            Event::Editor(message) => message,
        };
        // The editor's answer to a request of ours.
        if message.get("method").is_none() && message["id"].as_str().is_some_and(|id| documents.ours.remove(id)) {
            continue;
        }
        let asked = message["method"].as_str().map(str::to_owned);
        let answering = asked.as_deref().and_then(|asked| methods.iter().find(|(name, _)| name == asked));
        match (message.get("id"), answering) {
            (Some(id), Some((name, function))) => {
                *running.borrow_mut() = name.clone();
                let reply = match crate::expr::Ctx::call_static(&linter.grammar, function, vec![from_json(&message["params"])]) {
                    Ok(answer) => json!({ "jsonrpc": "2.0", "id": id, "result": to_json(&answer) }),
                    Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": error } }),
                };
                let _ = line.borrow().to_editor.send(reply);
            }
            _ => {
                let touched = asked.as_deref() == Some("workspace/didChangeWatchedFiles") && documents.touched(&message["params"]);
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

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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
    let mappings = Mappings {
        root: root.clone(), fingerprint: loaded.layout_fingerprint(), transforms: crate::engine::transform_states(&loaded.config),
        scoped: loaded.config.scoped_items.clone(),
    };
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
    let mut argv = server.argv.clone();
    if argv[0].contains(['/', '\\']) {
        argv[0] = normalize_path(&root.join(&argv[0])).to_string_lossy().into_owned();
    }
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]).current_dir(&root)
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::inherit());
    // An editor runs dxlint without a console: a console program it starts
    // would open a window of its own.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = writeln!(err, "dxlint host: cannot run `{}`: {error}", argv[0]);
            return 2;
        }
    };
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
    relay(linter, mappings, &methods, &server.documents, &server.document_sets, &root, Line { to_server, to_editor, events, wake: events_tx, queued: VecDeque::new(), next: 0 });
    let _ = child.kill();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A relay over channels, with a server answering as `answer` does; the
    /// editor sends `editor`, then, after the documents are worked out, a
    /// change to `changed` (if any). Returns what each side was sent.
    fn relayed(root: &Path, config: &str, editor: Vec<Json>, changed: Option<(&Path, &str)>, answer: fn(&Json) -> Json) -> (Vec<Json>, Vec<Json>) {
        relayed_then(root, config, editor, changed, None, answer)
    }

    /// [`relayed`], the editor sending `then` once the documents are open.
    fn relayed_then(root: &Path, config: &str, editor: Vec<Json>, changed: Option<(&Path, &str)>, then: Option<Json>, answer: fn(&Json) -> Json) -> (Vec<Json>, Vec<Json>) {
        let loaded = config::load_text("test.dx", config, &Disk);
        let protocols = loaded.config.protocols.clone();
        let mappings = Mappings {
            root: root.to_path_buf(), fingerprint: loaded.layout_fingerprint(), transforms: crate::engine::transform_states(&loaded.config),
            scoped: loaded.config.scoped_items.clone(),
        };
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
        let changed = changed.map(|(path, text)| (path.to_path_buf(), text.to_owned()));
        // It answers each request; once the documents are all open (and
        // changed, when a change was asked for), the line closes.
        // Each set lists one document here.
        let opens = documents.len() + sets.len();
        let server = std::thread::spawn(move || {
            let mut then = then;
            let mut seen = Vec::new();
            let (mut opened, mut changes, mut announced) = (0, 0, false);
            for message in server_rx {
                if let (Some(id), Some(_)) = (message.get("id"), message.get("method")) {
                    let _ = server_events.send(Event::Server(json!({ "jsonrpc": "2.0", "id": id, "result": answer(&message) })));
                }
                if message["method"] == "textDocument/didOpen" { opened += 1 }
                if message["method"] == "textDocument/didChange" { changes += 1 }
                seen.push(message);
                if opened < opens { continue }
                match &changed {
                    Some((path, text)) if !announced => {
                        announced = true;
                        std::fs::write(path, text).expect("change");
                        let _ = editor_events.send(Event::Editor(json!({ "jsonrpc": "2.0", "method": "workspace/didChangeWatchedFiles",
                            "params": { "changes": [{ "uri": uri::from_path(path), "type": 2 }] } })));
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
        relay(linter, mappings, &methods, &documents, &sets, root, Line { to_server, to_editor, events, wake: events_tx, queued: VecDeque::new(), next: 0 });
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
