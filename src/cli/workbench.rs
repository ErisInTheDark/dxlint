//! Agents in Workbench lint their arc view: files other live threads hold
//! read as the view has them, the rest from disk. `wb git arc held
//! --contents` gives each held file's checkout bytes in the view (or that it
//! is absent there). Nothing else in dxlint knows about Workbench: the view
//! becomes read overlays, and writes claim their paths first
//! ([`claim`], [`check`]).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{OnceLock, RwLock};

use crate::config::source::normalize_path;
use crate::engine::reads;

/// Whether this process runs in a Workbench agent's shell. Never in tests:
/// their results must not depend on the shell running them.
pub fn active() -> bool {
    !cfg!(test) && std::env::var_os("WORKBENCH_THREAD_ID").is_some_and(|id| !id.is_empty())
}

/// Held files as they read in the view: their text, or absent there. With
/// them, the daemon's write stamps: files it rewrites whenever it grants a
/// write lease, and a claim comes before the writes it allows, so while no
/// stamp moved no file can have joined the view.
#[derive(Debug, Default, PartialEq)]
pub struct View {
    pub texts: Vec<(PathBuf, String)>,
    pub absent: Vec<PathBuf>,
    pub stamps: Vec<PathBuf>,
}

/// Stamp tokens are 32 hex characters; reading more notices a longer write.
const TOKEN_BYTES: usize = 64;

/// Each stamp with its token now (`None`: unreadable).
type Tokens = Vec<(PathBuf, Option<Vec<u8>>)>;

fn tokens(stamps: &[PathBuf]) -> Tokens {
    stamps.iter().map(|path| (path.clone(), reads::peek_unrecorded(path, TOKEN_BYTES))).collect()
}

/// What this process reads as the view: the files it holds, and the stamps'
/// tokens as they were before it was read.
#[derive(Default)]
struct Applied {
    held: HashSet<PathBuf>,
    seen: Tokens,
}

impl Applied {
    /// Holds `view`'s files too.
    fn add(&mut self, view: &View, seen: Tokens) {
        for (path, text) in &view.texts {
            reads::set_buffer(path, text);
        }
        for path in &view.absent {
            // A buffer reads before a hidden file: it held text before.
            reads::drop_buffer(path);
            reads::hide_file(path);
        }
        self.held.extend(view.texts.iter().map(|(path, _)| path.clone()).chain(view.absent.iter().cloned()));
        self.seen = seen;
    }

    /// Reads as `view` alone: files it no longer holds read from disk again.
    fn replace(&mut self, view: &View, seen: Tokens) {
        let now: HashSet<&PathBuf> = view.texts.iter().map(|(path, _)| path).chain(&view.absent).collect();
        for path in self.held.iter().filter(|path| !now.contains(path)) {
            reads::drop_buffer(path);
        }
        self.held.clear();
        self.add(view, seen);
    }

    /// Reads the view again through `read` when a stamp moved since it was
    /// read; whether it did. Stamps are read before the view, so a lease
    /// granted while reading it moves them again; a failed read keeps the old
    /// tokens, so the next call retries.
    fn refresh(&mut self, read: impl FnOnce() -> Result<View, String>) -> Result<bool, String> {
        let stamps: Vec<PathBuf> = self.seen.iter().map(|(path, _)| path.clone()).collect();
        let before = tokens(&stamps);
        if before == self.seen { return Ok(false) }
        let view = read()?;
        let fresh: Vec<PathBuf> = view.stamps.iter().filter(|path| !stamps.contains(path)).cloned().collect();
        let seen = view.stamps.iter().filter_map(|path| before.iter().find(|(seen, _)| seen == path).cloned())
            .chain(tokens(&fresh)).collect();
        self.replace(&view, seen);
        Ok(true)
    }
}

fn applied() -> &'static RwLock<Applied> {
    static APPLIED: OnceLock<RwLock<Applied>> = OnceLock::new();
    APPLIED.get_or_init(Default::default)
}

/// Whether `path` is a file another thread holds: `--fix` leaves it alone.
pub fn holds(path: &Path) -> bool {
    let applied = applied().read().expect("held files");
    !applied.held.is_empty() && applied.held.contains(&normalize_path(path))
}

/// Reads the view for the repository holding `dir` on another thread.
pub fn start(dir: PathBuf) -> std::thread::JoinHandle<Result<View, String>> {
    std::thread::spawn(move || read(&dir))
}

/// Reads the view for the repository holding `dir` and applies it: tools
/// (`map`, `check`, ...) read configs and files as lint does.
pub fn apply_now(dir: &Path) -> Result<(), String> {
    read(dir).map(|view| apply(&view))
}

/// From now on, held files read as the view has them. Its stamps are read
/// just after `wb` listed it, so a lease granted in between goes unnoticed
/// until the next one.
pub fn apply(view: &View) {
    applied().write().expect("held files").add(view, tokens(&view.stamps));
}

/// For a long-lived process: when another thread may have claimed or
/// released files since the view was read, reads it again; whether it did.
pub fn refresh(dir: &Path) -> Result<bool, String> {
    applied().write().expect("held files").refresh(|| read(dir))
}

fn read(dir: &Path) -> Result<View, String> {
    let held = run(wb(dir).args(["git", "arc", "held", "--contents"]));
    match held {
        Ok(json) => view(&json, dir),
        Err(error) if no_view(&error) => Ok(View::default()),
        Err(error) => Err(error),
    }
}

/// The view of the innermost repository holding `dir`, from `wb git arc
/// held --contents` output: each held file's base64 bytes, or null when the
/// view has no such file.
fn view(json: &str, dir: &Path) -> Result<View, String> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("unexpected `wb git arc held` output: {e}"))?;
    let dir = normalize_path(dir);
    let repos = value["repositories"].as_array().into_iter().flatten();
    let Some((root, repo)) = repos.filter_map(|repo| Some((normalize_path(Path::new(repo["repoRoot"].as_str()?)), repo)))
        .filter(|(root, _)| dir.starts_with(root)).max_by_key(|(root, _)| root.components().count()) else { return Ok(View::default()) };
    let mut view = View {
        stamps: value["writeStamps"].as_array().into_iter().flatten().filter_map(|stamp| stamp.as_str()).map(|stamp| normalize_path(Path::new(stamp))).collect(),
        ..View::default()
    };
    for (path, bytes) in repo["contents"].as_object().into_iter().flatten() {
        let path = normalize_path(&root.join(path));
        match bytes.as_str() {
            Some(encoded) => {
                let bytes = base64(encoded).ok_or_else(|| format!("`wb git arc held` gave {} undecodable contents", path.display()))?;
                view.texts.push((path, String::from_utf8_lossy(&bytes).into_owned()));
            }
            None => view.absent.push(path),
        }
    }
    Ok(view)
}

/// Standard base64 (padding optional); `None` on any other character.
fn base64(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len() / 4 * 3);
    let (mut buffer, mut bits) = (0u32, 0);
    for c in text.bytes().filter(|&c| c != b'=') {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = buffer << 6 | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
        }
    }
    Some(bytes)
}

/// Where a path stands for the agent's arc (`wb git arc check`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// The agent claims it: writable now.
    Claimed,
    /// Git ignores it: writable without a claim.
    Ignored,
    /// Nobody claims it (or it does not exist yet): writable once claimed.
    Unclaimed,
    /// Uncommitted changes nobody owns.
    Dirty,
    /// Another thread claims it.
    Held,
    /// In one of the agent's own pending proposals.
    Frozen,
    /// Handed to the user as a task.
    Sliced,
}

impl State {
    fn parse(name: &str) -> Option<State> {
        Some(match name {
            "claimed" => State::Claimed,
            "ignored" => State::Ignored,
            "unclaimed" => State::Unclaimed,
            "dirty" => State::Dirty,
            "held" => State::Held,
            "frozen" => State::Frozen,
            "sliced" => State::Sliced,
            _ => return None,
        })
    }

    /// Whether a claim can make it writable.
    pub fn writable(self) -> bool {
        matches!(self, State::Claimed | State::Ignored | State::Unclaimed)
    }

    pub fn name(self) -> &'static str {
        match self {
            State::Claimed => "claimed",
            State::Ignored => "ignored",
            State::Unclaimed => "unclaimed",
            State::Dirty => "changed without an owner",
            State::Held => "held by another thread",
            State::Frozen => "in a pending proposal",
            State::Sliced => "handed to the user",
        }
    }
}

/// wb's rejection reason for a repository it does not manage for the agent.
const UNMANAGED: &str = "unmanagedRepository";

/// wb's answer in a project the agent's thread does not belong to. It comes
/// with no rejection reason, so its text is all there is to match.
const FOREIGN_PROJECT: &str = "does not belong to the requested project";

/// Whether wb's failure means it keeps no view there (a repository it does
/// not manage, another project): the disk is the view. Writes there still
/// refuse ([`claim`], [`check`]): no arc guards them.
fn no_view(error: &str) -> bool {
    rejection(error).as_deref() == Some(UNMANAGED) || error.contains(FOREIGN_PROJECT)
}

/// The claims file [`claim`] hands wb, at the project root beside the cache.
pub const CLAIMS_FILE: &str = ".dxcache-claims.json";

/// Paths per `wb git arc check` call: its paths are arguments.
const CHECK_BATCH: usize = 200;

/// Claims every path for the agent's arc in one atomic `wb git arc claims`
/// call (none on refusal, with wb's reason). Paths are relative to `root`,
/// which wb runs in.
pub fn claim(root: &Path, paths: &[PathBuf]) -> Result<(), String> {
    let file = root.join(CLAIMS_FILE);
    std::fs::write(&file, claims_json(root, paths)).map_err(|e| format!("cannot write {}: {e}", file.display()))?;
    let claimed = run(wb(root).args(["git", "arc", "claims", "--inherit", "--paths-file", CLAIMS_FILE]));
    let _ = std::fs::remove_file(&file);
    match claimed {
        // A repository Workbench does not manage has no claims to take.
        Err(error) if rejection(&error).as_deref() == Some(UNMANAGED) => Ok(()),
        other => other.map(|_| ()),
    }
}

fn claims_json(root: &Path, paths: &[PathBuf]) -> String {
    serde_json::json!({ "addPaths": paths.iter().map(|path| relative(root, path)).collect::<Vec<_>>() }).to_string()
}

/// Each path's state, in order (`None`: a state this dxlint does not know,
/// never writable). `Err` when the agent may not write at all (wb's denial).
pub fn check(root: &Path, paths: &[PathBuf]) -> Result<Vec<Option<State>>, String> {
    let mut states = Vec::with_capacity(paths.len());
    for batch in paths.chunks(CHECK_BATCH) {
        let json = run(wb(root).args(["git", "arc", "check", "--"]).args(batch.iter().map(|path| relative(root, path))))?;
        states.extend(parse_states(&json, batch.len())?);
    }
    Ok(states)
}

/// `wb git arc check` output: `{ denial, paths: [{ path, state }] }`, one
/// entry per asked path in order.
fn parse_states(json: &str, count: usize) -> Result<Vec<Option<State>>, String> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("unexpected `wb git arc check` output: {e}"))?;
    if let Some(denial) = value["denial"].as_str() {
        return Err(format!("Workbench denies writes: {denial}"));
    }
    let states: Vec<Option<State>> = value["paths"].as_array().into_iter().flatten().map(|entry| entry["state"].as_str().and_then(State::parse)).collect();
    if states.len() != count {
        return Err(format!("`wb git arc check` answered {} of {count} paths", states.len()));
    }
    Ok(states)
}

/// `path` as wb reads it from `root`: relative, with `/`.
fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

fn wb(dir: &Path) -> Command {
    let mut command = Command::new("wb");
    // A tool calling wb, as Workbench asks scripts to say.
    command.current_dir(dir).env("THIS_IS_A_MANAGED_SCRIPT", "1");
    command
}

/// The reason of a wb rejection (`rejection {"reason": ...}` in its output).
fn rejection(output: &str) -> Option<String> {
    let line = output.lines().find_map(|line| line.trim().strip_prefix("rejection "))?;
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    value["reason"].as_str().map(String::from)
}

fn run(command: &mut Command) -> Result<String, String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let out = command.stdin(Stdio::null()).output().map_err(|e| format!("cannot run `{name}`: {e}"))?;
    if !out.status.success() {
        // wb says why on either stream.
        let said = [&out.stderr, &out.stdout].map(|bytes| String::from_utf8_lossy(bytes).trim().to_owned());
        return Err(format!("`{name}` failed: {}", said.into_iter().filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_innermost_repository_holding_the_directory_gives_its_held_contents() {
        let json = r#"{"repositories":[
            {"repoRoot":"/w","contents":{"outer.ts":"eA=="}},
            {"repoRoot":"/w/inner","contents":{"src/a.ts":"Y29uc3QgYSA9IDE7Cg==","gone.ts":null}}
        ],"writeStamps":["/stamps/w.stamp"]}"#;
        let inner = |path: &str| normalize_path(&Path::new("/w/inner").join(path));
        let view = view(json, Path::new("/w/inner/src")).unwrap();
        assert_eq!(view, View {
            texts: vec![(inner("src/a.ts"), "const a = 1;\n".into())],
            absent: vec![inner("gone.ts")],
            stamps: vec![normalize_path(Path::new("/stamps/w.stamp"))],
        });
        assert_eq!(super::view(json, Path::new("/elsewhere")).unwrap(), View::default());
        assert!(super::view("not json", Path::new("/w")).is_err());
        assert!(super::view(r#"{"repositories":[{"repoRoot":"/w","contents":{"a":"not base64!"}}]}"#, Path::new("/w")).is_err());
    }

    /// A long-lived reader asks `wb` again only once a stamp moved, and then
    /// reads as the new view alone.
    #[test]
    fn a_moved_stamp_reads_the_view_again_and_released_files_read_from_disk() {
        let dir = std::env::temp_dir().join(format!("dxlint-view-refresh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| normalize_path(&dir.join(name));
        let (stamp, released, absent, held) = (file("w.stamp"), file("released.t"), file("absent.t"), file("held.t"));
        for (path, text) in [(&stamp, "a"), (&released, "disk"), (&absent, "disk")] {
            std::fs::write(path, text).unwrap();
        }
        let text = |path: &Path| reads::read_unrecorded(path).0.as_deref().map(str::to_owned);

        let mut applied = Applied::default();
        let first = View { texts: vec![(released.clone(), "view".into())], absent: Vec::new(), stamps: vec![stamp.clone()] };
        applied.add(&first, tokens(&first.stamps));
        assert_eq!(text(&released).as_deref(), Some("view"));
        assert_eq!(applied.refresh(|| panic!("no stamp moved: wb must not run")), Ok(false));

        std::fs::write(&stamp, "b").unwrap();
        let second = View { texts: vec![(held.clone(), "new".into())], absent: vec![absent.clone()], stamps: vec![stamp.clone()] };
        assert_eq!(applied.refresh(|| Ok(second)), Ok(true));
        assert_eq!(text(&released).as_deref(), Some("disk"), "a released file reads from disk again");
        assert_eq!(text(&absent), None, "a file the view lacks reads as absent");
        assert_eq!(text(&held).as_deref(), Some("new"));
        assert_eq!(applied.refresh(|| panic!("seen after reading")), Ok(false));

        std::fs::write(&stamp, "c").unwrap();
        assert!(applied.refresh(|| Err("wb is down".into())).is_err());
        let third = View { texts: Vec::new(), absent: Vec::new(), stamps: vec![stamp.clone()] };
        assert_eq!(applied.refresh(|| Ok(third)), Ok(true), "a failed read retries");
        assert_eq!(text(&absent).as_deref(), Some("disk"), "released while absent: shown again");
        for path in [&released, &absent, &held] { reads::drop_buffer(path) }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_answers_each_path_in_order_and_a_denial_refuses_them_all() {
        let json = r#"{"denial":null,"paths":[{"path":"a.ts","state":"claimed"},{"path":"b.ts","state":"held","owner":"x"},{"path":"c.ts","state":"brand-new"}]}"#;
        assert_eq!(parse_states(json, 3).unwrap(), [Some(State::Claimed), Some(State::Held), None]);
        assert!(parse_states(json, 2).is_err(), "an answer for other paths is no answer");
        assert!(parse_states(r#"{"denial":"Inspect mode denies edits","paths":[]}"#, 0).unwrap_err().contains("Inspect mode"));
        assert!(Some(State::Unclaimed).is_some_and(State::writable) && !State::Dirty.writable());
    }

    #[test]
    fn claims_name_paths_from_the_root_wb_runs_in() {
        let root = Path::new("/w/project");
        let json: serde_json::Value = serde_json::from_str(&claims_json(root, &[root.join("src").join("a.ts"), root.join("b.wts")])).unwrap();
        assert_eq!(json, serde_json::json!({ "addPaths": ["src/a.ts", "b.wts"] }));
    }

    #[test]
    fn rejections_give_their_reason() {
        let failure = "`wb` failed: arc failure arcHeld rejection\nrejection {\"reason\":\"unmanagedRepository\"}\ndiagnostic The managed thread has no Git arc identity";
        assert_eq!(rejection(failure).as_deref(), Some("unmanagedRepository"));
        assert_eq!(rejection("`wb` failed: cannot connect"), None);
        assert!(no_view(failure), "an unmanaged repository has no view");
        assert!(no_view("`wb` failed: Workbench thread does not belong to the requested project."), "nor has another project");
        assert!(!no_view("`wb` failed: cannot connect"), "a broken wb is no answer");
    }
}
