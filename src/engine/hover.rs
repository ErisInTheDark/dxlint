//! `hover` rules: what editors show for a node, hovering it or a use of it
//! (an editor finds the declaration and asks about it). Like highlights they
//! run on request, never as linting; their message is the markdown.

use std::path::Path;

use super::Linter;
use crate::config::ast::RuleKind;

impl Linter {
    /// What the innermost `hover` covering byte `offset` of `text` shows, or
    /// None. Of two covering the same bytes, the one defined later.
    pub fn hover(&self, path: &Path, text: &str, offset: usize) -> Option<String> {
        let only: Vec<bool> = self.rules.iter().map(|rule| matches!(rule.kind, RuleKind::Hover)).collect();
        if !only.contains(&true) { return None }
        let defined: std::collections::HashMap<&str, usize> = self.rules.iter().enumerate().map(|(i, rule)| (rule.name.as_str(), i)).collect();
        self.run().lint_only(path, text, &only).into_iter()
            .filter(|found| found.start <= offset && offset <= found.end)
            .min_by_key(|found| (found.end - found.start, std::cmp::Reverse(defined.get(found.rule.as_str()).copied().unwrap_or(0))))
            .map(|found| found.message)
    }
}
