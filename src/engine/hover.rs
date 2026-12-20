//! Rules that run on request, never as linting, like highlights: `hover`
//! (what editors show for a node, hovering it or a use of it: an editor
//! finds the declaration and asks about it), and `lens` and `inlay` (parts
//! editors show beside or inside a node's line). Their message is what they
//! show. They run on the asking thread, where the asker installs what
//! `indexed` reads (`crate::expr::protocol::install`): the `index` rules'
//! filings ([`super::search`]).

use std::collections::HashMap;
use std::path::Path;

use super::Linter;
use crate::config::ast::RuleKind;

/// One `lens` or `inlay` report: where, the place its rule names (`before`,
/// `after`, `start`, `end`) and its parts.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub rule: String,
    pub place: String,
    pub start: usize,
    pub end: usize,
    /// What the rule's `as` gave: a list of parts (`{ text, at?, peek? }`).
    pub parts: serde_json::Value,
}

impl Linter {
    /// What the innermost `hover` covering byte `offset` of `text` shows, or
    /// None. Of two covering the same bytes, the one defined later.
    pub fn hover(&self, path: &Path, text: &str, offset: usize) -> Option<String> {
        let only: Vec<bool> = self.rules.iter().map(|rule| matches!(rule.kind, RuleKind::Hover)).collect();
        if !only.contains(&true) { return None }
        let defined: HashMap<&str, usize> = self.rules.iter().enumerate().map(|(i, rule)| (rule.name.as_str(), i)).collect();
        self.run().serial().lint_only(path, text, &only).into_iter()
            .filter(|found| found.start <= offset && offset <= found.end)
            .min_by_key(|found| (found.end - found.start, std::cmp::Reverse(defined.get(found.rule.as_str()).copied().unwrap_or(0))))
            .map(|found| found.message)
    }

    /// Whether this config declares any `lens` (or `inlay`) rule at all.
    pub fn has_shown(&self, lens: bool) -> bool {
        self.rules.iter().any(|rule| match &rule.kind {
            RuleKind::Lens(_) => lens,
            RuleKind::Inlay(_) => !lens,
            _ => false,
        })
    }

    /// Every `lens` (or, with `lens` false, `inlay`) report of `text`, in
    /// text order.
    pub fn shown(&self, path: &Path, text: &str, lens: bool) -> Vec<Shown> {
        let place_of = |kind: &RuleKind| match kind {
            RuleKind::Lens(place) if lens => Some(place.text.clone()),
            RuleKind::Inlay(place) if !lens => Some(place.text.clone()),
            _ => None,
        };
        let places: HashMap<&str, String> = self.rules.iter().filter_map(|rule| Some((rule.name.as_str(), place_of(&rule.kind)?))).collect();
        if places.is_empty() { return Vec::new() }
        let only: Vec<bool> = self.rules.iter().map(|rule| places.contains_key(rule.name.as_str())).collect();
        let mut shown: Vec<Shown> = self.run().serial().lint_only(path, text, &only).into_iter().filter_map(|found| Some(Shown {
            place: places.get(found.rule.as_str())?.clone(),
            start: found.start,
            end: found.end,
            parts: serde_json::from_str(&found.message).unwrap_or(serde_json::Value::String(found.message)),
            rule: found.rule,
        })).collect();
        shown.sort_by_key(|s| (s.start, s.end));
        shown
    }
}
