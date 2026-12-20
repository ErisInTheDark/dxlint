//! The CLI entry end to end: config discovery, imports, exit codes,
//! output formats and fixing files in place.

use std::path::{Path, PathBuf};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

/// Not a test: runs the command line in `DXLINT_CLI_ARGS` (split on spaces)
/// from the test build, so checking a change compiles the crate once
/// (`npm run check`).
#[test]
#[ignore = "tool: npm run check sets DXLINT_CLI_ARGS"]
fn cli_from_env() {
    let Ok(args) = std::env::var("DXLINT_CLI_ARGS") else { return };
    let args = std::iter::once("dxlint").chain(args.split_whitespace()).map(std::ffi::OsString::from).collect();
    std::process::exit(i32::from(super::run_process(args, anstream::ColorChoice::Never)));
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("output capture").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Output {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn project(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join("dxlint-cli-tests").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    for (path, text) in files {
        let full = dir.join(path);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("mkdir");
        std::fs::write(full, text).expect("write");
    }
    dir
}

fn dxlint(dir: &Path, args: &[&str]) -> Output {
    dx_input(dir, args, "")
}

fn dx_input(dir: &Path, args: &[&str], input: &str) -> Output {
    let stdout = Capture::default();
    let stderr = Capture::default();
    let code = super::run(
        std::iter::once("dxlint").chain(args.iter().copied()),
        dir,
        io::Cursor::new(input.as_bytes().to_vec()),
        anstream::StripStream::new(Box::new(stdout.clone()) as Box<dyn Write + Send>),
        anstream::StripStream::new(Box::new(stderr.clone()) as Box<dyn Write + Send>),
    );
    let stdout = stdout.0.lock().expect("stdout capture").clone();
    let stderr = stderr.0.lock().expect("stderr capture").clone();
    Output { code: i32::from(code), stdout, stderr }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

const RULES: &str = r#"
lang t "*.t"
in .t match shout /\b[A-Z]{3,}\b/ {
  rule no-shout warn "`{text}` is shouting" fix as lower(text)
}
"#;

fn conformance_matches_standalone(dir: &Path, cases: &[(&str, Vec<(&Path, &str)>)]) -> Vec<serde_json::Value> {
    let config_path = dir.join(".dx");
    let requests: Vec<_> = cases.iter().enumerate().map(|(id, (config, sources))| serde_json::json!({
        "id": id.to_string(), "config": config,
        "sources": sources.iter().map(|(path, text)| serde_json::json!({ "path": path, "text": text })).collect::<Vec<_>>(),
    })).collect();
    let expected: Vec<_> = cases.iter().map(|(config, sources)| {
        let records = std::iter::once(serde_json::json!({ "path": config_path, "text": config }))
            .chain(sources.iter().map(|(path, text)| serde_json::json!({ "path": path, "text": text })))
            .map(|record| record.to_string()).collect::<Vec<_>>().join("\n");
        dx_input(dir, &["--sources", "-", "--no-cache", "--format", "jsonl", "--fix-preview", "--jobs", "1"], &records)
    }).collect();
    let input = requests.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
    let actual = dx_input(dir, &["conformance", "--config", config_path.to_str().unwrap()], &input);
    assert_eq!(actual.code, 0, "{}", String::from_utf8_lossy(&actual.stderr));
    assert!(actual.stderr.is_empty(), "worker output must be inside replies");
    let replies: Vec<serde_json::Value> = stdout(&actual).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(replies.len(), expected.len());
    for (id, (reply, expected)) in replies.iter().zip(&expected).enumerate() {
        assert_eq!(reply["id"], id.to_string());
        assert_eq!(reply["code"], expected.code);
        // A case is its code: conformance never lints its `.dx` files.
        let code_records: String = stdout(expected).lines()
            .filter(|line| !serde_json::from_str::<serde_json::Value>(line).ok()
                .and_then(|record| record["file"].as_str().map(|file| file == ".dx" || file.ends_with(".dx") || file.ends_with("/.dx")))
                .unwrap_or(false))
            .map(|line| format!("{line}\n")).collect();
        assert_eq!(reply["stdout"], code_records);
        assert_eq!(reply["stderr"], String::from_utf8_lossy(&expected.stderr).to_string());
    }
    replies
}

#[test]
fn conformance_reuses_config_without_leaking_sources_or_config_imports() {
    let dir = std::env::temp_dir().join("dxlint-cli-tests").join("conformance-config");
    let a = dir.join("a.t");
    let b = dir.join("b.t");
    let base = dir.with_extension("dxlint");
    let config = format!("import \"../{}\"\n", base.file_name().unwrap().to_string_lossy());
    let changed = format!("{config}rule no-shout error\n");
    let replacement = RULES.replace("lower(text)", "\"quiet\"");
    let replies = conformance_matches_standalone(&dir, &[
        (&config, vec![(&base, RULES), (&a, "LOUD"), (&b, "BAD")]),
        (&config, vec![(&base, RULES), (&a, "soft")]),
        (&config, vec![(&base, &replacement), (&a, "LOUD")]),
        (&changed, vec![(&base, RULES), (&a, "LOUD")]),
        ("in absent rule broken\n", vec![(&a, "LOUD")]),
        (&config, vec![(&base, RULES), (&a, "LOUD")]),
    ]);
    assert_ne!(replies[0]["stdout"], replies[1]["stdout"]);
    assert_ne!(replies[2]["stdout"], replies[5]["stdout"], "changed imported rules must rebuild");
    assert_eq!(replies[3]["code"], 1);
    assert_eq!(replies[4]["code"], 2);
    assert_eq!(replies[5]["code"], 0);
    for path in [&a, &b, &base, &dir.join(".dx")] {
        assert!(crate::engine::reads::buffer(path).is_none(), "worker leaked {}", path.display());
        assert!(!path.exists(), "worker wrote {}", path.display());
    }
}

#[test]
fn conformance_resets_imports_globals_and_project_settings() {
    let dir = std::env::temp_dir().join("dxlint-cli-tests").join("conformance-project");
    let main = dir.join("main.ts");
    let dep = dir.join("dep.ts");
    let globals = dir.join("globals.d.ts");
    let settings = dir.join("tsconfig.json");
    let config = "import .ts\nin ts_identifier rule probe info \"{text}: {if node always number then 'number' else if node always string then 'string' else if node always boolean then 'boolean' else 'unknown'}\" { when text == \"x\" || text == \"G\" }\n";
    let replies = conformance_matches_standalone(&dir, &[
        (config, vec![(&main, "import { x } from './dep';\nx;\nG;\n"),
            (&dep, "export const x: number = 1;"), (&globals, "declare const G: boolean;"),
            (&settings, "{\"compilerOptions\":{\"strictNullChecks\":true}}")]),
        (config, vec![(&main, "import { x } from './dep';\nx;\nG;\n"),
            (&dep, "export const x: string = '';"), (&settings, "{}")]),
        (config, vec![(&main, "import { x } from './dep';\nx;\nG;\n")]),
    ]);
    assert_ne!(replies[0]["stdout"], replies[1]["stdout"]);
    assert_ne!(replies[1]["stdout"], replies[2]["stdout"]);
}

#[test]
fn conformance_bad_frames_restore_overlays_before_the_next_request() {
    let dir = std::env::temp_dir().join("dxlint-cli-tests").join("conformance-bad-frame");
    let file = dir.join("a.t");
    let config_path = dir.join(".dx");
    let source = serde_json::json!({ "path": file, "text": "LOUD" });
    let frames = [
        "{".to_owned(),
        serde_json::json!({ "id": "duplicate", "config": RULES, "sources": [source.clone(), source.clone()] }).to_string(),
        serde_json::json!({ "id": "good", "config": RULES, "sources": [source] }).to_string(),
    ].join("\n");
    let out = dx_input(&dir, &["conformance", "--config", config_path.to_str().unwrap()], &frames);
    assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
    let replies: Vec<serde_json::Value> = stdout(&out).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0]["id"], serde_json::Value::Null);
    assert_eq!(replies[0]["code"], 2);
    assert_eq!(replies[1]["id"], "duplicate");
    assert_eq!(replies[1]["code"], 2);
    assert_eq!(replies[2]["id"], "good");
    assert_eq!(replies[2]["code"], 0);
    assert!(!replies[2]["stdout"].as_str().unwrap().is_empty());
    assert!(crate::engine::reads::buffer(&file).is_none());
    assert!(crate::engine::reads::buffer(&config_path).is_none());
}

#[test]
fn conformance_large_frames_survive_partial_writes() {
    struct Partial(Capture);
    impl Write for Partial {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.write(&bytes[..bytes.len().min(8192)])
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    let dir = std::env::temp_dir().join("dxlint-cli-tests").join("conformance-large-frames");
    let config_path = dir.join(".dx");
    let id = format!("{}{}", "x".repeat(8184),
        "\u{e9}\u{fc}\u{1f989}\u{009b}\u{2028}\u{2029} quotes \" slash \\ newline\nreturn\r".repeat(4096));
    let text = "LOUD ".repeat(128);
    let frames = [
        serde_json::json!({ "id": id, "config": RULES, "sources": [{ "path": dir.join("a.t"), "text": text }] }),
        serde_json::json!({ "id": "next", "config": RULES, "sources": [] }),
    ];
    let input = frames.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
    let stdout = Capture::default();
    let stderr = Capture::default();
    let code = super::run(
        ["dxlint", "conformance", "--config", config_path.to_str().unwrap()],
        &dir,
        io::Cursor::new(input.into_bytes()),
        anstream::AutoStream::new(
            Box::new(Partial(stdout.clone())) as Box<dyn Write + Send>,
            anstream::ColorChoice::Auto,
        ),
        stderr.clone(),
    );
    assert_eq!(code, 0);
    assert!(stderr.0.lock().unwrap().is_empty());
    let bytes = stdout.0.lock().unwrap();
    let output = std::str::from_utf8(&bytes).unwrap();
    let replies: Vec<serde_json::Value> = output.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["id"], id);
    let diagnostics: Vec<serde_json::Value> = replies[0]["stdout"].as_str().unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(diagnostics.iter().filter(|record| record["kind"] != "fix-preview").count(), 128);
    assert_eq!(replies[1]["id"], "next");
    assert_eq!(replies[1]["stdout"], "");
}

#[test]
fn jsonl_profile_counts_emitted_reports_and_includes_unfired_rules() {
    let dir = project("jsonl-profile", &[
        (".dx", "lang t \"*.t\"\nin .t match letter /[a-z]/ {\nrule hit warn \"hit\"\nrule quiet warn \"quiet\" { when false }\n}\n"),
        ("a.t", "ab"), ("b.t", "cd"),
    ]);
    for jobs in ["1", "3"] {
        let out = dxlint(&dir, &["--no-cache", "--profile", "--format", "jsonl", "--jobs", jobs]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        let records: Vec<serde_json::Value> = stdout(&out).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        // The `.dx` file's own rules (the prelude's `dx-*`) aside.
        let profiles: Vec<_> = records.iter()
            .filter(|record| record["kind"] == "rule-profile" && !record["rule"].as_str().is_some_and(|rule| rule.starts_with("dx-")))
            .collect();
        assert_eq!(profiles.len(), 2, "every compiled rule has a profile, including unfired rules");
        for profile in profiles {
            let emitted = records.iter().filter(|record| record["kind"] != "rule-profile" && record["rule"] == profile["rule"]).count();
            assert_eq!(profile["fired"].as_u64(), Some(emitted as u64));
            assert!(profile["evaluated"].as_u64().is_some_and(|count| count >= emitted as u64));
            assert!(profile["ms"].as_f64().is_some_and(|ms| ms.is_finite() && ms >= 0.0));
        }
    }
    let out = dxlint(&dir, &["--no-cache", "--format", "jsonl"]);
    assert!(stdout(&out).lines().all(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["kind"] != "rule-profile"));
}

#[test]
fn fix_preview_is_one_readonly_pass_for_disk_and_packed_sources() {
    let rules = "lang t \"*.t\"\nin .t match letter /[ab]/ { rule capitalise warn \"lowercase\" fix as upper(text) }\n";
    let files = [(".dx", rules), ("a.t", "ab"), ("clean.t", "XY"), ("ignored.js", "ab")];
    let dir = project("fix-preview", &files);
    let packed_dir = project("fix-preview-packed", &[("keep", "unchanged")]);
    let pack = files.into_iter().map(|(path, text)| serde_json::json!({ "path": path, "text": text }).to_string()).collect::<Vec<_>>().join("\n");
    for jobs in ["1", "3"] {
        for packed in [false, true] {
            let mut args = vec!["--fix-preview", "--format", "jsonl", "--jobs", jobs];
            if packed {
                args.extend(["--sources", "-"]);
            }
            let out = dx_input(if packed { &packed_dir } else { &dir }, &args, &pack);
            assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
            let records: Vec<serde_json::Value> = stdout(&out).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
            assert_eq!(records.len(), 5, "{records:?}");
            let diagnostics: Vec<_> = records.iter().filter(|record| record["kind"] != "fix-preview").collect();
            assert_eq!(diagnostics.len(), 2);
            assert!(diagnostics.iter().all(|record| record["file"] == "a.t" && record["fixable"] == true));
            for (file, text) in [("a.t", "Ab"), ("clean.t", "XY"), (".dx", rules)] {
                let previews: Vec<_> = records.iter().enumerate().filter(|(_, record)| record["file"] == file && record["kind"] == "fix-preview").collect();
                assert_eq!(previews.len(), 1, "{records:?}");
                let (index, preview) = previews[0];
                assert_eq!(preview["text"], text);
                assert!(records[index + 1..].iter().all(|record| record["file"] != file), "preview precedes diagnostics");
            }
            assert_eq!(std::fs::read_to_string(dir.join("a.t")).unwrap(), "ab");
            assert!(!crate::engine::cache::path(&dir).exists());
            assert_eq!(std::fs::read_dir(&packed_dir).unwrap().count(), 1);
            assert!(!crate::engine::reads::is_file(&packed_dir.join("a.t")), "invocation leaked buffers");
        }
    }
    for args in [
        vec!["--fix-preview"],
        vec!["--fix-preview", "--format", "jsonl", "--fix"],
    ] {
        let out = dxlint(&dir, &args);
        assert_eq!(out.code, 2);
        assert!(out.stdout.is_empty());
        assert_eq!(std::fs::read_to_string(dir.join("a.t")).unwrap(), "ab");
        assert!(!crate::engine::cache::path(&dir).exists());
    }
    std::fs::remove_dir_all(dir).expect("project cleanup");
    std::fs::remove_dir_all(packed_dir).expect("packed project cleanup");
}

#[test]
fn packed_sources_resolve_virtual_projects_without_writing_files() {
    let dir = std::env::temp_dir().join("dxlint-cli-tests").join("packed-sources");
    std::fs::create_dir_all(&dir).expect("empty project directory");
    let pack = [
        (".dx", "import shared\nimport rules:dx-off\n"),
        ("shared.dx", "import .ts\nin ts_identifier rule typed info \"{text}: {if node always number then 'number' else if node always string then 'string' else if node always boolean then 'boolean' else 'unknown'}\" { when reference_kind == \"import\" }\n"),
        ("dir/index.ts", "export const x: number = 1;\n"),
        ("main.ts", "import { x } from './dir';\nx;\n"),
    ].into_iter().map(|(path, text)| serde_json::json!({ "path": path, "text": text }).to_string()).collect::<Vec<_>>().join("\n");
    for jobs in ["1", "3"] {
        let out = dx_input(&dir, &["--sources", "-", "--no-cache", "--format", "jsonl", "--stats", "--jobs", jobs], &pack);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        let reports: Vec<serde_json::Value> = stdout(&out).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert!(!reports.is_empty(), "typed import was not checked");
        assert!(reports.iter().all(|report| report["file"] == "main.ts" && report["message"] == "x: number"), "{reports:?}");
        // The two `.dx` files are the project's too.
        assert!(String::from_utf8_lossy(&out.stderr).contains("4 files"), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }
    assert!(!crate::engine::reads::is_file(&dir.join("main.ts")), "invocation leaked buffers");
    std::fs::remove_dir(&dir).expect("empty project cleanup");
}

#[test]
fn packed_input_errors_restore_existing_buffers_before_any_lint() {
    use crate::engine::reads;
    let dir = std::env::temp_dir().join("dxlint-cli-tests").join("packed-input-errors");
    let file = dir.join("main.ts");
    reads::set_buffer(&file, "original");
    let record = serde_json::json!({ "path": "main.ts", "text": "replacement" }).to_string();
    for tail in [
        "not json".to_owned(),
        serde_json::json!({ "path": "sub/../main.ts", "text": "duplicate" }).to_string(),
    ] {
        let out = dx_input(&dir, &["--sources", "-", "--no-cache", "--format", "jsonl"], &format!("{record}\n{tail}"));
        assert_eq!(out.code, 2);
        assert!(out.stdout.is_empty());
        assert_eq!(reads::read(&file).as_deref(), Some("original"));
    }
    for extra in ["main.ts", "--fix"] {
        let out = dx_input(&dir, &["--sources", "-", extra], &record);
        assert_eq!(out.code, 2);
        assert_eq!(reads::read(&file).as_deref(), Some("original"));
    }
    reads::drop_buffer(&file);
}

#[test]
fn packed_config_is_available_to_tooling_commands() {
    let dir = std::env::temp_dir().join("dxlint-cli-tests").join("packed-tooling");
    let pack = [
        (".dx", "import rules/shout\n"),
        ("rules/shout.dx", RULES),
        ("main.t", "LOUD"),
    ].into_iter().map(|(path, text)| serde_json::json!({ "path": path, "text": text }).to_string()).collect::<Vec<_>>().join("\n");
    let out = dx_input(&dir, &["rules", "--sources", "-", "--config", ".dx"], &pack);
    assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).contains("no-shout"));
    for args in [
        vec!["--sources", "-", "check"],
        vec!["--sources", "-", "tree", "main.t"],
        vec!["--sources", "-", "eval", "shout", "lower(text)", "main.t"],
    ] {
        let out = dx_input(&dir, &args, &pack);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
    }
    let out = dx_input(&dir, &["--sources", "-", "lsp"], "");
    assert_eq!(out.code, 2);
    assert!(!crate::engine::reads::is_file(&dir.join(".dx")));
}

#[test]
fn json_fix_edits_reproduce_fixing_unicode_files_and_survive_cache_replay() {
    let config = r#"
lang t "*.t"
in .t {
  match shout /LOUD/ { rule lower warn "lower" fix as lower(text) }
  match remove /DEL/ { rule remove warn "remove" fix as "" }
  match insert /\+/ { rule insert warn "insert" fix space_after as " " }
  match question /\?/ { rule question warn "question" }
}
"#;
    let source = "\u{e9} LOUD DEL +?";
    let dir = project("cli-json-fix-edits", &[(".dx", config), ("a.t", source)]);
    let mut first = None;
    for cached in [false, true] {
        let out = dxlint(&dir, &["--jobs", "1", "--format", "jsonl", "--stats", "a.t"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        let reports: Vec<serde_json::Value> = stdout(&out).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(reports.len(), 4);
        if cached {
            assert!(String::from_utf8_lossy(&out.stderr).contains("1 from cache"));
            assert_eq!(first.as_ref(), Some(&reports));
        }
        let mut edits = Vec::new();
        for report in &reports {
            if report["fixable"] == true {
                for edit in report["fix"]["edits"].as_array().expect("fix edits") {
                    let start = edit["start"].as_u64().unwrap() as usize;
                    let end = edit["end"].as_u64().unwrap() as usize;
                    assert!(source.is_char_boundary(start) && source.is_char_boundary(end));
                    edits.push((start, end, edit["text"].as_str().unwrap().to_owned()));
                }
            } else {
                assert!(report["fix"].is_null());
            }
        }
        assert_eq!(edits.len(), 3);
        edits.sort_by_key(|&(start, end, _)| (start, end));
        let mut external = source.to_owned();
        for (start, end, replacement) in edits.into_iter().rev() {
            external.replace_range(start..end, &replacement);
        }
        assert_eq!(external, "\u{e9} loud  + ?");
        first = Some(reports);
    }
    let fixed = dxlint(&dir, &["--jobs", "1", "--fix", "a.t"]);
    assert_eq!(fixed.code, 0, "{}", String::from_utf8_lossy(&fixed.stderr));
    assert_eq!(std::fs::read_to_string(dir.join("a.t")).unwrap(), "\u{e9} loud  + ?");
}

#[test]
fn worker_limits_preserve_single_file_and_project_diagnostics() {
    let dir = project("cli-jobs", &[(".dx", RULES), ("a.t", "LOUD SMALL"), ("b.t", "QUIET")]);
    for paths in [&["a.t"][..], &["a.t", "b.t"][..]] {
        let run = |jobs: &str| {
            let mut args = vec!["--jobs", jobs, "--no-cache", "--format", "jsonl"];
            args.extend(paths);
            let out = dxlint(&dir, &args);
            assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
            let mut diagnostics: Vec<String> = stdout(&out).lines().map(str::to_owned).collect();
            diagnostics.sort();
            diagnostics
        };
        let serial = run("1");
        assert!(!serial.is_empty());
        assert_eq!(serial, run("3"));
    }
}

#[test]
fn a_command_run_never_keeps_other_files_from_linting() {
    let config = r#"
lang t "*.t"
command waits "node waits.js"
command writes "node writes.js"
in .t match waiter /WAIT/ {
  let out command_output(node, "waits", [])
  rule waited warn "{out.state}"
}
in .t match writer /WRITE/ {
  let out command_output(node, "writes", [])
  rule wrote warn "{out.state}"
}
"#;
    let waits = "const fs = require('fs'); const start = Date.now(); while (!fs.existsSync('token')) { if (Date.now() - start > 20000) process.exit(3); Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 20); }";
    let writes = "require('fs').writeFileSync('token', '')";
    let dir = project("cli-command-pool", &[(".dx", config), ("waits.js", waits), ("writes.js", writes),
        ("first.t", "WAIT and the biggest file, so one worker reaches it first"), ("second.t", "WAIT too"), ("third.t", "WRITE")]);
    let out = dxlint(&dir, &["--jobs", "1", "--no-cache", "--format", "jsonl"]);
    assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
    let states = stdout(&out);
    assert_eq!(states.matches("\"message\":\"ready\"").count(), 3, "{states}");
}

#[test]
fn a_config_edit_reruns_only_the_rules_it_touches() {
    let config = |other: &str, helper: &str| format!(r#"
lang t "*.t"
import rules:dx-off
{helper}
in .t match word /WORD/ {{
  rule stays warn "stays"
}}
in .t match shout /SHOUT/
in shout rule other {other} "other"
"#);
    let dir = project("cli-cache-per-rule", &[(".dx", &config("warn", "")), ("a.t", "WORD SHOUT")]);
    // The rules sorted with their severities, and how many rules ran again on
    // the one file: `None` when the whole file was linted afresh.
    let lint = || {
        let out = dxlint(&dir, &["--format", "jsonl", "--stats"]);
        let mut rules: Vec<(String, String)> = stdout(&out).lines().map(|line| {
            let row: serde_json::Value = serde_json::from_str(line).expect("json");
            (row["rule"].as_str().expect("rule").to_owned(), row["severity"].as_str().expect("severity").to_owned())
        }).collect();
        rules.sort();
        let stats = String::from_utf8_lossy(&out.stderr).into_owned();
        let again = (0..3).find(|n| stats.contains(&format!("1 partly: {n} rule runs")));
        (rules, again)
    };
    let pair = |rule: &str, severity: &str| (rule.to_owned(), severity.to_owned());
    assert_eq!(lint(), (vec![pair("other", "warn"), pair("stays", "warn")], None));
    // Only `other` changes: `stays` keeps its report without running.
    std::fs::write(dir.join(".dx"), config("error", "")).expect("config");
    assert_eq!(lint(), (vec![pair("other", "error"), pair("stays", "warn")], Some(1)));
    // A rule gone takes its reports along.
    std::fs::write(dir.join(".dx"), config("error", "").replace(r#"in shout rule other error "other""#, "")).expect("config");
    assert_eq!(lint(), (vec![pair("stays", "warn")], Some(0)));
    // Anything shared starts over.
    std::fs::write(dir.join(".dx"), config("error", "in .t match extra /EXTRA/")).expect("config");
    assert_eq!(lint(), (vec![pair("other", "error"), pair("stays", "warn")], None));
    // A helper only `other` reaches, directly and through another: `stays` keeps.
    let with = |text: &str| config("error", &format!("fn inner(x) = {text}\nfn outer(x) = inner(x)")).replace(r#"rule other error "other""#, r#"rule other error "{outer(1)}""#);
    std::fs::write(dir.join(".dx"), with("x")).expect("config");
    lint();
    std::fs::write(dir.join(".dx"), with("x + 1")).expect("config");
    let out = dxlint(&dir, &["--format", "jsonl"]);
    assert!(stdout(&out).contains("\"message\":\"2\""), "{}", stdout(&out));
    std::fs::write(dir.join(".dx"), with("x + 2")).expect("config");
    assert_eq!(lint().1, Some(1));
    // A helper the shared part reads is shared.
    let shared = |text: &str| config("error", &format!("fn inner(x) = {text}\nin .t let shared inner(1)"))
        .replace("in .t match word /WORD/ {", "in .t match word /WORD/ {\n  let reads shared");
    std::fs::write(dir.join(".dx"), shared("x")).expect("config");
    lint();
    std::fs::write(dir.join(".dx"), shared("x + 1")).expect("config");
    assert_eq!(lint().1, None);
}

#[test]
fn fix_migrates_older_dx_forms_to_what_they_meant() {
    let old = r#"
lang t "*.t"
import rules:dx-off
fn items(x) = [] [x] [2]
fn counted(x) = len([x] [2] [3])
fn kept(x) = { value [x, 0]; filter (c) c != 0 }
fn both() = kept(1) kept(2)
@macro sep (if true then "-" else "")
fn quoted() = json_string("a" @sep "b")
in .t match word /WORD/ {
  rule r warn "{len(items(1))}:{counted(1)}:{len(both())}:{quoted()}"
}
"#;
    let dir = project("cli-fix-config", &[(".dx", old), ("a.t", "WORD")]);
    assert_ne!(dxlint(&dir, &["check"]).code, 0);
    dxlint(&dir, &["--fix"]);
    let fixed = std::fs::read_to_string(dir.join(".dx")).expect("config");
    // A list joined in a call's argument becomes the argument; a `fn`
    // returning a list is one; a macro call is edited where it is written,
    // never in its definition.
    for form in ["fn items(x) = [x, 2]", "fn counted(x) = len([x, 2, 3])", "fn both() = [...kept(1), ...kept(2)]", r#"json_string(("a" @sep "b"))"#, r#"@macro sep (if true then "-" else "")"#] {
        assert!(fixed.contains(form), "{fixed}");
    }
    assert_eq!(dxlint(&dir, &["check"]).code, 0);
    let out = dxlint(&dir, &["--format", "jsonl"]);
    assert!(stdout(&out).contains(r#""message":"2:3:2:\"a-b\"""#), "{}", stdout(&out));
}

#[test]
fn dx_library_reads_the_built_in_library_from_disk() {
    // A library dir whose `whitespace` module defines a different rule.
    let library = project("library-override", &[
        ("std/whitespace.dx", "in .* layer text match bang /!/ {\n  rule bang warn \"bang\"\n}\n"),
        ("std/test-extra/nested.dx", "in .* layer text match extra /!/ {\n  rule library-extra warn \"extra\"\n}\n"),
        ("rules/test-extra/nested.dx", "rule library-extra\n"),
    ]);
    let dir = project("library-user", &[(".dx", "lang t \"*.t\"\nimport .whitespace\n"), ("a.t", "hi!\n")]);
    const CHILD: &str = "DXLINT_CLI_LIBRARY_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        if std::env::var_os("DXLINT_LIBRARY").is_some() {
            let names: Vec<_> = crate::config::std_lib::names().collect();
            assert!(names.contains(&"test-extra/nested"));
            assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
            assert_eq!(crate::config::std_lib::get("ts"), None);
            assert_eq!(crate::config::std_lib::ruleset("recommended"), None);
            assert!(crate::config::std_lib::get("test-extra/nested").is_some());
            assert!(crate::config::std_lib::rulesets().any(|name| name == "test-extra/nested"));
            assert!(crate::config::std_lib::ruleset("test-extra/nested").is_some());
            assert_eq!(crate::config::std_lib::defining_language("library-extra"), Some("test-extra"));
        } else {
            assert!(crate::config::std_lib::get("ts").is_some());
            assert!(!crate::config::std_lib::names().any(|name| name == "test-extra/nested"));
        }
        print!("{}", stdout(&dxlint(&dir, &["--no-cache"])));
        return;
    }
    let run = |library: Option<&Path>| {
        let mut cmd = std::process::Command::new(std::env::current_exe().expect("test executable"));
        cmd.args(["--exact", "cli::tests::dx_library_reads_the_built_in_library_from_disk", "--nocapture"])
            .env(CHILD, "1").env_remove("DXLINT_LIBRARY");
        if let Some(l) = library {
            cmd.env("DXLINT_LIBRARY", l);
        }
        let output = cmd.output().expect("run isolated library test");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    assert!(run(Some(&library)).contains("[bang]"));
    assert!(!run(None).contains("[bang]"));
}

#[test]
fn ignores_take_reasons_and_name_only_known_rules() {
    let config = format!("{RULES}\nin .t match whisper /\\bpst\\b/ {{\n  rule whisper off \"whisper\"\n}}\n");
    let text = "LOUD # dxlint-ignore no-shout: it is a heading\nLOUD # dxlint-ignore no-shuot -- typo\nLOUD # dxlint-ignore whisper\n";
    let dir = project("cli-ignore-names", &[(".dx", config.as_str()), ("a.t", text)]);
    let out = dxlint(&dir, &["--no-cache", "--format", "jsonl", "a.t"]);
    let found: Vec<String> = stdout(&out).lines().map(|line| {
        let d: serde_json::Value = serde_json::from_str(line).expect("json");
        format!("{}:{}", d["line"], d["rule"].as_str().expect("rule"))
    }).collect();
    // The reason silences nothing more; the typo silences nothing and says
    // so; an off rule is still a rule.
    assert_eq!(found, ["2:no-shout", "2:dxlint", "3:no-shout"], "{}", stdout(&out));
}

/// A file kept from a lint under other rules has its ignored names judged
/// by the rules there are now.
#[test]
fn kept_results_judge_ignored_names_by_the_current_rules() {
    let dir = project("cli-ignore-rerun", &[(".dx", RULES), ("a.t", "LOUD # dxlint-ignore whisper\n")]);
    let unknown = |out: &Output| stdout(out).contains("`whisper` is no rule");
    assert!(unknown(&dxlint(&dir, &["--jobs", "1"])));
    std::fs::write(dir.join(".dx"), format!("{RULES}in shout rule whisper warn \"whisper\"\n")).expect("add rule");
    assert!(!unknown(&dxlint(&dir, &["--jobs", "1"])));
    std::fs::write(dir.join(".dx"), RULES).expect("drop rule");
    assert!(unknown(&dxlint(&dir, &["--jobs", "1"])));
}

#[test]
fn answers_kept_for_a_file_never_outlive_its_numbering() {
    let lib = "interface PromiseLike<T> { then<R>(done?: (value: T) => R): PromiseLike<R> }\ninterface Promise<T> { then<R>(done?: (value: T) => R): Promise<R> }\n\
        interface Array<T> { length: number }\ninterface Boolean {}\ninterface Function {}\ninterface IArguments {}\ninterface Number {}\ninterface Object {}\ninterface RegExp {}\ninterface String {}\n";
    let capture = "export namespace Capture {\n\texport const first = 1\n\texport function hold (): void {}\n\texport async function offer (): Promise<void> {}\n}\n";
    let entry = "import { Capture } from './cap'\n\nexport async function run (): Promise<void> {\n\tCapture.hold()\n\tawait Capture.offer()\n}\n";
    let dir = project("cli-renumbered", &[
        (".dx", "import .ts\nrule es-await-thenable\nrule es-no-floating-promises\n"),
        ("tsconfig.json", r#"{"compilerOptions":{"strict":true,"noLib":true,"lib":[],"types":[]},"files":["lib.d.ts","cap.ts","entry.ts"]}"#),
        ("lib.d.ts", lib), ("cap.ts", capture), ("entry.ts", entry),
    ]);
    assert_eq!(dxlint(&dir, &["--jobs", "1"]).code, 0);
    // A member inserted before `hold` and `offer` renumbers both; what their
    // saved answers read still holds.
    for inserted in ["\texport const caughtUp = first\n", "\texport function caughtUp (): Promise<void> { return offer() }\n"] {
        std::fs::write(dir.join("cap.ts"), capture.replacen("\texport function hold", &format!("{inserted}\texport function hold"), 1)).expect("edit");
        let warm = dxlint(&dir, &["--jobs", "1"]);
        assert_eq!(warm.code, 0, "{}", stdout(&warm));
    }
}

#[test]
fn a_command_runs_again_when_a_variable_it_reported_changes() {
    const CHILD: &str = "DXLINT_CLI_ENV_TEST_CHILD";
    const SCOPE: &str = "DXLINT_CLI_ENV_TEST_SCOPE";
    let config = r#"
lang t "*.t"
command scope "node scope.js"
in .t match mark /mark/ {
  let out = command_output(node, "scope", [])
  rule scoped warn "{out.output}"
}
"#;
    let script = format!("const fs = require('fs'); const file = 'scopes/' + process.env.{SCOPE} + '.txt'; process.stdout.write('dxlint-env {SCOPE}\\ndxlint-input ' + file + '\\n' + fs.readFileSync(file, 'utf8'))");
    let files = [(".dx", config), ("scope.js", script.as_str()), ("a.t", "mark\n"), ("scopes/a.txt", "from-a"), ("scopes/b.txt", "from-b")];
    if std::env::var_os(CHILD).is_some() {
        let dir = std::env::temp_dir().join("dxlint-cli-tests").join("cli-command-env");
        print!("{}", stdout(&dxlint(&dir, &["--jobs", "1"])));
        return;
    }
    project("cli-command-env", &files);
    let run = |scope: &str| {
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", "cli::tests::a_command_runs_again_when_a_variable_it_reported_changes", "--nocapture"])
            .env(CHILD, "1").env(SCOPE, scope)
            .output().expect("run isolated env test");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    assert!(run("a").contains("from-a"));
    // The kept run (and the quick replay of the whole lint) read `a`'s file.
    assert!(run("b").contains("from-b"));
    assert!(run("a").contains("from-a"));
}

#[test]
fn lint_defers_unreachable_bodies_but_check_and_activation_validate_them() {
    for definition in [
        "define {\n  in token rule deferred warn \"bad\" { when dormant() }\n}",
        "in token rule deferred off \"bad\" { when dormant() }",
    ] {
        let source = format!(r#"
lang t "*.t"
in .t match token /X/
fn dormant() = missing()
{definition}
in token rule active warn "active" fix as lower(text)
"#);
        let dir = project("cli-runtime-config", &[(".dx", &source), ("test.t", "X")]);
        let out = dxlint(&dir, &["--no-cache", "--format", "jsonl", "test.t"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        let diagnostics: Vec<serde_json::Value> = stdout(&out).lines().map(|line| serde_json::from_str(line).expect("json")).collect();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
        assert_eq!(diagnostics[0]["fixable"], true);

        let check = dxlint(&dir, &["check"]);
        assert_eq!(check.code, 2, "{}", String::from_utf8_lossy(&check.stderr));

        let fixed = dxlint(&dir, &["--no-cache", "--fix", "test.t"]);
        assert_eq!(fixed.code, 0, "{}", String::from_utf8_lossy(&fixed.stderr));
        assert_eq!(std::fs::read_to_string(dir.join("test.t")).unwrap(), "x");

        std::fs::write(dir.join(".dx"), format!("{source}\nrule deferred warn\n")).unwrap();
        let activated = dxlint(&dir, &["--no-cache", "test.t"]);
        assert_eq!(activated.code, 2, "{}", String::from_utf8_lossy(&activated.stderr));
    }
}

#[test]
fn lint_validates_configured_options_even_when_the_rule_is_off() {
    for (value, status) in [("2", 0), ("\"bad\"", 2), ("unknown()", 2)] {
        let source = format!(
            "lang t \"*.t\"\nin .t match token /X/\ndefine {{\n in token rule dormant warn \"x\" {{ option max int = 1 }}\n}}\nrule dormant off {{ set max {value} }}\n"
        );
        let dir = project("cli-runtime-off-options", &[(".dx", &source), ("test.t", "X")]);
        let out = dxlint(&dir, &["--no-cache", "test.t"]);
        assert_eq!(out.code, status, "{value}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

#[test]
fn relative_imports_errors_exit_codes_and_fixing() {
    let dir = project(
        "cli-basic",
        &[
            (".dx", "import rules/shout\nrule no-shout error\n"),
            ("rules/shout.dx", RULES),
            ("src/a.t", "fine LOUD\nquiet # dxlint-ignore\nNOPE # dxlint-ignore no-shout\n"),
        ],
    );
    // Found from a subdirectory; the error makes the exit code 1.
    let out = dxlint(&dir.join("src"), &["--format", "jsonl"]);
    assert_eq!(out.code, 1, "{}", String::from_utf8_lossy(&out.stderr));
    let lines: Vec<serde_json::Value> = stdout(&out).lines().map(|l| serde_json::from_str(l).expect("json")).collect();
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert_eq!(lines[0]["message"], "`LOUD` is shouting");
    assert_eq!(lines[0]["severity"], "error");
    assert_eq!((lines[0]["line"].as_u64(), lines[0]["col"].as_u64()), (Some(1), Some(6)));

    let out = dxlint(&dir, &["--fix"]);
    assert_eq!(out.code, 0, "{}", stdout(&out));
    let fixed = std::fs::read_to_string(dir.join("src/a.t")).expect("read");
    assert!(fixed.starts_with("fine loud\n"), "{fixed}");
}

#[test]
fn cache_moves_with_its_checkout() {
    let files = [(".dx", "import .ts\nin ts_identifier rule named info \"{text}\" { when text == \"G\" }\n"), ("tsconfig.json", "{}"), ("a.ts", "export const x = 1;\nG;\n")];
    let first = project("cli-cache-checkout-a", &files);
    let cold = dxlint(&first, &["--stats"]);
    assert!(String::from_utf8_lossy(&cold.stderr).contains("(0 from cache)"), "{}", String::from_utf8_lossy(&cold.stderr));
    // CI restores the cache into a checkout somewhere else.
    let second = project("cli-cache-checkout-b", &files);
    std::fs::copy(crate::engine::cache::path(&first), crate::engine::cache::path(&second)).expect("copy cache");
    let warm = dxlint(&second, &["--stats"]);
    // The `.dx` file is the project's too.
    assert!(String::from_utf8_lossy(&warm.stderr).contains("(2 from cache)"), "{}", String::from_utf8_lossy(&warm.stderr));
    assert_eq!(stdout(&warm), stdout(&cold));
}

#[test]
fn cache_replays_results_and_relints_exactly_what_changed() {
    let rules = "import .ts\nin ts_identifier rule typed info \"{text}: {if node always number then 'number' else if node always string then 'string' else if node always boolean then 'boolean' else 'unknown'}\" { when text == \"G\" || reference_kind == \"import\" }\n";
    let dir = project(
        "cli-cache",
        &[
            (".dx", rules),
            ("tsconfig.json", "{}"),
            ("a/index.ts", "export const x: number = f();\nfunction f() { return 1 }\n"),
            ("b.ts", "import { x } from \"./a\";\nx;\nG;\n"),
        ],
    );
    // b's messages, and the `--stats` line.
    let run = || {
        let out = dxlint(&dir, &["--format", "jsonl", "--stats"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        let messages: Vec<String> = stdout(&out)
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("json"))
            .filter(|d| d["file"] == "b.ts")
            .map(|d| d["message"].as_str().unwrap_or_default().to_string())
            .collect();
        (messages, String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let write = |path: &str, text: &str| std::fs::write(dir.join(path), text).expect("write");

    // The `.dx` file is the project's too.
    let (cold, stats) = run();
    assert!(cold[0].contains("number") && stats.contains("3 files (0 from cache)"), "{cold:?} {stats}");
    let (warm, stats) = run();
    assert!(warm == cold && stats.contains("3 files (3 from cache)"), "{warm:?} {stats}");

    // b's type answers read a's text, so any edit to a relints b too; what
    // b reports stays the same.
    write("a/index.ts", "export const x: number = f();\nfunction f() { return 2 }\n");
    let (same, stats) = run();
    assert!(same == cold && stats.contains("(1 from cache)"), "{same:?} {stats}");

    // An export's type is what b sees.
    write("a/index.ts", "export const x: string = \"\";\n");
    let (changed, stats) = run();
    assert!(changed[0].contains("string") && stats.contains("(1 from cache)"), "{changed:?} {stats}");

    // A new `a.ts` takes over `./a` from `a/index.ts`.
    write("a.ts", "export const x: boolean = true;\n");
    let (moved, stats) = run();
    assert!(moved[0].contains("boolean") && stats.contains("4 files (2 from cache)"), "{moved:?} {stats}");

    // An undeclared name has no known value.
    assert_eq!(moved.last().map(String::as_str), Some("G: unknown"));

    // New rules start afresh (comments aside, which change nothing but the
    // `.dx` file's own text, which lints again).
    write(".dx", &format!("# note\n{rules}"));
    assert!(run().1.contains("(3 from cache)"));
    write(".dx", &rules.replace("{text}: ", "{text} is "));
    let (renamed, stats) = run();
    assert!(renamed[0].starts_with("x is ") && stats.contains("(0 from cache, 3 partly: 3 rule runs)"), "{renamed:?} {stats}");
}

#[test]
fn unchanged_runs_print_the_same_and_any_change_is_seen() {
    let rules = "import .ts\nin ts_identifier rule typed info \"{text}: {if node always number then 'number' else if node always string then 'string' else 'unknown'}\" { when text == \"G\" || reference_kind == \"import\" }\n";
    let dir = project("cli-unchanged-runs", &[(".dx", rules), ("tsconfig.json", "{}"), ("a/index.ts", "export const x: number = f();\nfunction f() { return 1 }\n"), ("b.ts", "import { x } from \"./a\";\nx;\nG;\n")]);
    // Without `--stats`, so each run may keep itself for the next.
    let run = || {
        let out = dxlint(&dir, &["--format", "jsonl", "--no-workbench-view"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        stdout(&out)
    };
    let cold = run();
    assert!(cold.contains("x: number"), "{cold}");
    assert_eq!(run(), cold);
    assert_eq!(run(), cold);
    // Same length, so only the modified time tells: b reads a's text.
    std::fs::write(dir.join("a/index.ts"), "export const x: string = f();\nfunction f() { return 1 }\n").expect("write");
    let edited = run();
    assert!(edited.contains("x: string"), "{edited}");
    assert_eq!(run(), edited);
    // A new file in a folder the walk listed.
    std::fs::write(dir.join("a/c.ts"), "G;\n").expect("write");
    assert!(run().contains("a/c.ts"));
    // Only the folder that changed is looked at again; b still reads a.
    std::fs::write(dir.join("a/index.ts"), "export const x: number = f();\nfunction f() { return 1 }\n").expect("write");
    let stats = dxlint(&dir, &["--format", "jsonl", "--no-workbench-view", "--stats"]);
    assert!(stdout(&stats).contains("x: number") && String::from_utf8_lossy(&stats.stderr).contains("4 files (2 from cache)"), "{}", String::from_utf8_lossy(&stats.stderr));
    // A config edit.
    std::fs::write(dir.join(".dx"), rules.replace("{text}: ", "{text} is ")).expect("write");
    assert!(run().contains("x is number"));
    std::fs::remove_dir_all(dir).expect("project cleanup");
}

#[test]
fn kept_program_inputs_and_catalogs_see_new_pulls_and_ambient_modules() {
    let rules = "import .ts\nin ts_identifier rule typed info \"{text}: {if node always number then 'number' else 'unknown'}\" { when text == \"G\" || text == \"y\" }\n";
    let dir = project("cli-kept-programs", &[(".dx", rules), ("tsconfig.json", "{ \"files\": [\"a.ts\"] }"),
        ("a.ts", "import \"./b\";\nimport \"./d\";\nimport { y } from \"m\";\nG;\ny;\n"), ("b.ts", "export {};\n"), ("c.ts", "declare const G: number;\n"), ("d.ts", "export const z = 1;\n")]);
    let run = || {
        let out = dxlint(&dir, &["--format", "jsonl", "--no-workbench-view"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        stdout(&out)
    };
    let cold = run();
    assert!(cold.contains("G: unknown") && cold.contains("y: unknown"), "{cold}");
    assert_eq!(run(), cold);
    // c joins the program only through b's new import.
    std::fs::write(dir.join("b.ts"), "import \"./c\";\nexport {};\n").expect("write");
    assert!(run().contains("G: number"));
    // d, already an input, now declares the module a imports.
    std::fs::write(dir.join("d.ts"), "declare module \"m\" { export const y: number }\n").expect("write");
    let declared = run();
    assert!(declared.contains("y: number") && declared.contains("G: number"), "{declared}");
    std::fs::remove_dir_all(dir).expect("project cleanup");
}

#[test]
fn import_edits_keep_program_lists_until_a_joined_file_loses_its_import() {
    let rules = "import .ts\nin ts_expression_statement rule typed info \"value {ts_value_print_handle(expression.node) ?? 'null'}\"\n";
    // a's program pulls b, d and, through b, c, whose global joins it.
    let dir = project("cli-kept-pulls", &[(".dx", rules), ("tsconfig.json", "{ \"compilerOptions\": { \"noLib\": true, \"lib\": [], \"types\": [] }, \"files\": [\"a.ts\"] }"),
        ("a.ts", "import \"./b\";\nimport \"./d\";\nG;\n"), ("b.ts", "import \"./c\";\nexport {};\n"),
        ("c.ts", "interface Clock { readonly tick: number }\ndeclare var G: Clock;\n"), ("d.ts", "export {};\n")]);
    let run = || {
        let out = dxlint(&dir, &["--format", "jsonl", "--no-workbench-view", "--stats"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        (stdout(&out), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let (cold, _) = run();
    assert!(cold.contains("value Clock"), "{cold}");
    // b, on the chain to c, now also imports d, which the list already has:
    // only b lints again.
    std::fs::write(dir.join("b.ts"), "import \"./c\";\nimport \"./d\";\nexport {};\n").expect("write");
    let (kept, stats) = run();
    assert!(kept == cold && stats.contains("5 files (4 from cache)"), "{kept} {stats}");
    // Without the import that pulled c, G is gone from a's program.
    std::fs::write(dir.join("b.ts"), "import \"./d\";\nexport {};\n").expect("write");
    let (dropped, _) = run();
    assert!(dropped.contains("value any"), "{dropped}");
    std::fs::remove_dir_all(dir).expect("project cleanup");
}

#[test]
fn augmentation_member_edits_keep_readers_of_the_module_cached() {
    let rules = "import .ts\nin ts_expression_statement rule typed info \"value {ts_value_print_handle(expression.node) ?? 'null'}\"\n";
    let augmenting = |members: &str, more: &str| format!("import \"./m\";\ndeclare module \"./m\" {{\n\tinterface I {{ {members} }}\n}}\n{more}export {{}};\n");
    // b reads module m's types, which a augments; b never reads I.
    let dir = project("cli-kept-augmentations", &[(".dx", rules), ("tsconfig.json", "{ \"compilerOptions\": { \"noLib\": true, \"lib\": [], \"types\": [] } }"),
        ("m.ts", "export interface I { a: string }\nexport interface Clock { readonly tick: number }\nexport declare const v: Clock;\n"),
        ("a.ts", &augmenting("b: string", "")), ("b.ts", "import * as M from \"./m\";\nM.v;\ndeclare const x: M.Clock;\nx;\n")]);
    let run = || {
        let out = dxlint(&dir, &["--format", "jsonl", "--no-workbench-view", "--stats"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        (stdout(&out), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let (cold, _) = run();
    assert!(cold.contains("value Clock"), "{cold}");
    // A member of the augmented interface: only a lints again.
    std::fs::write(dir.join("a.ts"), augmenting("b: string; c: number", "")).expect("write");
    let (kept, stats) = run();
    assert!(kept == cold && stats.contains("4 files (3 from cache)"), "{kept} {stats}");
    // Another augmentation of m: b's module may read otherwise now.
    std::fs::write(dir.join("a.ts"), augmenting("b: string; c: number", "declare module \"./m\" {\n\tinterface J {}\n}\n")).expect("write");
    let (_, stats) = run();
    assert!(stats.contains("4 files (2 from cache)"), "{stats}");
    std::fs::remove_dir_all(dir).expect("project cleanup");
}

#[test]
fn a_new_augmentation_relints_only_readers_of_its_module() {
    let rules = "import .ts\nin ts_expression_statement rule typed info \"value {ts_value_print_handle(expression.node) ?? 'null'}\"\n";
    // b reads m's types, d reads x's; a new file augments m.
    let dir = project("cli-new-augmentation", &[(".dx", rules), ("tsconfig.json", "{ \"compilerOptions\": { \"noLib\": true, \"lib\": [], \"types\": [] } }"),
        ("m.ts", "export interface Clock { readonly tick: number }\n"), ("x.ts", "export interface Other { o: number }\n"),
        ("b.ts", "import * as M from \"./m\";\ndeclare const x: M.Clock;\nx;\n"), ("d.ts", "import * as X from \"./x\";\ndeclare const y: X.Other;\ny;\n")]);
    let run = || {
        let out = dxlint(&dir, &["--format", "jsonl", "--no-workbench-view", "--stats"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        (stdout(&out), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let (cold, _) = run();
    assert!(cold.contains("value Clock") && cold.contains("value Other"), "{cold}");
    std::fs::write(dir.join("c.ts"), "import \"./m\";\ndeclare module \"./m\" {\n\tinterface Extra { e: string }\n}\nexport {};\n").expect("write");
    // c and b lint; d, m and x stay cached.
    let (_, stats) = run();
    assert!(stats.contains("6 files (4 from cache)"), "{stats}");
    std::fs::remove_dir_all(dir).expect("project cleanup");
}

#[test]
fn a_kept_build_serves_runs_until_a_config_source_changes() {
    let rules = "lang t \"*.t\"\nin .t match word /[a-z]+/\nin word rule w warn \"w {text}\"\n";
    let dir = project("cli-kept-build", &[(".dx", rules), ("a.t", "abc")]);
    // With `--stats`, so no run replays the last one's output.
    let run = || {
        let out = dxlint(&dir, &["--format", "jsonl", "--stats", "--no-workbench-view"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        let stats = String::from_utf8_lossy(&out.stderr).into_owned();
        (stdout(&out), stats.contains("phases (ms): kept"))
    };
    let (first, kept) = run();
    assert!(first.contains("w abc") && !kept, "{first}");
    assert_eq!(run(), (first, true));
    std::fs::write(dir.join(".dx"), rules.replace("w {text}", "v {text}")).expect("write");
    let (edited, kept) = run();
    assert!(edited.contains("v abc") && !kept, "{edited}");
    assert_eq!(run(), (edited, true));
    std::fs::remove_dir_all(dir).expect("project cleanup");
}

#[test]
fn config_edits_rerun_only_the_rules_they_reach() {
    let base = "lang t \"*.t\"\nin .t match word /[a-z]+/\nin word rule a warn \"a {text}\"\nin word rule b warn \"b {text}\"\nfn label(t) = \"A {t}\"\noverride in word rule a warn label(text)\nfiles \"one.t\" {\n  rule b info\n}\nfiles \"two.t\" {\n  rule a warn\n}\n";
    let dir = project("cli-cache-config-edits", &[(".dx", base), ("extra.dx", "in word rule c warn \"c {text}\"\n"), ("one.t", "x"), ("two.t", "y")]);
    // The `.t` reports as `file rule severity message`, and the stderr.
    let run = || {
        let out = dxlint(&dir, &["--format", "jsonl", "--stats"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        let mut reports: Vec<String> = stdout(&out).lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json"))
            .filter(|d| d["file"].as_str().is_some_and(|file| file.ends_with(".t")))
            .map(|d| format!("{} {} {} {}", d["file"].as_str().unwrap_or_default(), d["rule"].as_str().unwrap_or_default(), d["severity"].as_str().unwrap_or_default(), d["message"].as_str().unwrap_or_default()))
            .collect();
        reports.sort();
        (reports, String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let mut config = base.to_string();
    let mut edit = |from: &str, to: &str| {
        assert!(config.contains(from), "{config}");
        config = config.replacen(from, to, 1);
        std::fs::write(dir.join(".dx"), &config).expect("write config");
    };
    let warm = |what: &str, stats: &str| assert!(stats.contains("partly") && !stats.contains("without cached results"), "{what}: {stats}");
    run();
    let stats = run().1;
    assert!(!stats.contains("(0 from cache") && !stats.contains("partly"), "{stats}");

    edit("\"A {t}\"", "\"Big {t}\"");
    let (reports, stats) = run();
    warm("a fn only an override reaches", &stats);
    assert!(reports.contains(&"one.t a warn Big x".to_string()), "{reports:?}");

    edit("override in word rule a warn", "override in word rule a info");
    warm("an override", &run().1);

    edit("  rule b info\n", "  rule b hint\n");
    warm("a files block line", &run().1);

    // The same line in another block: b runs again for both files.
    edit("  rule b hint\n}\nfiles \"two.t\" {\n", "}\nfiles \"two.t\" {\n  rule b hint\n");
    let (reports, stats) = run();
    warm("a moved files block line", &stats);
    assert!(reports.contains(&"one.t b warn b x".to_string()) && reports.contains(&"two.t b hint b y".to_string()), "{reports:?}");

    edit("lang t \"*.t\"\n", "lang t \"*.t\"\nimport extra\n");
    let (reports, stats) = run();
    warm("an import of rules", &stats);
    assert!(reports.contains(&"one.t c warn c x".to_string()), "{reports:?}");

    edit("import extra", "import with commands extra");
    assert!(run().1.contains("linted without cached results"));
    std::fs::remove_dir_all(dir).expect("project cleanup");
}

#[test]
fn attribute_blocks_and_files_globs_rerun_only_the_rules_they_reach() {
    let base = "lang t \"*.t\"\nin .t match word /[a-z]+/\nin word {\n  let size = 1\n}\nin word rule a warn \"a {size}\"\nin word rule b warn \"b {text}\"\nfiles \"one.t\" {\n  rule b info\n}\n";
    let dir = project("cli-cache-blocks", &[(".dx", base), ("one.t", "x"), ("two.t", "y")]);
    let run = || {
        let out = dxlint(&dir, &["--format", "jsonl", "--stats"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        let mut reports: Vec<String> = stdout(&out).lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json"))
            .filter(|d| d["file"].as_str().is_some_and(|file| file.ends_with(".t")))
            .map(|d| format!("{} {} {}", d["file"].as_str().unwrap_or_default(), d["severity"].as_str().unwrap_or_default(), d["message"].as_str().unwrap_or_default()))
            .collect();
        reports.sort();
        (reports, String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let warm = |what: &str, stats: &str| assert!(stats.contains("partly") && !stats.contains("without cached results"), "{what}: {stats}");
    run();
    std::fs::write(dir.join(".dx"), base.replace("let size = 1", "let size = 2")).expect("write");
    let (reports, stats) = run();
    warm("a let in a block", &stats);
    assert!(reports.contains(&"one.t warn a 2".to_string()), "{reports:?}");
    std::fs::write(dir.join(".dx"), base.replace("let size = 1", "let size = 2").replace("files \"one.t\"", "files \"two.t\"")).expect("write");
    let (reports, stats) = run();
    warm("a files glob", &stats);
    assert!(reports.contains(&"one.t warn b x".to_string()) && reports.contains(&"two.t info b y".to_string()), "{reports:?}");
    std::fs::remove_dir_all(dir).expect("project cleanup");
}

#[test]
fn cache_relints_exactly_the_files_whose_reads_changed() {
    // a's question about `x` reads b, c and d; b only forwards and asks
    // nothing; e reads nothing of the others.
    let dir = project(
        "cli-cache-chain",
        &[
            (".dx", "import .ts\nin ts_identifier rule typed info \"{text}: {if node always number then 'number' else if node always string then 'string' else if node always boolean then 'boolean' else 'unknown'}\" { when reference_kind == \"import\" }\n"),
            ("tsconfig.json", "{}"),
            ("a.ts", "import { x } from \"./b\";\nx;\n"),
            ("b.ts", "export { v as x } from \"./c\";\n"),
            ("c.ts", "import { w } from \"./d\";\nexport const v = w;\n"),
            ("d/index.ts", "export declare const w: number;\n"),
            ("e.ts", "export const e = 1;\n"),
        ],
    );
    // What a says about `x`, and the `--stats` line.
    let run = || {
        let out = dxlint(&dir, &["--format", "jsonl", "--stats"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        let said = stdout(&out)
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("json"))
            .find(|d| d["file"] == "a.ts")
            .map(|d| d["message"].as_str().unwrap_or_default().to_string());
        (said.unwrap_or_default(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let write = |path: &str, text: &str| std::fs::write(dir.join(path), text).expect("write");
    let expect = |said: &str, stats: &str| {
        let (got, line) = run();
        assert!(got == said && line.contains(stats), "{got:?} {line}");
    };

    // The `.dx` file is the project's too, and never changes here.
    expect("x: number", "6 files (0 from cache)");
    expect("x: number", "6 files (6 from cache)");

    // Three imports away: d, c and a lint again, b and e do not.
    write("d/index.ts", "export declare const w: string;\n");
    expect("x: string", "6 files (3 from cache)");

    // A read file's whole text is the dep: an edit nothing exports still
    // relints its readers.
    write("d/index.ts", "export declare const w: string;\nfunction unused() { return 1 }\n");
    expect("x: string", "6 files (3 from cache)");

    // A new `d.ts` takes `./d` over from `d/index.ts`: a resolution probe
    // two imports away.
    write("d.ts", "export declare const w: boolean;\n");
    expect("x: boolean", "7 files (4 from cache)");
    std::fs::remove_file(dir.join("d.ts")).expect("remove");
    expect("x: string", "6 files (4 from cache)");

    write("e.ts", "export const e = 2;\n");
    expect("x: string", "6 files (5 from cache)");
}

#[test]
fn cache_global_lookups_relint_only_for_files_that_could_declare_the_name() {
    // a reads the global G, b the ambient module "pkg". Every file is a
    // program input, so both lookups scan all of them.
    let dir = project(
        "cli-cache-globals",
        &[
            (".dx", "import .ts\nignore \"node_modules\"\nin ts_identifier rule typed info \"{text}: {if node always number then 'number' else if node always string then 'string' else if node always boolean then 'boolean' else 'unknown'}\" { when text == \"G\" && parent is ts_expression_statement || reference_kind == \"import\" }\n"),
            ("tsconfig.json", "{}"),
            // Globals are read only once TypeScript's default libraries are there.
            ("node_modules/typescript/lib/lib.es2023.d.ts", "interface Array<T> {}\n"),
            ("node_modules/typescript/lib/lib.dom.d.ts", "interface Window {}\n"),
            ("globals.d.ts", "declare const G: number;\n"),
            ("a.ts", "G;\n"),
            ("mention.ts", "export function f() { return \"G\"; }\n"),
            ("plain.ts", "export const p = 1;\n"),
            ("ns.ts", "export namespace N { export const n = 1; }\n"),
            ("amb.d.ts", "declare module \"pkg\" { export const y: number; }\n"),
            ("b.ts", "import { y } from \"pkg\";\ny;\n"),
        ],
    );
    // What a and b say, and the `--stats` line.
    let run = || {
        let out = dxlint(&dir, &["--format", "jsonl", "--stats"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        let mut said: Vec<String> = stdout(&out)
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("json"))
            .filter(|d| d["file"] == "a.ts" || d["file"] == "b.ts")
            .map(|d| format!("{} {}", d["file"].as_str().unwrap_or_default(), d["message"].as_str().unwrap_or_default()))
            .collect();
        said.sort();
        (said.join(", "), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let write = |path: &str, text: &str| std::fs::write(dir.join(path), text).expect("write");
    let expect = |said: &str, stats: &str| {
        let (got, line) = run();
        assert!(got == said && line.contains(stats), "{got:?} {line}");
    };

    // The `.dx` file is the project's too, and never changes here.
    expect("a.ts G: number, b.ts y: number", "8 files (0 from cache)");
    expect("a.ts G: number, b.ts y: number", "8 files (8 from cache)");

    // A file naming neither G nor a module keyword answers neither lookup.
    write("plain.ts", "export const p = 1; \n");
    expect("a.ts G: number, b.ts y: number", "8 files (7 from cache)");

    // A file spelling G without declaring it globally answers the same.
    write("mention.ts", "export function f() { return \"G!\"; }\n");
    expect("a.ts G: number, b.ts y: number", "8 files (7 from cache)");

    // Module keywords that open no ambient module answer the same too.
    write("plain.ts", "// namespace\nexport const p = 1;\n");
    expect("a.ts G: number, b.ts y: number", "8 files (7 from cache)");
    write("ns.ts", "export namespace N { export const n = 2; }\n");
    expect("a.ts G: number, b.ts y: number", "8 files (7 from cache)");

    // A file starting to declare another ambient module answers neither.
    write("plain.ts", "export const p = 1;\ndeclare module \"other\" {}\n");
    expect("a.ts G: number, b.ts y: number", "8 files (7 from cache)");
    // One declaring "pkg" answers the module lookup.
    write("plain.ts", "export const p = 1;\ndeclare module \"pkg\" {}\n");
    expect("a.ts G: number, b.ts y: number", "8 files (6 from cache)");

    write("globals.d.ts", "declare const G: string;\n");
    expect("a.ts G: string, b.ts y: number", "8 files (6 from cache)");

    // G moves into a file that only spelled it so far.
    write("globals.d.ts", "declare const H: number;\n");
    write("mention.ts", "export function f() { return \"G!\"; }\ndeclare global { const G: boolean }\n");
    expect("a.ts G: boolean, b.ts y: number", "8 files (5 from cache)");

    write("amb.d.ts", "declare module \"pkg\" { export const y: string; }\n");
    expect("a.ts G: boolean, b.ts y: string", "8 files (6 from cache)");
}

#[test]
fn language_only_changes_invalidate_cached_diagnostics() {
    let rules = |setting| format!("import .ts\nlanguage .js {{ set globals {{ app: \"{setting}\" }} }}\nrule es-no-global-assign error\n");
    let dir = project("cli-language-cache", &[(".dx", &rules("readonly")), ("a.js", "app = 1;\n")]);
    let run = || {
        let out = dxlint(&dir, &["--jobs", "1", "--format", "jsonl", "a.js"]);
        assert_eq!(out.code, 1, "{}", String::from_utf8_lossy(&out.stderr));
        stdout(&out).lines().map(|line| serde_json::from_str::<serde_json::Value>(line).expect("diagnostic")).collect::<Vec<_>>()
    };
    let cold = run();
    assert_eq!(cold.len(), 1);
    assert_eq!(run(), cold);
    assert!(crate::engine::cache::path(&dir).is_file());
    std::fs::write(dir.join(".dx"), rules("writable")).expect("write config");
    let out = dxlint(&dir, &["--jobs", "1", "--format", "jsonl", "a.js"]);
    assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).is_empty());
    std::fs::write(dir.join(".dx"), rules("readonly")).expect("write config");
    assert_eq!(run(), cold);
}

#[test]
fn describe_explains_names_and_config_goes_anywhere() {
    let dir = project("cli-describe", &[("rules.dx", RULES), ("a.t", "x\n")]);
    // `-c` before or after the subcommand.
    for args in [&["-c", "rules.dx", "describe", "no-shout"][..], &["describe", "no-shout", "-c", "rules.dx"][..]] {
        let out = dxlint(&dir, args);
        let text = stdout(&out);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        assert!(text.contains("**rule** `no-shout`") && text.contains("checks `shout`") && text.contains("rules.dx:4"), "{text}");
    }
    let out = dxlint(&dir, &["-c", "rules.dx", "describe", "shoutt"]);
    assert_eq!(out.code, 1);
    assert!(String::from_utf8_lossy(&out.stderr).contains("did you mean `shout`?"));
}

#[test]
fn config_errors_point_into_the_imported_file() {
    let dir = project(
        "cli-config-error",
        &[(".dx", "import broken\n"), ("broken.dx", "lang t \"*.t\"\nin nope rule x\n")],
    );
    let out = dxlint(&dir, &["check"]);
    assert_eq!(out.code, 2);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unknown matcher `nope`") && err.contains("broken.dx:2:4"), "{err}");
}

#[test]
fn a_broken_config_still_lints_with_what_works() {
    let config = format!("{RULES}in nope rule x\nrule no-shout {{ set max 3 }}\n");
    let dir = project("cli-partly-broken", &[(".dx", config.as_str()), ("a.t", "LOUD\n")]);
    let out = dxlint(&dir, &["--format", "jsonl"]);
    // The errors are printed and fail the run, but the working rule ran.
    assert_eq!(out.code, 2);
    assert!(stdout(&out).contains("`LOUD` is shouting"), "{}", stdout(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unknown matcher `nope`") && err.contains("no option `max`"), "{err}");
}

#[test]
fn examples_find_what_their_comments_promise() {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    for (dir, expected) in [("js", vec!["todo", "es-arrow-parens", "strict-equality", "strict-equality", "es-arrow-parens", "es-no-console", "es-no-console"]),
        ("rust", vec!["sorted-use-lists", "annotation-colon", "expect-lowercase", "annotation-colon"])]
    {
        let out = dxlint(&examples.join(dir), &["--format", "jsonl"]);
        let rules: Vec<String> = stdout(&out)
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("json")["rule"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(rules, expected, "examples/{dir}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

#[test]
fn unreadable_config_is_explained() {
    let dir = project("cli-no-config", &[("a.t", "x")]);
    let out = dxlint(&dir, &["--config", "nope.dx"]);
    assert_eq!(out.code, 2);
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot read"));
}

#[test]
fn nested_configs_import_their_parent() {
    let dir = project("cli-dot-dx", &[(".dx", RULES), ("sub/.dx", "import ../.dx\nrule no-shout error\n"), ("sub/a.t", "LOUD\n")]);
    let out = dxlint(&dir.join("sub"), &["--format", "jsonl"]);
    assert_eq!(out.code, 1, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).contains("\"severity\":\"error\""), "{}", stdout(&out));
}

const NESTED: &str = "import ../.dx\nrule no-shout error\n";

#[test]
fn named_files_use_their_nearest_config() {
    let dir = project("cli-nearest", &[(".dx", RULES), ("sub/.dx", NESTED), ("sub/a.t", "LOUD\n"), ("b.t", "LOUD\n")]);
    let out = dxlint(&dir, &["--format", "jsonl", "sub/a.t", "b.t"]);
    let lines = stdout(&out);
    assert_eq!(out.code, 1, "{lines}");
    assert!(lines.lines().any(|l| l.contains("\"file\":\"sub/a.t\"") && l.contains("\"severity\":\"error\"")), "{lines}");
    assert!(lines.lines().any(|l| l.contains("\"file\":\"b.t\"") && l.contains("\"severity\":\"warn\"")), "{lines}");
}

#[test]
fn naming_the_project_config_keeps_its_folder_in_the_project() {
    let dir = project("cli-named-root-config", &[(".dx", RULES), ("a.t", "LOUD\n")]);
    let out = dxlint(&dir, &["--format", "jsonl", ".dx", "a.t"]);
    let lines = stdout(&out);
    assert!(lines.lines().any(|l| l.contains("\"file\":\"a.t\"")), "{lines}");
}

#[test]
fn paths_under_a_folding_config_lint_with_the_config_it_folds_into() {
    let root = format!("{RULES}command echo \"node --version\"\n");
    let dir = project("cli-fold-named", &[(".dx", root.as_str()), ("sub/.dx", NESTED), ("sub/a.t", "LOUD\n")]);
    for (cwd, args) in [(dir.clone(), vec!["sub/a.t"]), (dir.join("sub"), vec![])] {
        let out = dxlint(&cwd, &[&["--format", "jsonl"][..], &args].concat());
        let lines = stdout(&out);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.code, 1, "{lines}{err}");
        assert!(!err.contains("only the root config"), "{err}");
        assert!(lines.lines().any(|l| l.contains("a.t") && l.contains("\"severity\":\"error\"")), "{lines}");
    }
}

#[test]
fn tools_under_a_folding_config_load_the_config_it_folds_into() {
    let root = format!("{RULES}command echo \"node --version\"\n");
    let dir = project("cli-fold-tools", &[(".dx", root.as_str()), ("sub/.dx", NESTED), ("sub/a.t", "LOUD\n")]);
    for (cwd, file) in [(dir.clone(), "sub/a.t"), (dir.join("sub"), "a.t")] {
        let eval = dxlint(&cwd, &["eval", "shout", "lower(text)", file]);
        let err = String::from_utf8_lossy(&eval.stderr);
        assert_eq!(eval.code, 0, "{err}");
        assert!(stdout(&eval).contains("=> loud"), "{}", stdout(&eval));
        let check = dxlint(&cwd, &["check"]);
        assert_eq!(check.code, 0, "{}", String::from_utf8_lossy(&check.stderr));
    }
}

#[test]
fn walks_fold_nested_configs_importing_their_parent_and_skip_other_projects() {
    let dir = project("cli-nested-fold", &[(".dx", RULES), ("sub/.dx", NESTED), ("sub/a.t", "LOUD\n"), ("other/.dx", RULES), ("other/c.t", "LOUD\n"), ("b.t", "quiet\n")]);
    let out = dxlint(&dir, &["--format", "jsonl"]);
    let lines = stdout(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    // `sub` builds on this config: linted in the same run, with its settings.
    assert_eq!(out.code, 1, "{lines}");
    assert!(lines.lines().any(|l| l.contains("\"file\":\"sub/a.t\"") && l.contains("\"severity\":\"error\"")), "{lines}");
    // `other` is a project of its own.
    assert!(!lines.contains("other/c.t"), "{lines}");
    assert!(err.contains("skipped other") && !err.contains("sub"), "{err}");
    let named = dxlint(&dir, &["--format", "jsonl", ".", "other"]);
    assert!(stdout(&named).contains("\"file\":\"other/c.t\""), "{}", stdout(&named));
    assert!(!String::from_utf8_lossy(&named.stderr).contains("skipped"), "{}", String::from_utf8_lossy(&named.stderr));
}

#[test]
fn a_named_config_stands_in_for_its_folders_config() {
    let ci = "import ./.dx\nin .t match digits /[0-9]+/ { rule ci-digits warn \"digits\" }\n";
    let dir = project("cli-named-fold", &[(".dx", RULES), ("ci.dx", ci), ("sub/.dx", NESTED), ("sub/a.t", "LOUD 12\n"),
        ("other/.dx", "lang t \"*.t\"\n"), ("other/c.t", "LOUD 12\n"), ("b.t", "LOUD\n")]);
    let found = |lines: &str, file: &str, rule: &str, severity: &str| lines.lines()
        .any(|l| l.contains(&format!("\"file\":\"{file}\"")) && l.contains(&format!("\"rule\":\"{rule}\"")) && l.contains(&format!("\"severity\":\"{severity}\"")));
    let whole = dxlint(&dir, &["--format", "jsonl", "--no-cache", "-c", "ci.dx"]);
    let lines = stdout(&whole);
    // `sub` builds on `.dx`, which `ci.dx` reads: its settings hold, the CI rule too.
    assert!(found(&lines, "sub/a.t", "no-shout", "error") && found(&lines, "sub/a.t", "ci-digits", "warn"), "{lines}");
    assert!(found(&lines, "b.t", "no-shout", "warn"), "{lines}");
    // `other` builds on nothing `ci.dx` reads: a project of its own, as without `-c`.
    assert!(!lines.contains("other/c.t"), "{lines}");
    assert!(String::from_utf8_lossy(&whole.stderr).contains("skipped other"), "{}", String::from_utf8_lossy(&whole.stderr));
    let named = dxlint(&dir, &["--format", "jsonl", "--no-cache", "-c", "ci.dx", "sub/a.t"]);
    assert!(found(&stdout(&named), "sub/a.t", "no-shout", "error"), "{}", stdout(&named));
}

#[test]
fn a_named_config_beside_the_project_config_keeps_its_own_build() {
    let root = format!("{RULES}rule no-shout off\n");
    let dir = project("cli-named-beside", &[(".dx", root.as_str()), ("ci.dx", "import ./.dx\nrule no-shout warn\n"), ("a.t", "LOUD\n")]);
    // The plain run keeps `.dx`'s compiled config in the folder's cache.
    let plain = dxlint(&dir, &["--format", "jsonl"]);
    assert!(!stdout(&plain).contains("no-shout"), "{}", stdout(&plain));
    let ci = dxlint(&dir, &["--format", "jsonl", "-c", "ci.dx"]);
    assert!(stdout(&ci).contains("\"rule\":\"no-shout\""), "{}{}", stdout(&ci), String::from_utf8_lossy(&ci.stderr));
}

#[test]
fn a_workbench_view_lints_held_files_as_it_has_them() {
    let dir = crate::config::source::normalize_path(&project("cli-workbench-view", &[(".dx", RULES), ("held.t", "quiet\n"), ("gone.t", "LOUD\n"), ("own.t", "LOUD\n")]));
    // Another thread holds `held.t` (LOUD at HEAD, edited on disk) and `gone.t` (new, not at HEAD).
    super::workbench::apply(&super::workbench::View { texts: vec![(dir.join("held.t"), "LOUD\n".into())], absent: vec![dir.join("gone.t")], ..Default::default() });
    let out = dxlint(&dir, &["--format", "jsonl", "--no-cache"]);
    let lines = stdout(&out);
    assert!(lines.contains("\"file\":\"held.t\""), "{lines}");
    assert!(!lines.contains("gone.t"), "{lines}");
}

#[test]
fn fix_moves_files_and_lints_them_on_under_their_new_name() {
    let config = r#"
lang t "*.t"
lang u "*.u"
in .t match word /[a-z]+/
in word rule moves warn "moves" fix file as re_replace(file, "\\.t$", ".u")
in .u match shout /[a-z]+/
in shout rule loud warn "loud" fix if text == "quiet" as "LOUD"
"#;
    let dir = project("cli-fix-moves", &[(".dx", config), ("a.t", "quiet"), ("b.t", "quiet"), ("b.u", "taken")]);
    let out = dxlint(&dir, &["--no-cache", "--fix"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(std::fs::read_to_string(dir.join("a.u")).unwrap(), "LOUD");
    assert!(!dir.join("a.t").exists(), "moved files leave their old path");
    assert!(err.contains("moved a.t to a.u"), "{err}");
    // `b.u` exists: `b.t` keeps its place and its text, and the run fails.
    assert_eq!(std::fs::read_to_string(dir.join("b.t")).unwrap(), "quiet");
    assert_eq!(std::fs::read_to_string(dir.join("b.u")).unwrap(), "taken");
    assert!(err.contains("b.t: cannot move it to") && out.code == 1, "{err}");
}

#[test]
fn map_reads_configs_and_files_as_the_workbench_view_has_them() {
    let dir = crate::config::source::normalize_path(&project("cli-workbench-map", &[(".dx", "import .ts\n"), ("a.ts", "class A { x = 1; }\n")]));
    // Another thread holds the config: its transform exists only in the view.
    let held = "import .ts\nin ts_class_property transform t { rewrite as \"y = 2;\" }\n";
    super::workbench::apply(&super::workbench::View { texts: vec![(dir.join(".dx"), held.into())], ..Default::default() });
    let out = dxlint(&dir, &["map", "a.ts"]);
    assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).contains("y = 2;"), "{}", stdout(&out));
}

#[test]
fn search_reads_loose_words_and_answers_the_same_from_the_cache() {
    let config = r#"
lang t "*.t"
in .t match entry /\w+ \w+ \d+/
in entry index registrations by split(text, " ")[0] as { type: split(text, " ")[1], weight: parse_number(split(text, " ")[2]) }
in entry rule noisy warn "entry"
search registration "content registrations" from registrations default
"#;
    let files =[(".dx", config), ("a.t", "Branch item 2\nBranchwork doodad 40\nWaterskin item 9\n"), ("b.t", "Bandage item 5\nBleeding status 0\n")];
    let dir = project("cli-search", &files);
    let names = |args: &[&str]| -> Vec<String> {
        let out = dxlint(&dir, &[&["--format", "jsonl", "search"][..], args].concat());
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        stdout(&out).lines().map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json")["name"].as_str().expect("name").to_owned()).collect()
    };
    // Each word finds what it can be: `reg` the search, `it` the type, `bran` the name.
    let cold = dxlint(&dir, &["search", "reg", "it", "bran"]);
    assert_eq!(cold.code, 0, "{}", String::from_utf8_lossy(&cold.stderr));
    assert!(stdout(&cold).trim().starts_with("a.t:1  Branch  registrations") && stdout(&cold).lines().count() == 1, "{}", stdout(&cold));
    // `wt` names the field an operator compares, however it is spaced.
    for query in [&["it", "wt", ">7"][..], &["it", "wt>", "7"], &["it", "wt", ">", "7"], &["it wt>7"]] {
        assert_eq!(names(query), ["Waterskin"], "{query:?}");
    }
    // `-word` / `!field op n` leave out what they would match.
    let sorted = |mut names: Vec<String>| { names.sort(); names };
    assert_eq!(sorted(names(&["--", "registration:", "-bran"])), ["Bandage", "Bleeding", "Waterskin"]);
    assert_eq!(sorted(names(&["it", "!wt", ">", "6"])), ["Bandage", "Branch"]);
    // Typing straight after a search's `prefix:` reads as after a space.
    for glued in ["registration:-bran", "registration:!bran"] {
        assert_eq!(sorted(names(&["--", glued])), ["Bandage", "Bleeding", "Waterskin"], "{glued}");
    }
    let glued = dxlint(&dir, &["--format", "jsonl", "search", "registration:wt>6"]);
    assert!(!String::from_utf8_lossy(&glued.stderr).contains("note:"), "{}", String::from_utf8_lossy(&glued.stderr));
    assert_eq!(stdout(&glued).lines().count(), 2, "{}", stdout(&glued));
    // A field nothing indexes says so instead of finding nothing silently.
    let unknown = dxlint(&dir, &["search", "it", "zz>3"]);
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("no indexed field like `zz` (fields: type, weight)"), "{}", String::from_utf8_lossy(&unknown.stderr));
    assert!(!String::from_utf8_lossy(&cold.stderr).contains("note:"));
    // A lint keeps the filings in `.dxcache`'s index: the next search opens no file it lists.
    assert_eq!(dxlint(&dir, &[]).code, 0);
    let warm = dxlint(&dir, &["--stats", "search", "reg", "it", "bran"]);
    assert_eq!(stdout(&warm), stdout(&cold));
    assert!(String::from_utf8_lossy(&warm.stderr).contains(" from the index, 0 read"), "{}", String::from_utf8_lossy(&warm.stderr));
    // An edited file is read again, alone.
    std::fs::write(dir.join("b.t"), "Bandage item 5\nBleeding status 0\nBranchlet item 1\n").expect("b.t");
    let edited = dxlint(&dir, &["--stats", "search", "branchlet"]);
    assert!(String::from_utf8_lossy(&edited.stderr).contains(", 1 read"), "{}", String::from_utf8_lossy(&edited.stderr));
    assert!(stdout(&edited).starts_with("b.t:3  Branchlet"), "{}", stdout(&edited));
    // That search kept what it read: the next one reads nothing.
    let again = dxlint(&dir, &["--stats", "search", "branchlet"]);
    assert!(String::from_utf8_lossy(&again.stderr).contains(", 0 read"), "{}", String::from_utf8_lossy(&again.stderr));
    assert_eq!(stdout(&again), stdout(&edited));
    std::fs::write(dir.join("b.t"), files[2].1).expect("b.t");
    assert_eq!(names(&["registration:"]), ["Branch", "Bandage", "Bleeding", "Waterskin", "Branchwork"]);
    assert!(stdout(&dxlint(&dir, &["search"])).contains("registration:  content registrations (from registrations) (default)"));
    // Mapping turns `index` rules off with the rest: its searches are inert there, not errors.
    let mapped = dxlint(&dir, &["map", "a.t"]);
    assert_eq!(mapped.code, 0, "{}", String::from_utf8_lossy(&mapped.stderr));
}

#[test]
fn rules_read_the_whole_index_and_relint_when_their_answer_changes() {
    let config = r#"
lang t "*.t"
in .t match use /use \w+/
in use index uses by slice(text, 4)
in .t match entry /entry \w+/
in entry rule dead-entry warn "nothing uses {slice(text, 6)}" { when count(indexed("uses", slice(text, 6))) == 0 }
"#;
    let files = [(".dx", config), ("a.t", "entry Apple\nentry Pear\n"), ("b.t", "use Apple\n")];
    let dir = project("cli-index-readers", &files);
    let lint = |args: &[&str]| {
        let out = dxlint(&dir, &[&["--stats"][..], args].concat());
        (stdout(&out), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    // Whichever file lints first, the index is whole: only Pear is unused.
    let (cold, stats) = lint(&[]);
    assert!(cold.contains("nothing uses Pear") && !cold.contains("nothing uses Apple"), "{cold}");
    let files: usize = stats.split(" files (").next().and_then(|head| head.rsplit(char::is_whitespace).next()).and_then(|n| n.parse().ok()).expect("a file count");
    // A file filing nothing changes no answer: the reader stays cached.
    std::fs::write(dir.join("c.t"), "nothing here\n").expect("c.t");
    let (same, stats) = lint(&[]);
    let problems = |out: &str| out.rsplit_once("\n\n").map_or(out, |(body, _)| body).to_owned();
    assert_eq!(problems(&same), problems(&cold));
    assert!(stats.contains(&format!("{} files ({files} from cache)", files + 1)), "{stats}");
    // Another file now uses Pear: the reader's answer changed, so it lints again.
    std::fs::write(dir.join("c.t"), "use Pear\n").expect("c.t");
    let (warm, _) = lint(&[]);
    assert!(!warm.contains("nothing uses"), "{warm}");
    assert_eq!(warm, lint(&["--no-cache"]).0);
    // The same holds linting only the reader: the whole project is indexed.
    std::fs::write(dir.join("c.t"), "nothing here\n").expect("c.t");
    let (alone, _) = lint(&["a.t"]);
    assert!(alone.contains("nothing uses Pear"), "{alone}");
}

#[test]
fn files_reading_an_index_see_it_whole_while_the_lint_files_it() {
    // a.t reads `uses` and files `leads`, b.t reads `leads` and files `uses`,
    // c.t reads nothing: whichever group lints first, each reads every filing.
    let config = r#"
lang t "*.t"
in .t match use /use \w+/
in use index uses by slice(text, 4)
in .t match lead /lead \w+/
in lead index leads by slice(text, 5)
in .t match entry /entry \w+/
in entry rule unused warn "nothing uses {slice(text, 6)}" { when count(indexed("uses", slice(text, 6))) == 0 }
in .t match want /want \w+/
in want rule unled warn "nothing leads {slice(text, 5)}" { when count(indexed("leads", slice(text, 5))) == 0 }
"#;
    let files = [(".dx", config), ("a.t", "entry Apple\nentry Kiwi\nentry Plum\nlead Pear\n"), ("b.t", "want Pear\nwant Fig\nuse Kiwi\n"), ("c.t", "use Apple\nlead Fig2\n")];
    let dir = project("cli-index-waves", &files);
    let lint = |args: &[&str]| stdout(&dxlint(&dir, args));
    let cold = lint(&["--no-cache", "--jobs", "1"]);
    let reported = |name: &str| cold.contains(&format!("nothing {name}"));
    assert!(reported("uses Plum") && reported("leads Fig"), "{cold}");
    assert!(!reported("uses Apple") && !reported("uses Kiwi") && !reported("leads Pear"), "{cold}");
    assert_eq!(cold, lint(&["--jobs", "1"]));
    assert_eq!(cold, lint(&["--jobs", "1"]), "a warm run reads the index as the cold one");
}

#[test]
fn a_filing_that_reads_another_file_files_again_when_that_file_changes() {
    let config = r#"
import .ts
lang t "*.t"
in ts_identifier index uses by if reference_kind == "import" && node always number then [text] else []
in .t match entry /entry \w+/
in entry rule dead-entry warn "nothing uses {slice(text, 6)}" { when count(indexed("uses", slice(text, 6))) == 0 }
"#;
    let files = [(".dx", config), ("tsconfig.json", "{}"), ("a.t", "entry x\n"), ("b.ts", "import { x } from \"./c\";\nx;\n"), ("c.ts", "export const x = \"s\";\n")];
    let dir = project("cli-index-reads-elsewhere", &files);
    let lint = |args: &[&str]| stdout(&dxlint(&dir, args));
    assert!(lint(&[]).contains("nothing uses x"));
    // b.ts is unchanged, but what it files read c.ts: x is a number now.
    std::fs::write(dir.join("c.ts"), "export const x = 1;\n").expect("c.ts");
    let warm = lint(&[]);
    assert!(!warm.contains("nothing uses"), "{warm}");
    assert_eq!(warm, lint(&["--no-cache"]));
}

#[test]
fn index_rules_alone_file_what_they_file_in_a_whole_lint() {
    // A whole lint builds keyword tokens for `keywords`, an index-only run
    // doesn't need them: `site_text`'s leading text reads the same in both.
    let config = r#"
import .ts
lang t "*.t"
fn lead(n) = { value defs: name_definitions(n, 'value'); value if defs == null || count(defs) == 0 then "none" else site_text(n, first(defs)).leading }
in ts_identifier index leads by if text == "E" && reference_kind != null then [if ends_with(lead(node), "enum ") then "keyword" else "spaced"] else []
in ts_keyword rule keywords info "kw" { when false }
in .t match entry /entry \w+/
in entry rule dead-entry warn "nothing leads {slice(text, 6)}" { when count(indexed("leads", slice(text, 6))) == 0 }
"#;
    let files = [(".dx", config), ("tsconfig.json", "{}"), ("a.t", "entry keyword\nentry spaced\n"), ("b.ts", "enum E { A }\nE;\n")];
    let dir = project("cli-index-whole-lint-tree", &files);
    let lint = |args: &[&str]| stdout(&dxlint(&dir, args));
    let cold = lint(&[]);
    assert!(cold.contains("nothing leads spaced") && !cold.contains("nothing leads keyword"), "{cold}");
    assert_eq!(cold, lint(&[]), "a warm run's index (from whole lints) differs from the cold one's");
    assert_eq!(cold, lint(&["--no-cache"]));
}

#[test]
fn search_leaves_out_stand_ins_only_where_a_fuller_entry_shares_their_key() {
    let config = r#"
lang t "*.t"
in .t match entry /\w+ \w+/
in entry index registrations by split(text, " ")[0] as { form: split(text, " ")[1] }
search registration "content registrations" from registrations
"#;
    let files = [(".dx", config), ("a.t", "Waterskin name\nBandage name\n"), ("b.t", "Waterskin described\n")];
    let dir = project("cli-search-yields", &files);
    let found = |dir: &Path| -> Vec<String> {
        let out = dxlint(dir, &["search", "registration:"]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        let mut found: Vec<String> = stdout(&out).lines().map(|line| line.split("  ").take(2).collect::<Vec<_>>().join(" ")).collect();
        found.sort();
        found
    };
    assert_eq!(found(&dir), ["a.t:1 Waterskin", "a.t:2 Bandage", "b.t:1 Waterskin"]);
    // A config marks bare declarations as stand-ins: Waterskin's goes, Bandage's (alone) stays.
    std::fs::write(dir.join(".dx"), format!("{config}override fn dx_search_yields(asked) = [{{ form: \"name\" }}]\n")).expect(".dx");
    assert_eq!(found(&dir), ["a.t:2 Bandage", "b.t:1 Waterskin"]);
}

#[test]
fn search_data_joins_a_commands_fields_once_and_keeps_its_run() {
    let config = r#"
lang t "*.t"
command fields "node fields.js"
in .t match entry /\w+ \w+/
in entry index registrations by split(text, " ")[0] as { kind: split(text, " ")[1], weight: 1 }
search registration "content registrations" from registrations with map(json_parse(command_text("fields", [])), (row) => { key: row.name, where: { kind: row.kind }, fields: row.fields })
"#;
    let rows = r#"[
        { "name": "Waterskin", "kind": "item", "fields": { "durability": 3, "weight": 9 } },
        { "name": "Waterskin", "kind": "doodad", "fields": { "durability": 7 } },
        { "name": "Bandage", "kind": "item", "fields": { "durability": 1 } }
    ]"#;
    let script = format!("require('fs').appendFileSync('ran', 'x'); console.log(JSON.stringify({rows}))");
    let dir = project("cli-search-data", &[(".dx", config), ("fields.js", script.as_str()),("a.t", "Waterskin item\nWaterskin doodad\nBandage item\n")]);
    let found = |query: &str| -> Vec<String> {
        let out = dxlint(&dir, &["--format", "jsonl", "search", query]);
        assert_eq!(out.code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("note:"), "{}", String::from_utf8_lossy(&out.stderr));
        stdout(&out).lines().map(|line| { let hit: serde_json::Value = serde_json::from_str(line).expect("json"); format!("{}:{}", hit["name"].as_str().expect("name"), hit["line"]) }).collect()
    };
    // `where` keeps each record to the entry of its kind.
    assert_eq!(found("registration: durability>5"), ["Waterskin:2"]);
    assert_eq!(found("registration: durability<2"), ["Bandage:3"]);
    // The entry's own fields win: its weight stays 1.
    assert!(found("registration: weight>5").is_empty());
    // The command ran once: later searches take its kept run.
    assert_eq!(std::fs::read_to_string(dir.join("ran")).expect("ran"), "x");
}

#[test]
fn suggest_serves_many_files_from_one_run_the_cache_and_only_the_asked_rule() {
    let config = r#"
lang t "*.t"
command marks "node marks.js"
in .t match shout /\b[A-Z]{3,}\b/ {
  rule no-shout warn "`{text}` is shouting" {
    suggest "Lower it" as lower(text)
  }
}
in .t match mark /mark/ {
  let out command_output(node, "marks", [])
  rule marked warn "{out.state}"
}
"#;
    let marks = "require('fs').writeFileSync('marked', '')";
    let dir = project("cli-suggest-files", &[(".dx", config), ("marks.js", marks), ("a.t", "say HELLO"), ("b.t", "say BYE mark")]);
    let stderr = |o: &Output| String::from_utf8_lossy(&o.stderr).into_owned();
    // A file the cache can't answer runs only the asked rule: `marked`'s command never starts.
    let out = dxlint(&dir, &["--no-cache", "suggest", "--rule", "no-shout", "a.t", "b.t"]);
    assert_eq!(out.code, 0, "{}", stderr(&out));
    assert_eq!(stdout(&out).matches("1. Lower it").count(), 2, "{}", stdout(&out));
    assert!(!dir.join("marked").exists());
    // After a lint, both files come from its cache, and each gets its one suggestion applied.
    dxlint(&dir, &["--jobs", "1"]);
    assert!(dir.join("marked").exists());
    let out = dxlint(&dir, &["--stats", "suggest", "--apply", "1", "a.t", "b.t"]);
    assert_eq!(out.code, 0, "{}", stderr(&out));
    assert!(stderr(&out).contains("2 files (2 from cache)"), "{}", stderr(&out));
    assert_eq!(std::fs::read_to_string(dir.join("a.t")).expect("a.t"), "say hello");
    assert_eq!(std::fs::read_to_string(dir.join("b.t")).expect("b.t"), "say bye mark");
    // A file without a match fails the call; the others are still answered.
    let out = dxlint(&dir, &["suggest", "--apply", "1", "a.t", "b.t"]);
    assert_eq!(out.code, 1, "{}", stderr(&out));
    assert!(stderr(&out).contains("no suggestions in a.t"), "{}", stderr(&out));
}

#[test]
fn named_paths_inside_each_other_lint_each_file_once() {
    let dir = project("cli-overlapping-roots", &[(".dx", RULES), ("sub/.dx", NESTED), ("sub/a.t", "LOUD\n")]);
    let out = dxlint(&dir, &["--format", "jsonl", "-c", ".dx", ".", "sub"]);
    let lines = stdout(&out);
    assert_eq!(lines.lines().filter(|l| l.contains("\"file\":\"sub/a.t\"")).count(), 1, "{lines}");
}

#[test]
fn ignored_nested_projects_are_skipped_quietly() {
    let root = format!("{RULES}\nignore \"sub\"\n");
    let dir = project("cli-nested-ignored", &[(".dx", root.as_str()), ("sub/.dx", NESTED), ("sub/a.t", "LOUD\n")]);
    let out = dxlint(&dir, &["--format", "jsonl"]);
    assert_eq!(out.code, 0, "{}", stdout(&out));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("skipped"), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn foreign_language_rules_explain_the_required_import() {
    let dir = project("cli-hint", &[(".dx", "import .ts\nrule rs-indent\n"), ("a.ts", "if (x = 1) {}\nvar y = 1;\n")]);
    let out = dxlint(&dir, &["--format", "jsonl"]);
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("comes with `import .rs`"), "{error}");
}
