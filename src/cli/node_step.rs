//! Windows: TypeScript 7 starts a content mapper (dxlint's is `node bin/dxlint
//! map ...`) from inside its package folder, and a `node` that stays running
//! there, such as a version manager's shim waiting on the real node, keeps an
//! install from replacing the package. So servers dxlint hosts find a
//! `node.cmd` first on their PATH, which steps into the project and runs the
//! `node` PATH had.

use std::path::{Path, PathBuf};

/// `node.cmd`: its first argument as a full path when it names a file from
/// where it was started, then the rest, run from `DXLINT_NODE_CWD` with
/// `DXLINT_NODE`. Arguments holding `&` or `|` don't survive it.
const STEP: &str = "@echo off\r
rem Written by dxlint host: runs node from the project, so nothing node starts\r
rem stays in the folder it was started from.\r
setlocal\r
set DXLINT_NODE_ARGS=%1\r
if exist \"%~f1\" set \"DXLINT_NODE_ARGS=\"%~f1\"\"\r
:more\r
shift\r
if \"%~1\"==\"\" goto run\r
set DXLINT_NODE_ARGS=%DXLINT_NODE_ARGS% %1\r
goto more\r
:run\r
cd /d \"%DXLINT_NODE_CWD%\"\r
\"%DXLINT_NODE%\" %DXLINT_NODE_ARGS%\r
";

/// What a server started from `root` runs with so its `node` steps out:
/// nothing when PATH has no `node` or the step can't be written.
pub(super) fn env(root: &Path) -> Vec<(String, String)> {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else { return Vec::new() };
    env_in(PathBuf::from(local).join("dxlint").join("node"), root)
}

/// [`env`] with the step written into `dir`.
fn env_in(dir: PathBuf, root: &Path) -> Vec<(String, String)> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let others: Vec<PathBuf> = std::env::split_paths(&path).filter(|entry| *entry != dir).collect();
    let Some(node) = find_node(&others) else { return Vec::new() };
    if write_step(&dir).is_err() { return Vec::new() }
    let Ok(path) = std::env::join_paths(std::iter::once(dir).chain(others)) else { return Vec::new() };
    vec![
        ("PATH".to_owned(), path.to_string_lossy().into_owned()),
        ("DXLINT_NODE".to_owned(), node.to_string_lossy().into_owned()),
        ("DXLINT_NODE_CWD".to_owned(), root.to_string_lossy().into_owned()),
    ]
}

/// The `node` a program finds on `dirs`, extensions tried as Windows does.
fn find_node(dirs: &[PathBuf]) -> Option<PathBuf> {
    let extensions = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    dirs.iter().find_map(|dir| extensions.split(';').filter(|ext| !ext.is_empty()).map(|ext| dir.join(format!("node{ext}"))).find(|file| file.is_file()))
}

/// Writes `node.cmd` into `dir` unless it already holds this step.
fn write_step(dir: &Path) -> std::io::Result<()> {
    let file = dir.join("node.cmd");
    if std::fs::read_to_string(&file).is_ok_and(|text| text == STEP) { return Ok(()) }
    std::fs::create_dir_all(dir)?;
    let partial = dir.join(format!("node.cmd.{}.partial", std::process::id()));
    std::fs::write(&partial, STEP)?;
    std::fs::rename(&partial, &file).inspect_err(|_| { let _ = std::fs::remove_file(&partial); })
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    /// TypeScript starting `node bin\x.js` inside a package folder: the
    /// script still runs, from the project.
    #[test]
    fn node_a_hosted_server_starts_in_a_package_runs_from_the_project() {
        let root = std::env::temp_dir().join(format!("dxlint-node-step-{}", std::process::id()));
        let package = root.join("node_modules").join("p");
        std::fs::create_dir_all(package.join("bin")).expect("package");
        std::fs::write(package.join("bin").join("x.js"), "console.log(JSON.stringify({ cwd: process.cwd(), script: __filename }))").expect("script");
        let argv: Vec<String> = ["cmd", "/c", "cd", "/d", &package.to_string_lossy(), "&&", "node", "bin\\x.js"].map(str::to_owned).to_vec();
        let env = super::env_in(root.join("step"), &root);
        assert!(!env.is_empty(), "no node on PATH to step to");
        let mut child = super::super::helpers::spawn(&argv, &env, &root).expect("start");
        drop(child.stdin.take());
        let mut out = String::new();
        child.stdout.take().expect("stdout").read_to_string(&mut out).expect("output");
        child.wait().expect("exit");
        let _ = std::fs::remove_dir_all(&root);
        let ran: serde_json::Value = serde_json::from_str(out.trim()).unwrap_or_else(|_| panic!("script output: {out}"));
        let same = |a: &str, b: &std::path::Path| a.trim_end_matches('\\').eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches('\\'));
        assert!(same(ran["cwd"].as_str().unwrap_or_default(), &root), "ran from {}", ran["cwd"]);
        assert!(same(ran["script"].as_str().unwrap_or_default(), &package.join("bin").join("x.js")), "ran {}", ran["script"]);
    }
}
