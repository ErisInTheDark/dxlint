//! The config's `server`s without `files`: no editor attaches to them, `.dx`
//! asks them (`ask_server`) from a hosted server's relay. Each starts the first time
//! it is asked and stops with the process that asked; requests are JSON-RPC
//! with LSP's framing, one at a time, or with `framing lines` one JSON value
//! per line (`{ "Method": params }` out, the answer's line back). A `run as
//! <expr>` helper starts as the expression says (`{ program, args, env }`),
//! worked out before documents are ([`Helpers::launch`]).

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

/// `argv` started from `root` with `env` added, its stdio piped (stderr
/// passed on): a program written as a path runs from there too. On Windows
/// the `node` it starts runs from `root` too (`node_step`).
pub(super) fn spawn(argv: &[String], env: &[(String, String)], root: &Path) -> std::io::Result<Child> {
    let program = if argv[0].contains(['/', '\\']) { normalize_path(&root.join(&argv[0])).to_string_lossy().into_owned() } else { argv[0].clone() };
    let mut command = Command::new(program);
    #[cfg(windows)]
    command.envs(super::node_step::env(root));
    command.args(&argv[1..]).envs(env.iter().map(|(k, v)| (k, v))).current_dir(root).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    // An editor runs dxlint without a console: a console program it starts
    // would open a window of its own.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    command.spawn()
}

pub struct Helpers {
    root: PathBuf,
    declared: HashMap<String, Declared>,
    running: HashMap<String, Running>,
}

struct Declared {
    /// What it runs (empty until a `run as` expression is worked out).
    argv: Vec<String>,
    env: Vec<(String, String)>,
    /// The `fn` of its `run as` expression.
    computed: Option<String>,
    lines: bool,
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
        let declared = servers.iter().filter(|server| server.files.is_empty()).map(|server| (server.name.text.clone(), Declared {
            argv: server.argv.clone(), env: Vec::new(), computed: server.run_computed.as_ref().map(|(function, _)| function.clone()), lines: server.lines,
        })).collect();
        Helpers { root, declared, running: HashMap::new() }
    }

    /// The `fn`s of the `run as` helpers' expressions.
    pub fn runs(&self) -> Vec<String> {
        self.declared.values().filter_map(|declared| declared.computed.clone()).collect()
    }

    /// Takes what each `run as` helper runs from `evaluate` (its `fn` to
    /// `{ program, args, env }`); one whose launch changed restarts on its
    /// next ask. Says on stderr why one can't start.
    pub fn launch(&mut self, evaluate: impl Fn(&str) -> Result<Json, String>) {
        for (name, declared) in &mut self.declared {
            let Some(function) = &declared.computed else { continue };
            let launch = evaluate(function).and_then(|value| {
                let program = value["program"].as_str().ok_or("no `program`")?.to_owned();
                let args = value["args"].as_array().map_or(Vec::new(), |args| args.iter().map(|a| a.as_str().map_or_else(|| a.to_string(), str::to_owned)).collect());
                let env = value["env"].as_object().map_or(Vec::new(), |env| env.iter().map(|(k, v)| (k.clone(), v.as_str().map_or_else(|| v.to_string(), str::to_owned))).collect());
                Ok((std::iter::once(program).chain(args).collect::<Vec<_>>(), env))
            });
            match launch {
                Ok((argv, env)) => if argv != declared.argv || env != declared.env {
                    (declared.argv, declared.env) = (argv, env);
                    self.running.remove(name);
                },
                Err(why) => eprintln!("dxlint: server `{name}`: `run as` gave no program: {why}"),
            }
        }
    }

    /// Asks helper `name` `method` with `params`: its result, or why not.
    /// A helper that stopped is started again by the next ask.
    pub fn ask(&mut self, name: &str, method: &str, params: Json) -> Result<Json, String> {
        let Some(declared) = self.declared.get(name) else {
            return Err(format!("no server `{name}` without `files` to ask"));
        };
        if declared.argv.is_empty() { return Err(format!("server `{name}`: its `run as` expression gave nothing to run")) }
        let lines = declared.lines;
        if !self.running.contains_key(name) {
            let mut child = spawn(&declared.argv, &declared.env, &self.root).map_err(|error| format!("cannot run server `{name}`: {error}"))?;
            let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else { return Err(format!("server `{name}` has no stdio")) };
            self.running.insert(name.to_owned(), Running { child, stdin, stdout: BufReader::new(stdout), next: 0 });
        }
        let running = self.running.get_mut(name).expect("started above");
        let answer = if lines { ask_line(running, method, params) } else { ask_rpc(running, method, params) };
        match answer {
            Ok(Some(Ok(result))) => Ok(result),
            Ok(Some(Err(error))) => Err(format!("server `{name}`: {error}")),
            Ok(None) | Err(_) => {
                self.running.remove(name);
                Err(format!("server `{name}` stopped"))
            }
        }
    }
}

/// JSON-RPC with LSP's framing: the result or error message, or nothing
/// when the helper stopped.
fn ask_rpc(running: &mut Running, method: &str, params: Json) -> std::io::Result<Option<Result<Json, String>>> {
    running.next += 1;
    let id = running.next;
    transport::write(&mut running.stdin, &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
    loop {
        match transport::read(&mut running.stdout)? {
            Some(message) if message["id"] == id => break Ok(Some(match message.get("error") {
                Some(error) => Err(error["message"].as_str().unwrap_or("failed").to_owned()),
                None => Ok(message.get("result").cloned().unwrap_or(Json::Null)),
            })),
            Some(_) => {}
            None => break Ok(None),
        }
    }
}

/// One JSON value per line: `{ "Method": params }` out, the next line back.
fn ask_line(running: &mut Running, method: &str, params: Json) -> std::io::Result<Option<Result<Json, String>>> {
    use std::io::{BufRead, Write};
    let mut request = serde_json::to_vec(&Json::Object([(method.to_owned(), params)].into_iter().collect()))?;
    request.push(b'\n');
    running.stdin.write_all(&request)?;
    running.stdin.flush()?;
    let mut line = String::new();
    if running.stdout.read_line(&mut line)? == 0 { return Ok(None) }
    Ok(Some(serde_json::from_str(&line).map_err(|error| format!("answered a line that is not JSON: {error}"))))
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

    /// A helper speaking one JSON value per line, echoing the request and
    /// its env's `MARK`.
    const LINES: &str = r#"let rest = '';
process.stdin.on('data', chunk => {
  const lines = (rest + chunk).split('\n');
  rest = lines.pop();
  for (const line of lines) process.stdout.write(JSON.stringify({ got: JSON.parse(line), mark: process.env.MARK ?? null }) + '\n');
});"#;

    #[test]
    fn a_run_as_helper_starts_as_worked_out_and_speaks_lines() {
        let config = crate::config::load_text("test.dx", "server lines {\n  run as { program: \"node\" }\n  framing lines\n}", &crate::config::source::Disk);
        assert!(config.errors.is_empty(), "{:?}", config.errors.iter().map(|e| e.message.clone()).collect::<Vec<_>>());
        let mut helpers = Helpers::new(std::env::temp_dir(), &config.config.servers);
        assert!(helpers.ask("lines", "Count", json!(1)).is_err(), "nothing to run before the launch is worked out");
        assert_eq!(helpers.runs().len(), 1);
        helpers.launch(|_| Ok(json!({ "program": "node", "args": ["-e", LINES], "env": { "MARK": "set" } })));
        assert_eq!(helpers.ask("lines", "ListMacros", json!({ "a": 1 })), Ok(json!({ "got": { "ListMacros": { "a": 1 } }, "mark": "set" })));
        assert_eq!(helpers.ask("lines", "Other", json!(2)), Ok(json!({ "got": { "Other": 2 }, "mark": "set" })), "the same process answers the next line");
    }

    #[test]
    fn a_helper_that_stopped_starts_again_on_the_next_ask() {
        let mut helpers = helpers(vec!["node".to_owned(), "-e".to_owned(), "process.exit(0)".to_owned()]);
        assert_eq!(helpers.ask("count", "count", json!(null)), Err("server `count` stopped".to_owned()));
        assert_eq!(helpers.ask("count", "count", json!(null)), Err("server `count` stopped".to_owned()), "each ask starts it again");
    }
}
