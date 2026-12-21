//! Drives the LSP entry over framed streams like an editor would.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{json, Value};

const CONFIG: &str = r#"
lang t "*.t"
match paren /\(/ until /\)/
in .t, paren match paren
in .t, paren match str /"/ until /"/
in .t match bad /\bBAD\b/
in bad rule no-bad warn "no BAD here" fix as "good"
"#;

struct Client {
    server: JoinHandle<u8>,
    stdin: PipeWriter,
    rx: Receiver<Value>,
    next_id: i64,
}

struct PipeReader {
    rx: Receiver<Vec<u8>>,
    pending: io::Cursor<Vec<u8>>,
}

impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.pending.read(buf)?;
            if n != 0 {
                return Ok(n);
            }
            match self.rx.recv() {
                Ok(bytes) => self.pending = io::Cursor::new(bytes),
                Err(_) => return Ok(0),
            }
        }
    }
}

struct PipeWriter(Sender<Vec<u8>>);

impl Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.send(buf.to_vec()).map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn pipe() -> (PipeWriter, PipeReader) {
    let (tx, rx) = mpsc::channel();
    (PipeWriter(tx), PipeReader { rx, pending: io::Cursor::new(Vec::new()) })
}

fn uri(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let s = s.trim_start_matches('/');
    format!("file:///{}", s.replace(' ', "%20"))
}

fn same_uri(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.replace("%3A", ":").replace("%3a", ":").to_lowercase();
    norm(a) == norm(b)
}

fn read_message(r: &mut impl BufRead) -> Option<Value> {
    let mut len = 0;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("Content-Length:") {
            len = v.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

impl Client {
    fn start(root: &Path) -> Client {
        Client::hosting(root, super::hosted::processes())
    }

    /// [`Client::start`], hosted servers started by `spawn`.
    fn hosting(root: &Path, spawn: super::hosted::Spawn) -> Client {
        let (stdin, input) = pipe();
        let (output, stdout) = pipe();
        let pace = super::Pace { settle: Duration::ZERO, ..super::Pace::EDITOR };
        let server = std::thread::spawn(move || super::serve(pace, spawn, input, output, &mut io::sink()));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut r = BufReader::new(stdout);
            while let Some(msg) = read_message(&mut r) {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        let mut c = Client { server, stdin, rx, next_id: 0 };
        let capabilities = json!({
            "window": { "workDoneProgress": true },
            "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create", "rename", "delete"] } },
        });
        let init = c.request("initialize", json!({ "rootUri": uri(root), "capabilities": capabilities }));
        assert_eq!(init["capabilities"]["documentFormattingProvider"], true);
        c.notify("initialized", json!({}));
        c
    }

    fn send(&mut self, msg: Value) {
        let body = msg.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).expect("write");
        self.stdin.flush().expect("flush");
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// Next message matching `pred`, skipping everything else.
    fn wait(&mut self, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
        loop {
            match self.rx.recv_timeout(Duration::from_secs(20)) {
                Ok(msg) if pred(&msg) => return msg,
                Ok(_) => {}
                Err(_) => panic!("timed out waiting for {what}"),
            }
        }
    }

    /// [`Client::diagnostics_for`] `file`, also returning every diagnostics
    /// message for `watched` that arrived meanwhile.
    fn diagnostics_watching(&mut self, file: &Path, watched: &Path) -> (Vec<Value>, Vec<Value>) {
        let (u, w) = (uri(file), uri(watched));
        let mut seen = Vec::new();
        loop {
            let msg = self.wait("publishDiagnostics", |m| m["method"] == "textDocument/publishDiagnostics");
            let got = msg["params"]["uri"].as_str().unwrap_or("");
            let diags = msg["params"]["diagnostics"].as_array().cloned().unwrap_or_default();
            if same_uri(got, &w) { seen.push(Value::Array(diags.clone())) }
            if same_uri(got, &u) { return (diags, seen) }
        }
    }

    /// Writes `text` to `file` and tells the server the editor saved it.
    fn save(&mut self, file: &Path, text: &str) {
        std::fs::write(file, text).expect("write");
        self.notify("textDocument/didSave", json!({ "textDocument": { "uri": uri(file) } }));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let msg = self.wait(method, |m| m["id"] == id && m.get("method").is_none());
        msg["result"].clone()
    }

    /// Answers the server's requests `answers` names (by method, in any
    /// order they come); the requests, in that order.
    fn answer(&mut self, answers: &[(&str, Value)]) -> Vec<Value> {
        let mut asked: Vec<Option<Value>> = vec![None; answers.len()];
        while asked.iter().any(Option::is_none) {
            let request = self.wait("requests", |m| m.get("id").is_some() && answers.iter().zip(&asked).any(|((method, _), done)| done.is_none() && m["method"] == *method));
            let at = answers.iter().zip(&asked).position(|((method, _), done)| done.is_none() && request["method"] == *method).expect("asked");
            self.send(json!({ "jsonrpc": "2.0", "id": request["id"], "result": answers[at].1 }));
            asked[at] = Some(request);
        }
        asked.into_iter().flatten().collect()
    }

    fn diagnostics_for(&mut self, file: &Path) -> Vec<Value> {
        let u = uri(file);
        let msg = self.wait("publishDiagnostics", |m| {
            m["method"] == "textDocument/publishDiagnostics" && same_uri(m["params"]["uri"].as_str().unwrap_or(""), &u)
        });
        msg["params"]["diagnostics"].as_array().cloned().unwrap_or_default()
    }

    /// Diagnostics for each file, in whatever order the scan publishes them.
    fn diagnostics_for_each(&mut self, files: &[&Path]) -> Vec<Vec<Value>> {
        let uris: Vec<String> = files.iter().map(|f| uri(f)).collect();
        let mut found: Vec<Option<Vec<Value>>> = vec![None; files.len()];
        while found.iter().any(Option::is_none) {
            let msg = self.wait("publishDiagnostics", |m| m["method"] == "textDocument/publishDiagnostics");
            let got = msg["params"]["uri"].as_str().unwrap_or("");
            if let Some(i) = uris.iter().position(|u| same_uri(got, u)) {
                found[i] = Some(msg["params"]["diagnostics"].as_array().cloned().unwrap_or_default());
            }
        }
        found.into_iter().flatten().collect()
    }

    fn shutdown(mut self) {
        self.request("shutdown", Value::Null);
        self.notify("exit", Value::Null);
        drop(self.stdin);
        let code = self.server.join().expect("exit");
        assert_eq!(code, 0);
    }
}

fn project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("dxlint-lsp-tests").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("tmp dir");
    std::fs::write(dir.join(".dx"), CONFIG).expect("config");
    dir
}

#[test]
fn commands_run_in_the_background_and_their_seals_report_once_done() {
    let dir = project("lsp-commands");
    std::fs::write(dir.join(".dx"), "import .ts\ncommand gen \"node gen.mjs\"\nrule shared-frozen-file\n").expect("config");
    std::fs::write(dir.join("gen.mjs"), "import fs from 'node:fs'; process.stdout.write('dxlint-input in.txt\\n' + fs.readFileSync('in.txt', 'utf8'));\n").expect("script");
    std::fs::write(dir.join("in.txt"), "one").expect("input");
    let sealed = dir.join("sealed.ts");
    std::fs::write(&sealed, "// dxlint-frozen gen 0000000000000000\nexport {};\n").expect("sealed");
    let mut c = Client::start(&dir);
    // The command line shows as information on its own line.
    let notices = c.diagnostics_for(&dir.join(".dx"));
    assert!(notices.iter().any(|d| d["severity"] == 3 && d["message"].as_str().is_some_and(|m| m.contains("node gen.mjs"))), "{notices:#?}");
    // Pending at first (nothing to show); reported once the run finishes.
    let diags = loop {
        let diags = c.diagnostics_for(&sealed);
        if !diags.is_empty() { break diags }
    };
    assert!(diags[0]["message"].as_str().is_some_and(|m| m.contains("changed since it was sealed")), "{diags:#?}");
    c.shutdown();
}

#[test]
fn streams_workspace_diagnostics_and_serves_fixes() {
    let dir = project("lsp-stream");
    let on_disk = dir.join("disk.t");
    std::fs::write(&on_disk, "BAD \"BAD\" (BAD)\n").expect("write");
    let mut c = Client::start(&dir);

    // The background scan streams the unopened file. ad only lives at the
    // top level, so the ones in the string and the parens do not count.
    let diags = c.diagnostics_for(&on_disk);
    assert_eq!(diags.len(), 1, "{diags:#?}");
    assert_eq!(diags[0]["code"], "no-bad");
    assert_eq!(diags[0]["range"]["start"]["character"], 0);

    // Open a buffer with unsaved content; it is linted from the buffer.
    let open = dir.join("open.t");
    c.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": uri(&open), "languageId": "t", "version": 1, "text": "ok\nBAD\n" } }),
    );
    let diags = c.diagnostics_for(&open);
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0]["range"]["start"]["line"], 1);

    // Quick fix comes straight from the diagnostic's data.
    let actions = c.request(
        "textDocument/codeAction",
        json!({ "textDocument": { "uri": uri(&open) }, "range": diags[0]["range"], "context": { "diagnostics": diags } }),
    );
    let fix = actions.as_array().unwrap().iter().find(|a| a["kind"] == "quickfix").expect("quickfix");
    let edits = fix["edit"]["changes"].as_object().unwrap().values().next().unwrap();
    assert_eq!(edits[0]["newText"], "good");
    // Fixing the whole file waits until that action is chosen.
    let all = actions.as_array().unwrap().iter().find(|a| a["title"] == "Fix all dxlint problems in this file").expect("fix all");
    assert!(all["edit"].is_null());
    let resolved = c.request("codeAction/resolve", all.clone());
    assert_eq!(resolved["edit"]["changes"].as_object().unwrap().values().next().unwrap()[0]["newText"], "ok\ngood\n");

    // Incremental edit: replace `BAD` on line 1 with `fine`.
    c.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": uri(&open), "version": 2 },
            "contentChanges": [{ "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 3 } }, "text": "fine BAD" }]
        }),
    );
    // The editor still holds the old diagnostic: its fix was made for the old
    // text, and applied now it would land on the wrong characters.
    let stale = c.request(
        "textDocument/codeAction",
        json!({ "textDocument": { "uri": uri(&open) }, "range": diags[0]["range"], "context": { "diagnostics": diags } }),
    );
    let titles: Vec<&str> = stale.as_array().unwrap().iter().filter_map(|a| a["title"].as_str()).collect();
    assert_eq!(titles, ["Fix all dxlint problems in this file"]);
    let diags = c.diagnostics_for(&open);
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0]["range"]["start"]["character"], 5);

    // Formatting applies every fix.
    let edits = c.request("textDocument/formatting", json!({ "textDocument": { "uri": uri(&open) }, "options": {} }));
    assert_eq!(edits[0]["newText"], "ok\nfine good\n");

    c.shutdown();
}

#[test]
fn fixes_that_move_a_file_rename_it_after_their_edits_and_formatting_never_moves() {
    let dir = project("lsp-move");
    std::fs::write(dir.join(".dx"), format!("{CONFIG}\nin bad rule moves {{\n  warn \"moves\"\n  fix {{\n    as \"good\"\n    file as re_replace(file, \"\\\\.t$\", \".u\")\n  }}\n}}\n")).expect("config");
    let mut c = Client::start(&dir);
    let open = dir.join("open.t");
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&open), "languageId": "t", "version": 1, "text": "ok BAD\n" } }));
    let diags: Vec<Value> = c.diagnostics_for(&open).into_iter().filter(|d| d["code"] == "moves").collect();
    let actions = c.request(
        "textDocument/codeAction",
        json!({ "textDocument": { "uri": uri(&open) }, "range": diags[0]["range"], "context": { "diagnostics": diags } }),
    );
    let fix = actions.as_array().unwrap().iter().find(|a| a["title"] == "Fix: moves").expect("moving quick fix");
    let changes = fix["edit"]["documentChanges"].as_array().expect("document changes");
    assert!(same_uri(changes[0]["textDocument"]["uri"].as_str().unwrap(), &uri(&open)));
    assert_eq!(changes[0]["edits"][0]["newText"], "good");
    assert_eq!(changes[1]["kind"], "rename");
    assert!(same_uri(changes[1]["newUri"].as_str().unwrap(), &uri(&dir.join("open.u"))), "{changes:?}");
    // Formatting applies only fixes that leave the file where it is.
    let edits = c.request("textDocument/formatting", json!({ "textDocument": { "uri": uri(&open) }, "options": {} }));
    assert_eq!(edits[0]["newText"], "ok good\n");
    c.shutdown();
}

#[test]
fn suggestions_are_offered_as_quick_fixes_that_rename_their_placeholder() {
    let dir = project("lsp-suggest");
    std::fs::write(dir.join(".dx"), format!("{CONFIG}\nin .t match odd /\\bODD\\b/\nin odd rule no-odd warn \"odd\" {{\n  suggest \"Name it\" {{\n    at 0 as \"let \" placeholder(\"x\") \" = 1\\n\"\n    as placeholder(\"x\")\n  }}\n  suggest \"Drop it\" as \"\"\n}}\n")).expect("config");
    let mut c = Client::start(&dir);
    let open = dir.join("open.t");
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&open), "languageId": "t", "version": 1, "text": "ok ODD\n" } }));
    let diags = c.diagnostics_for(&open);
    let actions = c.request(
        "textDocument/codeAction",
        json!({ "textDocument": { "uri": uri(&open) }, "range": diags[0]["range"], "context": { "diagnostics": diags } }),
    );
    let titles: Vec<&str> = actions.as_array().unwrap().iter().filter_map(|a| a["title"].as_str()).collect();
    // Suggestions never join the fix-all action.
    assert_eq!(titles, ["Name it", "Drop it"]);
    let named = &actions[0];
    assert_eq!(named["isPreferred"], false);
    assert_eq!(named["command"]["command"], "dxlint.renamePlaceholder");
    // `let x = 1\nok x`: the rename starts at the declared name.
    assert_eq!(named["command"]["arguments"][1], json!({ "line": 0, "character": 4 }));
    assert!(actions[1]["command"].is_null());
    c.shutdown();
}

/// A file's `dxlint/semanticTokens` as absolute `(line, character, length,
/// token type)`, through the advertised legend.
fn semantic_tokens(c: &mut Client, path: &Path) -> Vec<(u64, u64, u64, String)> {
    let found = c.request("dxlint/semanticTokens", json!({ "textDocument": { "uri": uri(path) } }));
    let data: Vec<u64> = found["data"].as_array().expect("data").iter().map(|n| n.as_u64().expect("number")).collect();
    let legend = crate::engine::highlight::legend();
    let (mut line, mut character) = (0, 0);
    data.chunks(5).map(|token| {
        line += token[0];
        character = if token[0] == 0 { character + token[1] } else { token[1] };
        (line, character, token[2], legend[token[3] as usize].clone())
    }).collect()
}

#[test]
fn highlights_are_served_per_line_in_utf16() {
    let dir = project("lsp-highlights");
    std::fs::write(dir.join(".dx"), format!("{CONFIG}\nin str highlight strings string\nin bad highlight bads keyword\n")).expect("config");
    let mut c = Client::start(&dir);
    let open = dir.join("open.t");
    // A string over two lines, after a character two UTF-16 units wide.
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&open), "languageId": "t", "version": 1, "text": "\u{1F600}\"a\nb\" BAD\n" } }));
    c.diagnostics_for(&open);
    let string = || "string".to_string();
    let keyword = || "keyword".to_string();
    assert_eq!(semantic_tokens(&mut c, &open), [(0, 2, 2, string()), (1, 0, 2, string()), (1, 3, 3, keyword())]);
    // After an edit, the colours follow the new text (the editor's lint of it
    // coloured it already).
    c.notify("textDocument/didChange", json!({
        "textDocument": { "uri": uri(&open), "version": 2 },
        "contentChanges": [{ "range": { "start": { "line": 1, "character": 3 }, "end": { "line": 1, "character": 3 } }, "text": "BAD " }]
    }));
    c.diagnostics_for(&open);
    let found = semantic_tokens(&mut c, &open);
    assert_eq!(found[2..], [(1, 3, 3, keyword()), (1, 7, 3, keyword())]);
    c.shutdown();
}

#[test]
fn dx_files_are_coloured_by_what_their_words_are() {
    let dir = project("lsp-dx-colours");
    let config = dir.join(".dx");
    let text = format!("{CONFIG}# twice as bad\nfn twice(x) = x * 2\nin bad rule big info \"{{twice(3)}} bads\"\n");
    std::fs::write(&config, &text).expect("config");
    let mut c = Client::start(&dir);
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&config), "languageId": "dx", "version": 1, "text": text } }));
    let colours = |c: &mut Client| {
        let tokens = semantic_tokens(c, &config);
        move |line: u64, character: u64, length: u64| {
            tokens.iter().find(|t| (t.0, t.1, t.2) == (line, character, length)).map_or("none".to_string(), |t| t.3.clone())
        }
    };
    let at = colours(&mut c);
    // `in bad rule no-bad warn "no BAD here" fix as "good"`
    assert_eq!(at(6, 0, 2), "keyword-other");
    assert_eq!(at(6, 3, 3), "entity-name-type", "a layer, by what it resolves to");
    assert_eq!(at(6, 12, 6), "entity-name-tag", "the rule's name");
    assert_eq!(at(6, 19, 4), "constant-other", "a severity");
    assert_eq!(at(6, 24, 13), "string-quoted");
    assert_eq!(at(7, 0, 14), "comment-line");
    // `fn twice(x) = x * 2`
    assert_eq!(at(8, 0, 2), "storage-type-function");
    assert_eq!(at(8, 3, 5), "entity-name-function");
    assert_eq!(at(8, 18, 1), "constant-numeric");
    // A string's hole colours like code: `"{twice(3)} bads"`.
    assert_eq!(at(9, 23, 5), "entity-name-function");
    assert_eq!(at(9, 29, 1), "constant-numeric");

    // A line that breaks the config: its words colour from the text, and
    // names elsewhere keep their colours, moved.
    c.notify("textDocument/didChange", json!({
        "textDocument": { "uri": uri(&config), "version": 2 },
        "contentChanges": [{ "range": { "start": { "line": 7, "character": 0 }, "end": { "line": 7, "character": 0 } }, "text": "oops rule\n" }]
    }));
    let at = colours(&mut c);
    assert_eq!(at(7, 5, 4), "keyword-other");
    assert_eq!(at(10, 3, 3), "entity-name-type", "the layer `bad`, a line down");
    c.shutdown();
}

/// A server a config declares, living in the test: each message it is sent
/// goes to `seen`, and `behave` says what it sends back. Counts its starts.
fn hosted_server(behave: fn(&Value) -> Vec<Value>) -> (super::hosted::Spawn, Receiver<Value>, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let (seen_tx, seen) = mpsc::channel();
    let seen_tx = std::sync::Mutex::new(seen_tx);
    let starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = starts.clone();
    let spawn: super::hosted::Spawn = std::sync::Arc::new(move |_argv, _root| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (to_server, inbox) = mpsc::channel::<Value>();
        let (said, from_server) = mpsc::channel();
        let seen = seen_tx.lock().expect("seen").clone();
        std::thread::spawn(move || {
            for message in inbox {
                let _ = seen.send(message.clone());
                for reply in behave(&message) {
                    if said.send(reply).is_err() { return }
                }
            }
        });
        Ok(super::hosted::Pipes { to_server, from_server, process: None })
    });
    (spawn, seen, starts)
}

/// Answers like a small TypeScript: definitions, code actions it resolves,
/// files of its own it registers (`*.x`), settings it asks for, problems it
/// pushes for what it opens.
fn typescript_like(message: &Value) -> Vec<Value> {
    let answer = |result: Value| vec![json!({ "jsonrpc": "2.0", "id": message["id"], "result": result })];
    match message["method"].as_str() {
        Some("initialize") => answer(json!({ "capabilities": {
            "definitionProvider": true,
            "codeActionProvider": { "codeActionKinds": ["quickfix", "source.fixAll.ts"] },
            "renameProvider": true,
        } })),
        Some("initialized") => vec![
            json!({ "jsonrpc": "2.0", "id": "r1", "method": "client/registerCapability", "params": { "registrations": [
                { "id": "x-open", "method": "textDocument/didOpen", "registerOptions": { "documentSelector": [{ "pattern": "**/*.x" }] } },
            ] } }),
            json!({ "jsonrpc": "2.0", "id": "c1", "method": "workspace/configuration", "params": { "items": [{ "section": "fake" }, { "section": "editor" }] } }),
            json!({ "jsonrpc": "2.0", "id": "e1", "method": "workspace/applyEdit", "params": { "edit": {} } }),
        ],
        Some("textDocument/didOpen") => vec![json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {
            "uri": message["params"]["textDocument"]["uri"], "diagnostics": [{ "message": "from the server", "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } } }],
        } })],
        Some("textDocument/definition") => answer(json!([{ "uri": "file:///server", "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } } }])),
        Some("textDocument/codeAction") => answer(json!([{ "title": "server fix", "data": { "n": 1 } }])),
        Some("codeAction/resolve") => {
            let mut resolved = message["params"].clone();
            resolved["edit"] = json!({ "changes": {} });
            answer(resolved)
        }
        Some(_) if message.get("id").is_some() => answer(Value::Null),
        _ => Vec::new(),
    }
}

fn hosted_project(name: &str, options: &str) -> PathBuf {
    let dir = project(name);
    std::fs::write(dir.join(".dx"), format!("{CONFIG}\nin bad definition jump as {{ file: \"a.t\", offset: 0, end: 3 }}\nserver ts {{\n  run \"fake --lsp\"\n  files \"**/*.t\"\n  options \"{options}\"\n  settings \"fake\"\n}}\n")).expect("config");
    dir
}

fn open(c: &mut Client, path: &Path, language: &str, text: &str) {
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(path), "languageId": language, "version": 1, "text": text } }));
}

fn seen_until(seen: &Receiver<Value>, what: &str, pred: impl Fn(&Value) -> bool) -> Vec<Value> {
    let mut all = Vec::new();
    loop {
        let message = seen.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("the server never got {what}: {all:#?}"));
        let found = pred(&message);
        all.push(message);
        if found { return all }
    }
}

#[test]
fn a_hosted_server_starts_with_the_editors_capabilities_and_gets_the_files_it_serves() {
    let dir = hosted_project("lsp-hosted-start", "{ \\\"a\\\": 1 }");
    let (spawn, seen, _) = hosted_server(typescript_like);
    let mut c = Client::hosting(&dir, spawn);
    open(&mut c, &dir.join("a.t"), "t", "BAD\n");
    open(&mut c, &dir.join("b.other"), "other", "no\n");
    let got = seen_until(&seen, "a.t", |m| m["method"] == "textDocument/didOpen");
    assert_eq!(got[0]["method"], "initialize");
    assert_eq!(got[0]["params"]["initializationOptions"], json!({ "a": 1 }));
    assert_eq!(got[0]["params"]["capabilities"]["window"]["workDoneProgress"], true, "the editor's own capabilities");
    assert!(got.iter().any(|m| m["method"] == "initialized"));
    assert!(got.last().is_some_and(|m| m["params"]["textDocument"]["uri"].as_str().is_some_and(|u| same_uri(u, &uri(&dir.join("a.t"))))));
    // A file it registered for later reaches it; one it never asked for doesn't.
    open(&mut c, &dir.join("c.x"), "x", "x\n");
    let got = seen_until(&seen, "c.x", |m| m["method"] == "textDocument/didOpen");
    assert!(!got.iter().any(|m| m.to_string().contains("b.other")), "{got:#?}");
    // Its problems show with dxlint's own.
    let diags = loop {
        let diags = c.diagnostics_for(&dir.join("a.t"));
        if diags.len() == 2 { break diags }
    };
    assert!(diags.iter().any(|d| d["message"] == "from the server") && diags.iter().any(|d| d["source"] == "dxlint"), "{diags:#?}");
    c.shutdown();
}

#[test]
fn definitions_answer_from_dxlint_first_and_from_the_server_when_dxlint_is_unsure() {
    let dir = hosted_project("lsp-hosted-definition", "{}");
    let (spawn, seen, _) = hosted_server(typescript_like);
    let mut c = Client::hosting(&dir, spawn);
    let a = dir.join("a.t");
    open(&mut c, &a, "t", "BAD x\n");
    seen_until(&seen, "a.t", |m| m["method"] == "textDocument/didOpen");
    let ours = c.request("textDocument/definition", json!({ "textDocument": { "uri": uri(&a) }, "position": { "line": 0, "character": 1 } }));
    assert!(ours.to_string().contains("a.t"), "{ours:#?}");
    let theirs = c.request("textDocument/definition", json!({ "textDocument": { "uri": uri(&a) }, "position": { "line": 0, "character": 4 } }));
    assert_eq!(theirs[0]["uri"], "file:///server", "{theirs:#?}");
    let asked: Vec<Value> = seen.try_iter().filter(|m| m["method"] == "textDocument/definition").collect();
    assert_eq!(asked.len(), 1, "the server is asked only where dxlint was unsure: {asked:#?}");
    // A feature only the server has: answered at once on a file it doesn't serve.
    let other = dir.join("b.other");
    open(&mut c, &other, "other", "x\n");
    assert_eq!(c.request("textDocument/rename", json!({ "textDocument": { "uri": uri(&other) }, "position": { "line": 0, "character": 0 }, "newName": "y" })), Value::Null);
    c.shutdown();
}

#[test]
fn code_actions_join_resolve_with_their_maker_and_fix_all_on_save_never_waits_on_the_server() {
    let dir = hosted_project("lsp-hosted-actions", "{}");
    let (spawn, seen, _) = hosted_server(typescript_like);
    let mut c = Client::hosting(&dir, spawn);
    let a = dir.join("a.t");
    open(&mut c, &a, "t", "BAD\n");
    // dxlint's own problem, which its fix answers for.
    let diags = loop {
        let diags = c.diagnostics_for(&a);
        if diags.iter().any(|d| d["source"] == "dxlint") { break diags }
    };
    seen_until(&seen, "a.t", |m| m["method"] == "textDocument/didOpen");
    let range = json!({ "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } });
    let actions = c.request("textDocument/codeAction", json!({ "textDocument": { "uri": uri(&a) }, "range": range, "context": { "diagnostics": diags } }));
    let titles: Vec<&str> = actions.as_array().into_iter().flatten().filter_map(|a| a["title"].as_str()).collect();
    assert!(titles.contains(&"server fix") && titles.iter().any(|t| t.starts_with("Fix")), "{actions:#?}");
    let theirs = actions.as_array().into_iter().flatten().find(|a| a["title"] == "server fix").cloned().expect("theirs");
    let resolved = c.request("codeAction/resolve", theirs);
    assert_eq!(resolved["edit"], json!({ "changes": {} }));
    assert_eq!(resolved["title"], "server fix");
    let resolves: Vec<Value> = seen_until(&seen, "the resolve", |m| m["method"] == "codeAction/resolve");
    assert_eq!(resolves.last().map(|m| m["params"]["data"].clone()), Some(json!({ "n": 1 })), "it gets its item back as it made it");
    let saved = c.request("textDocument/codeAction", json!({ "textDocument": { "uri": uri(&a) }, "range": range, "context": { "diagnostics": diags, "only": ["source.fixAll.dx"] } }));
    assert!(saved.as_array().is_some_and(|actions| actions.iter().all(|a| a["title"] != "server fix")), "{saved:#?}");
    c.shutdown();
    assert!(!seen.try_iter().any(|m| m["method"] == "textDocument/codeAction" && m["params"]["context"]["only"].is_array()), "dxlint's fix-all never reaches it");
}

#[test]
fn a_servers_requests_reach_the_editor_and_its_settings_answer_what_it_asks() {
    let dir = hosted_project("lsp-hosted-requests", "{}");
    let (spawn, seen, _) = hosted_server(typescript_like);
    let mut c = Client::hosting(&dir, spawn);
    open(&mut c, &dir.join("a.t"), "t", "BAD\n");
    let asked = c.answer(&[
        ("dxlint/settings", json!([{ "defaults": { "x": 1 }, "explicit": { "y": 2 } }])),
        ("workspace/configuration", json!([{ "ignored": true }, { "tabSize": 4 }])),
        ("workspace/applyEdit", json!({ "applied": true })),
    ]);
    assert_eq!(asked[0]["params"]["sections"], json!(["fake"]));
    assert_eq!(asked[1]["params"]["items"], json!([{ "section": "fake" }, { "section": "editor" }]));
    assert_ne!(asked[2]["id"], "e1", "its ids are its own to the editor");
    let mut got: Vec<Value> = Vec::new();
    while !(got.iter().any(|m| m["id"] == "c1") && got.iter().any(|m| m["id"] == "e1")) {
        got.extend(seen_until(&seen, "its answers", |m| m["id"] == "c1" || m["id"] == "e1"));
    }
    assert!(got.iter().any(|m| m["id"] == "c1" && m["result"] == json!([{ "x": 1, "y": 2 }, { "tabSize": 4 }])), "its section from settings, the rest from the editor: {got:#?}");
    assert!(got.iter().any(|m| m["method"] == "workspace/didChangeConfiguration" && m["params"]["settings"] == json!({ "fake": { "x": 1, "y": 2 } })), "{got:#?}");
    assert!(got.iter().any(|m| m["id"] == "e1" && m["result"] == json!({ "applied": true })), "{got:#?}");
    c.shutdown();
}

#[test]
fn a_config_edit_keeps_its_server_and_a_changed_declaration_starts_it_again() {
    let dir = hosted_project("lsp-hosted-reload", "{}");
    let (spawn, seen, starts) = hosted_server(typescript_like);
    let mut c = Client::hosting(&dir, spawn);
    let a = dir.join("a.t");
    open(&mut c, &a, "t", "BAD\n");
    seen_until(&seen, "a.t", |m| m["method"] == "textDocument/didOpen");
    let config = dir.join(".dx");
    let text = std::fs::read_to_string(&config).expect("config");
    open(&mut c, &config, "dx", &text);
    let edit = |c: &mut Client, version: i64, text: String| c.notify("textDocument/didChange", json!({ "textDocument": { "uri": uri(&config), "version": version }, "contentChanges": [{ "text": text }] }));
    edit(&mut c, 2, format!("{text}\n# a comment\n"));
    c.request("textDocument/definition", json!({ "textDocument": { "uri": uri(&a) }, "position": { "line": 0, "character": 1 } }));
    assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1, "an unrelated edit keeps it running");
    edit(&mut c, 3, text.replace("options \"{}\"", "options \"{ \\\"b\\\": 2 }\""));
    let got = seen_until(&seen, "a second start", |m| m["method"] == "initialize");
    assert_eq!(got.last().map(|m| m["params"]["initializationOptions"].clone()), Some(json!({ "b": 2 })));
    assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 2);
    c.shutdown();
}

#[test]
fn rescans_leave_open_buffers_diagnostics_alone() {
    let dir = project("lsp-rescan-open");
    let config = dir.join(".dx");
    let mut c = Client::start(&dir);
    let scan_end = |m: &Value| m["method"] == "$/progress" && m["params"]["value"]["kind"] == "end";
    c.wait("first scan", scan_end);

    let open = dir.join("open.t");
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&open), "languageId": "t", "version": 1, "text": "BAD\n" } }));
    assert_eq!(c.diagnostics_for(&open).len(), 1);

    // A config change rescans the workspace; the buffer is the editor's, so
    // the scan's sweep of stale files must not clear it.
    std::fs::write(&config, format!("{CONFIG}# touched\n")).expect("config");
    c.notify("workspace/didChangeWatchedFiles", json!({ "changes": [{ "uri": uri(&config), "type": 2 }] }));
    let u = uri(&open);
    loop {
        let m = c.wait("rescan", |m| scan_end(m) || m["method"] == "textDocument/publishDiagnostics");
        if scan_end(&m) {
            break;
        }
        if same_uri(m["params"]["uri"].as_str().unwrap_or(""), &u) {
            assert_eq!(m["params"]["diagnostics"].as_array().map(Vec::len), Some(1), "{m:#}");
        }
    }
    c.shutdown();
}

#[test]
fn dx_files_have_hover_definitions_references_and_completion() {
    let dir = project("lsp-config-docs");
    let config = dir.join(".dx");
    let file = dir.join("f.t");
    std::fs::write(&file, "BAD\n").expect("write");
    let mut c = Client::start(&dir);

    // Diagnostics link their rule's definition.
    let diags = c.diagnostics_for(&file);
    let href = diags[0]["codeDescription"]["href"].as_str().unwrap_or_default();
    assert!(href.ends_with(".dx#L7"), "{href}");

    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&config), "languageId": "dxlint", "version": 1, "text": format!("{CONFIG}rule ") } }));
    let at = |line: u32, character: u32| json!({ "textDocument": { "uri": uri(&config) }, "position": { "line": line, "character": character } });

    // `bad` in `in bad rule no-bad`: the layer, defined a line above.
    let hover = c.request("textDocument/hover", at(6, 4));
    let text = hover["contents"]["value"].as_str().unwrap_or_default();
    assert!(text.contains("**layer** `bad`") && text.contains("no-bad"), "{text}");
    let defs = c.request("textDocument/definition", at(6, 4));
    assert_eq!(defs[0]["range"]["start"]["line"], 5, "{defs:#}");
    assert!(same_uri(defs[0]["uri"].as_str().unwrap_or_default(), &uri(&config)));
    let refs = c.request("textDocument/references", json!({ "textDocument": { "uri": uri(&config) }, "position": { "line": 6, "character": 4 }, "context": { "includeDeclaration": false } }));
    assert_eq!(refs.as_array().map(Vec::len), Some(1), "{refs:#}");

    // Keywords explain themselves; layer lists complete layers.
    let hover = c.request("textDocument/hover", at(6, 9));
    assert!(hover["contents"]["value"].as_str().unwrap_or_default().contains("**keyword** `rule`"), "{hover:#}");
    let items = c.request("textDocument/completion", at(6, 3));
    let labels: Vec<&str> = items["items"].as_array().into_iter().flatten().filter_map(|i| i["label"].as_str()).collect();
    assert!(labels.contains(&"paren") && labels.contains(&"t"), "{labels:?}");
    // `rule ` without `in` turns a defined rule on: rules complete.
    let items = c.request("textDocument/completion", at(7, 5));
    let labels: Vec<&str> = items["items"].as_array().into_iter().flatten().filter_map(|i| i["label"].as_str()).collect();
    assert!(labels.contains(&"no-bad"), "{items:#}");

    // The outline lists what the file defines.
    let outline = c.request("textDocument/documentSymbol", json!({ "textDocument": { "uri": uri(&config) } }));
    let names: Vec<&str> = outline.as_array().into_iter().flatten().filter_map(|s| s["name"].as_str()).collect();
    assert!(names.contains(&"no-bad") && names.contains(&"str"), "{names:?}");
    c.shutdown();
}

#[test]
fn rule_lines_complete_each_variants_default_option() {
    let dir = project("lsp-default-options");
    let config = dir.join(".dx");
    let variants = "schema dangle_mode enum(never, always-multiline)\n\
        define {\n\
        in bad rule dangle:arrays warn \"x\" { default option mode dangle_mode = never }\n\
        in bad rule dangle:objects warn \"x\" { default option mode enum(never, only-multiline) = never }\n\
        in bad rule plain warn \"x\" { option mode enum(a, b) = a }\n\
        }\n";
    let base = format!("{CONFIG}{variants}");
    std::fs::write(&config, &base).expect("config");
    let mut c = Client::start(&dir);
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&config), "languageId": "dxlint", "version": 1, "text": base } }));
    // Completes at the end of `typed`'s line `row`, typed after the rules.
    let mut version = 1;
    let mut labels_at = |typed: &str, row: usize| -> Vec<String> {        version += 1;
        let text = format!("{base}{typed}\n");
        c.notify("textDocument/didChange", json!({ "textDocument": { "uri": uri(&config), "version": version }, "contentChanges": [{ "text": text }] }));
        let cursor = typed.lines().nth(row).unwrap_or_default();
        let at = json!({ "textDocument": { "uri": uri(&config) }, "position": { "line": base.lines().count() + row, "character": cursor.len() } });
        let items = c.request("textDocument/completion", at);
        items["items"].as_array().into_iter().flatten().filter_map(|i| i["label"].as_str().map(String::from)).collect()
    };
    // After the name: severities, plus `set` only for rules with a default option.
    let after_name = labels_at("rule dangle:arrays ", 0);
    assert!(after_name.iter().any(|l| l == "error") && after_name.iter().any(|l| l == "set"), "{after_name:?}");
    let plain = labels_at("rule plain ", 0);
    assert!(plain.iter().any(|l| l == "error") && !plain.iter().any(|l| l == "set"), "{plain:?}");
    // After `set`: the words of that variant's own default option, also by
    // name inside the variant's block.
    assert_eq!(labels_at("rule dangle:arrays error set ", 0), ["never", "always-multiline"]);
    assert_eq!(labels_at("rule dangle:objects set ", 0), ["never", "only-multiline"]);
    // Half-typed `set` lines break their rule's build; it still completes.
    assert_eq!(labels_at("rule dangle:objects {\n  set mode \n}", 1), ["never", "only-multiline"]);
    assert_eq!(labels_at("rule dangle:objects {\n  set \n}", 1), ["mode"]);
    c.shutdown();
}

#[test]
fn editing_an_export_relints_its_importers() {
    let dir = std::env::temp_dir().join("dxlint-lsp-tests").join("lsp-cross-file");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("tmp dir");
    std::fs::write(dir.join(".dx"), "import .ts\nin ts_identifier rule typed info \"{text}: {if node always number then 'number' else if node always string then 'string' else if node always boolean then 'boolean' else 'unknown'}\" { when reference_kind == \"import\" }\n")
        .expect("config");
    let a = dir.join("a.ts");
    let open = dir.join("b.ts");
    let closed = dir.join("c.ts");
    let importer = "import { x } from \"./a\";\nx;\n";
    std::fs::write(&a, "export const x: number = 1;\n").expect("write");
    std::fs::write(&open, importer).expect("write");
    std::fs::write(&closed, importer).expect("write");
    let mut c = Client::start(&dir);
    assert_eq!(c.diagnostics_for_each(&[&open, &closed]).iter().map(|d| d[0]["message"].clone()).collect::<Vec<_>>(), ["x: number", "x: number"]);

    // Unsaved edits to `a` reach the open importer as you type; the closed
    // one waits for the save, and sees only the saved text.
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&open), "languageId": "typescript", "version": 1, "text": importer } }));
    assert_eq!(c.diagnostics_for(&open)[0]["message"], "x: number");
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&a), "languageId": "typescript", "version": 1, "text": "export const x: number = 1;\n" } }));
    let edit = |c: &mut Client, version: i64, text: &str| c.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri(&a), "version": version }, "contentChanges": [{ "text": text }] }),
    );
    edit(&mut c, 2, "export const x: string = \"\";\n");
    let (diags, mut early) = c.diagnostics_watching(&open, &closed);
    assert_eq!(diags[0]["message"], "x: string");
    edit(&mut c, 3, "export const x: boolean = true;\n");
    let (diags, more) = c.diagnostics_watching(&open, &closed);
    early.extend(more);
    assert_eq!(diags[0]["message"], "x: boolean", "{early:?}");
    assert!(early.is_empty(), "the closed importer relinted before the save: {early:?}");
    c.save(&a, "export const x: boolean = true;\n");
    assert_eq!(c.diagnostics_for(&closed)[0]["message"], "x: boolean");

    // Closing without saving goes back to what the disk says.
    edit(&mut c, 4, "export const x: string = \"\";\n");
    assert_eq!(c.diagnostics_for(&open)[0]["message"], "x: string");
    c.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri(&a) } }));
    assert_eq!(c.diagnostics_for(&open)[0]["message"], "x: boolean");
    c.shutdown();
}

#[test]
fn editing_a_file_deep_in_an_import_chain_relints_its_far_importers() {
    let dir = std::env::temp_dir().join("dxlint-lsp-tests").join("lsp-chain");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("tmp dir");
    std::fs::write(dir.join(".dx"), "import .ts\nin ts_identifier rule typed info \"{text}: {if node always number then 'number' else if node always string then 'string' else 'unknown'}\" { when reference_kind == \"import\" }\n")
        .expect("config");
    let a = dir.join("a.ts");
    let d = dir.join("d.ts");
    std::fs::write(&a, "import { x } from \"./b\";\nx;\n").expect("write");
    std::fs::write(dir.join("b.ts"), "export { v as x } from \"./c\";\n").expect("write");
    std::fs::write(dir.join("c.ts"), "import { w } from \"./d\";\nexport const v = w;\n").expect("write");
    std::fs::write(&d, "export declare const w: number;\n").expect("write");
    let mut c = Client::start(&dir);
    assert_eq!(c.diagnostics_for(&a)[0]["message"], "x: number");

    // Saving an edit three imports away reaches `a`, which is not open.
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&d), "languageId": "typescript", "version": 1, "text": "export declare const w: number;\n" } }));
    c.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri(&d), "version": 2 }, "contentChanges": [{ "text": "export declare const w: string;\n" }] }),
    );
    c.save(&d, "export declare const w: string;\n");
    assert_eq!(c.diagnostics_for(&a)[0]["message"], "x: string");
    c.shutdown();
}

#[test]
fn a_file_starting_to_declare_a_global_relints_its_readers() {
    let dir = std::env::temp_dir().join("dxlint-lsp-tests").join("lsp-global");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("node_modules/typescript/lib")).expect("tmp dir");
    std::fs::write(dir.join(".dx"), "import .ts\nignore \"node_modules\"\nin ts_identifier rule typed info \"{text}: {if node always boolean then 'boolean' else 'unknown'}\" { when text == \"G\" && parent is ts_expression_statement }\n")
        .expect("config");
    // Globals are read only once TypeScript's default libraries are there.
    std::fs::write(dir.join("node_modules/typescript/lib/lib.es2023.d.ts"), "interface Array<T> {}\n").expect("write");
    std::fs::write(dir.join("node_modules/typescript/lib/lib.dom.d.ts"), "interface Window {}\n").expect("write");
    let a = dir.join("a.ts");
    let mention = dir.join("mention.ts");
    let before = "export function f() { return \"G\"; }\n";
    std::fs::write(&a, "G;\n").expect("write");
    std::fs::write(&mention, before).expect("write");
    let mut c = Client::start(&dir);
    assert_eq!(c.diagnostics_for(&a)[0]["message"], "G: unknown");

    // `mention` only spelled G: its global lookup holds until it declares it.
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&mention), "languageId": "typescript", "version": 1, "text": before } }));
    let declares = format!("{before}declare global {{ const G: boolean }}\n");
    c.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri(&mention), "version": 2 }, "contentChanges": [{ "text": declares }] }),
    );
    c.save(&mention, &declares);
    assert_eq!(c.diagnostics_for(&a)[0]["message"], "G: boolean");

    // Changed on disk by something else: read again at once.
    c.notify("textDocument/didClose", json!({ "textDocument": { "uri": uri(&mention) } }));
    std::fs::write(&mention, before).expect("write");
    c.notify("workspace/didChangeWatchedFiles", json!({ "changes": [{ "uri": uri(&mention), "type": 2 }] }));
    assert_eq!(c.diagnostics_for(&a)[0]["message"], "G: unknown");
    c.shutdown();
}

#[test]
fn nested_configs_lint_their_own_files() {
    let dir = project("lsp-nested");
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).expect("sub dir");
    std::fs::write(sub.join(".dx"), CONFIG.replace("no BAD here", "nested says no")).expect("nested config");
    let top = dir.join("top.t");
    let inner = sub.join("inner.t");
    std::fs::write(&top, "BAD\n").expect("write");
    std::fs::write(&inner, "BAD\n").expect("write");
    let mut c = Client::start(&dir);

    // The scan lints each file with its nearest config.
    let diags = c.diagnostics_for_each(&[&top, &inner]);
    assert_eq!(diags[0][0]["message"], "no BAD here");
    assert_eq!(diags[1][0]["message"], "nested says no");

    // So does an open buffer.
    let open = sub.join("open.t");
    c.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": uri(&open), "languageId": "t", "version": 1, "text": "BAD\n" } }),
    );
    assert_eq!(c.diagnostics_for(&open)[0]["message"], "nested says no");
    c.shutdown();
}

#[test]
fn nested_configs_importing_their_parent_lint_with_its_linter_and_reload_it() {
    let dir = project("lsp-folded");
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).expect("sub dir");
    let nested = sub.join(".dx");
    std::fs::write(&nested, "import ../.dx\nrule no-bad error\n").expect("nested config");
    let top = dir.join("top.t");
    let inner = sub.join("inner.t");
    std::fs::write(&top, "BAD\n").expect("write");
    std::fs::write(&inner, "BAD\n").expect("write");
    let mut c = Client::start(&dir);

    // LSP severities: 1 error, 2 warning, 3 information.
    let diags = c.diagnostics_for_each(&[&top, &inner]);
    assert_eq!((&diags[0][0]["severity"], &diags[1][0]["severity"]), (&json!(2), &json!(1)));

    // Editing the nested config reloads the parent it folded into.
    std::fs::write(&nested, "import ../.dx\nrule no-bad info\n").expect("nested config");
    c.notify("workspace/didChangeWatchedFiles", json!({ "changes": [{ "uri": uri(&nested), "type": 2 }] }));
    assert_eq!(c.diagnostics_for(&inner)[0]["severity"], json!(3));
    c.shutdown();
}

#[test]
fn scan_reaches_configs_below_uncovered_and_ignored_dirs() {
    // The workspace root has no config; `proj` has one that ignores
    // `skipped`, which still holds a nested config of its own.
    let dir = std::env::temp_dir().join("dxlint-lsp-tests").join("lsp-skip");
    let _ = std::fs::remove_dir_all(&dir);
    let deep = dir.join("proj").join("skipped").join("sub");
    std::fs::create_dir_all(&deep).expect("dirs");
    std::fs::write(dir.join("proj").join(".dx"), format!("{CONFIG}\nignore \"skipped\"\n")).expect("config");
    std::fs::write(deep.join(".dx"), CONFIG.replace("no BAD here", "deep says no")).expect("deep config");
    let file = deep.join("f.t");
    std::fs::write(&file, "BAD\n").expect("write");
    let mut c = Client::start(&dir);
    assert_eq!(c.diagnostics_for(&file)[0]["message"], "deep says no");
    c.shutdown();
}

#[test]
fn gitignored_files_lint_only_under_gitignored_configs() {
    let dir = project("lsp-ignored");
    // `.gitignore` only applies inside a repository.
    std::fs::create_dir_all(dir.join(".git")).expect(".git");
    std::fs::write(dir.join(".gitignore"), "/scratch\n").expect("gitignore");
    let scratch = dir.join("scratch").join("s");
    std::fs::create_dir_all(&scratch).expect("dirs");
    std::fs::write(scratch.join(".dx"), CONFIG.replace("no BAD here", "scratch says no")).expect("config");
    let tab = scratch.join("tab.t");
    std::fs::write(&tab, "BAD\n").expect("write");
    let mut c = Client::start(&dir);

    // A tab that was never opened, under a gitignored config, uses it.
    c.notify("dxlint/focus", json!({ "visible": [], "tabs": [uri(&tab)] }));
    assert_eq!(c.diagnostics_for(&tab)[0]["message"], "scratch says no");

    // Buffers: a gitignored file is only linted (and fixed) by a gitignored
    // config, never by the tracked root one. Formatting applies the fixes
    // of the problems shown.
    let plain = dir.join("scratch").join("plain.t");
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&plain), "languageId": "t", "version": 1, "text": "BAD\n" } }));
    assert_eq!(c.request("textDocument/formatting", json!({ "textDocument": { "uri": uri(&plain) }, "options": {} })), json!([]));
    let open = scratch.join("open.t");
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&open), "languageId": "t", "version": 1, "text": "BAD\n" } }));
    c.diagnostics_for(&open);
    assert_eq!(c.request("textDocument/formatting", json!({ "textDocument": { "uri": uri(&open) }, "options": {} }))[0]["newText"], "good\n");
    c.shutdown();
}

#[test]
fn config_errors_show_up_in_the_config_and_recover() {
    let dir = project("lsp-config");
    let file = dir.join("a.t");
    std::fs::write(&file, "BAD\n").expect("write");
    let config = dir.join(".dx");
    let mut c = Client::start(&dir);
    assert_eq!(c.diagnostics_for(&file).len(), 1);

    // A broken unsaved config reports in place.
    let broken = CONFIG.replace("in bad rule", "in bas rule");
    c.notify(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": uri(&config), "languageId": "dxlint", "version": 1, "text": broken } }),
    );
    let errors = c.diagnostics_for(&config);
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert!(errors[0]["message"].as_str().unwrap().contains("did you mean `bad`?"));

    // Fixing it clears the errors and relints with the new rules.
    let renamed = CONFIG.replace("no BAD here", "BAD is not allowed");
    c.notify(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": uri(&config), "version": 2 }, "contentChanges": [{ "text": renamed }] }),
    );
    assert!(c.diagnostics_for(&config).is_empty());
    // The broken config's own relint of the file (no rules, no reports) may
    // still be on its way.
    while c.diagnostics_for(&file).first().is_none_or(|report| report["message"] != "BAD is not allowed") {}
    c.shutdown();
}

#[test]
fn on_save_fix_all_inlines_edit_and_returns_empty_when_nothing_is_fixable() {
    let dir = project("lsp-on-save-fix-all");
    let open = dir.join("open.t");
    std::fs::write(&open, "ok BAD\n").expect("write");
    let mut c = Client::start(&dir);
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&open), "languageId": "t", "version": 1, "text": "ok BAD\n" } }));
    assert_eq!(c.diagnostics_for(&open).len(), 1);

    let ask_fix_all = |c: &mut Client| c.request(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": uri(&open) },
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
            "context": { "only": ["source.fixAll.dx"], "diagnostics": [] }
        }),
    );

    // When shown problems match the current text, `source.fixAll.dx` returns
    // the ready-to-apply edit directly (no second `codeAction/resolve` hop).
    let actions = ask_fix_all(&mut c);
    let list = actions.as_array().expect("actions");
    assert_eq!(list.len(), 1, "{list:#?}");
    assert_eq!(list[0]["kind"], "source.fixAll.dx");
    assert_eq!(list[0]["edit"]["changes"].as_object().unwrap().values().next().unwrap()[0]["newText"], "ok good\n");

    // Save, immediately edit, and immediately ask on-save fixAll again:
    // nothing matches the new text yet, so it answers `[]` right away.
    c.save(&open, "ok BAD\n");
    c.notify("textDocument/didChange", json!({
        "textDocument": { "uri": uri(&open), "version": 2 },
        "contentChanges": [{ "text": "clean\n" }]
    }));
    assert_eq!(ask_fix_all(&mut c), json!([]));
    assert!(c.diagnostics_for(&open).is_empty());
    assert_eq!(ask_fix_all(&mut c), json!([]));
    c.shutdown();
}

#[test]
fn off_thread_code_lens_and_semantic_tokens_cache_miss_answer_cleanly() {
    let dir = project("lsp-off-thread");
    std::fs::write(
        dir.join(".dx"),
        format!("{CONFIG}\nin bad highlight bads keyword\nin bad lens show-bad before as {{ text: \"bad here\" }}\n"),
    ).expect("config");
    let open = dir.join("open.t");
    let mut c = Client::start(&dir);
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&open), "languageId": "t", "version": 1, "text": "ok BAD\n" } }));
    // Request semantic tokens (cache miss -> interactive pool) and codeLens
    // (interactive pool) before waiting for diagnostics, plus an on-save
    // codeAction right behind them.
    let tokens = semantic_tokens(&mut c, &open);
    assert_eq!(tokens, [(0, 3, 3, "keyword".to_string())]);
    let lenses = c.request("textDocument/codeLens", json!({ "textDocument": { "uri": uri(&open) } }));
    let lenses = lenses.as_array().expect("lenses");
    assert_eq!(lenses.len(), 1, "{lenses:#?}");
    assert_eq!(lenses[0]["command"]["title"], "bad here");
    c.shutdown();
}

#[test]
fn ts_navigation_answers_definition_and_references_across_files() {
    let dir = std::env::temp_dir().join("dxlint-lsp-tests").join("lsp-ts-nav");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("tmp dir");
    std::fs::write(dir.join(".dx"), "import .ts\n").expect("config");
    std::fs::write(dir.join("tsconfig.json"), "{\"compilerOptions\":{\"lib\":[]}}\n").expect("tsconfig");
    let defs = dir.join("defs.ts");
    let user = dir.join("user.ts");
    let alias_user = dir.join("alias.ts");
    let defs_text = "export class Greeter {\n  greet(name: string) {\n    const msg = name;\n    return msg;\n  }\n}\nexport function helper(g: Greeter) {\n  return g.greet(\"hi\");\n}\n";
    let user_text = "import { Greeter, helper } from \"./defs\";\nconst g = new Greeter();\nhelper(g);\ng.greet(\"world\");\n";
    let alias_text = "import { helper as runHelper } from \"./defs\";\nrunHelper({} as any);\n";
    std::fs::write(&defs, defs_text).expect("write");
    std::fs::write(&user, user_text).expect("write");
    std::fs::write(&alias_user, alias_text).expect("write");

    let mut c = Client::start(&dir);
    // Open `user.ts` and `defs.ts`
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&defs), "languageId": "typescript", "version": 1, "text": defs_text } }));
    c.notify("textDocument/didOpen", json!({ "textDocument": { "uri": uri(&user), "languageId": "typescript", "version": 1, "text": user_text } }));

    // 1. Go to definition on module specifier `"./defs"` (line 0, char 34) -> defs.ts:0:0
    let mod_def = c.request("textDocument/definition", json!({ "textDocument": { "uri": uri(&user) }, "position": { "line": 0, "character": 34 } }));
    assert!(same_uri(mod_def[0]["uri"].as_str().unwrap_or(""), &uri(&defs)), "{mod_def:#?}");
    assert_eq!(mod_def[0]["range"]["start"]["line"], 0);

    // 2. Go to definition on `helper` call in `user.ts` (line 2, char 2) -> defs.ts line 6
    let fn_def = c.request("textDocument/definition", json!({ "textDocument": { "uri": uri(&user) }, "position": { "line": 2, "character": 2 } }));
    assert!(same_uri(fn_def[0]["uri"].as_str().unwrap_or(""), &uri(&defs)), "{fn_def:#?}");
    assert_eq!(fn_def[0]["range"]["start"]["line"], 6, "{fn_def:#?}");

    // 3. Find all references on exported `helper` (line 6, char 17 in defs.ts) -> includes user.ts AND aliased `runHelper` in alias.ts!
    let exp_refs = c.request("textDocument/references", json!({
        "textDocument": { "uri": uri(&defs) },
        "position": { "line": 6, "character": 17 },
        "context": { "includeDeclaration": true }
    }));
    let exp_list = exp_refs.as_array().expect("export refs");
    assert!(exp_list.iter().any(|l| same_uri(l["uri"].as_str().unwrap_or(""), &uri(&defs)) && l["range"]["start"]["line"] == 6), "{exp_list:#?}");
    assert!(exp_list.iter().any(|l| same_uri(l["uri"].as_str().unwrap_or(""), &uri(&user)) && l["range"]["start"]["line"] == 2), "{exp_list:#?}");
    assert!(exp_list.iter().any(|l| same_uri(l["uri"].as_str().unwrap_or(""), &uri(&alias_user)) && l["range"]["start"]["line"] == 1), "aliased import use: {exp_list:#?}");

    c.shutdown();
}
