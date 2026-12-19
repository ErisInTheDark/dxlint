//! Engine contracts and shared helpers. Rule and DSL behaviour lives in
//! `fixtures/engine`.

use std::path::{Path, PathBuf};

use super::{build, Diagnostic, Linter};
use crate::config::source::Disk;
use crate::config::{self, ast::Severity};

mod text_hygiene;

mod ts_naming;
mod ts_core_rules;

const LANG: &str = r#"
lang t "*.t"
match paren /\(/ until /\)/
in .t, paren {
  match paren
  match str /"/ until /"/ {
    match escape /\\./
  }
  match comment /\/\// until /$/
}
"#;

/// A linter for `rules` (no config errors allowed). Shared with other
/// modules' tests, as are `errors`, `lint` and `native_linter`.
pub(crate) fn linter(rules: &str) -> Linter {
    let src = format!("{LANG}\n{rules}");
    let built = build(config::load_text("test.dx", &src, &Disk), PathBuf::from("/root"));
    assert!(built.errors.is_empty(), "{:#?}", built.errors);
    built.linter.expect("no errors")
}

/// [`linter`] of a real directory, for what touches its `.dxcache`.
pub(crate) fn linter_at(root: &Path, rules: &str) -> Linter {
    let src = format!("{LANG}\n{rules}");
    build(config::load_text("test.dx", &src, &Disk), root.to_path_buf()).linter.expect("no errors")
}

pub(crate) fn errors(rules: &str) -> Vec<String> {
    let src = format!("{LANG}\n{rules}");
    build(config::load_text("test.dx", &src, &Disk), PathBuf::from("/root"))
        .errors
        .into_iter()
        .map(|e| format!("{} {}", e.message, e.notes.join(" ")))
        .collect()
}

pub(crate) fn lint(l: &Linter, text: &str) -> Vec<Diagnostic> {
    l.lint(Path::new("/root/file.t"), text)
}

#[test]
fn fix_application_counts_only_changed_matches() {
    let l = linter(r#"
        in .t, paren match param name:/\w+/ /\s*:\s*/ ty:/\w+/ {
          rule colon warn "one space after `:`" fix as "{name}: {ty}"
        }
    "#);
    let text = "(a:int, b: int, c  :  int)";
    let fixed = l.fix(Path::new("/root/file.t"), text, super::Moves::Follow);
    assert_eq!(fixed.applied, 2);
}

#[test]
fn highlights_colour_only_when_asked_and_inner_ones_win() {
    let l = linter(r#"
        in .t match word /\b[a-z]+\b/
        in word highlight words variable { when text != "skip" }
        in str highlight strings string
        in escape highlight escapes keyword
    "#);
    let text = r#"abc "a\nb" skip"#;
    assert!(lint(&l, text).is_empty(), "linting never runs highlights");
    let found: Vec<(usize, usize, String)> = l.highlights(Path::new("/root/file.t"), text).into_iter().map(|h| (h.start, h.end, h.token_type)).collect();
    let at = |start, end, token_type: &str| (start, end, token_type.to_owned());
    assert_eq!(found, [at(0, 3, "variable"), at(4, 6, "string"), at(6, 8, "keyword"), at(8, 10, "string")]);
    assert!(errors("in str highlight strings strng").iter().any(|e| e.contains("`strng` is not a token type")));
}

#[test]
fn hovers_describe_only_when_asked_and_the_innermost_wins() {
    let l = linter(r#"
        in .t match word /\b[a-z]+\b/
        in word hover words as "word `{text}`" { when text != "skip" }
        in str hover strings as "a string"
    "#);
    let text = r#"abc "a\nb" skip"#;
    assert!(lint(&l, text).is_empty(), "linting never runs hovers");
    let at = |offset| l.hover(Path::new("/root/file.t"), text, offset);
    assert_eq!(at(1).as_deref(), Some("word `abc`"));
    assert_eq!(at(5).as_deref(), Some("a string"));
    assert_eq!(at(3), Some("word `abc`".to_string()), "an end offset still touches it");
    assert_eq!(at(12), None, "`skip` has no hover");
    assert!(errors("in str hover strings warn \"x\"").iter().any(|e| e.contains("a hover is")));
}

#[test]
fn lenses_and_inlays_give_their_parts_only_when_asked() {
    let l = linter(r#"
        in .t match word /\b[a-z]+\b/
        in word lens names after as [{ text: "see {text}", at: { file: "/root/b.t", offset: 1, end: 2 } }, "plain"] { when text != "skip" }
        in word inlay kinds end as ": word"
    "#);
    let text = "abc skip";
    assert!(lint(&l, text).is_empty(), "linting never runs lenses or inlays");
    let lenses = l.shown(Path::new("/root/file.t"), text, true);
    assert_eq!(lenses.len(), 1);
    assert_eq!((lenses[0].place.as_str(), lenses[0].start, lenses[0].end), ("after", 0, 3));
    assert_eq!(lenses[0].parts, serde_json::json!([{ "text": "see abc", "at": { "file": "/root/b.t", "offset": 1, "end": 2 } }, "plain"]));
    let inlays = l.shown(Path::new("/root/file.t"), text, false);
    assert_eq!(inlays.iter().map(|s| (s.place.as_str(), s.end, s.parts.clone())).collect::<Vec<_>>(), [("end", 3, serde_json::json!(": word")), ("end", 8, serde_json::json!(": word"))]);
    assert!(errors("in word lens names beside as \"x\"").iter().any(|e| e.contains("expected `before` or `after`")));
}

#[test]
fn indexed_reads_what_the_asker_filed_and_lints_read_the_whole_index() {
    use crate::expr::protocol::{install, Host};
    use crate::expr::Value;
    struct Filings(Vec<(String, String, serde_json::Value)>);
    impl Host for Filings {
        fn map_file(&mut self, _: &str, _: &str) -> Result<Value<'static>, String> { Err("no".into()) }
        fn config_identity(&mut self, _: &str) -> Result<Value<'static>, String> { Err("no".into()) }
        fn config_files(&mut self, _: &str) -> Result<Value<'static>, String> { Err("no".into()) }
        fn indexed(&mut self, name: &str, key: &str) -> Result<Value<'static>, String> {
            let found: Vec<serde_json::Value> = self.0.iter().filter(|(n, k, _)| n == name && k == key).map(|(_, _, e)| e.clone()).collect();
            Ok(crate::expr::json::from_json(&serde_json::Value::Array(found)))
        }
    }
    let l = linter(r#"
        in .t match word /\b[a-z]+\b/
        in word index words by [text, "all"] as "w:{text}"
        in word lens related before as map(indexed("words", text), e => { text: e.label, at: e })
        in word inlay counted end as count(indexed("words", "all"))
        fn all_words() = count(indexed("words", "all"))
        in word rule linting warn "{all_words()}"
    "#);
    let other = Path::new("/root/other.t");
    let filed = l.run().linted(other, "abc def").filed;
    assert_eq!(filed.iter().map(|f| (f.keys.clone(), f.label.clone(), f.start)).collect::<Vec<_>>(), [
        (vec!["abc".to_string(), "all".to_string()], serde_json::json!("w:abc"), 0),
        (vec!["def".to_string(), "all".to_string()], serde_json::json!("w:def"), 4),
    ]);
    let entries = filed.iter().flat_map(|f| f.keys.iter().map(move |k| (f.index.clone(), k.clone(),
        serde_json::json!({ "file": "/root/other.t", "offset": f.start, "end": f.end, "label": f.label })))).collect();
    let _host = install(Box::new(Filings(entries)));
    let lenses = l.shown(Path::new("/root/file.t"), "abc", true);
    assert_eq!(lenses[0].parts, serde_json::json!([{ "text": "w:abc", "at": { "file": "/root/other.t", "offset": 0, "end": 3, "label": "w:abc" } }]));
    assert_eq!(l.shown(Path::new("/root/file.t"), "abc", false)[0].parts, serde_json::json!(2));
    drop(_host);
    assert!(l.reads_index, "a rule's helper calls `indexed`");
    let linted = lint(&l, "abc");
    assert!(linted.iter().any(|d| d.rule == "linting" && d.message.contains("once the project is indexed")), "{linted:?}");
    assert!(!linted.iter().any(|d| d.rule == "words"), "filings are never problems: {linted:?}");
    // With the whole index set, lints read it and note what they read.
    use super::{reads, Filed};
    let index =|filed: &[Filed]| crate::engine::index_answers::IndexAnswers::of(Path::new("/root"), [(other, filed)]);
    l.set_index(index(&filed));
    let (linted, reads) = reads::track(|| lint(&l, "abc"));
    assert!(linted.iter().any(|d| d.rule == "linting" && d.message == "2"), "{linted:?}");
    assert!(reads.deps.iter().any(|dep| matches!(dep, reads::Dep::Indexed(read) if &*read.key == "all")), "{:?}", reads.deps);
    assert!(l.index_holds(&reads));
    // Another file filing under the key changes the answer: the read breaks.
    l.set_index(index(&filed[..1]));
    assert!(!l.index_holds(&reads));
}

#[test]
fn searches_name_index_rules_that_are_on_once_each() {
    let index = "in .t match word /\\b[a-z]+\\b/\nin word index words by text\n";
    let fine = errors(&format!("{index}search w \"words\" from words\n"));
    assert!(fine.is_empty(), "{fine:?}");
    assert!(errors(&format!("{index}search w \"words\" from nope\n")).iter().any(|e| e.contains("no `index` rule `nope` is on")));
    assert!(errors(&format!("{index}search w \"a\" from words\nsearch w \"b\" from words\n")).iter().any(|e| e.contains("search `w` is already declared")));
    assert!(errors(&format!("{index}search w \"a\" from words default\nsearch v \"b\" from words\n")).is_empty());
    assert!(errors(&format!("{index}search w \"a\" from words default\nsearch v \"b\" from words default\n")).iter().any(|e| e.contains("only one search is the default")));
}

#[test]
fn index_rules_reading_the_index_fail_to_build() {
    let base = "in .t match word /\\b[a-z]+\\b/\nin word index words by text\n";
    let direct = errors(&format!("{base}in word index counted by text as count(indexed(\"words\", text))\n"));
    assert!(direct.iter().any(|e| e.contains("index `counted` reads `indexed(...)`")), "{direct:?}");
    let helped = errors(&format!("{base}fn uses(n) = count(indexed(\"words\", n.text))\nin word index counted by text as uses(node)\n"));
    assert!(helped.iter().any(|e| e.contains("index `counted` reads `indexed(...)`")), "{helped:?}");
    let reader = errors(&format!("{base}in word rule lone info \"lone\" {{ when count(indexed(\"words\", text)) == 1 }}\n"));
    assert!(reader.is_empty(), "{reader:?}");
}

#[test]
fn filings_outlive_suppressions_and_the_cache() {
    let root = std::env::temp_dir().join("dxlint-engine-tests").join("filings");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("tmp dir");
    let l = linter_at(&root, r#"
        in .t match word /\b[a-z]+\b/
        in word index words by text as { size: len(text) }
        in word rule loud warn "word"
    "#);
    let path = root.join("a.t");
    let text = "// dxlint-ignore-file\nabc";
    let (linted, reads) = l.lint_tracked(&path, text);
    assert!(linted.diags.is_empty(), "the file suppresses its problems: {:?}", linted.diags);
    let keys = |filed: &[super::Filed]| filed.iter().flat_map(|f| f.keys.clone()).collect::<Vec<_>>();
    assert!(keys(&linted.filed).contains(&"abc".to_string()), "{:?}", linted.filed);
    let cache = super::cache::Cache::open(&l);
    cache.store(&l, "a.t", text, &linted, reads.into());
    cache.save(false).expect("save");
    let saved = super::cache::Cache::open(&l).lookup(&l, "a.t", text).expect("kept");
    assert_eq!(keys(&saved.filed), keys(&linted.filed));
    assert_eq!(saved.filed.iter().find(|f| f.keys == ["abc"]).map(|f| f.label.clone()), Some(serde_json::json!({ "size": 3 })));
    assert!(saved.diags.is_empty());
}

#[test]
fn std_names_up_to_seven_and_places_lenses_per_editor() {
    use crate::expr::protocol::{install, Host};
    use crate::expr::{json, Ctx, Value};
    struct Many(usize);
    impl Host for Many {
        fn map_file(&mut self, _: &str, _: &str) -> Result<Value<'static>, String> { Err("no".into()) }
        fn config_identity(&mut self, _: &str) -> Result<Value<'static>, String> { Err("no".into()) }
        fn config_files(&mut self, _: &str) -> Result<Value<'static>, String> { Err("no".into()) }
        fn indexed(&mut self, _: &str, _: &str) -> Result<Value<'static>, String> {
            Ok(json::from_json(&serde_json::Value::Array((0..self.0).map(|i| serde_json::json!({ "file": "/root/a.t", "offset": i, "end": i + 1, "label": format!("n{i}") })).collect())))
        }
    }
    // Real configs have it through their prelude (`import .dx`).
    let l = linter(r#"
        import .dx/editor
        in .t match word /\b[a-z]+\b/
        in word lens related after as editor_lens_names("Also:", indexed("w", text))
    "#);
    let names = |n: usize| {
        let _host = install(Box::new(Many(n)));
        l.shown(Path::new("/root/file.t"), "abc", true).remove(0).parts
    };
    let texts = |parts: serde_json::Value| parts.as_array().expect("parts").iter().map(|p| p["text"].as_str().expect("text").to_owned()).collect::<Vec<_>>();
    assert_eq!(texts(names(7)), ["Also:", "n0", "n1", "n2", "n3", "n4", "n5", "n6"]);
    let eight = names(8);
    assert_eq!(texts(eight.clone()), ["Also:", "n0", "n1", "n2", "n3", "n4", "3 more"]);
    assert_eq!(eight[6]["peek"].as_array().map(Vec::len), Some(3));
    let method = crate::config::ast::Protocol::function_name("dxlint_editor", "lens/line");
    let line = |client: &str, place: &str| Ctx::call_static(&l.grammar, &method, vec![json::from_json(&serde_json::json!({ "client": client, "place": place, "line": 4, "last": 9 }))]).expect("std method").num().expect("number");
    assert_eq!((line("Visual Studio Code", "after"), line("Visual Studio Code", "before"), line("other", "after")), (5.0, 4.0, 4.0));
}

#[test]
fn context_blocks_preserve_message_severity() {
    let l = linter(r#"
        in .t {
          match kw /\bkw\b/ {
            rule kw-rule info "keyword"
            match kw_tail /!/
          }
          match brk /\[/ until /\]/ {
            match word /\w+/ {
              rule words warn "{text} in {kind_name(parent)}"
            }
          }
        }
        in kw_tail rule tails warn "tail"
    "#);
    let diags = lint(&l, "kw [a] x");
    assert_eq!(diags[0].severity, Severity::Info);
}

#[test]
fn big_files_report_the_same_when_their_rules_run_in_groups() {
    let mut l = native_linter("rule es-semi\nrule es-comma-spacing\nrule es-keyword-spacing\nrule es-no-unused-vars\nrule es-prefer-const\nrule es-eqeqeq\nrule es-indent-binary-ops");
    let text = (0..300).map(|i| format!("let a{i} = f(1 ,2)\nif(a{i} == 1){{ return }}\n")).collect::<String>();
    let path = Path::new("/root/big.ts");
    l.split_at = usize::MAX;
    let together = l.lint(path, &text);
    l.split_at = 1;
    assert!(together.len() > 300, "{}", together.len());
    for jobs in [1, 2, 4] {
        l.set_rule_jobs(jobs);
        let active = vec![true; l.rules.len()];
        assert_eq!(l.rule_groups(&active, text.len(), jobs).len(), jobs);
        let split = l.lint(path, &text);
        assert_eq!(together.iter().map(|d| (d.start, d.end, &d.rule, &d.message)).collect::<Vec<_>>(), split.iter().map(|d| (d.start, d.end, &d.rule, &d.message)).collect::<Vec<_>>());
    }
}

#[test]
fn name_classes_must_be_declared_or_opened_somewhere() {
    let errors = errors(r#"
        in paren {
          scope block
          declares value x in nearest blok
          resolves valeu
        }
    "#);
    assert!(errors.iter().any(|e| e.contains("no layer opens a scope of class `blok`")), "{errors:?}");
    assert!(errors.iter().any(|e| e.contains("nothing declares class `valeu`")), "{errors:?}");
    assert!(errors.iter().any(|e| e.contains("no layer has a field or attribute `x`")), "{errors:?}");
}

#[test]
fn failed_fix_conditions_produce_no_fix() {
    let l = linter(r#"
        in .t match word /[a-z]+/
        in word rule up warn "up" { fix if text == "a" as "X" }
    "#);
    let diags = lint(&l, "a b");
    assert_eq!(diags.iter().map(|d| d.fix.is_some()).collect::<Vec<_>>(), vec![true, false]);
}

#[test]
fn opener_indentation_is_corrected_in_one_fix_pass() {
    let l = linter(r#"
        in .t, paren layer lines match line /^[ \t]*\S/ {
          @macro level (if !indented then "" else if indent_closes then indent_anchor else indent_anchor "  ")
          rule ind warn "indent" {
            indent in paren
            when slice(text, 0, -1) != @level
            fix as @level slice(text, -1)
          }
        }
    "#);
    // Only the over-indented opener is wrong: its lines are right relative to
    // where it belongs, so they are not reported, and one pass fixes it all.
    let text = "x (\n    a (\n    b\n  )\n)";
    let diags = lint(&l, text);
    assert_eq!(super::apply_fixes(text, &diags).text, "x (\n  a (\n    b\n  )\n)");
}

#[test]
fn importers_stay_valid_while_edits_stay_inside_annotated_bodies() {
    use super::reads::{drop_buffer, set_buffer};
    let l = native_linter("in ts_call rule typed info \"{if node always number then 'number' else 'other'}\"");
    let (a, signature, inferred) = (Path::new("/root/opaque-a.ts"), Path::new("/root/opaque-b.ts"), Path::new("/root/opaque-c.ts"));
    let source = |f: &str, g: &str| format!("export function f(): number {{ {f} }}\nexport function g() {{ {g} }}\n");
    // No default libraries: calls need a known program, nothing more.
    let config = Path::new("/root/tsconfig.json");
    set_buffer(config, r#"{ "compilerOptions": { "lib": [] } }"#);
    set_buffer(a, &source("return 1;", "return 1;"));
    let importers = [(signature, "import { f } from \"./opaque-a\";\nf();\n"), (inferred, "import { g } from \"./opaque-a\";\ng();\n")];
    for (path, text) in importers { set_buffer(path, text) }
    let reads: Vec<_> = importers.iter().map(|&(path, text)| {
        let (linted, reads) = l.lint_tracked(path, text);
        assert_eq!(linted.diags.iter().map(|d| d.message.as_str()).collect::<Vec<_>>(), ["number"], "{}", path.display());
        reads
    }).collect();
    // `f`'s body is behind its declared return type: nobody read it.
    set_buffer(a, &source("return 2;", "return 1;"));
    let stale = l.invalidate(&[a.to_owned()]);
    assert!(reads.iter().all(|reads| !l.is_stale(&stale, reads)));
    // `g`'s body is what its callers' type comes from.
    set_buffer(a, &source("return 1;", "return \"1\";"));
    assert!(l.is_stale(&l.invalidate(&[a.to_owned()]), &reads[1]));
    // A `}` typed inside `f`'s body ends it early: what follows is
    // top-level now (here another `f`), though the text around the old
    // body still matches.
    set_buffer(a, &source("return 2; } export function f(): string { return \"\";", "return 1;"));
    assert!(l.is_stale(&l.invalidate(&[a.to_owned()]), &reads[0]));
    for path in [config, a, signature, inferred] { drop_buffer(path) }
}

/// A program's files bring in what their leading references name, rooted
/// paths included; one rooted reference leaves the relative ones working.
#[test]
fn rooted_reference_paths_bring_in_their_globals() {
    use super::reads::{drop_buffer, set_buffer};
    let l = native_linter("in ts_call rule typed info \"{if node always number then 'number' else 'other'}\"");
    let (config, user, rooted, near) = (Path::new("/refs/tsconfig.json"), Path::new("/refs/user.ts"), Path::new("/elsewhere/rooted.d.ts"), Path::new("/refs/near.d.ts"));
    set_buffer(config, r#"{ "compilerOptions": { "lib": [] }, "files": ["user.ts"] }"#);
    set_buffer(rooted, "declare function rooted(): number;\n");
    set_buffer(near, "declare function near(): number;\n");
    let text = "/// <reference path=\"/elsewhere/rooted.d.ts\" />\n/// <reference path=\"./near.d.ts\" />\nrooted();\nnear();\nexport {};\n";
    set_buffer(user, text);
    assert_eq!(l.lint(user, text).iter().map(|d| d.message.as_str()).collect::<Vec<_>>(), ["number", "number"]);
    for path in [config, user, rooted, near] { drop_buffer(path) }
}

#[test]
fn new_files_break_only_lookups_they_could_answer() {
    use super::reads::{drop_buffer, set_buffer};
    let l = native_linter("in ts_call rule typed info \"{if node always number then 'number' else 'other'}\"");
    let (config, user, module, script) = (Path::new("/listing/tsconfig.json"), Path::new("/listing/user.ts"), Path::new("/listing/module.ts"), Path::new("/listing/script.ts"));
    set_buffer(config, r#"{ "compilerOptions": { "lib": [] } }"#);
    let text = "export const y = g();\n";
    set_buffer(user, text);
    let (linted, reads) = l.lint_tracked(user, text);
    assert_eq!(linted.diags.iter().map(|d| d.message.as_str()).collect::<Vec<_>>(), ["other"]);
    // A new module joins the program but declares no global `g`.
    set_buffer(module, "export const unrelated = 1;\n");
    assert!(!l.is_stale(&l.invalidate(&[module.to_owned()]), &reads));
    // A new script declares it.
    set_buffer(script, "declare function g(): number;\n");
    assert!(l.is_stale(&l.invalidate(&[script.to_owned()]), &reads));
    assert_eq!(l.lint(user, text).iter().map(|d| d.message.as_str()).collect::<Vec<_>>(), ["number"]);
    for path in [config, user, module, script] { drop_buffer(path) }
}

#[test]
fn editor_runs_see_globals_another_file_starts_declaring() {
    use super::reads::{drop_buffer, set_buffer};
    let l = native_linter("in ts_call rule typed info \"{if node always number then 'number' else 'other'}\"");
    let (config, user, script) = (Path::new("/survey/tsconfig.json"), Path::new("/survey/user.ts"), Path::new("/survey/script.ts"));
    set_buffer(config, r#"{ "compilerOptions": { "lib": [] } }"#);
    let text = "export const y = g();\n";
    set_buffer(user, text);
    set_buffer(script, "declare function h(): number;\n");
    let messages = |diags: Vec<Diagnostic>| diags.into_iter().map(|d| d.message).collect::<Vec<_>>();
    let run = l.run_after(None);
    assert_eq!(messages(run.lint(user, text)), ["other"]);
    let carried = run.carried();
    set_buffer(script, "declare function h(): number;\ndeclare function g(): number;\n");
    l.invalidate(&[script.to_owned()]);
    let run = l.run_after(Some(carried));
    assert_eq!(messages(run.lint(user, text)), ["number"]);
    for path in [config, user, script] { drop_buffer(path) }
}

#[test]
fn changes_only_matter_where_a_kept_read_could_see_them() {
    use super::reads::{drop_buffer, set_buffer};
    let l = native_linter("in ts_call rule typed info \"{if node always number then 'number' else 'other'}\"");
    let (config, user, script) = (Path::new("/seen/tsconfig.json"), Path::new("/seen/user.ts"), Path::new("/seen/script.ts"));
    set_buffer(config, r#"{ "compilerOptions": { "lib": [] } }"#);
    let text = "export const y = g();\n";
    set_buffer(user, text);
    set_buffer(script, "declare function g(): number;\n");
    let (_, reads) = l.lint_tracked(user, text);
    let sees = |path: &str, edited: bool| l.could_see(&[PathBuf::from(path)], &[edited], std::iter::once(&reads)).is_some();
    // Build output elsewhere: nothing the lint read is there.
    assert!(!sees("/elsewhere/out/build.js", false));
    // The script the global came from, edited, and a file joining the program.
    assert!(sees("/seen/script.ts", true));
    assert!(sees("/seen/new.ts", false));
    // A file of the program's folder that nothing read, edited.
    assert!(!sees("/seen/notes.md", true));
    for path in [config, user, script] { drop_buffer(path) }
}

#[test]
fn global_lookups_read_only_the_name_they_found() {
    use super::reads::{drop_buffer, set_buffer};
    let l = native_linter("in ts_call rule typed info \"{if node always number then 'number' else 'other'}\"");
    let (config, user, script, module) = (Path::new("/found/tsconfig.json"), Path::new("/found/user.ts"), Path::new("/found/script.ts"), Path::new("/found/module.ts"));
    set_buffer(config, r#"{ "compilerOptions": { "lib": [] } }"#);
    let text = "export const y = g();\n";
    set_buffer(user, text);
    set_buffer(script, "declare function g(): number;\n");
    // Declares a `g` too, but as a module: not a global.
    set_buffer(module, "export const first = 1;\nexport function g(): string { return \"\"; }\n");
    let (linted, reads) = l.lint_tracked(user, text);
    assert_eq!(linted.diags.iter().map(|d| d.message.as_str()).collect::<Vec<_>>(), ["number"]);
    // Anything else the module gains changes nothing the lookup read.
    set_buffer(module, "export const first = 1;\nexport function g(): string { return \"\"; }\nexport const other = 1;\n");
    assert!(!l.is_stale(&l.invalidate(&[module.to_owned()]), &reads));
    // Without its exports it is a script: its `g` joins the global one.
    set_buffer(module, "const first = 1;\nfunction g(): string { return \"\"; }\n");
    assert!(l.is_stale(&l.invalidate(&[module.to_owned()]), &reads));
    for path in [config, user, script, module] { drop_buffer(path) }
}

#[test]
fn editor_lints_after_an_edit_inside_one_body_match_fresh_lints() {
    use super::reads::{drop_buffer, set_buffer};
    let l = native_linter("in ts_call rule typed info \"{if node always number then 'number' else 'other'}\"");
    let path = Path::new("/root/carried.ts");
    let config = Path::new("/root/tsconfig.json");
    set_buffer(config, r#"{ "compilerOptions": { "lib": [] } }"#);
    let text = |body: &str| format!(
        "function one(): number {{ return 1; }}\nexport class A {{\n  run(): number {{ {body} }}\n  other(): number {{ return one(); }}\n}}\nconst x = one();\n");
    let edits = ["return one();", "return (one());", "const s = \"1\"; return one() + s.length;", "return one();"];
    let mut carried = None;
    for body in edits {
        let source = text(body);
        set_buffer(path, &source);
        l.invalidate(&[path.to_owned()]);
        let run = l.run_after(carried.take());
        let found = run.lint(path, &source);
        carried = Some(run.carried());
        let fresh = l.lint(path, &source);
        let key = |d: &Diagnostic| (d.start, d.end, d.message.clone());
        assert_eq!(found.iter().map(key).collect::<Vec<_>>(), fresh.iter().map(key).collect::<Vec<_>>(), "after editing to {body}");
    }
    for p in [config, path] { drop_buffer(p) }
}

/// This process's CPU time so far (user + kernel), for timing probes on a
/// busy machine.
#[cfg(windows)]
fn process_cpu() -> std::time::Duration {
    #[repr(C)]
    #[derive(Default)]
    struct FileTime { low: u32, high: u32 }
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(process: isize, creation: *mut FileTime, exit: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
    }
    let (mut creation, mut exit, mut kernel, mut user) = Default::default();
    // SAFETY: plain out-parameters of this process's times.
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut creation, &mut exit, &mut kernel, &mut user) };
    let ticks = |t: &FileTime| (u64::from(t.high) << 32) | u64::from(t.low);
    std::time::Duration::from_nanos((ticks(&kernel) + ticks(&user)) * 100)
}

#[cfg(not(windows))]
fn process_cpu() -> std::time::Duration {
    std::time::Duration::ZERO
}

/// `DXLINT_EDITOR_PROBE=<project>|<file>|<text>|<replacement>`: the
/// editor's carried lints of a real file, edit and revert, against fresh
/// lints.
#[test]
#[ignore = "needs a real project"]
fn editor_probe() {
    let Ok(spec) = std::env::var("DXLINT_EDITOR_PROBE") else { return };
    let parts: Vec<&str> = spec.split('|').collect();
    let (root, file, from, to) = (PathBuf::from(parts[0]), PathBuf::from(parts[0]).join(parts[1]), parts[2], parts[3]);
    let loaded = config::load_text(".dx", &std::fs::read_to_string(root.join(".dx")).unwrap(), &Disk);
    let mut l = build(loaded, root.clone()).linter.unwrap();
    let profiled = std::env::var_os("DXLINT_PROBE_PROFILE").is_some();
    if profiled { l.enable_profile() }
    let original = std::fs::read_to_string(&file).unwrap();
    // `DXLINT_PROBE_AUTO=<n>`: n edits spread over the file, each from the
    // original. `DXLINT_PROBE_KIND`: `body` (a local's or a returned value
    // replaced by `undefined as any`), `signature` (a method gains a first
    // parameter), `member` (a field declared before a method), `enter` (a
    // blank line before a statement), `delete` (a statement removed).
    let auto: usize = std::env::var("DXLINT_PROBE_AUTO").ok().and_then(|n| n.parse().ok()).unwrap_or(0);
    let kind = std::env::var("DXLINT_PROBE_KIND").unwrap_or_else(|_| "body".into());
    let mut texts = vec![original.clone()];
    if auto > 0 {
        let lines: Vec<&str> = original.lines().collect();
        let statement = |line: &str| {
            let trimmed = line.trim_start();
            line.starts_with("\t\t") && trimmed.ends_with(';') && (trimmed.starts_with("const ") && trimmed.contains(" = ") || trimmed.starts_with("return ") && trimmed.len() > 8)
        };
        let method = |line: &str| line.starts_with("\tpublic ") && line.ends_with(" {") && line.contains('(');
        let candidates: Vec<usize> = (0..lines.len()).filter(|&i| match kind.as_str() {
            "signature" | "member" => method(lines[i]),
            _ => statement(lines[i]),
        }).collect();
        for k in 0..auto.min(candidates.len()) {
            let at = candidates[k * candidates.len() / auto.min(candidates.len())];
            let line = lines[at];
            let indent = &line[..line.len() - line.trim_start().len()];
            // Line endings stay as they are: only this line changes.
            let edited: String = original.split_inclusive('\n').enumerate().map(|(i, piece)| {
                if i != at { return piece.to_owned() }
                let ending = &piece[line.len()..];
                match kind.as_str() {
                    "signature" => {
                        let open = line.find('(').unwrap();
                        let parameter = if line[open + 1..].starts_with(')') { "probe?: number" } else { "probe?: number, " };
                        format!("{}{parameter}{}{ending}", &line[..=open], &line[open + 1..])
                    }
                    "member" => format!("\tprivate probeField{k} = 1;{ending}{piece}"),
                    "enter" => format!("{ending}{piece}"),
                    "delete" => String::new(),
                    _ if line.trim_start().starts_with("return ") => format!("{indent}return undefined as any;{ending}"),
                    _ => format!("{} = undefined as any;{ending}", &line[..line.find(" = ").unwrap()]),
                }
            }).collect();
            texts.push(edited);
            texts.push(original.clone());
        }
    } else {
        let edited = original.replacen(from, to, 1);
        let rounds: usize = std::env::var("DXLINT_PROBE_ROUNDS").ok().and_then(|n| n.parse().ok()).unwrap_or(4);
        texts = (0..rounds).map(|i| if i % 2 == 0 { original.clone() } else { edited.clone() }).collect();
    }
    let mut carried = None;
    // `DXLINT_SAMPLE`: samples every round but the first (cold) one.
    let mut sampler = None;
    for (round, source) in texts.iter().enumerate() {
        if round == usize::from(std::env::var_os("DXLINT_PROBE_COLD").is_none()) { sampler = Some(crate::sampler::start_from_env()) }
        super::reads::set_buffer(&file, source);
        l.invalidate(&[file.clone()]);
        let started = std::time::Instant::now();
        let cpu = process_cpu();
        let run = l.run_after(carried.take());
        let found = run.lint(&file, source);
        carried = Some(run.carried());
        let took = started.elapsed();
        let cpu = process_cpu() - cpu;
        if std::env::var_os("DXLINT_PROBE_NO_FRESH").is_some() {
            eprintln!("round {round}: {took:?} (cpu {cpu:?})");
            if let Some(p) = l.profile.as_ref().filter(|_| profiled) {
                let mut rules: Vec<(u64, &str)> = l.rules.iter().enumerate()
                    .map(|(i, r)| (p.rule_nanos[i].swap(0, std::sync::atomic::Ordering::Relaxed), r.name.as_str())).filter(|(n, _)| *n > 0).collect();
                rules.sort_by_key(|r| std::cmp::Reverse(r.0));
                for (nanos, name) in rules.iter().take(8) { eprintln!("  {:>8.1} ms {name}", *nanos as f64 / 1e6) }
            }
            continue;
        }
        let fresh = l.lint(&file, source);
        let key = |d: &Diagnostic| format!("{}:{} {}", d.rule, d.start, d.message);
        let (a, b): (Vec<_>, Vec<_>) = (found.iter().map(key).collect(), fresh.iter().map(key).collect());
        eprintln!("round {round}: {took:?} (cpu {cpu:?}), {} problems, same: {}", a.len(), a == b);
        for line in a.iter().filter(|line| !b.contains(line)) { eprintln!("  EXTRA {line}") }
        for line in b.iter().filter(|line| !a.contains(line)) { eprintln!("  MISSING {line}") }
    }
    drop(sampler);
    super::reads::drop_buffer(&file);
}

/// `rules` after `import .ts`; lint with `l.lint(Path::new("/root/file.ts"), text)`.
pub(crate) fn native_linter(rules: &str) -> Linter {
    let src = format!("import .ts\n{rules}");
    let built = build(config::load_text("test.dx", &src, &Disk), PathBuf::from("/root"));
    assert!(built.errors.is_empty(), "{:#?}", built.errors);
    built.linter.expect("no errors")
}

/// std's TypeScript highlights colour keywords, not names that read like
/// them; a template's text, not its `${}` code; `await`'s word, not its operand.
#[test]
fn std_ts_highlights_colour_syntax_not_names() {
    let l = native_linter("rule ts-highlight-*");
    let text = "let type = `a${type}b`;\nasync function f() { await type; }\nfor (const k of [\"x\" in type]) {}\n";
    let found: Vec<(&str, String)> = l.highlights(Path::new("/root/file.ts"), text).into_iter()
        .map(|h| (&text[h.start..h.end], h.token_type)).collect();
    let has = |part: &str, token_type: &str| found.iter().any(|(p, t)| *p == part && t == token_type);
    assert!(has("let", "storage.type") && has("async", "storage.modifier") && has("function", "storage.type"), "{found:?}");
    assert!(has("of", "keyword.control") && has("in", "keyword.operator.expression"), "a loop's `of`, an operator's `in`: {found:?}");
    assert!(has("await", "keyword.control") && has("`a${", "string.template") && has("}b`", "string.template"), "{found:?}");
    assert!(has("f", "entity.name.function"), "{found:?}");
    assert!(found.iter().filter(|(part, _)| *part == "type").all(|(_, t)| t == "variable.other"), "a name is no keyword: {found:?}");
}

/// Of two highlights covering exactly the same text, the later definition
/// wins: a project recolours a word std already colours.
#[test]
fn a_later_highlight_recolours_the_same_text() {
    let l = native_linter("rule ts-highlight-*\nin ts_keyword highlight mine keyword.operator.expression { when text == \"readonly\" }");
    let text = "class A { readonly x = 1; static y = 2; }\n";
    let found: Vec<(&str, String)> = l.highlights(Path::new("/root/file.ts"), text).into_iter()
        .map(|h| (&text[h.start..h.end], h.token_type)).collect();
    assert!(found.contains(&("readonly", "keyword.operator.expression".to_owned())), "{found:?}");
    assert!(found.contains(&("static", "storage.modifier".to_owned())), "{found:?}");
}

#[test]
fn native_layers_cannot_be_redefined_as_patterns() {
    let src = "import .ts\nmatch ts_if /y/\nin ts_call let text 1\n";
    let errors: Vec<String> = build(config::load_text("test.dx", src, &Disk), PathBuf::from("/root"))
        .errors
        .into_iter()
        .map(|e| e.message)
        .collect();
    assert_eq!(errors.len(), 2, "{errors:#?}");
    assert!(errors[0].contains("already a matcher") && errors[1].contains("built-in"), "{errors:#?}");
}

#[test]
fn broken_parts_leave_the_rest_linting() {
    let src = format!(
        r#"{LANG}
        in .t match bad /x/ nope
        in .t match w /W/
        in w rule works warn "x"
        in missing rule broken warn "x"
        in w rule half-written warn "x" fix lower(text)
        rule works {{ set nope 1 }}
        rule broken error
        rule half-written error
    "#
    );
    let built = build(config::load_text("test.dx", &src, &Disk), PathBuf::from("/root"));
    // Settings for broken rules add no errors of their own, and a rule whose
    // fix did not parse does not run without it (reporting every node).
    assert_eq!(built.errors.len(), 4, "{:#?}", built.errors);
    let l = built.linter.expect("a broken config still builds a linter");
    // `bad` never matches (and never crashes); `works` still reports.
    assert_eq!(lint(&l, "x W").iter().map(|d| d.rule.as_str()).collect::<Vec<_>>(), vec!["works"]);
}

#[test]
fn a_mistake_in_a_macro_is_reported_once() {
    let errs = errors(r#"
        @macro bad no_such_name
        in .t match w /\w+/ {
          rule a warn "x" { when @bad }
          rule b warn "x" { when @bad }
        }
    "#);
    assert_eq!(errs.len(), 1, "{errs:?}");
}

#[test]
fn option_settings_preserve_severity_overrides() {
    let l = linter(r#"
        in .t layer lines match line /^[^\n]+/ {
          rule long-line warn "max {max}" {
            option max int(0..) = 10 "max chars"
            when len(text) > max
          }
        }
        rule long-line error { set max 5 }
    "#);
    let diags = lint(&l, "123456\n12345\n");
    assert_eq!(diags[0].severity, Severity::Error);
}

#[test]
fn macro_generated_rules_preserve_severity() {
    let l = linter(r#"
        @macro forbid(name, pat, why) {
          in .t match name pat {
            rule name error why
          }
        }
        @forbid(dbg, "dbg!", "remove dbg! calls")
        @forbid(todo_macro, "todo!", "finish this")
    "#);
    let diags = lint(&l, "dbg!(x); todo!()");
    assert_eq!(diags[0].severity, Severity::Error);
}

#[test]
fn overridden_rules_forget_old_severity_settings() {
    let l = linter(r#"
        in .t match word /\b[a-z]+\b/
        in word rule shout warn "old {text}"
        rule shout error
        @macro twice(x) x x
        override in word rule shout info "new {@twice(text)}"
        override @macro twice(x) x "+" x
        fn tag(x) = upper(x)
        in word rule echo warn "{tag(text)}"
        override fn tag(x) = replace(x, "a", "n")
        override in .t match word /\b[a-z]{2}\b/
    "#);
    let diags = lint(&l, "ab abc");
    assert!(diags.iter().any(|d| d.rule == "shout" && d.severity == Severity::Info), "{diags:?}");
    assert!(diags.iter().any(|d| d.rule == "echo" && d.message == "nb"), "{diags:?}");
}

#[test]
fn redefinitions_need_override() {
    let errs = errors(r#"
        in .t match word /\w+/
        in word rule r warn "x"
        in word rule r warn "y"
        @macro m 1
        @macro m 2
        override in word rule ghost warn "z"
        fn f() = 1
        fn f() = 2
        override fn phantom() = 3
    "#);
    let all = errs.join("\n");
    assert!(all.contains("function `f` is defined twice") && all.contains("nothing to override: no function `phantom`"), "{all}");
    assert!(all.contains("rule `r` is defined twice") && all.contains("override in <layer> rule r"), "{all}");
    assert!(all.contains("macro `m` is defined twice"), "{all}");
    assert!(all.contains("nothing to override: no rule `ghost`"), "{all}");
}

#[test]
fn drop_removes_definitions_and_reports_what_still_uses_them() {
    let src = format!(
        "{LANG}\n{}",
        r#"
        in .t match word /\w+/
        in word rule a warn "a"
        in word rule b:one warn "b1"
        in word rule b:two warn "b2"
        rule a error
        rule b:* error
        drop rule a
        drop rule b:*
        rule a warn
        drop match word
    "#
    );
    let built = build(config::load_text("test.dx", &src, &Disk), PathBuf::from("/root"));
    let messages: Vec<&str> = built.errors.iter().map(|e| e.message.as_str()).collect();
    // The settings above the drops went with the rules; the one below and
    // nothing else is an error. The dropped matcher's own rules went first,
    // so dropping it leaves no users.
    assert_eq!(messages, vec!["`a` is dropped here, but it is still used"], "{:#?}", built.errors);
    let err = &built.errors[0];
    let used = err.related[0].0;
    assert_eq!(&src[used.start as usize..used.end as usize], "a");
    assert_eq!(&src[err.span.unwrap().start as usize..err.span.unwrap().end as usize], "drop rule a");
}

#[test]
fn dropping_something_in_use_is_an_error_at_the_drop() {
    let src = format!(
        "{LANG}\n{}",
        r#"
        in .t match word /\w+/
        in word rule w warn "w"
        in .t match pair word /=/ word
        drop match word
    "#
    );
    let built = build(config::load_text("test.dx", &src, &Disk), PathBuf::from("/root"));
    let uses: Vec<String> = built
        .errors
        .iter()
        .map(|e| {
            assert_eq!(e.message, "`word` is dropped here, but it is still used");
            let (span, _) = e.related[0];
            src[span.start as usize..span.end as usize].lines().next().unwrap_or_default().to_string()
        })
        .collect();
    // The rule's target and the other matcher's pattern.
    assert_eq!(uses.len(), 2, "{:#?}", built.errors);
}

#[test]
fn dropping_ignore_restores_file_eligibility() {
    let l = linter("ignore \"gen/**\"\ndrop ignore \"gen/**\"");
    assert!(l.wants(Path::new("/root/gen/x.t")));
}

#[test]
fn rule_activation_restores_definition_severity() {
    let l = linter(r#"
        define {
          in .t match word /[a-z]+/
          in word rule quiet error "quiet {text}"
          in word rule shy warn "shy {text}"
          in word rule loud:a info "a"
          in word rule loud:b info "b"
        }
        rule loud:*
        rule shy
        rule shy hint
        rule quiet
        rule quiet off
        rule quiet
    "#);
    let diags = lint(&l, "ab");
    let got: Vec<(&str, Severity)> = diags.iter().map(|d| (d.rule.as_str(), d.severity)).collect();
    // `rule x` turns on at the definition's severity, a severity alone keeps
    // the message, and `off` then `rule x` turns it on again.
    assert_eq!(got, vec![("loud:a", Severity::Info), ("loud:b", Severity::Info), ("quiet", Severity::Error), ("shy", Severity::Hint)]);
}

#[test]
fn severity_lines_set_rules_on_above_and_leave_off_rules_and_later_lines() {
    let l = linter(r#"
        define {
          in .t match a /a/ { rule first error "a" }
          in .t match b /b/ { rule second error "b" }
          in .t match c /c/ { rule off_one error "c" }
          in .t match d /d/ { rule later error "d" }
        }
        rule first
        rule second hint
        severity warn
        rule second error
        rule later
    "#);
    let diags = lint(&l, "abcd");
    let got: Vec<(&str, Severity)> = diags.iter().map(|d| (d.rule.as_str(), d.severity)).collect();
    assert_eq!(got, vec![("first", Severity::Warn), ("second", Severity::Error), ("later", Severity::Error)]);
    let errs = errors("severity off\nseverity loud\n");
    assert_eq!(errs.len(), 2, "{errs:?}");
}

#[test]
fn files_blocks_set_severity_and_options_for_their_files_in_config_order() {
    let l = linter(r#"
        define {
          in .t match a /a/ {
            rule a_rule {
              option mode string = "base"
              error "a {mode}"
            }
          }
          in .t match b /b/ { rule b_rule error "b" }
          in .t match c /c/ { rule c_rule error "c" }
          in .t match d /d/ { rule d_rule error "d" }
        }
        rule a_rule
        rule b_rule warn
        rule d_rule
        files "src/**" "!src/keep/**" {
          rule a_rule { set mode "src" }
          rule b_rule off
          rule c_rule
          rule d_rule off
        }
        files "src/deep/**" {
          rule a_rule { set mode "deep" }
          severity hint
        }
        rule b_rule info
    "#);
    let at = |path: &str| -> Vec<(String, Severity)> {
        l.lint(Path::new(path), "abcd").into_iter().map(|d| (d.message, d.severity)).collect()
    };
    let outside = vec![("a base".to_string(), Severity::Error), ("b".into(), Severity::Info), ("d".into(), Severity::Error)];
    assert_eq!(at("/root/file.t"), outside);
    assert_eq!(at("/root/src/keep/x.t"), outside);
    assert_eq!(at("/root/src/x.t"), vec![("a src".to_string(), Severity::Error), ("b".into(), Severity::Info), ("c".into(), Severity::Error)]);
    assert_eq!(at("/root/src/deep/x.t"), vec![("a deep".to_string(), Severity::Hint), ("b".into(), Severity::Info), ("c".into(), Severity::Hint)]);
    // Severity is data; only distinct option sets compile another copy.
    let copies = |name: &str| l.rules.iter().filter(|r| r.name == name).count();
    assert_eq!((copies("a_rule"), copies("b_rule"), copies("c_rule"), copies("d_rule")), (3, 1, 1, 1));
}

#[test]
fn many_option_sets_share_one_copy_reading_options_at_runtime() {
    let blocks: String = (0..10).map(|i| format!("files \"p{i}/**\" {{ rule a_rule {{ set mode \"v{i}\" }} }}\n")).collect();
    let l = linter(&format!("in .t match a /a/ {{\n  rule a_rule {{\n    option mode string = \"base\"\n    error \"a {{mode}}\"\n  }}\n}}\n{blocks}"));
    assert_eq!(l.rules.iter().filter(|r| r.name == "a_rule").count(), 2);
    let message = |path: &str| l.lint(Path::new(path), "a").into_iter().map(|d| d.message).collect::<Vec<_>>();
    assert_eq!(message("/root/p7/x.t"), vec!["a v7"]);
    assert_eq!(message("/root/x.t"), vec!["a base"]);
}

#[test]
fn files_blocks_hold_settings_only() {
    let rules = "in .t match a /a/ { rule a_rule error \"a\" }\n";
    for body in ["in .t match b /b/", "rule a_rule { when true }", "rule a_rule error \"other\"", "import .t", "files \"x\" { rule a_rule }"] {
        let errs = errors(&format!("{rules}files \"src/**\" {{\n  {body}\n}}\n"));
        assert!(!errs.is_empty(), "accepted inside a block: {body}");
    }
    assert!(!errors(&format!("{rules}rule a_rule {{ files \"src/**\" }}\n")).is_empty(), "configuring lines take no files");
}

#[test]
fn early_rule_settings_and_partial_rulesets_compile() {
    let l = linter(r#"
        rule late error
        define {
          in .t match word /[a-z]+/ { rule late warn "late" }
        }
    "#);
    assert_eq!(lint(&l, "x")[0].severity, Severity::Error);
    // A built-in ruleset names rules of languages not imported.
    let src = format!("{LANG}\nimport rules:formatting\n");
    let built = build(config::load_text("test.dx", &src, &Disk), PathBuf::from("/root"));
    assert!(built.errors.is_empty(), "{:#?}", built.errors);
}

#[test]
fn pruned_library_rules_remain_in_inert_metadata() {
    let src = r#"
        define {
          in .t match lib_word /[a-z]+/ { rule lib warn "lib" }
          in .t match lib_other /[0-9]+/ { rule other warn "other" { when parent is lib_word } }
        }
        in .t match mine /[a-z]+/ { rule mine warn "mine" }
    "#;
    let l = linter(src);
    assert!(l.inert.iter().any(|r| r.name == "lib") && l.inert.iter().any(|r| r.name == "other"), "{:?}", l.inert.iter().map(|r| &r.name).collect::<Vec<_>>());
}

#[test]
fn invalid_option_types_defaults_and_legacy_syntax_are_rejected() {
    let errs = errors(r#"
        schema word_choice { word: string = "*" "which word"; say?: string }
        in .t match word /[a-z]+/ {
          rule pick warn "x" { option config word_choice[] = [] }
          rule count warn "x" { option max int(0..) = 2 }
          rule mode warn "x" { option style "a" | "b" = "c" }
          rule pattern warn "x" { option ignore regex = "" }
        }
        rule pick { set config [{ word: "x" }, { word: 1 }] }
        rule count { set max -1 }
        rule pattern { set ignore "(" }
    "#);
    let has = |s: &str| errs.iter().any(|e| e.contains(s));
    assert!(has("`[1].word` must be string, got 1 (which word)"), "{errs:?}");
    assert!(has("`max` of `count`: must be int(0..), got -1"), "{errs:?}");
    assert!(has("the default of option `style` does not fit its type"), "{errs:?}");
    assert!(has("is not a valid regex"), "{errs:?}");
    let old = errors(r#"
        in .t match word /[a-z]+/ {
          rule f warn "x" { option max 3 "old style" }
          rule g warn "x" { option kind strng = "" }
        }
    "#);
    assert!(old.iter().any(|e| e.contains("option `max` needs a default")), "{old:?}");
    assert!(old.iter().any(|e| e.contains("unknown type `strng`")), "{old:?}");
}

#[test]
fn nested_fact_arguments_are_restored_after_the_call() {
    use crate::expr::{facts, Value};
    let inner = facts::with_args(vec![Value::Num(1.0)], || {
        let nested = facts::with_args(vec![Value::Num(2.0)], || Value::list(facts::args()));
        Value::list(vec![nested, Value::list(facts::args())])
    });
    assert_eq!(inner, Value::list(vec![Value::list(vec![Value::Num(2.0)]), Value::list(vec![Value::Num(1.0)])]));
    assert!(facts::args().is_empty());
}

#[test]
fn rule_lets_reject_direct_self_reference() {
    // A `let` naming itself directly is an error: it reads on other nodes.
    let built = build(config::load_text("t.dx", "import .ts\nin ts_identifier rule r { let x x + 1 }\n", &Disk), PathBuf::from("/root"));
    assert_eq!(built.errors.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(), ["`x` refers to itself"]);
}

#[test]
fn load_time_iteration_rejects_node_values() {
    // `@each` reads options only.
    let built = build(config::load_text("t.dx", "import .ts\nin ts_identifier rule r { @each x in [text] }\n", &Disk), PathBuf::from("/root"));
    assert_eq!(built.errors.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(), ["`text` is not a constant"]);
}

#[test]
fn config_functions_see_no_node_and_take_no_builtin_names() {
    for (src, wanted) in [
        ("fn f(x) = text\n", "`text` is not a parameter of `f`"),
        ("fn upper(x) = x\n", "`upper` is a built-in function or fact; pick another name"),
        ("fn g(x) = x\nin .t match w /a/ { rule r info \"{g(1, 2)}\" }\n", "`g` takes 1 argument(s), got 2"),
    ] {
        let built = build(config::load_text("test.dx", &format!("lang t \"*.t\"\n{src}"), &Disk), PathBuf::from("/root"));
        let messages: Vec<&str> = built.errors.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(messages, [wanted], "{src}");
    }
}

#[test]
fn message_overrides_preserve_their_severity() {
    let l = linter(r#"
        in .t match word /[a-z]+/ { rule w warn "word" }
        rule w info "short {text}" { when len(text) < 3 }
    "#);
    let diags = lint(&l, "ab abcd");
    assert_eq!(diags[0].severity, Severity::Info);
}

#[test]
fn inspect_names_the_layers_and_fields_at_a_position() {
    let l = native_linter("in ts_call rule c warn \"c\"");
    let text = "const n = 1;\nparseInt(\"2\");\n";
    let at = text.find("parseInt").unwrap() + 2;
    let md = l.inspect(Path::new("/root/file.ts"), text, at).expect("linted");
    // Innermost first, each with the field it sits in.
    let identifier = md.find("`ts_identifier` — `callee` of `ts_call`").expect(&md);
    let call = md.find("`ts_call` — `expression` of `ts_expression_statement`").expect(&md);
    assert!(identifier < call, "{md}");
}

#[test]
fn runtime_failures_are_error_severity() {
    let l = linter(r#"
        in .t match x /X+/ {
          rule boom warn "x" { when num(text) > 1 }
        }
    "#);
    let diags = lint(&l, "XX");
    assert_eq!(diags[0].severity, Severity::Error);
}

#[test]
fn config_errors_explain_themselves() {
    let errs = errors(r#"
        in .t match a parn
        match empty /^(?=x)/
        in .t match loop loop2 /x/
        match loop2 loop /y/
        in nope rule f warn "x"
        in a.missing rule g warn "x"
        rule nobody off
    "#);
    let all = errs.join("\n");
    assert!(all.contains("unknown matcher `parn`") && all.contains("did you mean `paren`?"), "{all}");
    assert!(all.contains("can only match empty text"), "{all}");
    assert!(all.contains("left recursion"), "{all}");
    assert!(all.contains("unknown matcher `nope`"), "{all}");
    assert!(all.contains("no field or attribute `missing`"), "{all}");
    assert!(all.contains("no rule `nobody`"), "{all}");
}

#[test]
fn a_broken_pattern_is_one_error_not_one_per_use() {
    let errs = errors(r#"
        in .t match broken /(/ {
          match a /a/
          match b /b/
          rule f warn "x"
        }
    "#);
    assert_eq!(errs.len(), 1, "{errs:#?}");
}

#[test]
fn option_types_are_checked() {
    let errs = errors(r#"
        in .t match x /X/ {
          rule f warn "x" { option max number = 3 }
        }
        rule f { set max "three" }
    "#);
    assert!(errs.iter().any(|e| e.contains("must be number, got \"three\"")), "{errs:?}");
}

#[test]
fn all_std_rules_and_rulesets_compile_without_inert_targets() {
    let src = r#"
        import .rs
        import .ts
        import .py
        import .c
        import .dx
        import .md
        import .toml
        import .rs
        in rs_block match dbg /\bdbg!/ {
          rule no-dbg warn "no dbg"
        }
    "#;
    let located = |built: &super::Built| -> String {
        built.errors.iter().map(|error| match error.span {
            Some(span) => {
                let file = built.sources.get(span.file);
                let line = file.text[..span.start as usize].matches('\n').count() + 1;
                format!("{}:{line}: {}", file.name, error.message)
            }
            None => error.message.clone(),
        }).collect::<Vec<_>>().join("\n")
    };
    let built = build(config::load_text("test.dx", src, &Disk), PathBuf::from("/root"));
    assert!(built.errors.is_empty(), "{}", located(&built));
    // Every built-in rule and ruleset compiles when turned on.
    let rulesets: Vec<&str> = config::std_lib::rulesets().collect();
    assert!(!rulesets.is_empty());
    let imports: String = rulesets.iter().map(|name| format!("import rules:{name}\n")).collect();
    let all = format!("{src}\n{imports}rule *\n");
    let built = build(config::load_text("test.dx", &all, &Disk), PathBuf::from("/root"));
    assert!(built.errors.is_empty(), "{}", located(&built));
    let l = built.linter.unwrap();
    // Every ruleset line names a rule (rulesets skip absent ones silently),
    // and no rule is in two rulesets; `es-no-semi` reconfigures `formatting`.
    let names: Vec<&str> = l.rules.iter().map(|rule| rule.name.as_str()).chain(l.inert.iter().map(|rule| rule.name.as_str())).collect();
    let mut owners: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for set in rulesets {
        let text = config::std_lib::ruleset(set).expect("listed ruleset");
        for pattern in text.lines().filter_map(|line| line.strip_prefix("rule ")).filter_map(|rest| rest.split_whitespace().next()) {
            let family = format!("{pattern}:");
            let matched: Vec<&str> = names.iter().copied()
                .filter(|name| crate::path_globs::wildcard(pattern, name) || !pattern.contains(['*', ':']) && name.starts_with(&family))
                .collect();
            assert!(!matched.is_empty(), "rules:{set}: `rule {pattern}` names no rule");
            if set == "es-no-semi" { continue }
            for name in matched {
                if let Some(other) = owners.insert(name, set) {
                    assert_eq!(other, set, "{name} is in rules:{other} and rules:{set}");
                }
            }
        }
    }
    for rule in &l.inert {
        for target in rule.target_text.split(',') {
            assert!(l.grammar.group(target.trim()).is_some_and(|members| members.is_empty()), "{}: unexpected inert target {target}", rule.name);
        }
    }
    assert!(l.rules.iter().all(|r| r.severity != Severity::Off));
    // Option names are what configs `set`: camelCase, like upstream's.
    let uncased: Vec<String> = l.rules.iter()
        .flat_map(|rule| rule.options().iter().map(move |option| (rule, option)))
        .filter(|(_, option)| !option.name.starts_with(|c: char| c.is_ascii_lowercase()) || !option.name.chars().all(|c| c.is_ascii_alphanumeric()))
        .map(|(rule, option)| format!("{} {}", rule.name, option.name))
        .collect();
    assert!(uncased.is_empty(), "option names not camelCase:\n{}", uncased.join("\n"));
}
