//! The runtime layer grammar: every matcher compiled, wired to its parents,
//! and pre-resolved per language so parsing a file is pure table lookups.

pub mod frontend;
mod parse;
mod shapes;
mod states;
pub mod syntax;
mod text;

pub use dx_tree::tree::{self, FieldOne, Tree};
pub use dx_tree::{Edge, Node, Syntax, ROOT, TEXT};
pub use parse::{full_match, probe, Parser, Probe};
pub use shapes::FieldTargets;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use regex_automata::meta::Cache;

use dx_config::ast::{Config, Dropped, Expr, MatcherDef, Name, Parent};
use dx_config::error::ConfigError;
use dx_config::source::Span;
use dx_core::path_globs::PathGlobs;
use dx_ir::value::Value;
use dx_pattern::class::CharClass;
use dx_pattern::compile::{compile, Inst, Labels, Program};
use dx_pattern::dfa::{guard_prefix, is_pure, Dfa};
use dx_pattern::prefilter::{first_set, max_len, ByteSet, PairSet, Prefilter, PrevSet, RequiredLiteral};
use dx_pattern::Pat;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Matcher {
    pub name: String,
    pub span: Span,
    pub pat: Pat,
    pub prog: Program,
    pub first: ByteSet,
    /// Where overlay searches for this matcher may start.
    pub prefilter: Prefilter,
    /// Text required somewhere in an overlay host before searching candidates.
    pub required: Option<RequiredLiteral>,
    /// Which first two bytes can start a match, when that is selective.
    pub pairs: Option<PairSet>,
    /// Which byte can come right before a match (from a leading lookbehind).
    pub prev: Option<PrevSet>,
    /// The whole matcher as a DFA, when it is pure regex.
    pub dfa: Option<Dfa>,
    /// A DFA for the pure leading part of an impure matcher: a cheap way to
    /// reject positions before running the interpreter.
    pub guard: Option<Dfa>,
    /// Does the program record labelled text (so nodes need the
    /// interpreter even when a DFA decided the match)?
    pub has_captures: bool,
    /// Does the pattern contain * (which decides where children go)?
    pub has_skip: bool,
    /// The matcher this one specialises (`match x like base`).
    pub like: Option<u32>,
    /// `in A layer L match ...`: the named layer (index into
    /// [`Grammar::layers`]) whose tree its nodes go in. Searched anywhere in
    /// its parents' text without consuming it.
    pub layer: Option<u16>,
    /// A node kind of a native front end (`native ts`), not a pattern.
    pub native: Option<NativeKind>,
    /// A native kind's field names: its own, then `token` (its own
    /// punctuation and keywords, `ts_member.token`: the `.`) unless it is one.
    native_labels: Vec<String>,
    /// Languages this matcher is restricted to; `None` means every language.
    gate: Option<Vec<usize>>,
    children: Vec<u32>,
    overlays: Vec<u32>,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct NativeKind {
    /// Index into [`Grammar::natives`].
    pub front: u8,
    pub kind: u16,
    /// A token node (punctuation, keywords), built only when rules need it.
    pub token: bool,
    /// The kind of a whole file's root node.
    pub root: bool,
}

impl NativeKind {
    pub fn is_token(self) -> bool {
        self.token
    }
}

impl std::fmt::Debug for NativeKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "native{}#{}", self.front, self.kind)
    }
}

impl PartialEq for NativeKind {
    fn eq(&self, other: &Self) -> bool {
        (self.front, self.kind) == (other.front, other.kind)
    }
}

impl Eq for NativeKind {}

/// A declared parser enabled as its language's front end by `native <name>`.
pub struct NativeFront {
    pub name: String,
    pub frontend: std::sync::Arc<dyn crate::frontend::Frontend>,
    /// The same front end as declared: what a saved grammar keeps of it.
    declared: std::sync::Arc<syntax::DeclaredFrontend>,
    /// Matcher id of its first node kind; kinds are contiguous.
    pub base: u32,
    /// Label id of each of its fields.
    pub labels: Vec<u16>,
    /// The language it is declared for, whose files are all its to read.
    pub lang: usize,
}

impl serde::Serialize for NativeFront {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (&self.name, &*self.declared, self.base, &self.labels, self.lang).serialize(s)
    }
}

impl<'de> serde::Deserialize<'de> for NativeFront {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let (name, declared, base, labels, lang) = <(String, syntax::DeclaredFrontend, u32, Vec<u16>, usize)>::deserialize(d)?;
        let declared = std::sync::Arc::new(declared);
        Ok(NativeFront { name, frontend: declared.clone(), declared, base, labels, lang })
    }
}

impl NativeFront {
    /// Turns front-end kind and field numbers into this grammar's ids.
    pub fn remap(&self, mut nodes: Vec<Node>) -> Vec<Node> {
        for n in &mut nodes {
            if n.matcher != TEXT {
                n.matcher += self.base;
            }
            for e in &mut n.children {
                e.label = self.labels[e.label as usize];
            }
        }
        nodes
    }
}

impl Matcher {
    /// Field labels of this matcher's pattern, and which matcher each
    /// labelled reference points at.
    pub fn fields(&self) -> Vec<(String, Option<String>)> {
        self.labels().into_iter().map(|l| (l.clone(), self.pat.label_target(&l).map(str::to_string))).collect()
    }

    /// The field names nodes of this matcher can have.
    pub fn labels(&self) -> Vec<String> {
        match self.native {
            Some(_) => self.native_labels.clone(),
            None => self.pat.labels(),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Lang {
    pub name: String,
    pub span: Span,
    pub globs: Vec<String>,
    files: PathGlobs,
    children: Vec<u32>,
    overlays: Vec<u32>,
}

impl Lang {
    /// Does this language own `path` (relative to the project root)?
    pub fn owns(&self, rel_path: &Path) -> bool {
        self.files.matches(rel_path)
    }
}

/// Everything about one language, resolved for fast parsing.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct View {
    children: Vec<Vec<u32>>,
    child_first: Vec<ByteSet>,
    overlays: Vec<Vec<u32>>,
    root_children: Vec<u32>,
    root_prefilter: Prefilter,
    root_overlays: Vec<u32>,
}

/// What only the expression runtime above can answer while a grammar is
/// built. Building a grammar is otherwise self-contained.
pub struct BuildEnv<'a> {
    /// Whether `name` is a built-in function or fact, so a user `fn` may not
    /// take it.
    pub is_builtin: &'a dyn Fn(&str) -> bool,
    pub constant: &'a Constant,
    /// The query functions the semantic layer answers, by name.
    pub queries: &'a [dx_ir::expr::QuerySpec],
}

/// Evaluates a constant `.dx` expression (module-resolution settings are
/// literals, but folding them is rule-expression work): `Err(None)` when it
/// is not a constant (the reasons pushed to the errors), `Err(Some(why))`
/// when evaluating it failed.
pub type Constant = dyn Fn(&Grammar, &Expr, &mut Vec<ConfigError>) -> Result<Value<'static>, Option<String>>;

fn no_builtin(_: &str) -> bool {
    false
}

fn no_constant(_: &Grammar, _: &Expr, _: &mut Vec<ConfigError>) -> Result<Value<'static>, Option<String>> {
    Err(Some("no constant evaluator".into()))
}

impl BuildEnv<'static> {
    /// Builds plain grammars where no built-in names, constants or queries
    /// exist: tests, and the semantic layer's own test helpers.
    #[doc(hidden)]
    pub fn plain() -> BuildEnv<'static> {
        BuildEnv { is_builtin: &no_builtin, constant: &no_constant, queries: &[] }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Grammar {
    shapes: shapes::Shapes,
    pub matchers: Vec<Matcher>,
    pub langs: Vec<Lang>,
    pub labels: Labels,
    /// Every group's final members.
    groups: HashMap<String, Vec<Parent>>,
    pub natives: Vec<NativeFront>,
    /// Per matcher: the native layers its nodes can sit in (directly, or
    /// through pattern layers), so their nodes get built when it is needed.
    pub native_hosts: Vec<Vec<u32>>,
    /// Names of the named layers (`in A layer L`), by index.
    pub layers: Vec<String>,
    views: Vec<View>,
    by_name: HashMap<String, u32>,
    /// Per matcher: itself and its resolved `like` ancestors.
    ancestors: Vec<Vec<u64>>,
    /// Per matcher: itself and the matchers specialising it, ascending.
    specialisations: Vec<Vec<u32>>,
    /// Warm DFA caches, reused across files (building one is not cheap).
    #[serde(skip)]
    cache_pool: Mutex<Vec<DfaCaches>>,
    /// What the config `drop`ped: unknown names that were dropped are
    /// reported at their `drop`.
    pub dropped: Vec<Dropped>,
    /// The config's `fn`s, by index; bodies are compiled once every
    /// function is known (they may call each other).
    pub functions: Vec<UserFn>,
    pub parsers: syntax::Parsers,
}

/// A config `fn`: its name, its arity and its compiled body.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct UserFn {
    pub name: String,
    pub arity: usize,
    #[serde(with = "dx_core::serial::once_lock")]
    pub body: std::sync::OnceLock<dx_ir::expr::CExpr>,
    /// The body as written: what the compiler reads about its result (a
    /// list or not) before every body is compiled.
    pub source: std::sync::Arc<dx_config::ast::Expr>,
}

impl dx_tree::Matchers for Grammar {
    fn in_layer(&self, matcher: u32) -> bool {
        self.matchers[matcher as usize].layer.is_some()
    }

    fn is_a(&self, matcher: u32, of: u32) -> bool {
        Grammar::is_a(self, matcher, of)
    }

    fn has_any(&self, of: u32, present: &[u64]) -> bool {
        self.specialisations(of).iter().any(|&m| {
            let idx = (m as usize) >> 6;
            present.get(idx).is_some_and(|&word| (word >> (m & 63)) & 1 != 0)
        })
    }
}

impl Grammar {
    /// Parses `text` of language `lang` into its layer tree.
    pub fn parse_tree(&self, lang: usize, text: &str) -> Tree {
        self.parse_tree_with(lang, text, None, None)
    }

    /// Like [`Grammar::parse_tree`], searching only overlays flagged in `overlays`.
    pub fn parse_tree_with(&self, lang: usize, text: &str, overlays: Option<&[bool]>, profile: Option<&dx_core::profile::Profile>) -> Tree {
        let mut p = Parser::new(self, lang, text);
        p.enabled_overlays = overlays;
        p.profile = profile;
        let root = p.parse();
        let too_deep = p.too_deep;
        let mut tree = Tree::from_nodes(std::mem::take(&mut p.nodes), std::mem::take(&mut p.holes), root, too_deep);
        tree.layer_roots = std::mem::take(&mut p.layer_roots);
        tree
    }

    /// A front end's tree (in this grammar's ids) with the pattern layers
    /// that live inside it: one tree per file. `layers` (by matcher) limits
    /// which overlays are searched and, under each node, whether its child
    /// layers are built at all (all of them when any is wanted, since they
    /// compete for the same text).
    pub fn graft_tree(&self, lang: usize, text: &str, mut nodes: Vec<Node>, root: u32, layers: Option<&[bool]>, child_layers: bool, profile: Option<&dx_core::profile::Profile>) -> Tree {
        let mut p = Parser::new(self, lang, text);
        p.enabled_overlays = layers;
        p.masked_children = child_layers;
        p.profile = profile;
        let holes = p.graft(&mut nodes, root);
        let too_deep = p.too_deep;
        let layer_roots = std::mem::take(&mut p.layer_roots);
        drop(p);
        let mut tree = Tree::from_nodes(nodes, holes, root, too_deep);
        tree.layer_roots = layer_roots;
        tree
    }
}

impl Grammar {
    pub fn function(&self, name: &str) -> Option<usize> {
        self.functions.iter().position(|f| f.name == name)
    }
}

/// Per-matcher lazy DFA caches for one parser.
#[derive(Default)]
pub struct DfaCaches {
    pub dfa: Vec<Option<Cache>>,
    pub guard: Vec<Option<Cache>>,
}

impl Grammar {
    pub fn take_caches(&self) -> DfaCaches {
        let pooled = self.cache_pool.lock().ok().and_then(|mut p| p.pop());
        pooled.unwrap_or_else(|| {
            let n = self.matchers.len();
            DfaCaches { dfa: (0..n).map(|_| None).collect(), guard: (0..n).map(|_| None).collect() }
        })
    }

    pub fn give_caches(&self, caches: DfaCaches) {
        if caches.dfa.len() == self.matchers.len() {
            if let Ok(mut pool) = self.cache_pool.lock() {
                pool.push(caches);
            }
        }
    }

    pub fn matcher(&self, name: &str) -> Option<u32> {
        self.by_name.get(name).copied()
    }

    /// The matchers that are `base` ([`Grammar::is_a`]), ascending; none for
    /// `ROOT` and `TEXT`.
    pub fn specialisations(&self, base: u32) -> &[u32] {
        self.specialisations.get(base as usize).map_or(&[], Vec::as_slice)
    }

    /// Is matcher `m` `base` itself, or a specialisation of it?
    pub fn is_a(&self, m: u32, base: u32) -> bool {
        m == base
            || self.ancestors.get(m as usize)
                .and_then(|bits| bits.get(base as usize / 64))
                .is_some_and(|word| word & (1 << (base % 64)) != 0)
    }

    /// For every matcher, which matchers can appear inside its nodes (via
    /// children, overlays or references), itself included. Lets the linter
    /// skip overlay searches no active rule could ever see.
    pub fn reach(&self) -> Vec<Vec<bool>> {
        let n = self.matchers.len();
        let edges: Vec<Vec<u32>> = self
            .matchers
            .iter()
            .map(|m| {
                let mut out: Vec<u32> = m.children.iter().chain(&m.overlays).copied().collect();
                m.pat.walk(&mut |p| {
                    if let Pat::Ref { name, .. } = p {
                        out.extend(self.matcher(name));
                    }
                });
                out
            })
            .collect();
        (0..n)
            .map(|start| {
                let mut seen = vec![false; n];
                let mut stack = vec![start as u32];
                while let Some(m) = stack.pop() {
                    if !std::mem::replace(&mut seen[m as usize], true) {
                        stack.extend(&edges[m as usize]);
                    }
                }
                seen
            })
            .collect()
    }

    /// Per language, per matcher: can nodes of it (or of a specialisation)
    /// appear in that language's files? Their trees start at the language's
    /// layers and its front end's kinds; `reach` is [`Grammar::reach`].
    pub fn occurs(&self, reach: &[Vec<bool>]) -> Vec<Vec<bool>> {
        self.langs.iter().enumerate().map(|(li, lang)| {
            let fronts = self.natives.iter().filter(|front| front.lang == li)
                .flat_map(|front| front.base..front.base + front.frontend.kinds().len() as u32);
            let mut seen = vec![false; self.matchers.len()];
            for root in lang.children.iter().chain(&lang.overlays).copied().chain(fronts) {
                for (seen, &reached) in seen.iter_mut().zip(&reach[root as usize]) {
                    *seen |= reached;
                }
            }
            (0..self.matchers.len()).map(|m| self.specialisations(m as u32).iter().any(|&s| seen[s as usize])).collect()
        }).collect()
    }

    /// The pattern of a pure matcher (one a DFA can inline).
    pub fn pure_pat(&self, name: &str) -> Option<&Pat> {
        let m = &self.matchers[self.matcher(name)? as usize];
        m.dfa.as_ref().map(|_| &m.pat)
    }

    pub fn lang(&self, name: &str) -> Option<usize> {
        self.langs.iter().position(|l| l.name == name)
    }

    /// The front end reading files of language `lang`.
    pub fn native_for(&self, lang: usize) -> Option<usize> {
        self.natives.iter().position(|front| front.lang == lang)
    }

    pub fn lang_for(&self, rel_path: &Path) -> Option<usize> {
        // Later definitions win, so users can override std languages.
        self.langs.iter().rposition(|l| l.owns(rel_path))
    }

    pub fn view(&self, lang: usize) -> &View {
        &self.views[lang]
    }

    pub fn build(config: &Config, errors: &mut Vec<ConfigError>, env: &BuildEnv<'_>) -> Grammar {
        let mut langs: Vec<Lang> = Vec::new();
        for def in &config.langs {
            if let Some(prev) = langs.iter().position(|l| l.name == def.name.text) {
                // Redefining a language replaces its file globs.
                langs.remove(prev);
            }
            let files = match PathGlobs::new(def.globs.iter().map(|(g, _)| g.as_str())) {
                Ok(f) => f,
                Err((glob, e)) => {
                    let span = def.globs.iter().find(|(g, _)| *g == glob).map_or(def.name.span, |(_, s)| *s);
                    errors.push(ConfigError::new(span, format!("invalid glob `{glob}`: {e}")));
                    PathGlobs::default()
                }
            };
            langs.push(Lang {
                name: def.name.text.clone(),
                span: def.name.span,
                globs: def.globs.iter().map(|(g, _)| g.clone()).collect(),
                files,
                children: Vec::new(),
                overlays: Vec::new(),
            });
        }

        // Pass 1: names, so patterns may reference matchers defined later.
        let mut by_name: HashMap<String, u32> = HashMap::new();
        let mut defs = Vec::new();
        for def in &config.matchers {
            let Some((pat, span)) = &def.pattern else { continue };
            if let Some(&prev) = by_name.get(&def.name.text) {
                let prev_span = config.matchers.iter().filter(|d| d.pattern.is_some()).nth(prev as usize).map(|d| d.name.span);
                errors.push(
                    ConfigError::new(def.name.span, format!("matcher `{}` is defined twice", def.name.text))
                        .related(prev_span, "first defined here")
                        .note("`override match name pattern` replaces it; `in parent match name` (no pattern) attaches it to more parents"),
                );
                continue;
            }
            by_name.insert(def.name.text.clone(), defs.len() as u32);
            defs.push((def, pat, *span));
        }

        // Pass 2: compile.
        let mut labels = Labels::default();
        let mut matchers = Vec::with_capacity(defs.len());
        for (def, pat, span) in &defs {
            let mut pat = (*pat).clone();
            let prog = match compile(&pat, &by_name, &mut labels) {
                Ok(p) => p,
                Err(e) => {
                    let mut err = ConfigError::new(*span, format!("in matcher `{}`: {e}", def.name.text));
                    if let Some(unknown) = e.strip_prefix("unknown matcher `").and_then(|r| r.strip_suffix('`')) {
                        err = match Dropped::find(&config.dropped, unknown) {
                            Some(d) => d.still_used(*span),
                            None => err.suggest(unknown, by_name.keys().map(String::as_str)),
                        };
                    }
                    errors.push(err);
                    // The rest of the config still lints: this matcher just
                    // never matches.
                    pat = Pat::Class(CharClass::new(Vec::new(), Vec::new(), false));
                    compile(&pat, &by_name, &mut labels).unwrap_or_default()
                }
            };
            // Patterns may be able to match empty text (the engine skips
            // empty matches), but not *only* empty text.
            if max_len(&pat) == Some(0) {
                errors.push(
                    ConfigError::new(*span, format!("matcher `{}` can only match empty text", def.name.text))
                        .note("layers never match empty text, so this matcher would never match"),
                );
            }
            let prev = PrevSet::build(&pat);
            matchers.push(Matcher {
                name: def.name.text.clone(),
                span: def.name.span,
                pat,
                prog,
                first: ByteSet::default(),
                prefilter: Prefilter::All,
                required: None,
                pairs: None,
                prev,
                dfa: None,
                guard: None,
                has_captures: false,
                has_skip: false,
                like: None,
                layer: None,
                native: None,
                native_labels: Vec::new(),
                gate: Some(Vec::new()),
                children: Vec::new(),
                overlays: Vec::new(),
            });
        }
        let natives = add_natives(config, &langs, &mut matchers, &mut by_name, &mut labels, errors);

        // Pass 3: parents (definitions and `in x match y` attachments), with
        // groups resolved to their final members.
        let groups = resolve_groups(config, &by_name, errors);
        let mut ungated = vec![false; matchers.len()];
        let mut layers: Vec<String> = Vec::new();
        for def in &config.matchers {
            let Some(&id) = by_name.get(&def.name.text) else {
                if def.pattern.is_none() {
                    errors.push(match Dropped::find(&config.dropped, &def.name.text) {
                        Some(d) => d.still_used(def.name.span),
                        None => ConfigError::new(def.name.span, format!("unknown matcher `{}`", def.name.text))
                            .suggest(&def.name.text, by_name.keys().map(String::as_str)),
                    });
                }
                continue;
            };
            if matchers[id as usize].native.is_some() {
                errors.push(ConfigError::new(
                    def.name.span,
                    format!("`{}` is a native layer: its nodes come from its front end, not from parents", def.name.text),
                ));
                continue;
            }
            let parents: Vec<&Parent> = def
                .parents
                .iter()
                .flat_map(|p| match p {
                    Parent::Matcher(n) if groups.contains_key(&n.text) => groups[&n.text].iter().collect(),
                    other => vec![other],
                })
                .collect();
            let overlay = def.layer.is_some();
            if let Some(l) = &def.layer {
                let at = match layers.iter().position(|n| *n == l.text) {
                    Some(at) => at,
                    None => {
                        layers.push(l.text.clone());
                        layers.len() - 1
                    }
                };
                matchers[id as usize].layer = Some(at as u16);
            }
            for parent in parents {
                match parent {
                    Parent::Lang(name) => match langs.iter().position(|l| l.name == name.text) {
                        Some(li) => {
                            let lang = &mut langs[li];
                            push_unique(if overlay { &mut lang.overlays } else { &mut lang.children }, id);
                            if let Some(gate) = &mut matchers[id as usize].gate {
                                if !gate.contains(&li) {
                                    gate.push(li);
                                }
                            }
                        }
                        None => errors.push(
                            ConfigError::new(name.span, format!("unknown language `.{}`", name.text))
                                .note("declare it with `lang name \"*.ext\"`")
                                .suggest(&name.text, langs.iter().map(|l| l.name.as_str())),
                        ),
                    },
                    Parent::AnyLang(_) => {
                        for lang in &mut langs {
                            push_unique(if overlay { &mut lang.overlays } else { &mut lang.children }, id);
                        }
                        ungated[id as usize] = true;
                    }
                    // Inside a native layer too: matched across its node's
                    // text once the front end has built the tree.
                    Parent::Matcher(name) => match by_name.get(&name.text) {
                        Some(&pid) => {
                            let p = &mut matchers[pid as usize];
                            push_unique(if overlay { &mut p.overlays } else { &mut p.children }, id);
                        }
                        None => errors.push(match Dropped::find(&config.dropped, &name.text) {
                            Some(d) => d.still_used(name.span),
                            None => ConfigError::new(name.span, format!("unknown parent matcher `{}`", name.text))
                                .suggest(&name.text, by_name.keys().map(String::as_str)),
                        }),
                    },
                }
            }
        }
        for (m, ungated) in matchers.iter_mut().zip(ungated) {
            if ungated || m.gate.as_ref().is_some_and(Vec::is_empty) {
                m.gate = None;
            }
        }
        resolve_likes(&mut matchers, &defs, &by_name, &config.dropped, errors);

        // First-byte sets: a fixpoint, since references can be mutual.
        loop {
            let mut changed = false;
            for i in 0..matchers.len() {
                let mut set = ByteSet::default();
                let refs = |name: &str| by_name.get(name).map(|&j| matchers[j as usize].first.clone()).unwrap_or_default();
                first_set(&matchers[i].pat, &refs, &mut set);
                if set != matchers[i].first {
                    matchers[i].first = set;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for i in 0..matchers.len() {
            let refs = |name: &str| by_name.get(name).map(|&j| matchers[j as usize].first.clone()).unwrap_or_default();
            let pre = Prefilter::build(&matchers[i].pat, &refs);
            let pairs = PairSet::build(&matchers[i].pat, &refs);
            matchers[i].prefilter = pre;
            matchers[i].pairs = pairs;
        }

        compile_fast_paths(&mut matchers, &by_name, errors);
        check_left_recursion(&matchers, &by_name, errors);

        let views = (0..langs.len()).map(|li| build_view(li, &langs[li], &matchers)).collect();
        let native_hosts = native_hosts(&matchers);
        let mut specialisations = vec![Vec::new(); matchers.len()];
        let ancestors = matchers.iter().enumerate().map(|(id, _)| {
            let mut bits = vec![0; matchers.len().div_ceil(64)];
            let mut current = Some(id as u32);
            while let Some(m) = current {
                bits[m as usize / 64] |= 1 << (m % 64);
                specialisations[m as usize].push(id as u32);
                current = matchers[m as usize].like;
            }
            bits
        }).collect();
        let mut grammar = Grammar {
            shapes: shapes::Shapes::default(),
            ancestors,
            specialisations,
            native_hosts,
            layers,
            matchers,
            langs,
            labels,
            groups,
            natives,
            views,
            by_name,
            cache_pool: Mutex::new(Vec::new()),
            dropped: config.dropped.clone(),
            functions: user_functions(config, errors, env.is_builtin, env.queries),
            parsers: syntax::Parsers::build(&config.parsers, errors),
        };
        grammar.shapes = shapes::Shapes::build(&grammar);
        grammar
    }

    /// The native node kind of matcher `m`, if it has one.
    pub fn native_kind(&self, m: u32) -> Option<NativeKind> {
        self.matchers.get(m as usize).and_then(|x| x.native)
    }

    /// A group's members (`group name a or .lang`), nested groups flattened.
    pub fn group(&self, name: &str) -> Option<&[Parent]> {
        self.groups.get(name).map(Vec::as_slice)
    }

}

/// Registers the node kinds of every `native <name>` front end as matchers.
fn add_natives(
    config: &Config,
    langs: &[Lang],
    matchers: &mut Vec<Matcher>,
    by_name: &mut HashMap<String, u32>,
    labels: &mut Labels,
    errors: &mut Vec<ConfigError>,
) -> Vec<NativeFront> {
    let mut fronts: Vec<NativeFront> = Vec::new();
    for name in &config.natives {
        if fronts.iter().any(|f| f.name == name.text) {
            continue;
        }
        // The declared parser of that name owns its language's root.
        let Some(parser) = config.parsers.iter().rfind(|parser| parser.name.text == name.text) else {
            errors.push(ConfigError::new(name.span, format!("no parser `{}` above", name.text))
                .note("`native <name>` makes a `parser <name> in <lang>` its language's front end (`import .ts` declares `ts`)"));
            continue;
        };
        let Some(lang) = langs.iter().position(|lang| lang.name == parser.language.text) else {
            errors.push(ConfigError::new(name.span, format!("`native {}`: no language `{}`", name.text, parser.language.text)));
            continue;
        };
        let declared = match syntax::DeclaredFrontend::build(parser) {
            Ok(front) => std::sync::Arc::new(front),
            Err(error) => {
                errors.push(ConfigError::new(name.span, format!("`native {}`: {error}", name.text)));
                continue;
            }
        };
        let front: std::sync::Arc<dyn crate::frontend::Frontend> = declared.clone();
        let base = matchers.len() as u32;
        let field_names = front.fields();
        let token_field = &field_names[front.token_field() as usize];
        for (kind, layer) in front.kinds().iter().enumerate() {
            let kind = kind as u16;
            if by_name.contains_key(layer.as_str()) {
                errors.push(ConfigError::new(name.span, format!("`native {}` defines `{layer}`, which is already a matcher", name.text)));
            } else {
                by_name.insert(layer.to_string(), matchers.len() as u32);
            }
            let token = front.is_token(kind);
            let native_labels = front.kind_fields(kind).into_iter().map(|field| field_names[field as usize].clone())
                .chain((!token).then(|| token_field.clone())).collect();
            matchers.push(Matcher {
                name: layer.to_string(),
                span: name.span,
                pat: Pat::Class(CharClass::new(Vec::new(), Vec::new(), false)),
                prog: Program::default(),
                first: ByteSet::default(),
                prefilter: Prefilter::All,
                required: None,
                pairs: None,
                prev: None,
                dfa: None,
                guard: None,
                has_captures: false,
                has_skip: false,
                like: None,
                layer: None,
                native: Some(NativeKind { front: fronts.len() as u8, kind, token, root: kind == front.root_kind() }),
                native_labels,
                gate: None,
                children: Vec::new(),
                overlays: Vec::new(),
            });
        }
        let labels = field_names.iter().map(|f| labels.intern(f)).collect();
        fronts.push(NativeFront { name: name.text.clone(), frontend: front, declared, base, labels, lang });
    }
    fronts
}

impl Grammar {
    /// A rule's `indent` targets as (matcher, field) pairs, groups expanded.
    pub fn indent_targets(&self, targets: &[(Parent, Option<Name>)], errors: &mut Vec<ConfigError>) -> Vec<(u32, Option<u16>)> {
        let mut out = Vec::new();
        for (parent, field) in targets {
            let members: Vec<&Parent> = match parent {
                Parent::Matcher(n) if self.groups.contains_key(&n.text) => self.groups[&n.text].iter().collect(),
                other => vec![other],
            };
            for member in members {
                let name = match member {
                    Parent::Matcher(name) => name,
                    Parent::Lang(name) => {
                        errors.push(ConfigError::new(name.span, "a language root has no inside to indent").note("indent its brackets or blocks instead"));
                        continue;
                    }
                    Parent::AnyLang(span) => {
                        errors.push(ConfigError::new(*span, "a language root has no inside to indent").note("indent its brackets or blocks instead"));
                        continue;
                    }
                };
                let Some(id) = self.matcher(&name.text) else {
                    errors.push(match Dropped::find(&self.dropped, &name.text) {
                        Some(d) => d.still_used(name.span),
                        None => ConfigError::new(name.span, format!("unknown matcher `{}`", name.text))
                            .suggest(&name.text, self.by_name.keys().map(String::as_str)),
                    });
                    continue;
                };
                let label = match field {
                    None => None,
                    Some(f) => {
                        let has = self.matchers[id as usize].fields().iter().any(|(l, _)| *l == f.text);
                        match self.labels.get(&f.text).filter(|_| has) {
                            Some(l) => Some(l),
                            None => {
                                errors.push(ConfigError::new(f.span, format!("`{}` has no field `{}`", name.text, f.text)));
                                continue;
                            }
                        }
                    }
                };
                if !out.contains(&(id, label)) {
                    out.push((id, label));
                }
            }
        }
        out
    }
}

/// The config's functions; a name taken twice, or by a built-in function,
/// fact or query function, is an error (the later definition is left out).
pub fn function_declarations<'a>(config: &'a Config, errors: &mut Vec<ConfigError>, is_builtin: &dyn Fn(&str) -> bool, queries: &[dx_ir::expr::QuerySpec]) -> Vec<&'a dx_config::ast::FnDef> {
    let mut out = Vec::new();
    let mut names = std::collections::HashSet::new();
    for def in &config.functions {
        let name = &def.name.text;
        if is_builtin(name) || queries.iter().any(|query| query.name == name) {
            errors.push(ConfigError::new(def.name.span, format!("`{name}` is a built-in function or fact; pick another name")));
        } else if !names.insert(name.as_str()) {
            errors.push(ConfigError::new(def.name.span, format!("function `{name}` is defined twice")));
        } else {
            out.push(&**def);
        }
    }
    out
}

fn user_functions(config: &Config, errors: &mut Vec<ConfigError>, is_builtin: &dyn Fn(&str) -> bool, queries: &[dx_ir::expr::QuerySpec]) -> Vec<UserFn> {
    function_declarations(config, errors, is_builtin, queries)
        .into_iter()
        .map(|def| UserFn { name: def.name.text.clone(), arity: def.params.len(), body: std::sync::OnceLock::new(), source: def.body.clone() })
        .collect()
}

fn compile_fast_paths(matchers: &mut [Matcher], by_name: &HashMap<String, u32>, errors: &mut Vec<ConfigError>) {
    // A DFA cannot skip an empty match to find a longer one, so patterns
    // that could match empty always run on the interpreter.
    let pure: Vec<bool> = matchers.iter().map(|m| m.native.is_none() && is_pure(&m.pat) && !m.pat.nullable()).collect();
    let mut built = Vec::with_capacity(matchers.len());
    {
        let ms: &[Matcher] = matchers;
        let resolve = |name: &str| by_name.get(name).filter(|&&j| pure[j as usize]).map(|&j| &ms[j as usize].pat);
        for (i, m) in ms.iter().enumerate() {
            let result = if pure[i] {
                Dfa::new(&m.pat, &resolve).map(|d| (Some(d), None))
            } else {
                guard_prefix(&m.pat, &resolve).map(|g| Dfa::new(&g, &resolve)).transpose().map(|g| (None, g))
            };
            match result {
                Ok(pair) => built.push(pair),
                Err(e) => {
                    errors.push(ConfigError::new(m.span, format!("matcher `{}` cannot compile: {e}", m.name)));
                    built.push((None, None));
                }
            }
        }
    }
    let firsts: Vec<ByteSet> = matchers.iter().map(|m| m.first.clone()).collect();
    for (m, (dfa, guard)) in matchers.iter_mut().zip(built) {
        m.dfa = dfa;
        m.guard = guard;
        m.required = if m.dfa.is_none() && m.native.is_none() { RequiredLiteral::build(&m.pat) } else { None };
        m.has_captures = m.prog.insts.iter().any(|i| matches!(i, Inst::Save(_)));
        m.has_skip = m.prog.insts.iter().any(|i| matches!(i, Inst::Skip(_)));
        let call_first = |id: u32| firsts[id as usize].clone();
        for pc in 1..m.prog.insts.len() {
            if let (Inst::Skip(idx), Inst::Split(after, _)) = (m.prog.insts[pc], m.prog.insts[pc - 1]) {
                m.prog.skip_stops[idx as usize] = m.prog.first_from(after as usize, &call_first);
            }
        }
    }
}

/// Final members of every `group`, with nested groups flattened. Every
/// `group name ...` line adds members. A group cannot share a name with a
/// matcher.
fn resolve_groups(config: &Config, by_name: &HashMap<String, u32>, errors: &mut Vec<ConfigError>) -> HashMap<String, Vec<Parent>> {
    let mut raw: HashMap<String, Vec<Parent>> = HashMap::new();
    for g in &config.groups {
        if by_name.contains_key(&g.name.text) {
            errors.push(ConfigError::new(g.name.span, format!("`{}` is already a matcher; groups need their own name", g.name.text)));
            continue;
        }
        for p in &g.parents {
            if let (Parent::Matcher(n), Some(d)) = (p, Dropped::find(&config.dropped, &p.text())) {
                if !by_name.contains_key(&n.text) {
                    errors.push(d.still_used(n.span));
                }
            }
        }
        raw.entry(g.name.text.clone()).or_default().extend(g.parents.iter().cloned());
    }
    fn flatten(name: &str, raw: &HashMap<String, Vec<Parent>>, seen: &mut Vec<String>, out: &mut Vec<Parent>) {
        if seen.iter().any(|s| s == name) {
            return;
        }
        seen.push(name.to_string());
        for p in &raw[name] {
            match p {
                Parent::Matcher(n) if raw.contains_key(&n.text) => flatten(&n.text, raw, seen, out),
                other => out.push(other.clone()),
            }
        }
    }
    raw.keys()
        .map(|name| {
            let mut out = Vec::new();
            flatten(name, &raw, &mut Vec::new(), &mut out);
            (name.clone(), out)
        })
        .collect()
}

/// Resolves `like` bases and gives every specialisation its bases'
/// children and overlays (own ones first, so they win ties).
fn resolve_likes(
    matchers: &mut [Matcher],
    defs: &[(&MatcherDef, &Pat, Span)],
    by_name: &HashMap<String, u32>,
    dropped: &[Dropped],
    errors: &mut Vec<ConfigError>,
) {
    for (i, (def, _, _)) in defs.iter().enumerate() {
        let Some(base) = &def.like else { continue };
        match by_name.get(&base.text) {
            Some(&b) => matchers[i].like = Some(b),
            None => errors.push(match Dropped::find(dropped, &base.text) {
                Some(d) => d.still_used(base.span),
                None => ConfigError::new(base.span, format!("unknown matcher `{}`", base.text))
                    .suggest(&base.text, by_name.keys().map(String::as_str)),
            }),
        }
    }
    // Reject cycles before walking chains.
    for start in 0..matchers.len() {
        let mut seen = vec![false; matchers.len()];
        let mut m = start;
        while let Some(next) = matchers[m].like {
            if std::mem::replace(&mut seen[m], true) {
                errors.push(ConfigError::new(matchers[start].span, format!("matcher `{}` is `like` itself", matchers[start].name)));
                matchers[start].like = None;
                break;
            }
            m = next as usize;
        }
    }
    let originals: Vec<(Vec<u32>, Vec<u32>)> = matchers.iter().map(|m| (m.children.clone(), m.overlays.clone())).collect();
    for i in 0..matchers.len() {
        let mut base = matchers[i].like;
        while let Some(b) = base {
            let (children, overlays) = &originals[b as usize];
            for &c in children {
                push_unique(&mut matchers[i].children, c);
            }
            for &o in overlays {
                push_unique(&mut matchers[i].overlays, o);
            }
            base = matchers[b as usize].like;
        }
    }
}

fn push_unique(list: &mut Vec<u32>, id: u32) {
    if !list.contains(&id) {
        list.push(id);
    }
}

fn active(m: &Matcher, lang: usize) -> bool {
    m.gate.as_ref().is_none_or(|g| g.contains(&lang))
}

fn build_view(li: usize, lang: &Lang, matchers: &[Matcher]) -> View {
    let gated = |list: &[u32]| -> Vec<u32> { list.iter().copied().filter(|&c| active(&matchers[c as usize], li)).collect() };
    let union = |list: &[u32]| {
        let mut set = ByteSet::default();
        for &c in list {
            set.union(&matchers[c as usize].first);
        }
        set
    };
    let children: Vec<Vec<u32>> = matchers.iter().map(|m| gated(&m.children)).collect();
    let child_first = children.iter().map(|c| union(c)).collect();
    let root_children = gated(&lang.children);
    View {
        children,
        child_first,
        overlays: matchers.iter().map(|m| gated(&m.overlays)).collect(),
        root_prefilter: Prefilter::from_set(&union(&root_children)),
        root_children,
        root_overlays: gated(&lang.overlays),
    }
}

/// For each pattern matcher, the native matchers it can be nested in.
fn native_hosts(matchers: &[Matcher]) -> Vec<Vec<u32>> {
    let mut hosts: Vec<Vec<u32>> = vec![Vec::new(); matchers.len()];
    loop {
        let mut changed = false;
        for (p, m) in matchers.iter().enumerate() {
            let from: Vec<u32> = if m.native.is_some() { vec![p as u32] } else { hosts[p].clone() };
            for &c in m.children.iter().chain(&m.overlays) {
                if matchers[c as usize].native.is_some() {
                    continue;
                }
                for &h in &from {
                    if !hosts[c as usize].contains(&h) {
                        hosts[c as usize].push(h);
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            return hosts;
        }
    }
}

/// Matchers that can call themselves without consuming text would loop
/// forever; reject them up front with the cycle spelled out.
fn check_left_recursion(matchers: &[Matcher], by_name: &HashMap<String, u32>, errors: &mut Vec<ConfigError>) {
    let leading: Vec<Vec<u32>> = matchers
        .iter()
        .map(|m| {
            let mut out = Vec::new();
            leading_calls(&m.pat, by_name, &m.children, &mut out);
            out
        })
        .collect();
    let mut state = vec![0u8; matchers.len()]; // 0 new, 1 on stack, 2 done
    let mut path = Vec::new();
    for start in 0..matchers.len() {
        if let Some(cycle) = visit(start as u32, &leading, &mut state, &mut path) {
            let names: Vec<&str> = cycle.iter().map(|&i| matchers[i as usize].name.as_str()).collect();
            errors.push(
                ConfigError::new(matchers[cycle[0] as usize].span, format!("left recursion: {}", names.join(" -> ")))
                    .note("a matcher may only reach itself after consuming text; use `in parent match child` for nesting"),
            );
            return;
        }
    }
}

fn visit(i: u32, leading: &[Vec<u32>], state: &mut [u8], path: &mut Vec<u32>) -> Option<Vec<u32>> {
    match state[i as usize] {
        1 => {
            let from = path.iter().position(|&p| p == i).unwrap_or(0);
            let mut cycle = path[from..].to_vec();
            cycle.push(i);
            return Some(cycle);
        }
        2 => return None,
        _ => {}
    }
    state[i as usize] = 1;
    path.push(i);
    for &next in &leading[i as usize] {
        if let Some(c) = visit(next, leading, state, path) {
            return Some(c);
        }
    }
    path.pop();
    state[i as usize] = 2;
    None
}

/// Matchers `pat` may call at its very first position. Returns nullable.
fn leading_calls(pat: &Pat, by_name: &HashMap<String, u32>, children: &[u32], out: &mut Vec<u32>) -> bool {
    match pat {
        Pat::Ref { name, .. } => {
            if let Some(&id) = by_name.get(name) {
                out.push(id);
            }
            false
        }
        Pat::Skip => {
            out.extend_from_slice(children);
            true
        }
        Pat::Seq(items) => items.iter().all(|p| leading_calls(p, by_name, children, out)),
        Pat::Alt(items) => items.iter().fold(false, |n, p| leading_calls(p, by_name, children, out) | n),
        Pat::Repeat { inner, min, .. } => leading_calls(inner, by_name, children, out) || *min == 0,
        Pat::Capture { inner, .. } => leading_calls(inner, by_name, children, out),
        other => other.nullable(),
    }
}

#[cfg(test)]
mod precheck_tests {
    use super::*;
    use dx_config::source::Disk;

    fn fixture() -> Grammar {
        grammar(r#"
lang t "*.t"
match quoted /"(?:\\[\s\S]|[^"\\])*"/
match comment /\/\*/ until /\*\//
in comment match quoted
match gap /\s+/ or comment
in .t layer attributes match attributes module:quoted gap* /\b(?:with|assert)/ gap* open:/\{/ until close:/\}/ /\s*\z/
in attributes {
  match quoted
  match gap
}
"#)
    }

    fn grammar(source: &str) -> Grammar {
        let loaded = dx_config::load_text("guard.dx", source, &Disk);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        let mut errors = Vec::new();
        let grammar = Grammar::build(&loaded.config, &mut errors, &BuildEnv::plain());
        assert!(errors.is_empty(), "{errors:?}");
        grammar
    }

    #[test]
    fn specialisations_keep_transitive_ancestors_without_sibling_matches() {
        let grammar = grammar(r#"
lang t "*.t"
match root "r"
match branch like root "b"
match leaf like branch "l"
match sibling like root "s"
"#);
        let ids: Vec<_> = ["root", "branch", "leaf", "sibling"].map(|name| grammar.matcher(name).unwrap()).into();
        for (i, &m) in ids.iter().enumerate() {
            for (j, &base) in ids.iter().enumerate() {
                assert_eq!(grammar.is_a(m, base), i == j || j == 0 || i == 2 && j == 1);
            }
        }
        for sentinel in [ROOT, TEXT, grammar.matchers.len() as u32, u32::MAX - 2] {
            assert!(grammar.is_a(sentinel, sentinel));
            for &m in &ids {
                assert!(!grammar.is_a(m, sentinel));
                assert!(!grammar.is_a(sentinel, m));
            }
        }
    }

    #[test]
    fn definitive_rejection_preserves_depth_limits_when_matching_is_needed() {
        let grammar = grammar(r#"
lang t "*.t"
match prefix "prefix"
match branch "a" branch or "b"
in .t layer candidate match candidate prefix branch "suffix"
"#);
        let deep = format!("prefix{}b", "a".repeat(4096));
        assert!(!grammar.parse_tree(0, &deep).too_deep);
        assert!(grammar.parse_tree(0, &(deep + "suffix")).too_deep);
    }

    #[test]
    fn missing_required_text_skips_overlay_interpreter() {
        use std::sync::atomic::Ordering;
        let grammar = fixture();
        let id = grammar.matcher("attributes").unwrap();
        for source in [r#""module""#, r#""module" /* irrelevant */"#] {
            let profile = dx_core::profile::Profile::new(grammar.matchers.len(), 0, 0, []);
            grammar.parse_tree_with(0, source, None, Some(&profile));
            assert_eq!(profile.matcher_runs[id as usize].load(Ordering::Relaxed), 0, "{source}");
        }
    }

    #[test]
    fn prechecks_preserve_reachable_children_fields_order_and_inside_ranges() {
        for source in [
            r#""module" with {a:"x"}"#,
            r#""module" /* gap */ assert {a:"x"}"#,
            r#""module" /* "*/" hidden */ with {a:"x"}"#,
            "\"m\u{e9}\\\"odule\"\r\n/* gap */\u{2028}with\u{2029}{a:\"x\"}",
            r#""with-assert-module" /* with { } */"#,
            r#""module" /* early */ junk /* late */ with {a:"x"}"#,
        ] {
            let mut grammar = fixture();
            let observed = |tree: Tree| {
                let signature = tree.order.iter().map(|&id| {
                    let node = tree.node(id);
                    let edges = tree.children(id).iter().map(|edge| {
                        let child = tree.node(edge.node);
                        (edge.label, child.matcher, child.start, child.end)
                    }).collect::<Vec<_>>();
                    let parent = tree.parent(id).map(|p| {
                        let node = tree.node(p);
                        (node.matcher, node.start, node.end)
                    });
                    (node.matcher, node.start, node.end, tree.label(id), parent, tree.hole(id), edges)
                }).collect::<Vec<_>>();
                (tree.too_deep, signature)
            };
            let filtered = observed(grammar.parse_tree(0, source));
            for matcher in &mut grammar.matchers {
                matcher.guard = None;
                matcher.required = None;
            }
            assert_eq!(filtered, observed(grammar.parse_tree(0, source)), "{source}");
        }
    }
}
