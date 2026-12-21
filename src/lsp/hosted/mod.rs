//! The servers loaded configs declare with `files` (`server` items), run by
//! the language server itself: one relay thread each ([`relay`]), the
//! editor's documents forwarded to those serving them, and requests on their
//! files answered as [`features`] says, with the language server's own
//! linter. Servers start when a config that declares them loads, keep
//! running while their declaration stays the same (reading the config's
//! newest build), and stop when it goes. One that stops on its own stays
//! down until its config changes or the editor restarts servers.

mod features;
mod helpers;
mod merge;
#[cfg(windows)]
mod node_step;
mod relay;
mod settings;
mod wire;

use std::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};

use globset::{GlobBuilder, GlobMatcher};
use serde_json::{json, Value as Json};

use crate::config::ast::{DocumentSource, ServerAction, ServerDef};
use crate::engine::Linter;

use super::projects::Linters;
use super::scan::Shared;
use super::transport::{self, Outbox};
use super::{uri, Doc, Inbox};
use features::{Feature, Rule};
use relay::Event;

pub(crate) use features::capabilities;
pub(crate) use wire::{GONE, SAID};

/// The editor learns which servers run (auto insert triggers, commands).
pub(crate) const SERVERS_CHANGED: &str = "dxlint/serversChanged";

/// A server program's stdio as JSON messages: what it is sent, what it says
/// (ending when it exits), and its process when there is one.
pub(crate) struct Pipes {
    pub to_server: Sender<Json>,
    pub from_server: Receiver<Json>,
    pub process: Option<std::process::Child>,
}

/// Starts a server's program (`argv`) from its config's folder.
pub(crate) type Spawn = Arc<dyn Fn(&[String], &Path) -> std::io::Result<Pipes> + Send + Sync>;

/// [`Spawn`] running real programs.
pub(crate) fn processes() -> Spawn {
    Arc::new(|argv, root| {
        let mut child = helpers::spawn(argv, &[], root)?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else { return Err(std::io::Error::other("no stdio")) };
        let (to_server, outgoing) = mpsc::channel::<Json>();
        std::thread::spawn(move || {
            let mut stdin = stdin;
            for message in outgoing {
                if transport::write(&mut stdin, &message).is_err() { return }
            }
        });
        let (said, from_server) = mpsc::channel();
        std::thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            while let Ok(Some(message)) = transport::read(&mut stdout) {
                if said.send(message).is_err() { return }
            }
        });
        Ok(Pipes { to_server, from_server, process: Some(child) })
    })
}

/// A document filter: `{ language, scheme, pattern }`, the pattern a glob
/// (of the whole path) or `{ baseUri, pattern }`.
struct Filter {
    language: Option<String>,
    files: bool,
    glob: Option<(Option<PathBuf>, GlobMatcher)>,
}

fn glob(pattern: &str) -> Option<GlobMatcher> {
    GlobBuilder::new(pattern).literal_separator(true).build().ok().map(|glob| glob.compile_matcher())
}

fn unix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

impl Filter {
    fn of(selector: &Json) -> Vec<Filter> {
        selector.as_array().into_iter().flatten().filter_map(|filter| {
            let glob = match &filter["pattern"] {
                Json::String(pattern) => Some((None, glob(pattern)?)),
                Json::Object(relative) => Some((relative.get("baseUri").and_then(Json::as_str).and_then(uri::to_path), glob(relative.get("pattern")?.as_str()?)?)),
                _ => None,
            };
            Some(Filter { language: filter["language"].as_str().map(str::to_owned), files: filter["scheme"].as_str().is_none_or(|scheme| scheme == "file"), glob })
        }).collect()
    }

    fn matches(&self, path: &Path, language: &str) -> bool {
        self.files && self.language.as_deref().is_none_or(|wanted| wanted == language) && match &self.glob {
            None => true,
            Some((None, glob)) => glob.is_match(unix(path)),
            Some((Some(base), glob)) => path.strip_prefix(base).is_ok_and(|rel| glob.is_match(unix(rel))),
        }
    }
}

struct Running {
    id: u32,
    identity: String,
    def: ServerDef,
    root: PathBuf,
    /// Its `files` globs, relative to `root`.
    files: Vec<GlobMatcher>,
    slot: relay::Slot,
    events: Sender<Event>,
    process: Option<std::process::Child>,
    /// What it answered `initialize` with; none while it starts.
    capabilities: Option<Json>,
    /// What waits for it to start.
    queued: Vec<Json>,
    /// The documents it registered to be sent (beyond its `files`).
    sync: Vec<(Json, Vec<Filter>)>,
    /// Features it registered later, by registration id.
    registered: Vec<(Json, String)>,
    open: HashSet<PathBuf>,
    /// The settings it is sent, once read from the editor.
    settings: Option<Json>,
}

impl Running {
    fn serves(&self, path: &Path, language: &str) -> bool {
        path.strip_prefix(&self.root).is_ok_and(|rel| { let rel = unix(rel); self.files.iter().any(|glob| glob.is_match(&rel)) })
            || self.sync.iter().any(|(_, filters)| filters.iter().any(|filter| filter.matches(path, language)))
    }

    fn accepts(&self, feature: &Feature, params: &Json) -> bool {
        let Some(capabilities) = &self.capabilities else { return false };
        features::accepts(feature, capabilities, params) || self.registered.iter().any(|(_, method)| method == feature.method)
    }
}

/// What the request loop's own asks wait for.
enum Ask {
    Initialize,
    Join(String),
    Settings { server: u32, fallback: bool },
    /// The editor's answer to a registration of ours: nothing to do.
    Registered,
}

/// A server's `workspace/configuration` ask, waiting for the editor's
/// answer and the server's settings.
struct Configuring {
    server: u32,
    id: Json,
    items: Vec<Option<String>>,
    editor: Option<Json>,
}

/// How the request loop answers a request on hosted files.
pub(crate) enum Plan {
    /// Nothing serves it: this at once.
    Empty(Json),
    /// Joined with these servers' answers; the language server answers its
    /// half too, unless the rule is [`Rule::Theirs`].
    Join { feature: &'static Feature, servers: Vec<u32> },
}

pub(crate) struct Hosted {
    spawn: Spawn,
    out: Outbox,
    inject: Inbox,
    /// The editor's `initialize` params: servers are started with them.
    editor: Json,
    servers: Vec<Running>,
    next_server: u32,
    next_ask: u64,
    asks: HashMap<String, Ask>,
    joins: HashMap<String, merge::Join>,
    configuring: Vec<Configuring>,
}

fn key(id: &Json) -> String {
    id.to_string()
}

/// The document a request is about: its `textDocument`, or a hierarchy item's.
fn document_of(params: &Json) -> Option<PathBuf> {
    let at = params["textDocument"]["uri"].as_str().or_else(|| params["_vs_textDocument"]["uri"].as_str()).or_else(|| params["item"]["uri"].as_str())?;
    uri::to_path(at)
}

/// What decides whether a running server must start again: its declaration
/// as written, not where in the config it sits.
fn identity(root: &Path, server: &ServerDef) -> String {
    json!({
        "root": root, "name": server.name.text, "argv": server.argv, "run": server.run_computed, "files": server.files,
        "options": server.options, "settings": server.settings, "merged": server.merged_settings,
        "protocol": server.protocol.as_ref().map(|name| &name.text), "methods": server.methods,
        "documents": server.documents.iter().map(|document| (&document.path, match &document.source {
            DocumentSource::Text(text) => json!({ "text": text }),
            DocumentSource::Computed { expression, .. } => json!({ "expression": expression }),
        })).collect::<Vec<_>>(),
        "sets": server.document_sets.iter().map(|(_, expression)| expression).collect::<Vec<_>>(),
    }).to_string()
}

impl Hosted {
    pub fn new(spawn: Spawn, out: Outbox, inject: Inbox) -> Hosted {
        Hosted { spawn, out, inject, editor: Json::Null, servers: Vec::new(), next_server: 0, next_ask: 0, asks: HashMap::new(), joins: HashMap::new(), configuring: Vec::new() }
    }

    pub fn initialize(&mut self, params: &Json) {
        self.editor = params.clone();
    }

    fn running(&mut self, server: u32) -> Option<&mut Running> {
        self.servers.iter_mut().find(|running| running.id == server)
    }

    fn ask_id(&mut self, ask: Ask) -> String {
        self.next_ask += 1;
        let id = format!("{}{}", wire::ASK, self.next_ask);
        self.asks.insert(id.clone(), ask);
        id
    }

    /// Sends `message` to `server`, or keeps it until the server has started.
    fn send(&mut self, server: u32, message: Json) {
        let Some(running) = self.running(server) else { return };
        if running.capabilities.is_none() {
            running.queued.push(message);
        } else {
            let _ = running.events.send(Event::Editor(message));
        }
    }

    /// Starts the servers loaded configs declare, keeps those whose
    /// declaration is unchanged (reading their config's new build) and stops
    /// the rest. None run in an untrusted workspace.
    pub fn sync(&mut self, linters: &Linters, trusted: bool) {
        let wanted: Vec<(String, Arc<Linter>, ServerDef)> = if trusted {
            linters.all().flat_map(|linter| linter.servers.iter().filter(|server| !server.files.is_empty())
                .map(|server| (identity(&linter.root, server), linter.clone(), server.clone())).collect::<Vec<_>>()).collect()
        } else {
            Vec::new()
        };
        let gone: Vec<u32> = self.servers.iter().filter(|running| !wanted.iter().any(|(identity, ..)| *identity == running.identity)).map(|running| running.id).collect();
        for server in gone { self.stop(server) }
        for (identity, linter, def) in wanted {
            match self.servers.iter().find(|running| running.identity == identity) {
                Some(running) => *running.slot.write().expect("linter slot") = linter,
                None => self.start(identity, linter, def),
            }
        }
    }

    /// Stops every server and starts them again.
    pub fn restart(&mut self, linters: &Linters, trusted: bool) {
        self.stop_all();
        self.sync(linters, trusted);
    }

    pub fn stop_all(&mut self) {
        let all: Vec<u32> = self.servers.iter().map(|running| running.id).collect();
        for server in all { self.stop(server) }
    }

    fn start(&mut self, identity: String, linter: Arc<Linter>, def: ServerDef) {
        let root = linter.root.clone();
        let pipes = match (self.spawn)(&def.argv, &root) {
            Ok(pipes) => pipes,
            Err(why) => {
                self.out.notify("window/showMessage", json!({ "type": 1, "message": format!("dxlint: couldn't start server `{}` (`{}`): {why}", def.name.text, def.argv.join(" ")) }));
                return;
            }
        };
        self.next_server += 1;
        let id = self.next_server;
        let (events_tx, events) = mpsc::channel();
        let from_server = pipes.from_server;
        let server_events = events_tx.clone();
        std::thread::spawn(move || {
            for message in from_server {
                if server_events.send(Event::Server(message)).is_err() { return }
            }
            let _ = server_events.send(Event::ServerClosed);
        });
        let (to_editor, said) = mpsc::channel();
        wire::forward(id, def.name.text.clone(), said, self.out.clone(), self.inject.clone());
        let slot: relay::Slot = Arc::new(RwLock::new(linter));
        {
            let (slot, def, to_server, wake) = (slot.clone(), def.clone(), pipes.to_server, events_tx.clone());
            std::thread::spawn(move || relay::run(slot, &def, relay::Line::new(to_server, to_editor, events, wake)));
        }
        let mut params = self.editor.clone();
        params["processId"] = json!(std::process::id());
        match def.options.as_deref().and_then(|options| serde_json::from_str::<Json>(options).ok()) {
            Some(options) => params["initializationOptions"] = options,
            None => { if let Some(params) = params.as_object_mut() { params.remove("initializationOptions"); } }
        }
        let files = def.files.iter().filter_map(|pattern| glob(pattern)).collect();
        let ask = self.ask_id(Ask::Initialize);
        let _ = events_tx.send(Event::Editor(json!({ "jsonrpc": "2.0", "id": ask, "method": "initialize", "params": params })));
        self.servers.push(Running {
            id, identity, def, root, files, slot, events: events_tx, process: pipes.process, capabilities: None, queued: Vec::new(),
            sync: Vec::new(), registered: Vec::new(), open: HashSet::new(), settings: None,
        });
    }

    fn stop(&mut self, server: u32) {
        let Some(at) = self.servers.iter().position(|running| running.id == server) else { return };
        let mut running = self.servers.remove(at);
        let _ = running.events.send(Event::Editor(json!({ "jsonrpc": "2.0", "method": "exit" })));
        let _ = running.events.send(Event::EditorClosed);
        if let Some(process) = &mut running.process { let _ = process.kill(); }
        if self.semantic_tokens(&running).is_some() {
            let id = self.ask_id(Ask::Registered);
            self.out.send(json!({ "jsonrpc": "2.0", "id": id, "method": "client/unregisterCapability",
                "params": { "unregisterations": [{ "id": tokens_registration(server), "method": "textDocument/semanticTokens" }] } }));
        }
        self.left(server);
    }

    /// What waited on `server` gets on without it.
    fn left(&mut self, server: u32) {
        self.configuring.retain(|configuring| configuring.server != server);
        let waiting: Vec<(String, String)> = self.joins.iter().flat_map(|(key, join)| join.asked.iter().filter(|(_, asked)| **asked == server).map(|(id, _)| (key.clone(), id.clone())).collect::<Vec<_>>()).collect();
        for (key, id) in waiting {
            self.asks.remove(&id);
            if let Some(join) = self.joins.get_mut(&key) {
                join.asked.remove(&id);
                join.theirs.push(Json::Null);
            }
            self.advance(&key);
        }
        for join in self.joins.values_mut() { join.servers.retain(|asked| *asked != server) }
        self.out.notify(SERVERS_CHANGED, Json::Null);
    }

    /// Its relay ended: it stopped on its own (or was stopped).
    pub fn gone(&mut self, params: &Json, shared: &Shared) {
        let Some(server) = params["server"].as_u64().and_then(|n| u32::try_from(n).ok()) else { return };
        shared.forget_hosted(&self.out, server);
        let Some(at) = self.servers.iter().position(|running| running.id == server) else { return };
        let mut running = self.servers.remove(at);
        if let Some(process) = &mut running.process { let _ = process.kill(); }
        self.out.notify("window/showMessage", json!({ "type": 1, "message": format!(
            "dxlint: server `{}` stopped; it starts again when its config changes, or with \"dxlint: Restart hosted servers\"", running.def.name.text) }));
        self.left(server);
    }

    /// The editor's documents a server serves and hasn't been sent.
    fn open_served(&mut self, server: u32, docs: &HashMap<PathBuf, Doc>) {
        let Some(running) = self.running(server) else { return };
        if running.capabilities.is_none() { return }
        let opens: Vec<(PathBuf, Json)> = docs.iter().filter(|(path, doc)| !running.open.contains(*path) && running.serves(path, &doc.language)).map(|(path, doc)| (path.clone(), json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": doc.uri, "languageId": doc.language, "version": doc.version, "text": doc.text } },
        }))).collect();
        for (path, open) in opens {
            running.open.insert(path);
            let _ = running.events.send(Event::Editor(open));
        }
    }

    /// An editor notification about a document (open, change, save, close),
    /// after the request loop took it in.
    pub fn document(&mut self, method: &str, message: &Json, docs: &HashMap<PathBuf, Doc>) {
        let Some(path) = document_of(&message["params"]) else { return };
        let path = crate::config::source::normalize_path(&path);
        if method == "textDocument/didOpen" {
            let opened: Vec<u32> = self.servers.iter().map(|running| running.id).collect();
            for server in opened { self.open_served(server, docs) }
            return;
        }
        for running in self.servers.iter_mut().filter(|running| running.open.contains(&path)) {
            if method == "textDocument/didClose" { running.open.remove(&path); }
            let _ = running.events.send(Event::Editor(message.clone()));
        }
    }

    /// Editor notifications every server hears (files changed on disk).
    pub fn broadcast(&mut self, message: &Json) {
        let all: Vec<u32> = self.servers.iter().map(|running| running.id).collect();
        for server in all { self.send(server, message.clone()) }
    }

    /// The editor's settings changed: each server's are read again.
    pub fn settings_changed(&mut self) {
        let all: Vec<u32> = self.servers.iter().filter(|running| running.capabilities.is_some()).map(|running| running.id).collect();
        for server in all { self.read_settings(server) }
    }

    fn read_settings(&mut self, server: u32) {
        let Some(running) = self.running(server) else { return };
        if running.def.settings.is_empty() {
            running.settings = Some(json!({}));
            self.configured(server);
            return;
        }
        let sections = running.def.settings.clone();
        let id = self.ask_id(Ask::Settings { server, fallback: false });
        self.out.request(&id, "dxlint/settings", json!({ "sections": sections }));
    }

    fn settings_read(&mut self, server: u32, fallback: bool, answer: Result<Json, Json>) {
        let Some(running) = self.running(server) else { return };
        let sections = running.def.settings.clone();
        let read: Vec<settings::Section> = match (answer, fallback) {
            (Err(_), false) => {
                // An editor without `dxlint/settings`: what each section
                // holds, defaults and all.
                let id = self.ask_id(Ask::Settings { server, fallback: true });
                self.out.request(&id, "workspace/configuration", json!({ "items": sections.iter().map(|section| json!({ "section": section })).collect::<Vec<_>>() }));
                return;
            }
            (Err(_), true) => Vec::new(),
            (Ok(values), true) => values.as_array().into_iter().flatten().map(|value| settings::Section { defaults: Json::Null, explicit: value.clone() }).collect(),
            (Ok(values), false) => values.as_array().into_iter().flatten().map(|value| settings::Section { defaults: value["defaults"].clone(), explicit: value["explicit"].clone() }).collect(),
        };
        let Some(running) = self.running(server) else { return };
        let sent = settings::sent(&sections, running.def.merged_settings, &read);
        running.settings = Some(sent.clone());
        let _ = running.events.send(Event::Editor(json!({ "jsonrpc": "2.0", "method": "workspace/didChangeConfiguration", "params": { "settings": sent } })));
        self.configured(server);
    }

    /// Answers `server`'s `workspace/configuration` asks that have all they need.
    fn configured(&mut self, server: u32) {
        let Some(sent) = self.servers.iter().find(|running| running.id == server).and_then(|running| running.settings.clone()) else { return };
        let (ready, waiting): (Vec<Configuring>, Vec<Configuring>) = std::mem::take(&mut self.configuring).into_iter().partition(|c| c.server == server && c.editor.is_some());
        self.configuring = waiting;
        for configuring in ready {
            let editor = configuring.editor.unwrap_or(Json::Null);
            let answer: Vec<Json> = configuring.items.iter().enumerate()
                .map(|(i, item)| settings::configured(&sent, item.as_deref()).unwrap_or_else(|| editor.get(i).cloned().unwrap_or(Json::Null)))
                .collect();
            self.send(server, json!({ "jsonrpc": "2.0", "id": configuring.id, "result": answer }));
        }
    }

    /// The semantic token registration a started server needs, when it
    /// colours with a legend and the editor takes registrations.
    fn semantic_tokens(&self, running: &Running) -> Option<Json> {
        let provider = &running.capabilities.as_ref()?["semanticTokensProvider"];
        let legend = provider.get("legend").filter(|legend| legend["tokenTypes"].as_array().is_some_and(|types| !types.is_empty()))?;
        (self.editor["capabilities"]["textDocument"]["semanticTokens"]["dynamicRegistration"] == true).then(|| {
            let selector: Vec<Json> = running.def.files.iter().map(|pattern| json!({ "scheme": "file", "pattern": { "baseUri": uri::from_path(&running.root), "pattern": pattern } })).collect();
            json!({ "id": tokens_registration(running.id), "method": "textDocument/semanticTokens", "registerOptions": {
                "documentSelector": selector, "legend": legend, "full": provider["full"].as_bool().unwrap_or(true) || provider["full"].is_object(), "range": provider["range"] == true,
            } })
        })
    }

    fn started(&mut self, server: u32, answer: Result<Json, Json>, docs: &HashMap<PathBuf, Doc>) {
        let Ok(result) = answer else {
            let name = self.running(server).map(|running| running.def.name.text.clone()).unwrap_or_default();
            self.out.notify("window/showMessage", json!({ "type": 1, "message": format!("dxlint: server `{name}` didn't start") }));
            self.stop(server);
            return;
        };
        let Some(running) = self.running(server) else { return };
        running.capabilities = Some(result["capabilities"].clone());
        let _ = running.events.send(Event::Editor(json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} })));
        let queued = std::mem::take(&mut running.queued);
        self.open_served(server, docs);
        for message in queued { self.send(server, message) }
        if let Some(registration) = self.servers.iter().find(|running| running.id == server).and_then(|running| self.semantic_tokens(running)) {
            let id = self.ask_id(Ask::Registered);
            self.out.send(json!({ "jsonrpc": "2.0", "id": id, "method": "client/registerCapability", "params": { "registrations": [registration] } }));
        }
        self.read_settings(server);
        self.out.notify(SERVERS_CHANGED, Json::Null);
    }

    /// A server's registration: documents it wants sent and features it
    /// adds are its own to route; file watchers are the editor's.
    fn register(&mut self, server: u32, id: Json, params: &Json, adding: bool, docs: &HashMap<PathBuf, Doc>) {
        let Some(running) = self.running(server) else { return };
        let listed = if adding { &params["registrations"] } else { &params["unregisterations"] };
        let mut editor = Vec::new();
        let mut opens = false;
        for registration in listed.as_array().into_iter().flatten() {
            let method = registration["method"].as_str().unwrap_or_default();
            let own = registration["id"].clone();
            match method {
                "workspace/didChangeWatchedFiles" => {
                    let mut relayed = registration.clone();
                    relayed["id"] = wire::marked(server, &own);
                    editor.push(relayed);
                }
                "workspace/didChangeConfiguration" => {}
                "textDocument/didOpen" | "textDocument/didChange" | "textDocument/didClose" | "textDocument/didSave" | "textDocument/willSave" | "textDocument/willSaveWaitUntil" => {
                    running.sync.retain(|(id, _)| *id != own);
                    if adding {
                        running.sync.push((own, Filter::of(&registration["registerOptions"]["documentSelector"])));
                        opens = true;
                    }
                }
                _ => {
                    running.registered.retain(|(id, _)| *id != own);
                    if adding { running.registered.push((own, method.to_owned())) }
                }
            }
        }
        if editor.is_empty() {
            self.send(server, json!({ "jsonrpc": "2.0", "id": id, "result": null }));
        } else {
            let (method, list) = if adding { ("client/registerCapability", "registrations") } else { ("client/unregisterCapability", "unregisterations") };
            self.out.send(json!({ "jsonrpc": "2.0", "id": wire::marked(server, &id), "method": method, "params": { list: editor } }));
        }
        if opens { self.open_served(server, docs) }
    }

    /// What a server said that the request loop owns ([`wire::SAID`]).
    pub fn said(&mut self, params: &Json, docs: &HashMap<PathBuf, Doc>, shared: &Shared) {
        let Some(server) = params["server"].as_u64().and_then(|n| u32::try_from(n).ok()) else { return };
        let message = &params["message"];
        let answer = || message.get("error").map_or_else(|| Ok(message.get("result").cloned().unwrap_or(Json::Null)), |error| Err(error.clone()));
        match message["method"].as_str() {
            None => {
                let Some(ask) = message["id"].as_str().and_then(|id| self.asks.remove(id)) else { return };
                match ask {
                    Ask::Initialize => self.started(server, answer(), docs),
                    Ask::Join(key) => {
                        let id = message["id"].as_str().unwrap_or_default().to_owned();
                        let Some(join) = self.joins.get_mut(&key) else { return };
                        let Some(asked) = join.asked.remove(&id) else { return };
                        let mut theirs = answer().unwrap_or(Json::Null);
                        if join.feature.tagged { merge::tag(asked, &mut theirs) }
                        join.theirs.push(theirs);
                        self.advance(&key);
                    }
                    Ask::Settings { .. } | Ask::Registered => {}
                }
            }
            Some("client/registerCapability") => self.register(server, message["id"].clone(), &message["params"], true, docs),
            Some("client/unregisterCapability") => self.register(server, message["id"].clone(), &message["params"], false, docs),
            Some("workspace/configuration") => {
                let items = message["params"]["items"].as_array().into_iter().flatten().map(|item| item["section"].as_str().map(str::to_owned)).collect();
                self.configuring.push(Configuring { server, id: message["id"].clone(), items, editor: None });
                self.out.send(json!({ "jsonrpc": "2.0", "id": wire::marked(server, &message["id"]), "method": "workspace/configuration", "params": message["params"] }));
            }
            Some("textDocument/publishDiagnostics") => {
                let Some(at) = message["params"]["uri"].as_str() else { return };
                let diagnostics = message["params"]["diagnostics"].as_array().cloned().unwrap_or_default();
                shared.publish_hosted(&self.out, server, at, diagnostics);
            }
            Some(_) => {}
        }
    }

    /// The editor answered a request of ours or of a server's. Whether it
    /// was one.
    pub fn answered(&mut self, message: &Json) -> bool {
        let answer = message.get("error").map_or_else(|| Ok(message.get("result").cloned().unwrap_or(Json::Null)), |error| Err(error.clone()));
        if let Some(id) = message["id"].as_str().filter(|id| id.starts_with(wire::ASK)) {
            match self.asks.remove(id) {
                Some(Ask::Settings { server, fallback }) => self.settings_read(server, fallback, answer),
                Some(_) | None => {}
            }
            return true;
        }
        let Some((server, own)) = wire::unmarked(&message["id"]) else { return false };
        if let Some(configuring) = self.configuring.iter_mut().find(|c| c.server == server && c.id == own) {
            configuring.editor = Some(answer.unwrap_or(Json::Null));
            self.configured(server);
            return true;
        }
        let mut reply = message.clone();
        reply["id"] = own;
        self.send(server, reply);
        true
    }

    /// The editor gave up on a request: on its joined halves, and on what
    /// passed to servers as it was.
    pub fn cancel(&mut self, params: &Json) {
        if let Some(join) = self.joins.get(&key(&params["id"])) {
            let asked: Vec<(String, u32)> = join.asked.iter().map(|(id, server)| (id.clone(), *server)).collect();
            for (id, server) in asked {
                self.send(server, json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": id } }));
            }
        }
        self.broadcast(&json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": params }));
    }

    /// The editor cancelled a server's progress.
    pub fn cancel_progress(&mut self, params: &Json) {
        let Some((server, token)) = wire::unmarked(&params["token"]) else { return };
        self.send(server, json!({ "jsonrpc": "2.0", "method": "window/workDoneProgress/cancel", "params": { "token": token } }));
    }

    /// Which running servers serve `path`.
    fn serving(&self, path: &Path, docs: &HashMap<PathBuf, Doc>) -> impl Iterator<Item = &Running> {
        let language = docs.get(path).map(|doc| doc.language.clone()).unwrap_or_default();
        let path = path.to_path_buf();
        self.servers.iter().filter(move |running| running.serves(&path, &language))
    }

    /// How a request is answered when it is a hosted feature's (none: the
    /// language server answers alone, as when nothing is hosted).
    /// `coloured`: whether dxlint colours a file itself.
    pub fn plan(&self, method: &str, params: &Json, docs: &HashMap<PathBuf, Doc>, coloured: impl Fn(&Path) -> bool) -> Option<Plan> {
        let feature = features::find(method)?;
        if feature.resolves {
            return match merge::untag(params) {
                Some((server, _)) if self.servers.iter().any(|running| running.id == server && running.capabilities.is_some()) => Some(Plan::Join { feature, servers: vec![server] }),
                Some(_) => Some(Plan::Empty(params.clone())),
                None if method == "codeAction/resolve" => None,
                None => Some(Plan::Empty(feature.empty.of(params))),
            };
        }
        let servers: Vec<u32> = if feature.workspace {
            self.servers.iter().filter(|running| running.accepts(feature, params)).map(|running| running.id).collect()
        } else {
            let Some(path) = document_of(params) else { return (feature.rule == Rule::Theirs).then(|| Plan::Empty(feature.empty.of(params))) };
            let path = crate::config::source::normalize_path(&path);
            if features::SEMANTIC_TOKENS.contains(&method) && coloured(&path) { return Some(Plan::Empty(Json::Null)) }
            // A server still starting answers only what is wholly its own:
            // the language server's half never waits for it.
            self.serving(&path, docs).filter(|running| match running.capabilities {
                None => feature.rule == Rule::Theirs,
                Some(_) => running.accepts(feature, params),
            }).map(|running| running.id).collect()
        };
        match (servers.is_empty(), feature.rule) {
            (true, Rule::Theirs) => Some(Plan::Empty(feature.empty.of(params))),
            (true, _) => None,
            (false, _) => Some(Plan::Join { feature, servers }),
        }
    }

    /// Opens a joined request. Whether the language server answers its half
    /// (through [`Hosted::own`]): not for what only servers answer.
    pub fn join(&mut self, id: Json, feature: &'static Feature, params: &Json, servers: Vec<u32>) -> bool {
        let key = key(&id);
        let mut join = merge::Join { editor_id: id.clone(), feature, params: params.clone(), own: None, servers, asked: HashMap::new(), theirs: Vec::new(), legend: None };
        if feature.resolves {
            if let Some((_, item)) = merge::untag(params) { join.params = item }
        }
        if feature.rule != Rule::First {
            let servers = std::mem::take(&mut join.servers);
            self.joins.insert(key.clone(), join);
            self.ask(&key, servers);
        } else {
            self.joins.insert(key.clone(), join);
        }
        if feature.rule == Rule::Theirs {
            self.own(&id, Ok(Json::Null));
            return false;
        }
        true
    }

    /// `dxlint/hostedTokens`: the semantic tokens of the started server that
    /// colours the file with a legend of its own, as `{ data, legend }`
    /// (null when none does). The editor lays them over dxlint's colours
    /// without waiting for them.
    pub fn tokens(&mut self, id: Json, params: &Json, docs: &HashMap<PathBuf, Doc>) {
        let found = document_of(params).and_then(|path| self.serving(&path, docs).find_map(|running| {
            let legend = running.capabilities.as_ref()?["semanticTokensProvider"].get("legend")?.clone();
            legend["tokenTypes"].as_array().is_some_and(|types| !types.is_empty()).then_some((running.id, legend))
        }));
        let Some((server, legend)) = found else {
            self.out.respond(id, Json::Null);
            return;
        };
        let feature = features::find(features::SEMANTIC_TOKENS[0]).expect("a feature");
        let key = key(&id);
        let params = json!({ "textDocument": params["textDocument"] });
        self.joins.insert(key.clone(), merge::Join { editor_id: id, feature, params, own: Some(Json::Null), servers: Vec::new(), asked: HashMap::new(), theirs: Vec::new(), legend: Some(legend) });
        self.ask(&key, vec![server]);
    }

    fn ask(&mut self, key: &str, servers: Vec<u32>) {
        let Some(join) = self.joins.get(key) else { return };
        let (method, params) = (join.feature.method, join.params.clone());
        for server in servers {
            let id = self.ask_id(Ask::Join(key.to_owned()));
            if let Some(join) = self.joins.get_mut(key) { join.asked.insert(id.clone(), server); }
            self.send(server, json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        }
    }

    /// The language server's own half of joined request `id`: its answer, or
    /// the error it answered with.
    pub fn own(&mut self, id: &Json, answer: Result<Json, (i64, String)>) {
        let key = key(id);
        let Some(join) = self.joins.get_mut(&key) else { return };
        match answer {
            Ok(own) => join.own = Some(own),
            Err((code, message)) if code == super::scan::REQUEST_CANCELLED => {
                let join = self.joins.remove(&key).expect("joined");
                for id in join.asked.keys() { self.asks.remove(id); }
                self.out.respond_error(join.editor_id, code, &message);
                return;
            }
            Err(_) => join.own = Some(Json::Null),
        }
        self.advance(&key);
    }

    fn advance(&mut self, key: &str) {
        let Some(join) = self.joins.get_mut(key) else { return };
        match join.step() {
            merge::Step::Wait => {}
            merge::Step::Ask(servers) => self.ask(key, servers),
            merge::Step::Done(answer) => {
                let join = self.joins.remove(key).expect("joined");
                self.out.respond(join.editor_id, answer);
            }
        }
    }

    /// A request dxlint doesn't know (a server's own, `custom/...`), on a
    /// file a running server serves: it passes as it is. Whether it did.
    pub fn pass(&mut self, message: &Json, docs: &HashMap<PathBuf, Doc>) -> bool {
        let Some(path) = document_of(&message["params"]) else { return false };
        let path = crate::config::source::normalize_path(&path);
        let Some(server) = self.serving(&path, docs).map(|running| running.id).next() else { return false };
        self.send(server, message.clone());
        true
    }

    /// `dxlint/commands`: the `.dx`-declared commands of servers serving the file.
    pub fn commands(&self, params: &Json, docs: &HashMap<PathBuf, Doc>) -> Json {
        let Some(path) = document_of(params) else { return json!([]) };
        let path = crate::config::source::normalize_path(&path);
        Json::Array(self.serving(&path, docs).flat_map(|running| running.def.commands.iter().map(|command| match &command.action {
            ServerAction::SourceAction(kind) => json!({ "title": command.title, "sourceAction": kind }),
            ServerAction::Locations(method) => json!({ "title": command.title, "locations": method }),
        })).collect())
    }

    /// `dxlint/autoInsertTriggers`: the characters Visual Studio's auto
    /// insert (closing tags) runs on, for the servers that declare it.
    pub fn auto_insert_triggers(&self) -> Json {
        let mut found: Vec<Json> = Vec::new();
        for running in &self.servers {
            let listed = running.capabilities.as_ref().and_then(|capabilities| capabilities["_vs_onAutoInsertProvider"]["_vs_triggerCharacters"].as_array().cloned());
            for character in listed.into_iter().flatten() {
                if !found.contains(&character) { found.push(character) }
            }
        }
        Json::Array(found)
    }
}

fn tokens_registration(server: u32) -> String {
    format!("dxlint-hosted-tokens-{server}")
}
