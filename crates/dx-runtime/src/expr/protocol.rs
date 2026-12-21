//! What `protocol` methods ask the process serving them: a file's mapping
//! and its config's identity (`dxlint map --protocol`), or the server a
//! `server` block runs and its `hover`s (the language server's relay). The serving process
//! installs a [`Host`] for its lifetime; elsewhere these functions fail.

use std::cell::{Cell, RefCell};

use super::Value;

pub trait Host {
    /// `text` of `path` as its config's transforms map it: `{ text, pieces,
    /// problems }` (the engine's `Mapped`).
    fn map_file(&mut self, path: &str, text: &str) -> Result<Value<'static>, String>;
    /// What a mapping depends on besides file text, for the config `path`
    /// (a file or directory) falls under.
    fn config_identity(&mut self, path: &str) -> Result<Value<'static>, String>;
    /// The config files a change to which changes mappings under `path`.
    fn config_files(&mut self, path: &str) -> Result<Value<'static>, String>;
    /// The request the method answers, with `params`, answered by the server
    /// it fronts.
    fn forward(&mut self, _params: Value<'static>) -> Result<Value<'static>, String> {
        Err(HOSTED.to_owned())
    }
    /// Another request to the server it fronts.
    fn ask(&mut self, _method: &str, _params: Value<'static>) -> Result<Value<'static>, String> {
        Err(HOSTED.to_owned())
    }
    /// What the config's `hover`s show for the file `uri` at `position`
    /// (`{ line, character }`), or null.
    fn hover_at(&mut self, _uri: &str, _position: Value<'static>) -> Result<Value<'static>, String> {
        Err(HOSTED.to_owned())
    }
    /// What the root config's command `name` prints for `args`, run to the
    /// end.
    fn command_text(&mut self, _name: &str, _args: Vec<String>, _reads: Vec<String>) -> Result<Value<'static>, String> {
        Err(COMPUTING.to_owned())
    }
    /// Every file under `dir` whose name ends with `.extension`, sorted.
    fn list_files(&mut self, _dir: &str, _extension: &str) -> Result<Value<'static>, String> {
        Err(COMPUTING.to_owned())
    }
    /// The text of the file `path` (a protocol method may name it by uri; an
    /// editor's, unsaved, when it has the file open), or null when there is
    /// none.
    fn read_text(&mut self, _path: &str) -> Result<Value<'static>, String> {
        Err(COMPUTING.to_owned())
    }
    /// `method` with `params` asked of the config's server `name` (one
    /// without `files`): its result.
    fn ask_server(&mut self, _name: &str, _method: &str, _params: Value<'static>) -> Result<Value<'static>, String> {
        Err(HOSTED.to_owned())
    }
    /// Where a position in a document a hosted server was given came from:
    /// `{ uri, position }` in the source file, or null.
    fn document_source(&mut self, _uri: &str, _position: Value<'static>) -> Result<Value<'static>, String> {
        Err(HOSTED.to_owned())
    }
    /// What the config's `index` rule `name` filed under `key` in every
    /// project file: `[{ file, offset, end, label }]`.
    fn indexed(&mut self, _name: &str, _key: &str) -> Result<Value<'static>, String> {
        Err(ASKED.to_owned())
    }
}

const ASKED: &str = "answers in rules once the project is indexed, never in `index` rules themselves";

const COMPUTING: &str = "answers in a `server`'s `document(s) ... as` expression";

const HOSTED: &str = "only a `server`'s protocol, which the language server runs, fronts a server";

thread_local! {
    static HOST: RefCell<Option<Box<dyn Host>>> = const { RefCell::new(None) };
    static TAKEN_IN: Cell<u64> = const { Cell::new(0) };
}

/// Bytes the host's answers have brought into this thread so far: what a
/// whole computation's step budget grows with.
pub(super) fn taken_in() -> u64 {
    TAKEN_IN.get()
}

fn size(value: &Value<'_>) -> u64 {
    match value {
        Value::Str(_) | Value::Node(..) => value.text().len() as u64,
        Value::List(items) => items.iter().map(size).sum::<u64>() + 1,
        Value::Record(entries) => entries.iter().map(|(_, value)| size(value) + 1).sum::<u64>() + 1,
        Value::Null | Value::Bool(_) | Value::Num(_) => 1,
    }
}

/// Serves protocol requests on this thread with `host` until dropped.
pub fn install(host: Box<dyn Host>) -> Installed {
    HOST.with(|slot| *slot.borrow_mut() = Some(host));
    Installed
}

/// Whether a host serves this thread.
pub fn installed() -> bool {
    HOST.with(|slot| slot.borrow().is_some())
}

pub struct Installed;

impl Drop for Installed {
    fn drop(&mut self) {
        HOST.with(|slot| *slot.borrow_mut() = None);
    }
}

pub(super) fn with<'s>(name: &str, ask: impl FnOnce(&mut dyn Host) -> Result<Value<'static>, String>) -> Result<Value<'s>, String> {
    HOST.with(|slot| match slot.borrow_mut().as_deref_mut() {
        Some(host) => ask(host).inspect(|answer| TAKEN_IN.set(TAKEN_IN.get() + size(answer))),
        None if name == "indexed" => Err(format!("`{name}` {ASKED}")),
        None => Err(format!("`{name}` answers only inside a `protocol` method (`dxlint map --protocol`, or a `server`'s)")),
    })
}
