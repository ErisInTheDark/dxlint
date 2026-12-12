//! How editors colour a file: its `highlight`s' nodes, each with the token
//! type it names. Language-neutral: a highlight is written like a rule
//! (`in <layer> highlight name <token type>`) and runs only when asked.

use std::path::Path;

use super::{Diagnostic, LintRun, Linter};
use crate::config::ast::{Name, RuleKind};
use crate::config::error::ConfigError;

/// The token types a highlight may name: the editor's standard semantic
/// token types, so a theme colours them without any setup.
pub const TOKEN_TYPES: [&str; 23] = [
    "namespace", "type", "class", "enum", "interface", "struct", "typeParameter", "parameter", "variable", "property",
    "enumMember", "event", "function", "method", "macro", "keyword", "modifier", "comment", "string", "number", "regexp",
    "operator", "decorator",
];

/// TextMate scopes a highlight may name instead: the vocabulary themes
/// colour grammars by. Editors take them as token types named by
/// [`token_type_id`]; the VS Code extension's manifest declares each one.
pub const SCOPES: [&str; 62] = [
    "keyword.control", "keyword.control.flow", "keyword.control.import", "keyword.control.conditional", "keyword.control.loop",
    "keyword.control.trycatch", "keyword.control.export", "keyword.operator", "keyword.operator.expression", "keyword.operator.new",
    "keyword.operator.assignment", "keyword.operator.arithmetic", "keyword.operator.logical", "keyword.operator.comparison",
    "keyword.operator.type", "keyword.operator.type.annotation", "keyword.operator.spread", "keyword.operator.optional",
    "keyword.operator.ternary", "keyword.other", "storage.type", "storage.type.function", "storage.type.function.arrow",
    "storage.type.class", "storage.type.interface", "storage.type.type", "storage.type.enum", "storage.type.namespace",
    "storage.modifier", "storage.modifier.async", "constant.language", "constant.numeric", "constant.character.escape",
    "constant.other", "variable.language", "variable.parameter", "variable.other", "variable.other.constant",
    "variable.other.property", "variable.other.object", "entity.name.function", "entity.name.type", "entity.name.type.class",
    "entity.name.namespace", "entity.name.tag", "entity.other.attribute-name", "entity.other.inherited-class",
    "support.type.primitive", "string.quoted", "string.template", "string.regexp", "comment.line", "comment.block",
    "comment.block.documentation", "punctuation.definition.block", "punctuation.definition.typeparameters",
    "punctuation.separator", "punctuation.terminator", "punctuation.accessor", "punctuation.decorator",
    "meta.brace.round", "meta.brace.square",
];

/// A token type's name for editors: TextMate scopes with `-` for `.`
/// (semantic token type names allow no dots).
pub fn token_type_id(token_type: &str) -> String {
    token_type.replace('.', "-")
}

/// Every token type a highlight may produce, as editors name them.
pub fn legend() -> Vec<String> {
    TOKEN_TYPES.iter().chain(SCOPES.iter()).map(|t| token_type_id(t)).collect()
}

/// A token type's position in [`legend`]; none for one no editor knows
/// (a config with an unknown one fails to build).
pub fn legend_index(token_type: &str) -> Option<u32> {
    TOKEN_TYPES.iter().chain(SCOPES.iter()).position(|t| *t == token_type).map(|at| at as u32)
}

/// A stretch of a file to colour, by byte range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Highlight {
    pub start: usize,
    pub end: usize,
    pub token_type: String,
}

/// Reports a token type no editor knows.
pub(super) fn check_token_type(token_type: &Name, errors: &mut Vec<ConfigError>) {
    let text = token_type.text.as_str();
    if !TOKEN_TYPES.contains(&text) && !SCOPES.contains(&text) {
        errors.push(ConfigError::new(token_type.span, format!("`{text}` is not a token type or known scope"))
            .suggest(text, TOKEN_TYPES.iter().chain(SCOPES.iter()).copied())
            .note(format!("token types: {}; scopes: {}", TOKEN_TYPES.join(", "), SCOPES.join(", "))));
    }
}

impl Linter {
    /// Whether some `highlight` is defined: nothing to ask a file otherwise.
    pub fn highlights_anything(&self) -> bool {
        self.rules.iter().any(|rule| matches!(rule.kind, RuleKind::Highlight(_)))
    }

    /// What `text` of `path` looks like to its highlights, in text order;
    /// where two cover the same bytes, the inner (later starting, earlier
    /// ending) one wins, and of two covering exactly the same bytes, the one
    /// defined later.
    pub fn highlights(&self, path: &Path, text: &str) -> Vec<Highlight> {
        if !self.highlights_anything() { return Vec::new() }
        let only: Vec<bool> = self.rules.iter().map(is_highlight).collect();
        ordered(&self.rules, self.run().lint_only(path, text, &only))
    }
}

impl LintRun<'_> {
    /// [`LintRun::lint`] that also runs the file's highlights over the same
    /// tree: an editor's lint has just parsed the text the editor colours next.
    /// No highlights (`None`) when the config defines none.
    pub fn lint_highlighting(&self, path: &Path, text: &str) -> (super::Linted, Option<Vec<Highlight>>) {
        if !self.linter.highlights_anything() { return (self.linted(path, text), None) }
        let only: Vec<bool> = self.linter.rules.iter().map(|rule| rule.lints() || is_highlight(rule)).collect();
        let found = crate::parts::linting(path, || {
            let jobs = self.rule_jobs.load(std::sync::atomic::Ordering::Relaxed);
            let found = self.linter.lint_rules(&self.programs, jobs, path, text, Some(&only), None);
            self.programs.lint_ended(&self.linter.units);
            found
        });
        let colouring: std::collections::HashSet<&str> = self.linter.rules.iter().filter(|rule| is_highlight(rule)).map(|rule| rule.name.as_str()).collect();
        let (highlights, found): (Vec<Diagnostic>, Vec<Diagnostic>) = found.into_iter().partition(|d| colouring.contains(d.rule.as_str()));
        (self.linter.split(found), Some(ordered(&self.linter.rules, highlights)))
    }
}

fn is_highlight(rule: &super::Rule) -> bool {
    matches!(rule.kind, RuleKind::Highlight(_))
}

/// Highlight rules' findings as non-overlapping highlights in text order;
/// of equal spans, the later definition's.
fn ordered(rules: &[super::Rule], found: Vec<Diagnostic>) -> Vec<Highlight> {
    let defined: std::collections::HashMap<&str, usize> = rules.iter().enumerate().map(|(i, rule)| (rule.name.as_str(), i)).collect();
    let mut found: Vec<(usize, Highlight)> = found.into_iter()
        .map(|d| (defined.get(d.rule.as_str()).copied().unwrap_or(0), Highlight { start: d.start, end: d.end, token_type: d.message }))
        .collect();
    found.sort_by_key(|(order, _)| *order);
    nest(found.into_iter().map(|(_, h)| h).collect())
}

/// Possibly nested highlights as non-overlapping ones in text order: an
/// inner one wins over the one around it, and of two covering exactly the
/// same text, the one later in `found`.
pub fn nest(mut found: Vec<Highlight>) -> Vec<Highlight> {
    found.retain(|h| h.start < h.end);
    found.sort_by_key(|h| (h.start, std::cmp::Reverse(h.end)));
    flatten(found)
}

/// Non-overlapping highlights: an inner one splits the one around it.
fn flatten(nested: Vec<Highlight>) -> Vec<Highlight> {
    let mut flat: Vec<Highlight> = Vec::new();
    // Outer highlights still open, innermost last.
    let mut open: Vec<Highlight> = Vec::new();
    let mut at = 0;
    let emit = |flat: &mut Vec<Highlight>, open: &[Highlight], from: usize, to: usize| {
        if let Some(innermost) = open.last().filter(|_| from < to) {
            flat.push(Highlight { start: from, end: to, token_type: innermost.token_type.clone() });
        }
    };
    for next in nested {
        // Close what ends before `next` starts.
        while let Some(end) = open.last().map(|h| h.end).filter(|&end| end <= next.start) {
            emit(&mut flat, &open, at, end);
            at = at.max(end);
            open.pop();
        }
        emit(&mut flat, &open, at, next.start);
        at = at.max(next.start);
        open.push(next);
    }
    while let Some(end) = open.last().map(|h| h.end) {
        emit(&mut flat, &open, at, end);
        at = at.max(end);
        open.pop();
    }
    flat
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(start: usize, end: usize, token_type: &str) -> Highlight {
        Highlight { start, end, token_type: token_type.into() }
    }

    /// VS Code colours a token type only if the extension declares it: every
    /// scope must be declared there, mapped to itself under a `source` root,
    /// as grammar tokens sit (themes write rules like `source variable`).
    #[test]
    fn the_vs_code_extension_declares_every_scope() {
        let manifest = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/editors/vscode/package.json")).expect("extension manifest");
        let manifest: serde_json::Value = serde_json::from_str(&manifest).expect("json");
        let contributes = &manifest["contributes"];
        let declared: Vec<&str> = contributes["semanticTokenTypes"].as_array().expect("types").iter().filter_map(|t| t["id"].as_str()).collect();
        let mapped = &contributes["semanticTokenScopes"][0]["scopes"];
        let wanted: Vec<String> = SCOPES.iter().map(|scope| token_type_id(scope)).collect();
        assert_eq!(declared, wanted);
        for scope in SCOPES {
            assert_eq!(mapped[token_type_id(scope)], serde_json::json!([format!("source {scope}")]), "{scope}");
        }
    }

    #[test]
    fn colours_outlive_a_syntax_error_between_them() {
        let linter = crate::engine::tests::linter("import .ts\nin ts_number highlight numbers number\n");
        let text = "let a = 1;\nlet b = ;\nlet c = 3;\n";
        let found = linter.highlights(Path::new("/root/file.ts"), text);
        let coloured: Vec<&str> = found.iter().map(|h| &text[h.start..h.end]).collect();
        assert_eq!(coloured, ["1", "3"]);
    }

    #[test]
    fn inner_highlights_split_the_ones_around_them() {
        // `state quality = 1` as a property with `state` a keyword inside it.
        assert_eq!(flatten(vec![h(0, 17, "property"), h(0, 5, "keyword"), h(16, 17, "number")]), vec![
            h(0, 5, "keyword"), h(5, 16, "property"), h(16, 17, "number"),
        ]);
        // Side by side, and one ending where the next starts.
        assert_eq!(flatten(vec![h(0, 2, "keyword"), h(2, 4, "string"), h(6, 8, "number")]), vec![
            h(0, 2, "keyword"), h(2, 4, "string"), h(6, 8, "number"),
        ]);
    }
}
