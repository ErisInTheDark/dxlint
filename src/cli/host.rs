//! `dxlint host <server>`: runs a `server` the root config declares, standing
//! between it and the editor. The server's `document`s open unsaved after
//! `initialized`; a request its `protocol` has a method for is answered by
//! that method, which may `forward` it, `ask` the server more and read the
//! config's `hover`s; everything else passes through as it is.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};

use serde_json::{json, Value as Json};

use super::map::{from_json, to_json};
use crate::config::ast::ServerDocument;
use crate::config::source::{normalize_path, Disk};
use crate::config::{self};
use crate::engine::Linter;
use crate::expr::Value;
use crate::line_index::LineIndex;
use crate::lsp::{transport, uri};

/// A message from either side, or one side ending.
enum Event {
    Editor(Json),
    Server(Json),
    EditorClosed,
    ServerClosed,
}

/// Both sides of the line, as methods reach them while they run.
struct Line {
    to_server: Sender<Json>,
    to_editor: Sender<Json>,
    events: Receiver<Event>,
    /// What the editor said while a method waited on the server.
    queued: VecDeque<Event>,
    next: u64,
}

impl Line {
    /// Asks the server and waits for its answer (null when it answers with
    /// an error), passing on what else it says meanwhile.
    fn request(&mut self, method: &str, params: Json) -> Result<Json, String> {
        self.next += 1;
        let id = format!("dxlint-host-{}", self.next);
        let _ = self.to_server.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            match self.events.recv() {
                Ok(Event::Server(message)) if message.get("method").is_none() && message["id"] == id => {
                    return Ok(message.get("result").cloned().unwrap_or(Json::Null));
                }
                Ok(Event::Server(message)) => { let _ = self.to_editor.send(message); }
                Ok(event @ (Event::Editor(_) | Event::EditorClosed)) => self.queued.push_back(event),
                Ok(Event::ServerClosed) | Err(_) => return Err("the server is gone".to_owned()),
            }
        }
    }
}

/// What a running method's `forward`, `ask` and `hover_at` reach.
struct Hosted {
    line: Rc<RefCell<Line>>,
    linter: Rc<Linter>,
    /// The request the running method answers.
    method: Rc<RefCell<String>>,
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
}

/// The relay itself: answers the editor's messages until a side ends.
/// `methods`: the protocol's (request method, `fn` answering it).
fn relay(linter: Linter, methods: &[(String, String)], documents: &[ServerDocument], root: &Path, line: Line) {
    let linter = Rc::new(linter);
    let line = Rc::new(RefCell::new(line));
    let running = Rc::new(RefCell::new(String::new()));
    let _host = crate::expr::protocol::install(Box::new(Hosted { line: line.clone(), linter: linter.clone(), method: running.clone() }));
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
            Event::Editor(message) => message,
        };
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
                let _ = line.borrow().to_server.send(message);
                if asked.as_deref() == Some("initialized") {
                    open_documents(&line.borrow().to_server, documents, root);
                }
            }
        }
    }
}

/// The server's `document`s, opened unsaved where no file is.
fn open_documents(to_server: &Sender<Json>, documents: &[ServerDocument], root: &Path) {
    for document in documents {
        let path = normalize_path(&root.join(&document.path));
        if path.exists() {
            continue;
        }
        let language = match path.extension().and_then(|e| e.to_str()) {
            Some("json") => "jsonc",
            Some("ts" | "mts" | "cts") => "typescript",
            Some("js" | "mjs" | "cjs") => "javascript",
            _ => "plaintext",
        };
        let text_document = json!({ "uri": uri::from_path(&path), "languageId": language, "version": 1, "text": document.text });
        let _ = to_server.send(json!({ "jsonrpc": "2.0", "method": "textDocument/didOpen", "params": { "textDocument": text_document } }));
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
    pump(events_tx, Box::new(child.stdout.take().expect("piped")), Event::Server, Event::ServerClosed);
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
    relay(linter, &methods, &server.documents, &root, Line { to_server, to_editor, events, queued: VecDeque::new(), next: 0 });
    let _ = child.kill();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A relay over channels, with a server answering as `answer` does.
    fn relayed(config: &str, editor: Vec<Json>, answer: fn(&Json) -> Json) -> (Vec<Json>, Vec<Json>) {
        let loaded = config::load_text("test.dx", config, &Disk);
        let protocols = loaded.config.protocols.clone();
        let built = crate::engine::build_for_lint(loaded, PathBuf::from("/root"));
        assert!(built.errors.is_empty(), "{:?}", built.errors.iter().map(|e| e.message.clone()).collect::<Vec<_>>());
        let linter = built.linter.expect("builds");
        let methods: Vec<(String, String)> = protocols.iter().flat_map(|p| p.methods.iter().map(|(m, f)| (m.text.clone(), f.clone()))).collect();
        let documents = vec![ServerDocument { path: "virtual.json".into(), text: "{}".into() }];
        let (events_tx, events) = mpsc::channel();
        let (to_server, server_rx) = mpsc::channel::<Json>();
        let (to_editor, editor_rx) = mpsc::channel::<Json>();
        let server_events = events_tx.clone();
        // It answers each request, and stops once a document opens.
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for message in server_rx {
                if let (Some(id), Some(_)) = (message.get("id"), message.get("method")) {
                    let _ = server_events.send(Event::Server(json!({ "jsonrpc": "2.0", "id": id, "result": answer(&message) })));
                }
                let opened = message["method"] == "textDocument/didOpen";
                seen.push(message);
                if opened {
                    let _ = server_events.send(Event::ServerClosed);
                }
            }
            seen
        });
        for message in editor {
            events_tx.send(Event::Editor(message)).expect("send");
        }
        relay(linter, &methods, &documents, Path::new("/nowhere-real"), Line { to_server, to_editor, events, queued: VecDeque::new(), next: 0 });
        (editor_rx.try_iter().collect(), server.join().expect("server"))
    }

    fn request(id: u64, method: &str) -> Json {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": { "n": id } })
    }

    #[test]
    fn methods_answer_through_the_server_and_the_rest_passes() {
        let config = r#"
            protocol editor {
              method "a/twice" (params) = { first: forward(params), other: ask("b/other", params) }
            }
        "#;
        let (editor, server) = relayed(config, vec![
            request(1, "a/twice"),
            request(2, "c/plain"),
            json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
        ], |message| json!(format!("{} {}", message["method"].as_str().unwrap_or(""), message["params"]["n"])));
        let answer = |id: u64| editor.iter().find(|m| m["id"] == id).map(|m| m["result"].clone());
        assert_eq!(answer(1), Some(json!({ "first": "a/twice 1", "other": "b/other 1" })), "{editor:#?}");
        assert_eq!(answer(2), Some(json!("c/plain 2")), "a request without a method passes through");
        let methods: Vec<&str> = server.iter().filter_map(|m| m["method"].as_str()).collect();
        assert_eq!(methods, ["a/twice", "b/other", "c/plain", "initialized", "textDocument/didOpen"], "the document opens after `initialized`");
    }
}
