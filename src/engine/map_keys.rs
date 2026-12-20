//! What a kept mapping ([`super::cache::MappedCache`]) depends on besides
//! its file's text: the config items that can shape the file's parse or its
//! transforms' run, and the engine code a mapping runs through. Nothing
//! else, so editing a protocol, a server, a rule or another language's
//! parser keeps every mapping.

use std::collections::HashMap;
use std::hash::Hasher;
use std::path::Path;

use super::build::{reach, reached_helpers, rule_items_state, Helper};
use super::fronts::Fronts;
use crate::config::ast::{Config, RuleKind, ScopedKind, SharedKind, Target};
use crate::fx_hash::{FxHashSet, FxHasher};
use crate::path_globs::PathGlobs;

/// The names (sorted) of the helpers `words` [`reach`].
fn reached_names(words: FxHashSet<u64>, helpers: &[Helper<'_>]) -> Vec<u64> {
    let mut names: Vec<u64> = reach(words, helpers).iter().flat_map(|helper| helper.names.iter().copied()).collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// The engine code a mapping runs through: all of dxlint's source except
/// its front ends (`src/cli`, `src/lsp`, `src/main.rs`), which nothing
/// below them reaches (`build.rs` hashes it; self-lint keeps `src/engine`
/// from naming them).
pub const ENGINE: &str = env!("DXLINT_MAP_STAMP");

#[derive(serde::Serialize, serde::Deserialize)]
pub struct MapKeys {
    /// The languages by their file globs, in the order
    /// [`crate::grammar::Grammar::lang_for`] reads them.
    langs: Vec<(String, PathGlobs)>,
    /// Per language, the config items its files' parse can depend on; and
    /// those of files of no language.
    parses: HashMap<String, u64>,
    unparsed: u64,
    fronts: Fronts,
    transforms: Vec<(String, TransformState)>,
    /// Per name a `fn` or `let` item defines ([`crate::config::word_hash`]),
    /// those items hashed in order.
    helpers: HashMap<u64, u64>,
}

/// A transform's share of a kept mapping (`state`): its rule items, and the
/// names of the helpers they reach, so a new helper that changes what a
/// name means changes it; the bodies a file's run evaluated are the
/// entry's own ([`MapKeys::evaluated`]). And what it targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransformState {
    pub state: u64,
    pub targets: u64,
}

impl MapKeys {
    /// From the parsed config alone: answering from kept mappings never
    /// needs a build.
    pub fn new(config: &Config) -> MapKeys {
        let mut langs: Vec<(String, PathGlobs)> = Vec::new();
        for def in &config.langs {
            langs.retain(|(name, _)| *name != def.name.text);
            langs.push((def.name.text.clone(), PathGlobs::new(def.globs.iter().map(|(glob, _)| glob.as_str())).unwrap_or_default()));
        }
        let helpers: Vec<Helper<'_>> = config.helpers.iter().map(Helper::of)
            .chain(config.shared_items.iter().filter_map(|item| match &item.kind {
                SharedKind::Helper { names } => Some(Helper { names, words: &item.words, hash: item.hash }),
                _ => None,
            }))
            .collect();
        let parser_lang = |parser: &str| config.parsers.iter().rev().find(|decl| decl.name.text == parser).map(|decl| decl.language.text.as_str());
        let parse = |lang: Option<&str>| {
            let mut hash = FxHasher::default();
            let mut words = FxHashSet::default();
            for item in &config.shared_items {
                let counts = match &item.kind {
                    SharedKind::Plain => true,
                    SharedKind::Host | SharedKind::Helper { .. } => false,
                    SharedKind::Parser { lang: of } => lang == Some(of.as_str()),
                    // Extending a parser no `parser` item declares: nothing to scope it by.
                    SharedKind::Extends { parser } => parser_lang(parser).is_none_or(|of| lang == Some(of)),
                };
                if counts {
                    hash.write_u64(item.hash);
                    words.extend(item.words.iter());
                }
            }
            // The build scopes each to its matchers' languages; before it, all count.
            for item in &config.layer_items { hash.write_u64(item.hash) }
            for helper in reached_helpers(words, &helpers) { hash.write_u64(helper) }
            hash.finish()
        };
        let parses = langs.iter().map(|(name, _)| (name.clone(), parse(Some(name)))).collect();
        let mut transforms: Vec<(String, TransformState)> = config.rules.iter().filter(|rule| matches!(rule.kind, RuleKind::Transform)).map(|rule| {
            let targets: Vec<String> = rule.targets.iter().map(|target| match target {
                Target::Matcher(name) => format!("m {}", name.text),
                Target::Field(owner, field) => format!("f {}.{}", owner.text, field.text),
                Target::Lang(name) => format!("l {}", name.text),
            }).collect();
            let (mut state, words) = rule_items_state(&rule.name.text, config);
            for name in reached_names(words, &helpers) { state.write_u64(name) }
            (rule.name.text.clone(), TransformState { state: state.finish(), targets: super::reads::hash_bytes(targets.join("\n").as_bytes()) })
        }).collect();
        transforms.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut by_name: HashMap<u64, FxHasher> = HashMap::new();
        for helper in &helpers {
            for name in helper.names { by_name.entry(*name).or_default().write_u64(helper.hash) }
        }
        let helpers = by_name.into_iter().map(|(name, hash)| (name, hash.finish())).collect();
        MapKeys { langs, parses, unparsed: parse(None), fronts: Fronts::new(config.scoped_items.clone()), transforms, helpers }
    }

    /// The helpers named `names` (sorted) as the config has them now: what
    /// a run that evaluated them depends on.
    pub fn evaluated(&self, names: &[u64]) -> u64 {
        let mut hash = FxHasher::default();
        for name in names {
            hash.write_u64(*name);
            // A name no helper defines lives in an item the parse or a met
            // transform counts.
            hash.write_u64(self.helpers.get(name).copied().unwrap_or(0));
        }
        hash.finish()
    }

    /// What `rel`'s parse can depend on: its language's items, and the
    /// scoped items matching it.
    pub fn parse(&self, rel: &Path) -> u64 {
        let lang = self.langs.iter().rev().find(|(_, globs)| globs.matches(rel)).map(|(name, _)| name);
        let mut hash = FxHasher::default();
        hash.write_u64(lang.and_then(|lang| self.parses.get(lang)).copied().unwrap_or(self.unparsed));
        hash.write_u64(self.fronts.state_of(rel, &[ScopedKind::Parse, ScopedKind::Layer]));
        hash.finish()
    }

    pub fn transform(&self, name: &str) -> Option<TransformState> {
        self.transforms.binary_search_by(|(own, _)| own.as_str().cmp(name)).ok().map(|at| self.transforms[at].1)
    }

    /// The names and targets of the transforms not in `met`.
    pub fn rest(&self, met: &[(String, u64)]) -> u64 {
        let mut hash = FxHasher::default();
        for (name, state) in self.transforms.iter().filter(|(name, _)| !met.iter().any(|(met, _)| met == name)) {
            hash.write(name.as_bytes());
            hash.write_u8(0);
            hash.write_u64(state.targets);
        }
        hash.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
lang a "*.a"
lang b "*.b"
fn shout(n) = "{n}!"
fn quiet(n) = n
in a_word transform loud {
  rewrite at { start: 0, end: 0 } as shout(trim("x"))
}
in a_word rule other warn "x" { when quiet(text) == "" }
protocol p {
  method "x/y" (params) = quiet(params)
}
"#;

    /// A kept mapping's keys for `f.a` under `config`: its parse, transform
    /// `loud`'s state, and helper `shout` as a run that evaluated it sees it.
    fn keys(config: &str) -> (u64, TransformState, u64) {
        let loaded = crate::config::load_text("t.dx", config, &crate::config::source::Disk);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors.iter().map(|e| e.message.clone()).collect::<Vec<_>>());
        let keys = MapKeys::new(&loaded.config);
        (keys.parse(Path::new("f.a")), keys.transform("loud").expect("transform"), keys.evaluated(&[crate::config::word_hash("shout")]))
    }

    #[test]
    fn a_mapping_holds_while_only_what_cannot_shape_it_changes() {
        let base = keys(BASE);
        // The protocol now reaches `shout` too, which leaves it the transform's.
        assert_eq!(keys(&BASE.replace("quiet(params)", "shout(params)")), base, "a protocol");
        assert_eq!(keys(&BASE.replace(r#"warn "x""#, r#"warn "y""#)), base, "another rule");
        assert_eq!(keys(&BASE.replace(r#"lang b "*.b""#, r#"lang b "*.b" "*.c""#)), base, "another language");
        assert_eq!(keys(&BASE.replace("fn quiet(n) = n", "fn quiet(n) = [n]")), base, "a helper the transform never reaches");
    }

    #[test]
    fn a_mapping_breaks_when_what_shaped_it_changes() {
        let (parse, loud, shout) = keys(BASE);
        let edited = keys(&BASE.replace(r#""{n}!""#, r#""{n}!!""#));
        assert_eq!((edited.0, edited.1), (parse, loud), "a helper's body counts only where a run evaluated it");
        assert_ne!(edited.2, shout, "where it did");
        assert_ne!(keys(&BASE.replace(r#"trim("x")"#, r#"trim("y")"#)).1.state, loud.state, "its own item");
        assert_ne!(keys(&BASE.replace(r#"lang a "*.a""#, r#"lang a "*.a" "*.z""#)).0, parse, "its language");
        // A `fn` named like the builtin its item calls makes that call mean it.
        assert_ne!(keys(&format!("{BASE}\nfn trim(n) = n")).1.state, loud.state, "a helper shadowing what it reads");
    }
}
