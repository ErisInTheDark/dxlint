//! The config's `server`s without `files`: no editor attaches to them, `.dx`
//! asks them (`ask_server`) from `dxlint host`. Each starts the first time
//! it is asked and stops with the process that asked; requests are JSON-RPC
//! with LSP's framing, one at a time.

use std::collections::HashMap;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value as Json};

use crate::config::ast::ServerDef;
use crate::config::source::normalize_path;
use crate::lsp::transport;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `argv` started from `root`, its stdio piped (stderr passed on): a
/// program written as a path runs from there too.
pub(super) fn spawn(argv: &[String], root: &Path) -> std::io::Result<Child> {
    let program = if argv[0].contains(['/', '\\']) { normalize_path(&root.join(&argv[0])).to_string_lossy().into_owned() } else { argv[0].clone() };
    let mut command = Command::new(program);
    command.args(&argv[1..]).current_dir(root).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    // An editor runs dxlint without a console: a console program it starts
    // would open a window of its own.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    command.spawn()
}

pub struct Helpers {
    root: PathBuf,
    declared: HashMap<String, Vec<String>>,
    running: HashMap<String, Running>,
}

struct Running {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

impl Helpers {
    pub fn new(root: PathBuf, servers: &[ServerDef]) -> Helpers {
        let declared = servers.iter().filter(|server| server.files.is_empty()).map(|server| (server.name.text.clone(), server.argv.clone())).collect();
        Helpers { root, declared, running: HashMap::new() }
    }

    /// Asks helper `name` `method` with `params`: its result, or why not.
    /// A helper that stopped is started again by the next ask.
    pub fn ask(&mut self, name: &str, method: &str, params: Json) -> Result<Json, String> {
        let Some(argv) = self.declared.get(name) else {
            return Err(format!("no server `{name}` without `files` to ask"));
        };
        if !self.running.contains_key(name) {
            let mut child = spawn(argv, &self.root).map_err(|error| format!("cannot run server `{name}`: {error}"))?;
            let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else { return Err(format!("server `{name}` has no stdio")) };
            self.running.insert(name.to_owned(), Running { child, stdin, stdout: BufReader::new(stdout), next: 0 });
        }
        let running = self.running.get_mut(name).expect("started above");
        running.next += 1;
        let id = running.next;
        let answer = transport::write(&mut running.stdin, &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .and_then(|()| loop {
                match transport::read(&mut running.stdout)? {
                    Some(message) if message["id"] == id => break Ok(Some(message)),
                    Some(_) => {}
                    None => break Ok(None),
                }
            });
        match answer {
            Ok(Some(message)) => match message.get("error") {
                Some(error) => Err(format!("server `{name}`: {}", error["message"].as_str().unwrap_or("failed"))),
                None => Ok(message.get("result").cloned().unwrap_or(Json::Null)),
            },
            Ok(None) | Err(_) => {
                self.running.remove(name);
                Err(format!("server `{name}` stopped"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A helper counting the requests it answered: one process serves every ask.
    const COUNTER: &str = r#"let n = 0, buffer = Buffer.alloc(0);
process.stdin.on('data', chunk => {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const head = buffer.indexOf('\r\n\r\n');
    if (head < 0) return;
    const length = Number(/Content-Length: (\d+)/i.exec(buffer.toString('latin1', 0, head))[1]);
    if (buffer.length < head + 4 + length) return;
    const m = JSON.parse(buffer.toString('utf8', head + 4, head + 4 + length));
    buffer = buffer.subarray(head + 4 + length);
    n += 1;
    const reply = m.method === 'count' ? { result: { n, echo: m.params } } : { error: { code: -1, message: 'no ' + m.method } };
    const body = Buffer.from(JSON.stringify({ jsonrpc: '2.0', id: m.id, ...reply }));
    process.stdout.write('Content-Length: ' + body.length + '\r\n\r\n');
    process.stdout.write(body);
  }
});"#;

    fn helpers(argv: Vec<String>) -> Helpers {
        let config = crate::config::load_text("test.dx", "server count { run \"node\" }", &crate::config::source::Disk);
        let mut servers = config.config.servers.clone();
        servers[0].argv = argv;
        Helpers::new(std::env::temp_dir(), &servers)
    }

    #[test]
    fn a_helper_answers_each_ask_from_one_process_and_says_why_it_fails() {
        let mut helpers = helpers(vec!["node".to_owned(), "-e".to_owned(), COUNTER.to_owned()]);
        assert_eq!(helpers.ask("count", "count", json!({ "a": 1 })), Ok(json!({ "n": 1, "echo": { "a": 1 } })));
        assert_eq!(helpers.ask("count", "count", json!(2)), Ok(json!({ "n": 2, "echo": 2 })), "the second ask reaches the same process");
        assert_eq!(helpers.ask("count", "other", json!(null)), Err("server `count`: no other".to_owned()));
        assert!(helpers.ask("missing", "count", json!(null)).is_err());
    }

    #[test]
    fn a_helper_that_stopped_starts_again_on_the_next_ask() {
        let mut helpers = helpers(vec!["node".to_owned(), "-e".to_owned(), "process.exit(0)".to_owned()]);
        assert_eq!(helpers.ask("count", "count", json!(null)), Err("server `count` stopped".to_owned()));
        assert_eq!(helpers.ask("count", "count", json!(null)), Err("server `count` stopped".to_owned()), "each ask starts it again");
    }
}
