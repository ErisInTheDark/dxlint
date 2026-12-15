//! `dxlint-ignore` directives, written in any comment syntax:
//!
//! ```text
//! // dxlint-ignore                  -> next line (comment alone on its line)
//! x = 1 // dxlint-ignore no-dbg     -> this line, only no-dbg
//! # dxlint-ignore-file style-*      -> whole file, rules matching style-*
//! /* dxlint-ignore-start no-dbg */  -> from here...
//! /* dxlint-ignore-end no-dbg */    -> ...to here (or the end of the file)
//! ```
//!
//! A rule name also matches every `family:variant` formatter of that family:
//! `dxlint-ignore semi` silences `semi:never` too. The list ends at `--` or
//! at a name ending in `:`; the rest is the reason (`rule-a: why`).

use std::collections::HashMap;

use memchr::memmem;

use super::diagnostic::Diagnostic;
use crate::line_index::LineIndex;
use crate::path_globs::wildcard;

const DIRECTIVE: &str = "dxlint-ignore";

/// Rule patterns; empty means "every rule".
type Rules = Vec<String>;

#[derive(Default)]
pub struct Suppressions {
    /// Zero-based line ranges `[from, to)` where rules are off.
    ranges: Vec<(usize, usize, Rules)>,
    lines: HashMap<usize, Rules>,
    /// Each directive's offset and the rules it names.
    named: Vec<(usize, Rules)>,
}

/// Combines two directives for the same place; "every rule" absorbs lists.
fn merged(existing: Option<Rules>, rules: Rules) -> Rules {
    match existing {
        Some(e) if e.is_empty() => e,
        _ if rules.is_empty() => Vec::new(),
        Some(mut e) => {
            e.extend(rules);
            e
        }
        None => rules,
    }
}

/// The rule names after a directive word: up to `--`, a name ending in `:`
/// (kept without it), or the first word that can't be a rule name.
fn rule_list(text: &str) -> Rules {
    let mut rules = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || c == ',').filter(|t| !t.is_empty()) {
        if word == "--" { break }
        let (name, last) = match word.strip_suffix(':') {
            Some(name) => (name, true),
            None => (word, false),
        };
        if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '*' | '.' | ':')) { break }
        rules.push(name.to_string());
        if last { break }
    }
    rules
}

fn covers(rules: &Rules, rule: &str) -> bool {
    let family = rule.split(':').next().unwrap_or(rule);
    rules.is_empty() || rules.iter().any(|r| wildcard(r, rule) || wildcard(r, family))
}

impl Suppressions {
    pub fn parse(text: &str, lines: &LineIndex) -> Suppressions {
        let mut out = Suppressions::default();
        // Open `-start` ranges: (first line, rules).
        let mut open: Vec<(usize, Rules)> = Vec::new();
        for at in memmem::find_iter(text.as_bytes(), DIRECTIVE) {
            let line = lines.line_of(at);
            let line_start = lines.line_start(line);
            let line_end = lines.line_end(text, line);
            let before = &text[line_start..at];
            // Only directives at the start of a comment count: everything
            // before them on the line is comment punctuation (or code
            // followed by a comment opener).
            if before.chars().last().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-') {
                continue;
            }
            // A directive in a code span (`` `dxlint-ignore x` ``, `` `// dxlint-ignore x` ``)
            // is an example in prose, not a comment. No comment syntax opens with a backtick.
            let opener = before.trim_end().trim_end_matches(|c: char| !c.is_alphanumeric() && !c.is_whitespace() && c != '`');
            if opener.ends_with('`') {
                continue;
            }
            let rest = &text[at + DIRECTIVE.len()..line_end];
            let kind = ["-file", "-start", "-end"].into_iter().find(|k| rest.starts_with(k)).unwrap_or("");
            let rest = &rest[kind.len()..];
            if rest.chars().next().is_some_and(|c| !c.is_whitespace() && c != ',' && c != '*') {
                continue;
            }
            let rules = rule_list(rest.split("*/").next().unwrap_or(rest));
            // Prose mentioning a directive (`see the dxlint-ignore docs`)
            // names no rules worth checking.
            let opens_comment = before.trim_end().chars().last().is_none_or(|c| !c.is_alphanumeric());
            if opens_comment && !rules.is_empty() {
                out.named.push((at, rules.clone()));
            }
            match kind {
                "-file" => out.ranges.push((0, usize::MAX, rules)),
                "-start" => open.push((line, rules)),
                "-end" => {
                    // A bare end closes every open range; a named one closes
                    // the ranges for exactly those rules.
                    let (closed, kept): (Vec<_>, Vec<_>) =
                        open.drain(..).partition(|(_, r)| rules.is_empty() || r.iter().all(|x| rules.contains(x)));
                    open = kept;
                    out.ranges.extend(closed.into_iter().map(|(from, r)| (from, line + 1, r)));
                }
                _ => {
                    let alone = before.chars().all(|c| !c.is_alphanumeric());
                    let target = if alone { line + 1 } else { line };
                    let existing = out.lines.remove(&target);
                    out.lines.insert(target, merged(existing, rules));
                }
            }
        }
        out.ranges.extend(open.into_iter().map(|(from, r)| (from, usize::MAX, r)));
        out
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty() && self.lines.is_empty()
    }

    /// Each plain name (no `*`) a directive gives that `known` says names no
    /// rule, with the directive's offset.
    pub fn unknown<'s>(&'s self, known: impl Fn(&str) -> bool + 's) -> impl Iterator<Item = (usize, &'s str)> + 's {
        self.named.iter()
            .flat_map(|(at, rules)| rules.iter().map(move |rule| (*at, rule.as_str())))
            .filter(move |(_, rule)| !rule.contains('*') && !known(rule))
    }

    /// Whether a directive naming rules starts at `at`.
    pub fn names_at(&self, at: usize) -> bool {
        self.named.iter().any(|(start, _)| *start == at)
    }

    pub fn allows(&self, d: &Diagnostic, lines: &LineIndex) -> bool {
        let line = lines.line_of(d.start);
        if self.ranges.iter().any(|(from, to, rules)| *from <= line && line < *to && covers(rules, &d.rule)) {
            return false;
        }
        !self.lines.get(&line).is_some_and(|r| covers(r, &d.rule))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ast::Severity;

    fn diag(rule: &str, text: &str, needle: &str) -> Diagnostic {
        let start = text.find(needle).unwrap();
        Diagnostic::new(rule.into(), Severity::Warn, String::new(), Some(0), start, start + 1)
    }

    fn check(text: &str, cases: &[(&str, &str, bool)]) {
        let lines = LineIndex::new(text);
        let s = Suppressions::parse(text, &lines);
        for (rule, needle, allowed) in cases {
            assert_eq!(s.allows(&diag(rule, text, needle), &lines), *allowed, "{rule} at {needle}");
        }
    }

    #[test]
    fn line_and_next_line_directives() {
        check(
            "// dxlint-ignore\nA\nB // dxlint-ignore rule-b\nC\n",
            &[("any", "A", false), ("rule-b", "B", false), ("rule-x", "B", true), ("any", "C", true)],
        );
    }

    #[test]
    fn file_directive_with_globs_and_prose_mentions() {
        check("/* dxlint-ignore-file style-* */\nsee the dxlint-ignore docs\nX\n", &[("style-a", "X", false), ("other", "X", true)]);
    }

    #[test]
    fn ranges_open_and_close() {
        let text = "/* dxlint-ignore-start semi */\nA\n/* dxlint-ignore-end semi */\nB\n/*dxlint-ignore-start*/\nC\n";
        check(text, &[("semi:never", "A", false), ("quotes", "A", true), ("semi", "B", true), ("any", "C", false)]);
    }

    #[test]
    fn families_match_their_variants() {
        check("X // dxlint-ignore semi\n", &[("semi:never", "X", false), ("semicolon", "X", true)]);
    }

    #[test]
    fn reasons_follow_a_colon_or_double_dash() {
        let text = "A // dxlint-ignore no-panic: the guard above\nB // dxlint-ignore rule-a rule-b -- why not\n";
        check(text, &[("no-panic:method", "A", false), ("rule-b", "B", false), ("why", "B", true)]);
        let lines = LineIndex::new(text);
        let suppressions = Suppressions::parse(text, &lines);
        let names: Vec<&str> = suppressions.unknown(|_| false).map(|(_, rule)| rule).collect();
        assert_eq!(names, ["no-panic", "rule-a", "rule-b"]);
    }

    #[test]
    fn unknown_names_skip_globs_and_prose_mentions() {
        let text = "// dxlint-ignore nope style-*\nsee the dxlint-ignore docs\nX\n";
        let lines = LineIndex::new(text);
        let suppressions = Suppressions::parse(text, &lines);
        let unknown: Vec<(usize, &str)> = suppressions.unknown(|rule| rule == "known").collect();
        assert_eq!(unknown, [(3, "nope")]);
    }

    #[test]
    fn directives_in_code_spans_are_examples() {
        let text = "# write `dxlint-ignore a` or `// dxlint-ignore-start a`\nX\n";
        check(text, &[("a", "X", true)]);
        let lines = LineIndex::new(text);
        assert!(Suppressions::parse(text, &lines).unknown(|_| false).next().is_none());
    }
}
