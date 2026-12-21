//! Item-level parser. Pulls tokens from a [`Stream`], so imports and macro
//! expansions are just more tokens arriving in place.

mod calls;
mod effects;
mod expr;
mod language;
mod modules;
mod pattern;
mod schema;
mod syntax;
mod values;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use super::ast::*;
use super::error::ConfigError;
use super::lexer::{lex, Tk, Token};
use super::source::{normalize_path, SourceMap, SourceProvider, Span};
use super::std_lib;
use super::stream::{MacroDef, Stream};
use dx_pattern::class::CharClass;
use dx_pattern::Pat;

/// Words with a meaning in items, clauses or patterns; they cannot name
/// macros or matchers.
const RESERVED: &[&str] = &[
    "import", "macro", "lang", "group", "match", "in", "layer", "rule", "indent", "dedent", "like", "set", "ignore", "option", "when",
    "fix", "rewrite", "protocol", "as", "files", "report", "until", "or", "if", "then", "else", "true", "false", "null", "off", "hint", "info",
    "warn", "error", "native", "let", "drop", "override", "forward", "is", "define", "schema", "each", "language",
];

/// Words defining something written like a rule on a context's layers.
const RULE_WORDS: [&str; 9] = ["rule", "transform", "highlight", "hover", "lens", "inlay", "index", "definition", "references"];

/// Items about names and effects; words only
/// in item position on a layer.
const NAME_ITEMS: &[&str] = &["scope", "declares", "resolves", "targets", "unwraps", "widens", "defines", "refers", "constrains", "defaults", "enumerates", "assigned", "fits", "carries", "arguments", "indexed", "members", "member", "runs", "labels", "opaque", "exports", "globals", "uses", "merges",
    "signature", "signatures", "calls", "constructs", "discards", "identity", "optional", "flag", "variance", "generics", "overloads", "pack"];

/// Other words items and clauses start with.
const ITEM_WORDS: &[&str] = &[
    "fn", "@macro", "@each", "protocol", "method", "parser", "extend", "production", "token", "pair", "exclusive", "trait", "top", "dynamic",
    "skip", "keys", "product", "apparent", "spells", "module_resolution", "command", "server", "search", "severity", "default", "suggest", "requires", "defer",
    "by", "from", "not", "highlight", "transform", "edit", "with", "commands",
];

/// Whether `word` has a meaning of its own in `.dx` (editors colour it as
/// a keyword wherever it names nothing).
pub fn is_keyword(word: &str) -> bool {
    [RESERVED, &RULE_WORDS, NAME_ITEMS, ITEM_WORDS].iter().any(|words| words.contains(&word))
}

/// What the lines of a `{ ... }` block (or one `in ...` line) are about:
/// their parent layers, or what their rules check.
#[derive(Clone)]
struct Context {
    /// Layers, languages or groups, each maybe narrowed to a field.
    parents: Vec<(Parent, Option<Name>)>,
    /// `in A layer L`: matchers defined here form the named layer `L`.
    layer: Option<Name>,
}

/// A rule target for one context parent.
fn target_of((parent, field): &(Parent, Option<Name>)) -> Target {
    match (parent, field) {
        (Parent::Lang(name), _) => Target::Lang(name.clone()),
        (Parent::AnyLang(span), _) => Target::Lang(Name { text: "*".into(), span: *span }),
        (Parent::Matcher(name), None) => Target::Matcher(name.clone()),
        (Parent::Matcher(name), Some(f)) => Target::Field(name.clone(), f.clone()),
    }
}

/// What a configuring `rule name ...` line sets: `set option value` lines in
/// its block, and the line's own `set value` (the default option).
#[derive(Default)]
struct Settings {
    options: Vec<(Name, Expr)>,
    value: Option<Expr>,
}

pub struct Parser<'a> {
    ts: Stream,
    sources: &'a mut SourceMap,
    provider: &'a dyn SourceProvider,
    pub errors: Vec<ConfigError>,
    imported: HashSet<String>,
    pub config: Config,
    /// The config loading starts from (not the prelude, an import or a
    /// folded nested config): it may declare commands and servers.
    root: Option<super::source::FileId>,
    /// Files imported `with commands` by a file that may declare them.
    command_files: HashSet<super::source::FileId>,
    /// Bracket depth inside expressions; operators may only continue onto
    /// the next line while it is above zero.
    expr_depth: usize,
    /// The bracket depth of the inline pipeline step being read: there a
    /// `|>` ends the step instead of starting a pipeline.
    pipe_step: Option<usize>,
    /// Reading `when { }` arms: a line starting with `is`/`not` starts an arm.
    in_arms: bool,
    /// Reading one comma slot (a call argument, list item, record value,
    /// index): it holds one value, so joining texts there needs `( )`.
    in_slot: bool,
    /// Inside a name item (`declares ... where filter in nearest block`):
    /// there `in` belongs to the item, not the membership operator.
    no_in: bool,
    /// Set by `override`: the next definition replaces an existing one.
    overriding: Option<Span>,
    /// Rules `override` replaced: the rule item that did it counts toward them.
    replaced: Vec<String>,
    /// The globs of the `extend parser` block just read, when they gate all
    /// of it ([`Config::scoped_items`]).
    front_globs: Option<Vec<String>>,
    /// Inside a rule's `each ... { }` block: `let`s and `when`s are per item.
    item_block: bool,
    /// Macros the current rule block defined, removed when it closes.
    local_macros: Vec<Rc<str>>,
    /// Inside `define { ... }`: rules are defined but off.
    defining: usize,
    /// Conditions of the `when cond { ... }` blocks around the current item.
    conditions: Vec<Expr>,
    /// Items started so far, nested ones included.
    items_started: usize,
    /// Items started and sources read before the configuration's own text
    /// (the prelude's: fixed text, so equal for every configuration).
    before_entry: (usize, usize),
    /// Inside `files "glob" { ... }` (or a folded nested config): the
    /// `Config::scopes` index its rule lines apply to.
    scope: Option<usize>,
    /// While folding a nested config: the files its parent config already
    /// read, which its imports of them skip.
    parent_files: HashSet<String>,
    /// While checking a nested config folds: whether an import of its parent
    /// came before any item that is not an import.
    fold_head: Option<FoldHead>,
}

#[derive(Clone, Copy, Default)]
struct FoldHead {
    parent_imported: bool,
    item_before_parent: bool,
}

/// A built-in import parsed as a configuration's first item: everything it
/// added, so the next configuration on this thread starting the same way
/// takes it instead of parsing the library again (built-in texts are fixed
/// for the process).
struct LibraryParse {
    config: Config,
    stream: super::stream::StreamState,
    imported: Vec<String>,
    errors: Vec<ConfigError>,
    files: Vec<(String, Option<PathBuf>, std::sync::Arc<str>)>,
    id: super::source::FileId,
}

thread_local! {
    /// By import key and the stream position before it. Kept unless this
    /// thread builds one configuration only ([`build_one_config`]), where
    /// the kept copy of the whole library's syntax only costs memory.
    static LIBRARY_PARSES: dx_core::recent::Recent<(String, (u64, bool)), Rc<LibraryParse>> = const { dx_core::recent::Recent::new(64) };
}

/// Declares that this thread builds a single configuration (a lint run):
/// library imports parse in place instead of keeping a copy for reuse.
pub fn build_one_config() {
    LIBRARY_PARSES.with(|parses| parses.set_capacity(0));
}

impl<'a> Parser<'a> {
    pub fn new(sources: &'a mut SourceMap, provider: &'a dyn SourceProvider) -> Self {
        Parser {
            ts: Stream::new(),
            sources,
            provider,
            errors: Vec::new(),
            imported: HashSet::new(),
            config: Config::default(),
            root: None,
            command_files: HashSet::new(),
            expr_depth: 0,
            pipe_step: None,
            in_arms: false,
            in_slot: false,
            no_in: false,
            overriding: None,
            replaced: Vec::new(),
            front_globs: None,
            item_block: false,
            local_macros: Vec::new(),
            defining: 0,
            conditions: Vec::new(),
            items_started: 0,
            before_entry: (0, 0),
            scope: None,
            parent_files: HashSet::new(),
            fold_head: None,
        }
    }

    /// Every file read so far, by import key.
    pub fn imported(&self) -> &HashSet<String> {
        &self.imported
    }

    /// Parses a nested config folded into this one: its lines, minus its
    /// import of `parent_files`, as a `files "<glob>"` block.
    pub fn parse_folded(&mut self, path: &Path, glob: String, parent_files: HashSet<String>) {
        let span = Span { file: super::source::FileId(0), start: 0, end: 0 };
        self.config.scopes.push(FilesScope { globs: vec![(glob, span)], span });
        self.scope = Some(self.config.scopes.len() - 1);
        self.parent_files = parent_files;
        self.parse_entry(path);
        self.scope = None;
        self.parent_files.clear();
    }

    /// Whether the nested config at `path` folds into a parent that read
    /// `parent_files`: it imports the parent first (directly or through
    /// plain files) and holds nothing a `files` block cannot. Returns the
    /// files it reads besides the parent's.
    pub fn folds(path: &Path, parent_files: &HashSet<String>, provider: &dyn SourceProvider) -> Option<HashSet<String>> {
        let mut sources = SourceMap::default();
        let mut parser = Parser::new(&mut sources, provider);
        parser.config.scopes.push(FilesScope { globs: Vec::new(), span: Span { file: super::source::FileId(0), start: 0, end: 0 } });
        parser.scope = Some(0);
        parser.parent_files = parent_files.clone();
        parser.fold_head = Some(FoldHead::default());
        parser.parse_entry(path);
        let head = parser.fold_head.unwrap_or_default();
        let folds = parser.errors.is_empty() && head.parent_imported && !head.item_before_parent;
        folds.then(|| parser.imported.iter().map(|key| key.split_once("#files").map_or(key.as_str(), |(file, _)| file).to_string()).collect())
    }

    /// Parses an entry file and everything it imports.
    pub fn parse_entry(&mut self, path: &Path) {
        let path = normalize_path(path);
        match self.provider.read(&path) {
            Ok(text) => {
                self.imported.insert(path.to_string_lossy().into_owned());
                let id = self.push_source(path.display().to_string(), Some(path), text);
                self.root.get_or_insert(id);
                self.items();
            }
            Err(e) => self.errors.push(ConfigError::new(None, format!("cannot read `{}`: {e}", path.display()))),
        }
    }

    /// What every project config starts with: its `.dx` files linted by the
    /// `dx-*` rules, which its own lines may turn off (`import rules:dx-off`).
    pub fn parse_prelude(&mut self) {
        self.push_source("prelude".into(), None, "import .dx\nrule dx-*\n".into());
        self.items();
        if self.errors.is_empty() {
            self.before_entry = (self.items_started, self.sources.files().count());
        }
    }

    /// Parses in-memory text (tests, `--rules` snippets).
    pub fn parse_text(&mut self, name: &str, text: &str) {
        let id = self.push_source(name.to_string(), None, text.to_string());
        self.root.get_or_insert(id);
        self.items();
    }

    fn push_source(&mut self, name: String, path: Option<PathBuf>, text: String) -> super::source::FileId {
        let text: Arc<str> = Arc::from(text);
        let id = self.sources.add(name, path, text.clone());
        let tokens = lex(id, &text, 0, &mut self.errors);
        self.ts.push_tokens(tokens);
        id
    }

    /// Hands over what the token stream collected: macro calls become uses,
    /// and the fingerprint of everything parsed.
    pub fn finish(&mut self) -> u64 {
        for (name, span) in std::mem::take(&mut self.ts.calls) {
            self.config.uses.push(Use::Macro(Name { text: name.to_string(), span }));
        }
        self.fingerprint_with_helpers()
    }

    // ---- token helpers -------------------------------------------------

    fn skip(&mut self, newlines: bool, invisible: bool) {
        while let Some(t) = self.ts.peek_raw(0) {
            let skip = match t.kind {
                Tk::Newline => newlines,
                Tk::InvOpen | Tk::InvClose => invisible,
                _ => false,
            };
            if !skip {
                break;
            }
            self.ts.next_raw();
        }
    }

    /// Next meaningful token at item/clause level (skips newlines and macro
    /// boundaries).
    fn peek(&mut self) -> Option<Token> {
        self.skip(true, true);
        self.ts.peek_raw(0).cloned()
    }

    fn bump(&mut self) -> Option<Token> {
        self.skip(true, true);
        self.ts.next_raw()
    }

    fn here(&mut self) -> Option<Span> {
        self.ts.peek_raw(0).map(|t| t.span).or(self.ts.last_span)
    }

    fn error_here(&mut self, msg: impl Into<String>) {
        let span = self.here();
        self.errors.push(ConfigError::new(span, msg));
    }

    fn expect(&mut self, kind: Tk, what: &str) -> Option<Token> {
        match self.peek() {
            Some(t) if t.kind == kind => self.bump(),
            Some(t) => {
                self.errors.push(ConfigError::new(t.span, format!("expected {what}, found {}", t.describe())));
                None
            }
            None => {
                self.error_here(format!("expected {what}, found end of file"));
                None
            }
        }
    }

    fn ident(&mut self, what: &str) -> Option<Name> {
        let t = self.expect(Tk::Ident, what)?;
        Some(Name { text: t.text.to_string(), span: t.span })
    }

    /// Rule names may name a variant (`family:variant`) and, in `set`, hold
    /// `*` globs (`style-*`). Pieces must touch: `a : b` is not a name.
    fn glued_name(&mut self, what: &str, allow_star: bool) -> Option<Name> {
        let first = self.peek()?;
        if !(first.kind == Tk::Ident || (allow_star && first.kind == Tk::Star)) {
            self.errors.push(ConfigError::new(first.span, format!("expected {what}, found {}", first.describe())));
            return None;
        }
        self.bump();
        let mut text = first.text.to_string();
        let mut span = first.span;
        let mut last = first;
        while let Some(next) = self.ts.peek_raw(0).cloned() {
            // `family:variant` names group several rules under one family
            // (`set family:* off`).
            let glues = matches!(next.kind, Tk::Ident | Tk::Minus | Tk::Num | Tk::Colon) || (allow_star && next.kind == Tk::Star);
            if !glues || !last.touches(&next) {
                break;
            }
            self.ts.next_raw();
            text.push_str(&next.text);
            span = span.to(next.span);
            last = next;
        }
        if text.ends_with('-') || text.ends_with(':') {
            self.errors.push(ConfigError::new(span, format!("{what} cannot end with `{}`", &text[text.len() - 1..])));
        }
        if text.matches(':').count() > 1 {
            self.errors.push(ConfigError::new(span, format!("{what} can have at most one `:`")));
        }
        Some(Name { text, span })
    }

    fn string(&mut self, what: &str) -> Option<(String, Span)> {
        let t = self.expect(Tk::Str, what)?;
        match super::lexer::decode_escapes(&t.text, t.span) {
            Ok(s) => Some((s, t.span)),
            Err(e) => {
                self.errors.push(e);
                None
            }
        }
    }

    /// Skips to the end of the current line (outside brackets) after an error.
    /// A `}` that closes an enclosing block is left for the block.
    fn recover(&mut self) {
        let mut depth = 0usize;
        while let Some(t) = self.ts.peek_raw(0).cloned() {
            match t.kind {
                Tk::RBrace if depth == 0 => return,
                Tk::LParen | Tk::LBrace | Tk::LBrack => depth += 1,
                Tk::RParen | Tk::RBrack => depth = depth.saturating_sub(1),
                Tk::RBrace => {
                    depth -= 1;
                    if depth == 0 {
                        self.ts.next_raw();
                        return;
                    }
                }
                Tk::Newline if depth == 0 => {
                    self.ts.next_raw();
                    return;
                }
                _ => {}
            }
            self.ts.next_raw();
        }
    }

    /// Requires the item to end here (newline, `;`, or end of input).
    fn end_of_item(&mut self) {
        self.skip(false, true);
        match self.ts.peek_raw(0) {
            None => {}
            Some(t) if t.kind == Tk::Newline || t.kind == Tk::RBrace => {}
            Some(t) => {
                let (span, what) = (t.span, t.describe());
                self.errors.push(ConfigError::new(span, format!("unexpected {what}; expected end of line")));
                self.recover();
            }
        }
    }

    // ---- items ---------------------------------------------------------

    fn items(&mut self) {
        while self.peek().is_some() {
            self.item(None);
        }
    }

    /// One item. Inside a `{ ... }` block, `ctx` is the block's context:
    /// `match`, `rule` and `indent` lines take their layers from it.
    /// One item. One that only defines or configures rules keeps its token
    /// hash apart ([`Config::rule_items`]).
    fn item(&mut self, ctx: Option<&Context>) {
        if ctx.is_some() { return self.any_item(ctx) }
        // What an import reads counts item by item; its own words change nothing.
        if self.at_plain_import() { return self.any_item(ctx) }
        if self.scope.is_some() {
            if self.at_rule_item() { return self.rule_item(ctx) }
            return self.shared_item(ctx);
        }
        if let Some(name) = self.at_helper() {
            let at = self.item_start();
            let outer = self.ts.apart();
            self.any_item(ctx);
            let (hash, words) = self.ts.rejoin(outer, false);
            self.config.helpers.push(RuleHelper { names: [super::stream::word_hash(&name)].into(), hash, words: words.into(), at });
            return;
        }
        if self.at_attributes() { return self.attributes_item(ctx) }
        if self.at_layer() { return self.layer_item(ctx) }
        if self.peek().is_some_and(|token| token.is_ident("lang")) && self.line_without_block() { return self.lang_item(ctx) }
        // A macro counts where it expands, in the tokens it gives each use.
        if self.peek().is_some_and(|t| t.is_ident("@macro")) {
            let outer = self.ts.apart();
            self.any_item(ctx);
            self.ts.rejoin(outer, false);
            return;
        }
        let first = self.peek();
        if first.as_ref().is_some_and(|token| token.is_ident("extend")) && self.ts.peek_raw(1).is_some_and(|token| token.is_ident("parser")) {
            return self.extension_item(ctx);
        }
        if first.as_ref().is_some_and(|token| token.is_ident("files")) && self.defining == 0 { return self.files_item(ctx) }
        if first.as_ref().is_some_and(|token| token.is_ident("ignore")) { return self.ignore_item(ctx) }
        if first.as_ref().is_some_and(|token| token.is_ident("search")) { return self.search_item(ctx) }
        if !self.at_rule_item() { return self.shared_item(ctx) }
        self.rule_item(ctx)
    }

    /// `extend parser`: everyone's, unless its `files` gate all of it; then
    /// a [`ScopedItem`] that only the files it matches depend on.
    fn extension_item(&mut self, ctx: Option<&Context>) {
        let at = self.item_start();
        let parser = self.ts.peek_raw(2).map(|token| token.text.to_string()).unwrap_or_default();
        let outer = self.ts.apart();
        self.any_item(ctx);
        let globs = self.front_globs.take();
        let (hash, words) = self.ts.rejoin(outer, globs.is_none());
        match globs {
            Some(globs) => self.config.scoped_items.push(ScopedItem { kind: ScopedKind::Parse, globs, hash }),
            None => self.config.shared_items.push(SharedItem { at, hash, kind: SharedKind::Extends { parser }, words: words.into() }),
        }
    }

    /// `ignore "glob" ...`: only the files it matches depend on it.
    fn ignore_item(&mut self, ctx: Option<&Context>) {
        let at = self.item_start();
        let held = self.config.ignores.len();
        let outer = self.ts.apart();
        self.any_item(ctx);
        let globs: Vec<String> = self.config.ignores.get(held..).unwrap_or_default().iter().map(|(glob, _)| glob.clone()).collect();
        let (hash, words) = self.ts.rejoin(outer, globs.is_empty());
        if globs.is_empty() {
            self.config.shared_items.push(SharedItem::plain(at, hash, words));
        } else {
            self.config.scoped_items.push(ScopedItem { kind: ScopedKind::Ignore, globs, hash });
        }
    }

    /// `search ...`: no lint or mapping reads it, so the fingerprint leaves
    /// it out (the kept build still holds it: its sources' texts).
    fn search_item(&mut self, ctx: Option<&Context>) {
        let outer = self.ts.apart();
        self.any_item(ctx);
        self.ts.rejoin(outer, false);
    }

    /// `files "glob" { ... }`: its rule lines carry its globs, so a block of
    /// only those counts for nothing itself.
    fn files_item(&mut self, ctx: Option<&Context>) {
        let held = self.config.shared_items.len();
        let outer = self.ts.apart();
        self.any_item(ctx);
        let shared_inside = self.config.shared_items.len() > held;
        self.ts.rejoin(outer, shared_inside);
    }

    /// `in <selectors> { let ... }` holding only `let` lines, or
    /// `in <selectors> forward ...`: counts toward the rules reaching the
    /// attributes it defines, as an `in <selectors> let` line does.
    fn attributes_item(&mut self, ctx: Option<&Context>) {
        let at = self.item_start();
        let (attrs, forwards) = (self.config.attrs.len(), self.config.forwards.len());
        let outer = self.ts.apart();
        self.any_item(ctx);
        let names: Box<[u64]> = self.config.attrs.get(attrs..).unwrap_or_default().iter().map(|attr| super::stream::word_hash(&attr.name.text))
            .chain(self.config.forwards.get(forwards..).unwrap_or_default().iter().flat_map(|forward| forward.attrs.iter().map(|attr| super::stream::word_hash(&attr.text))))
            .collect();
        let (hash, words) = self.ts.rejoin(outer, names.is_empty());
        if names.is_empty() {
            self.config.shared_items.push(SharedItem::plain(at, hash, words));
        } else {
            self.config.helpers.push(RuleHelper { names, hash, words: words.into(), at });
        }
    }

    /// `match name ...` or `in <selectors> match name ...` on one line: a
    /// [`LayerItem`], which the build scopes to its matcher's languages.
    fn layer_item(&mut self, ctx: Option<&Context>) {
        let at = self.item_start();
        let held = self.config.matchers.len();
        let outer = self.ts.apart();
        self.any_item(ctx);
        let matcher = (self.config.matchers.len() == held + 1).then(|| self.config.matchers[held].name.text.clone());
        let (hash, words) = self.ts.rejoin(outer, matcher.is_none());
        match matcher {
            Some(matcher) => self.config.layer_items.push(LayerItem { matcher, hash, at }),
            None => self.config.shared_items.push(SharedItem::plain(at, hash, words)),
        }
    }

    /// `lang name "glob" ...` without a block: only the files of its globs
    /// depend on it.
    fn lang_item(&mut self, ctx: Option<&Context>) {
        let at = self.item_start();
        let held = self.config.langs.len();
        let outer = self.ts.apart();
        self.any_item(ctx);
        let globs: Option<Vec<String>> = (self.config.langs.len() == held + 1)
            .then(|| self.config.langs[held].globs.iter().map(|(glob, _)| glob.clone()).collect());
        let (hash, words) = self.ts.rejoin(outer, globs.is_none());
        match globs {
            Some(globs) => self.config.scoped_items.push(ScopedItem { kind: ScopedKind::Layer, globs, hash }),
            None => self.config.shared_items.push(SharedItem::plain(at, hash, words)),
        }
    }

    /// Whether a one-line matcher item comes next: `match ...`, or
    /// `in <selectors> match ...`, with no block.
    fn at_layer(&mut self) -> bool {
        let Some(first) = self.peek() else { return false };
        if !first.is_ident("match") {
            if !first.is_ident("in") { return false }
            let mut ahead = 1;
            loop {
                let Some(token) = self.ts.peek_raw(ahead) else { return false };
                if token.is_ident("match") { break }
                if token.kind == Tk::Newline || token.kind == Tk::LBrace || token.kind == Tk::Ident && (RULE_WORDS.contains(&&*token.text) || ["let", "indent", "forward", "when"].contains(&&*token.text)) { return false }
                ahead += 1;
            }
        }
        self.line_without_block()
    }

    /// Whether the next item's line holds no `{` outside brackets.
    fn line_without_block(&mut self) -> bool {
        let mut depth = 0usize;
        for ahead in 0.. {
            let Some(token) = self.ts.peek_raw(ahead) else { return true };
            match token.kind {
                Tk::Newline if depth == 0 => return true,
                Tk::LBrace if depth == 0 => return false,
                Tk::LParen | Tk::LBrack | Tk::LBrace => depth += 1,
                Tk::RParen | Tk::RBrack | Tk::RBrace => {
                    if depth == 0 { return true }
                    depth -= 1;
                }
                _ => {}
            }
        }
        true
    }

    /// Whether [`Parser::attributes_item`]'s shape comes next.
    fn at_attributes(&mut self) -> bool {
        if !self.peek().is_some_and(|token| token.is_ident("in")) { return false }
        let mut ahead = 1;
        loop {
            let Some(token) = self.ts.peek_raw(ahead) else { return false };
            if token.is_ident("forward") { return true }
            if token.kind == Tk::LBrace { break }
            if token.kind == Tk::Newline || token.kind == Tk::Ident && (RULE_WORDS.contains(&&*token.text) || ["match", "let", "indent", "when"].contains(&&*token.text)) { return false }
            ahead += 1;
        }
        // Every line of the block a `let`, continuation lines included.
        let (mut depth, mut line_start, mut lets) = (0usize, true, false);
        loop {
            let Some(token) = self.ts.peek_raw(ahead) else { return false };
            ahead += 1;
            match token.kind {
                Tk::Newline => line_start = true,
                Tk::RBrace | Tk::RParen | Tk::RBrack => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 { return lets }
                }
                kind => {
                    if depth == 1 && line_start {
                        if !token.is_ident("let") { return false }
                        lets = true;
                    }
                    line_start = false;
                    if matches!(kind, Tk::LBrace | Tk::LParen | Tk::LBrack) { depth += 1 }
                }
            }
        }
    }

    /// A `rule` line or definition: its token hash counts toward the rules it
    /// defines, configures, extends or replaces ([`Config::rule_items`]).
    fn rule_item(&mut self, ctx: Option<&Context>) {
        use std::hash::Hasher;
        let at = self.item_start();
        let outer = self.ts.apart();
        let (rules, configs, extensions, replaced) = (self.config.rules.len(), self.config.configs.len(), self.config.extensions.len(), self.replaced.len());
        self.any_item(ctx);
        let names: Vec<String> = self.config.rules.get(rules..).unwrap_or_default().iter().map(|rule| rule.name.text.clone())
            .chain(self.config.configs.get(configs..).unwrap_or_default().iter().map(|config| config.patch.name.text.clone()))
            .chain(self.config.extensions.get(extensions..).unwrap_or_default().iter().map(|(name, _)| name.text.clone()))
            .chain(self.replaced.drain(replaced..))
            .collect();
        let (mut hash, words) = self.ts.rejoin(outer, names.is_empty());
        if names.is_empty() {
            self.config.shared_items.push(SharedItem::plain(at, hash, words));
            return;
        }
        // A line in a `files` block holds there only: moved to another block,
        // its rules run again.
        if let Some(scope) = self.scope.and_then(|scope| self.config.scopes.get(scope)) {
            let mut scoped = dx_core::fx_hash::FxHasher::default();
            scoped.write_u64(hash);
            for (glob, _) in &scope.globs { scoped.write(glob.as_bytes()); scoped.write_u8(0xff) }
            hash = scoped.finish();
        }
        self.config.rule_items.push(RuleItem { names, hash, words: words.into() });
    }

    /// Whether a plain `import` (not `with commands`) comes next.
    fn at_plain_import(&mut self) -> bool {
        self.peek().is_some_and(|token| token.is_ident("import")) && !self.ts.peek_raw(1).is_some_and(|token| token.is_ident("with"))
    }

    /// How many tokens the next item's own head starts after: one past an
    /// `override`, which an item is read through.
    fn override_lead(&mut self) -> usize {
        usize::from(self.peek().is_some_and(|token| token.is_ident("override")))
    }

    /// An item the fingerprint counts. One holding items (`define`, `files`,
    /// an import) is told apart by those.
    fn shared_item(&mut self, ctx: Option<&Context>) {
        let at = self.item_start();
        let held = self.config.shared_items.len();
        let parsers = self.config.parsers.len();
        let lead = self.override_lead();
        let host = self.ts.peek_raw(lead).is_some_and(|token| ["protocol", "server", "command"].iter().any(|word| token.is_ident(word)));
        let outer = self.ts.apart();
        self.any_item(ctx);
        let (hash, words) = self.ts.rejoin(outer, true);
        if self.config.shared_items.len() > held { return }
        let kind = match self.config.parsers.get(parsers..) {
            Some([parser]) => SharedKind::Parser { lang: parser.language.text.clone() },
            _ if host => SharedKind::Host,
            _ => SharedKind::Plain,
        };
        self.config.shared_items.push(SharedItem { at, hash, kind, words: words.into() });
    }

    /// The next item's first token.
    fn item_start(&mut self) -> Span {
        self.peek().map_or(Span { file: super::source::FileId(0), start: 0, end: 0 }, |token| token.span)
    }

    /// The name of the top-level `fn` or `in <selectors> let` coming next.
    fn at_helper(&mut self) -> Option<String> {
        let lead = self.override_lead();
        let first = self.ts.peek_raw(lead)?.clone();
        let name_at = |parser: &mut Self, at: usize| parser.ts.peek_raw(at).filter(|token| token.kind == Tk::Ident).map(|token| token.text.to_string());
        if first.is_ident("fn") { return name_at(self, lead + 1) }
        if !first.is_ident("in") { return None }
        for ahead in lead + 1.. {
            let token = self.ts.peek_raw(ahead)?;
            if token.is_ident("let") { return name_at(self, ahead + 1) }
            if token.kind == Tk::Newline || token.is_ident("rule") || token.is_ident("match") || &*token.text == "{" { return None }
        }
        None
    }

    /// The fingerprint, with the helpers something outside rules reaches:
    /// those are everyone's.
    fn fingerprint_with_helpers(&mut self) -> u64 {
        use std::hash::Hasher;
        let mut reached = self.ts.words().clone();
        let mut hash = dx_core::fx_hash::FxHasher::default();
        hash.write_u64(self.ts.fingerprint());
        let mut helpers = std::mem::take(&mut self.config.helpers);
        loop {
            let (shared, rest): (Vec<_>, Vec<_>) = helpers.into_iter().partition(|helper| helper.names.iter().any(|name| reached.contains(name)));
            helpers = rest;
            if shared.is_empty() { break }
            let mut hashes: Vec<u64> = shared.iter().map(|helper| helper.hash).collect();
            hashes.sort_unstable();
            for item in hashes { hash.write_u64(item) }
            for helper in shared {
                reached.extend(helper.words.iter().copied());
                self.config.shared_items.push(SharedItem { at: helper.at, hash: helper.hash, kind: SharedKind::Helper { names: helper.names.clone() }, words: helper.words.clone() });
            }
        }
        self.config.helpers = helpers;
        hash.finish()
    }

    /// Whether a `rule` line or `in <selectors> rule name` comes next. An
    /// `in` block holds more than rules: its `let`s are every rule's.
    fn at_rule_item(&mut self) -> bool {
        let lead = self.override_lead();
        let Some(first) = self.ts.peek_raw(lead).cloned() else { return false };
        if first.is_ident("rule") { return true }
        if !first.is_ident("in") { return false }
        for ahead in lead + 1.. {
            let Some(token) = self.ts.peek_raw(ahead) else { return false };
            if RULE_WORDS.iter().any(|word| token.is_ident(word)) { return true }
            if token.kind == Tk::Newline || token.is_ident("let") || token.is_ident("match") || &*token.text == "{" { return false }
        }
        false
    }

    fn any_item(&mut self, ctx: Option<&Context>) {
        let Some(t) = self.peek() else { return };
        self.items_started += 1;
        let before = self.errors.len();
        if let Some(head) = &mut self.fold_head {
            head.item_before_parent |= !head.parent_imported && !t.is_ident("import");
        }
        if self.scope.is_some() && !matches!((t.kind, &*t.text), (Tk::Ident, "rule" | "severity" | "import")) {
            self.errors.push(
                ConfigError::new(t.span, format!("a `files` block cannot hold {}", t.describe()))
                    .note("it holds `rule` lines, `severity` and imports of rulesets or settings files; definitions go outside it"),
            );
            self.bump();
            self.recover_if_mid_line();
            return;
        }
        match (t.kind, &*t.text) {
            (Tk::Ident, "import") => self.import(),
            (Tk::Ident, "@macro") => { self.macro_def(); }
            (Tk::Ident, "fn") => self.fn_def(),
            (Tk::Ident, "protocol") => self.protocol(),
            (Tk::Ident, "lang") => self.lang(),
            (Tk::Ident, "language") => self.language_options(),
            (Tk::Ident, "group") => self.group(),
            (Tk::Ident, "parser") => self.syntax_parser(),
            (Tk::Ident, "extend") if self.ts.peek_raw(1).is_some_and(|next| next.is_ident("parser")) => self.syntax_extension(),
            (Tk::Ident, "exclusive") => self.exclusive_item(ctx),
            (Tk::Ident, "trait") => self.implication_item(ctx),
            (Tk::Ident, "top" | "dynamic") => self.algebra_item(ctx),
            (Tk::Ident, "skip") => self.skip_item(ctx),
            (Tk::Ident, "keys") => self.key_domains_item(ctx),
            (Tk::Ident, "product") => self.product_shape_item(ctx),
            (Tk::Ident, "apparent") => self.apparent_item(ctx),
            (Tk::Ident, "spells") => self.spells_item(ctx),
            (Tk::Ident, "module_resolution") => {
                self.bump();
                if let Some(definition) = self.module_resolution() {
                    self.config.module_resolutions.push(definition);
                }
            }
            (Tk::Ident, "in") if ctx.is_some() && self.field_item_ahead() => self.name_item(ctx),
            (Tk::Ident, "in") => self.context_item(),
            (Tk::Ident, "match") => self.matcher(ctx),
            (Tk::Ident, "rule") => self.rule(ctx),
            (Tk::Ident, word) if ctx.is_some() && RULE_WORDS.contains(&word) => self.rule(ctx),
            (Tk::Ident, "indent") => self.indent(ctx),
            (Tk::Ident, "let") => self.attr(ctx),
            (Tk::Ident, "forward") => self.forward(ctx),
            (Tk::Ident, word) if ctx.is_some() && NAME_ITEMS.contains(&word) => self.name_item(ctx),
            (Tk::Ident, "when") if ctx.is_some() => self.when_block(ctx.expect("checked")),
            (Tk::Ident, "native") => self.native(),
            (Tk::Ident, "set") => self.old_set(),
            (Tk::Ident, "ignore") => self.ignore(),
            (Tk::Ident, "command") if ctx.is_none() => self.command(),
            (Tk::Ident, "server") if ctx.is_none() => self.server(),
            (Tk::Ident, "search") if ctx.is_none() => self.search(),
            (Tk::Ident, "severity") if ctx.is_none() => self.severity_item(),
            (Tk::Ident, "files") if ctx.is_none() && self.defining == 0 => self.files_block(),
            (Tk::Ident, "drop") => self.drop_item(),
            (Tk::Ident, "override") => self.override_item(ctx),
            (Tk::Ident, "define") => self.define_block(),
            (Tk::Ident, "schema") => self.schema_item(),
            (Tk::Ident, _) if self.ts.expand(&mut self.errors) => return,
            (Tk::Ident, name) if Dropped::find(&self.config.dropped, name).is_some() => {
                let d = Dropped::find(&self.config.dropped, name).expect("found").clone();
                self.errors.push(d.still_used(t.span));
                self.bump();
            }
            _ => {
                self.errors.push(
                    ConfigError::new(t.span, format!("expected an item, found {}", t.describe())).note(
                        "items are: lang, language, group, match, in ..., rule, indent, let, fn, @macro, schema, import, ignore, command, server, search, files, native, define, drop, override",
                    ),
                );
                self.bump();
            }
        }
        if self.errors.len() > before {
            // Keep one error per broken item.
            self.recover_if_mid_line();
        }
    }

    /// `in A or B [layer L] ...`: a context for the rest of the line, or for
    /// every line of the `{ ... }` block that follows.
    fn context_item(&mut self) {
        let kw = self.bump().expect("peeked");
        let parents = self.parent_items();
        if parents.is_empty() {
            return;
        }
        self.skip(false, true);
        let layer = if self.ts.peek_raw(0).is_some_and(|t| t.is_ident("layer")) {
            self.ts.next_raw();
            match self.ident("a layer name") {
                Some(l) => Some(l),
                None => return,
            }
        } else {
            None
        };
        let ctx = Context { parents, layer };
        self.skip(false, true);
        match self.ts.peek_raw(0).cloned() {
            Some(t) if t.kind == Tk::LBrace => {
                self.ts.next_raw();
                self.block(&ctx, t.span);
            }
            Some(t) if t.is_ident("match") => self.matcher(Some(&ctx)),
            Some(t) if RULE_WORDS.iter().any(|word| t.is_ident(word)) => self.rule(Some(&ctx)),
            Some(t) if t.is_ident("indent") => self.indent(Some(&ctx)),
            Some(t) if t.is_ident("let") => self.attr(Some(&ctx)),
            Some(t) if t.is_ident("forward") => self.forward(Some(&ctx)),
            Some(t) if NAME_ITEMS.iter().any(|w| t.is_ident(w)) => self.name_item(Some(&ctx)),
            other => {
                let span = other.map(|t| t.span).or(self.ts.last_span);
                self.errors.push(ConfigError::new(
                    span,
                    format!("expected `match`, `rule`, `indent`, `let`, `forward`, `scope`, `declares`, `resolves`, `targets`, `unwraps` or `{{` after `{} ...`", kw.text),
                ));
            }
        }
    }

    /// The lines of a `{ ... }` block, each an item in `ctx`.
    fn block(&mut self, ctx: &Context, opened: Span) {
        loop {
            match self.peek() {
                None => {
                    self.errors.push(ConfigError::new(opened, "unclosed `{`"));
                    return;
                }
                Some(t) if t.kind == Tk::RBrace => {
                    self.bump();
                    return;
                }
                Some(_) => self.item(Some(ctx)),
            }
        }
    }

    /// `in A indent` is gone: indentation belongs to the rule that measures it.
    fn indent(&mut self, _ctx: Option<&Context>) {
        let kw = self.bump().expect("peeked");
        self.errors.push(
            ConfigError::new(kw.span, "`indent` goes inside the rule that measures indentation")
                .note("write `rule name { indent in braces ... }`: `indent X` indents X itself, `indent in X` its inside"),
        );
        self.recover_if_mid_line();
    }

    /// The `=` after a `let`'s name (optional: the older spelling omits it).
    fn let_equals(&mut self) {
        if self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::Eq) {
            self.ts.next_raw();
        }
    }

    /// `in a or b let name = expr`: a computed attribute of those layers.
    fn attr(&mut self, ctx: Option<&Context>) {
        let overriding = self.overriding.take();
        let kw = self.bump().expect("peeked");
        let Some(name) = self.ident("an attribute name") else { return };
        if RESERVED.contains(&name.text.as_str()) {
            self.errors.push(ConfigError::new(name.span, format!("`{}` is a keyword and cannot name an attribute", name.text)));
            return;
        }
        self.let_equals();
        let targets = match ctx {
            Some(c) if c.layer.is_none() => {
                let mut out = Vec::new();
                for (parent, field) in &c.parents {
                    match (parent, field) {
                        (Parent::Matcher(m), None) => out.push(m.clone()),
                        (Parent::Matcher(_), Some(f)) => {
                            self.errors.push(ConfigError::new(f.span, "attributes belong to layers, not fields"))
                        }
                        (Parent::Lang(n), _) => self.errors.push(ConfigError::new(n.span, "attributes belong to layers, not languages")),
                        (Parent::AnyLang(s), _) => self.errors.push(ConfigError::new(*s, "attributes belong to layers, not languages")),
                    }
                }
                out
            }
            _ => {
                self.errors.push(ConfigError::new(kw.span, "`let` needs a layer: `in <layer> let name expr`"));
                return;
            }
        };
        let Some(expr) = self.expr() else { return };
        self.end_of_item();
        if targets.is_empty() {
            return;
        }
        // Overriding on a narrower layer than the definition (`in ts_node let x`,
        // then `override in ts_binary let x`) adds the narrower definition,
        // which wins on those nodes.
        let defined = self.config.attrs.iter().any(|d| d.name.text == name.text);
        if overriding.is_some() && self.remove_attr_targets(&name.text, &targets) == 0 && !defined {
            self.errors.push(ConfigError::new(name.span, format!("nothing to override: no attribute `{}`", name.text)));
        }
        self.config.attrs.push(AttrDef { name, targets, expr: expr.into(), library: self.defining > 0, mentions: Default::default() }.into());
    }

    /// Removes these layers from every definition of attribute `name`;
    /// returns how many it removed.
    fn remove_attr_targets(&mut self, name: &str, targets: &[Name]) -> usize {
        let mut removed = 0;
        let removes = |t: &Name| targets.iter().any(|x| x.text == t.text);
        for def in self.config.attrs.iter_mut().filter(|d| d.name.text == name && d.targets.iter().any(removes)) {
            let def = std::sync::Arc::make_mut(def);
            let before = def.targets.len();
            def.targets.retain(|t| !removes(t));
            removed += before - def.targets.len();
        }
        self.config.attrs.retain(|d| !d.targets.is_empty());
        removed
    }

    /// `in a, b forward x, y from field`: those attributes, where these
    /// layers lack them, come from that field's node.
    /// `scope c, ...`, `declares c, ... path in nearest s, ... [hoisted]`,
    /// `resolves c, ... [path]`, `targets a ?? b, c`, `unwraps effect
    /// path`: names and effects on the context's layers.
    /// A name, value or effect item: their own `in` (`declares ... in
    /// nearest block`, `fits t in members`) follows expressions there, so
    /// `in` is not the membership operator inside them.
    fn name_item(&mut self, ctx: Option<&Context>) {
        let outer = std::mem::replace(&mut self.no_in, true);
        self.name_item_body(ctx);
        self.no_in = outer;
    }

    fn name_item_body(&mut self, ctx: Option<&Context>) {
        let kw = self.bump().expect("peeked");
        let what = kw.text.to_string();
        let item = match what.as_str() {
            "widens" => {
                let Some(value) = self.unwrap_value() else { return };
                NameItem::Widens { value }
            }
            "defines" => {
                let Some(value) = self.unwrap_value() else { return };
                NameItem::Defines { value }
            }
            "refers" => {
                let Some(value) = self.unwrap_value() else { return };
                NameItem::Refers { value }
            }
            "constrains" => {
                let Some(value) = self.unwrap_value() else { return };
                NameItem::Constrains { value }
            }
            "defaults" => {
                let Some(value) = self.unwrap_value() else { return };
                NameItem::Defaults { value }
            }
            "enumerates" => {
                let Some(value) = self.unwrap_value() else { return };
                let views = if self.word("in") { self.name_list("a scope class") } else { Vec::new() };
                NameItem::Enumerates { value, views }
            }
            "pack" => {
                let Some(shape) = self.ident("a product shape") else { return };
                NameItem::Pack(shape)
            }
            "unwraps" => {
                self.skip(false, true);
                if self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::LBrace) {
                    self.unwraps_block(ctx, kw.span);
                    return;
                }
                match self.unwrap_line() {
                    Some(item) => item,
                    None => return,
                }
            }
            "members" => match self.members_item() { Some(item) => item, None => return },
            "member" => match self.member_item() { Some(item) => item, None => return },
            "carries" => {
                let arguments = if self.word("as") { None } else {
                    let Some(arguments) = self.name_path("an ordered argument field") else { return };
                    Some(arguments)
                };
                let value = if arguments.is_some() && self.word("using") {
                    let Some(value) = self.unwrap_value() else { return };
                    Some(value)
                } else { None };
                let spelled = if arguments.is_some() && self.word("spelled") {
                    let Some(texts) = self.expr() else { return };
                    Some(texts)
                } else { None };
                let family = if arguments.is_some() && self.word("family") {
                    let Some(family) = self.expr() else { return };
                    Some(family)
                } else { None };
                if arguments.is_some() && !self.word("as") {
                    self.error_here("expected `carries [<argument path> [using <value>] [spelled <texts>] [family <value>]] as <description>`");
                    return;
                }
                let Some(description) = self.expr() else { return };
                NameItem::Carries { description, arguments, value, spelled, family }
            }
            "arguments" => {
                let Some(arguments) = self.name_path("an ordered argument field") else { return };
                NameItem::Arguments(arguments)
            }
            "opaque" => {
                let Some(field) = self.name_path("a body field") else { return };
                if self.word("when") {
                    let Some(cond) = self.expr() else { return };
                    self.end_of_item();
                    self.conditions.push(cond);
                    self.name_def(ctx, kw.span, &what, NameItem::Opaque(field));
                    self.conditions.pop();
                    return;
                }
                NameItem::Opaque(field)
            }
            "indexed" => {
                let Some(item) = self.indexed_item() else { return };
                item
            }
            "fits" => {
                let traits = self.name_list("a trait name");
                if traits.is_empty() {
                    return;
                }
                let views = if self.word("in") { self.name_list("a scope class") } else { Vec::new() };
                let open = self.word("open");
                // `fits thenable when <cond>`: conditional like a `when` block.
                if self.word("when") {
                    let Some(cond) = self.expr() else { return };
                    self.end_of_item();
                    self.conditions.push(cond);
                    self.name_def(ctx, kw.span, &what, NameItem::Fits { traits, views, open });
                    self.conditions.pop();
                    return;
                }
                NameItem::Fits { traits, views, open }
            }
            "in" => {
                let Some(field) = self.name_path("a field") else { return };
                if self.word("propagates") {
                    let Some(value) = self.unwrap_value() else { return };
                    NameItem::Propagates { field, value }
                } else if self.word("expects") {
                    let Some(item) = self.call_expected(field) else { return };
                    NameItem::Calls(item)
                } else {
                    let Some(item) = self.execution_field(field) else { return };
                    NameItem::Execution(item)
                }
            }
            "assigned" | "runs" | "labels" => {
                let Some(item) = self.execution_item(&what) else { return };
                NameItem::Execution(item)
            }
            "exports" | "globals" | "uses" | "merges" => {
                let Some(item) = self.module_item(&what) else { return };
                NameItem::Module(item)
            }
            "generics" => {
                let Some(path) = self.generics_item() else { return };
                NameItem::Generics(path)
            }
            "signature" | "signatures" | "calls" | "constructs" | "discards" | "identity" | "optional" | "flag" | "variance" | "overloads" => {
                let Some(item) = self.call_item(&what) else { return };
                // `optional when <cond>`: conditional like a `when` block.
                if self.word("when") {
                    let Some(cond) = self.expr() else { return };
                    self.end_of_item();
                    self.conditions.push(cond);
                    self.name_def(ctx, kw.span, &what, NameItem::Calls(item));
                    self.conditions.pop();
                    return;
                }
                NameItem::Calls(item)
            }
            "targets" => {
                let mut groups = Vec::new();
                loop {
                    let mut alternatives = Vec::new();
                    loop {
                        let Some(path) = self.name_path("a field the target passes to") else { return };
                        alternatives.push(path);
                        self.skip(false, true);
                        if !self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::Nullish) {
                            break;
                        }
                        self.ts.next_raw();
                    }
                    groups.push(alternatives);
                    self.skip(false, true);
                    if !self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::Comma) {
                        break;
                    }
                    self.ts.next_raw();
                }
                NameItem::Targets(groups)
            }
            _ => {
                let classes = self.name_list("a class name");
                if classes.is_empty() {
                    return;
                }
                match self.class_item(&what, classes) {
                    Some(item) => item,
                    None => return,
                }
            }
        };
        self.end_of_item();
        self.name_def(ctx, kw.span, &what, item);
    }

    /// The rest of a `scope`, `declares` or `resolves` item after its classes.
    fn class_item(&mut self, what: &str, classes: Vec<Name>) -> Option<NameItem> {
        Some(match what {
            "scope" => {
                if self.word("named") {
                    return self.module_scope(classes).map(NameItem::Module);
                }
                let within = if self.word("within") { self.name_list("a field the scope covers") } else { Vec::new() };
                NameItem::Scope { classes, within }
            }
            "declares" => {
                self.skip(false, true);
                let (path, implicit) = match self.ts.peek_raw(0).cloned() {
                    Some(t) if t.kind == Tk::Str => {
                        self.ts.next_raw();
                        match super::lexer::decode_escapes(&t.text, t.span) {
                            Ok(text) => (Vec::new(), Some(text)),
                            Err(e) => {
                                self.errors.push(e);
                                return None;
                            }
                        }
                    }
                    _ => (self.name_path("the field holding the declared name")?, None),
                };
                let keyed = if self.word("keyed") { Some(self.expr()?) } else { None };
                let filter = if self.word("where") { Some(self.expr()?) } else { None };
                let at = self.word("in");
                let enclosing = if at && self.word("nearest") {
                    false
                } else if at && self.word("enclosing") {
                    true
                } else {
                    self.error_here("expected `in nearest <scope class>` or `in enclosing <scope class>`: `declares value name in nearest block`");
                    return None;
                };
                let nearest = self.name_list("a scope class");
                if nearest.is_empty() {
                    return None;
                }
                let hoisted = self.word("hoisted");
                NameItem::Declares { classes, path, implicit, nearest, enclosing, hoisted, keyed, filter }
            }
            _ => {
                if self.module_resolves_ahead() {
                    return self.module_resolves(classes).map(NameItem::Module);
                }
                self.skip(false, true);
                let path = if self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::Ident && !t.is_ident("keyed") && !t.is_ident("outside")) {
                    self.name_path("the field holding the used name")?
                } else {
                    Vec::new()
                };
                let keyed = if self.word("keyed") { Some(self.expr()?) } else { None };
                let outside = if self.word("outside") { Some(self.expr()?) } else { None };
                NameItem::Resolves { classes, path, keyed, outside }
            }
        })
    }

    /// `unwraps { line; line }`: one item per line.
    fn unwraps_block(&mut self, ctx: Option<&Context>, kw: Span) {
        let open = self.ts.next_raw().expect("peeked `{`");
        loop {
            self.skip(true, true);
            match self.ts.peek_raw(0) {
                None => {
                    self.errors.push(ConfigError::new(open.span, "unclosed `{`"));
                    return;
                }
                Some(t) if t.kind == Tk::RBrace => {
                    self.ts.next_raw();
                    self.end_of_item();
                    return;
                }
                Some(_) => {
                    let before = self.errors.len();
                    if let Some(item) = self.unwrap_line() {
                        self.end_of_item();
                        self.name_def(ctx, kw, "unwraps", item);
                    }
                    if self.errors.len() > before {
                        self.recover_if_mid_line();
                    }
                }
            }
        }
    }

    /// One `unwraps` line: `<value>`, or `<effect> [<value>] [nearest <scope>, ...]`.
    /// An effect is a word with more after it on the line (`thrown argument`,
    /// `returned nearest function`); a value starts any other way
    /// (`declaration`, `left | right`, `from object at property`).
    fn unwrap_line(&mut self) -> Option<NameItem> {
        self.skip(false, true);
        // `maybe thrown x`: the effect may happen, or the node completes.
        let possible = self.ts.peek_raw(0).is_some_and(|t| t.is_ident("maybe")) && self.ts.peek_raw(1).is_some_and(|t| t.kind == Tk::Ident);
        if possible {
            self.ts.next_raw();
        }
        let first = self.ts.peek_raw(0).cloned()?;
        let next = self.ts.peek_raw(1).map(|t| t.kind);
        // After `maybe` the word is always the effect (`unwraps maybe thrown`:
        // no payload).
        let effect = (first.kind == Tk::Ident
            && !self.ts.peek_raw(1).is_some_and(|token| token.is_ident("for"))
            && !matches!(&*first.text, "from" | "excludes" | "includes" | "has" | "scope" | "instance" | "instantiate" | "trait" | "select" | "product" | "modified" | "unknown")
            && !(first.is_ident("returned") && self.ts.peek_raw(1).is_some_and(|token| token.is_ident("default")))
            && !(first.is_ident("keys") && self.ts.peek_raw(1).is_some_and(|token| token.is_ident("of")))
            && !(first.is_ident("globals") && self.ts.peek_raw(1).is_some_and(|token| token.is_ident("in")))
            && (possible || matches!(next, Some(Tk::Ident | Tk::Bang | Tk::Str | Tk::LParen))))
        .then(|| {
            self.ts.next_raw();
            Name { text: first.text.to_string(), span: first.span }
        });
        self.skip(false, true);
        let ends = |t: Option<&Token>| t.is_none_or(|t| matches!(t.kind, Tk::Newline | Tk::RBrace) || t.is_ident("nearest"));
        let value = if effect.is_some() && ends(self.ts.peek_raw(0)) { None } else { Some(self.unwrap_value()?) };
        let nearest = if self.word("nearest") { self.name_list("a scope class") } else { Vec::new() };
        let classes = if self.word("for") { self.name_list("a declaration class") } else { Vec::new() };
        if effect.is_some() && !classes.is_empty() {
            self.error_here("declaration classes apply to values, not effects");
            return None;
        }
        if possible && effect.is_none() {
            self.error_here("`maybe` belongs before an effect: `unwraps maybe thrown it`");
            return None;
        }
        Some(NameItem::Unwraps { effect, possible, value, nearest, classes })
    }

    /// `a ?? b`, lowest precedence.
    fn unwrap_value(&mut self) -> Option<Unwrap> {
        let mut value = self.unwrap_union()?;
        while self.on_line(Tk::Nullish) {
            self.ts.next_raw();
            value = Unwrap::Either(Box::new(value), Box::new(self.unwrap_union()?));
        }
        Some(value)
    }

    /// `a | b`, or a leading `| ...types`.
    fn unwrap_union(&mut self) -> Option<Unwrap> {
        let leading = self.on_line(Tk::Pipe);
        if leading {
            self.ts.next_raw();
        }
        let mut parts = vec![self.unwrap_intersection()?];
        while self.on_line(Tk::Pipe) {
            self.ts.next_raw();
            parts.push(self.unwrap_intersection()?);
        }
        Some(if parts.len() == 1 && !leading { parts.pop().expect("one") } else { Unwrap::Union(parts) })
    }

    /// `a & b`, or a leading `& ...types`; `&` binds tighter than `|`.
    fn unwrap_intersection(&mut self) -> Option<Unwrap> {
        let leading = self.on_line(Tk::Amp);
        if leading {
            self.ts.next_raw();
        }
        let mut parts = vec![self.unwrap_difference()?];
        while self.on_line(Tk::Amp) {
            self.ts.next_raw();
            parts.push(self.unwrap_difference()?);
        }
        if parts.len() == 1 && !leading {
            return parts.pop();
        }
        for part in &mut parts {
            if let Unwrap::Spread { intersection, .. } = part {
                *intersection = true;
            }
        }
        Some(Unwrap::Intersection(parts))
    }

    /// `a \ nullish, falsy`: `a` without values of those traits (as
    /// `excludes nullish, falsy from a`); binds tighter than `&`.
    fn unwrap_difference(&mut self) -> Option<Unwrap> {
        let mut value = self.unwrap_unary()?;
        while self.on_line(Tk::Backslash) {
            self.ts.next_raw();
            let traits = self.name_list("a trait name");
            if traits.is_empty() {
                return None;
            }
            value = Unwrap::Excludes { traits, at: None, from: Some(Box::new(value)) };
        }
        Some(value)
    }

    fn unwrap_unary(&mut self) -> Option<Unwrap> {
        if self.on_line(Tk::Bang) {
            self.ts.next_raw();
            return Some(Unwrap::Not(Box::new(self.unwrap_unary()?)));
        }
        self.unwrap_lookup()
    }

    /// `a.[key]`: the member of `a` at `key` (as `from a at key`); `a.?[key]`
    /// reads it only from the alternatives that have it. Binds tightest.
    fn unwrap_lookup(&mut self) -> Option<Unwrap> {
        let mut value = self.unwrap_primary()?;
        loop {
            let present = self.ts.peek_raw(1).is_some_and(|t| t.kind == Tk::Question)
                && self.ts.peek_raw(2).is_some_and(|t| t.kind == Tk::LBrack);
            if !self.on_line(Tk::Dot) || !(present || self.ts.peek_raw(1).is_some_and(|t| t.kind == Tk::LBrack)) { break }
            self.ts.next_raw();
            if present { self.ts.next_raw(); }
            self.ts.next_raw();
            let key = self.unwrap_value()?;
            self.expect(Tk::RBrack, "`]`")?;
            value = if present { Unwrap::Present(Box::new(value), Box::new(key)) }
                else { Unwrap::From(Box::new(value), Box::new(key), Vec::new()) };
        }
        Some(value)
    }

    fn unwrap_primary(&mut self) -> Option<Unwrap> {
        self.skip(false, true);
        let Some(t) = self.ts.peek_raw(0).cloned() else {
            self.error_here("expected a value: a field, `from x at key`, `a | b`, ...");
            return None;
        };
        match t.kind {
            Tk::Dot => {
                for _ in 0..3 {
                    if !self.on_line(Tk::Dot) {
                        self.error_here("expected `...` before a field to spread");
                        return None;
                    }
                    self.ts.next_raw();
                }
                let path = self.name_path("the field to spread")?;
                let value = if self.word("using") { Some(Box::new(self.unwrap_value()?)) } else { None };
                Some(Unwrap::Spread { intersection: false, path, value })
            }
            Tk::LParen => {
                self.ts.next_raw();
                let value = self.unwrap_value()?;
                self.expect(Tk::RParen, "`)`")?;
                Some(value)
            }
            Tk::Str => {
                self.ts.next_raw();
                match super::lexer::decode_escapes(&t.text, t.span) {
                    Ok(text) => Some(Unwrap::Text(text)),
                    Err(e) => {
                        self.errors.push(e);
                        None
                    }
                }
            }
            Tk::Num => {
                self.ts.next_raw();
                self.ordinal_value(&t.text, t.span)
            }
            Tk::Ident if &*t.text == "instance" => {
                self.ts.next_raw();
                self.instance_value()
            }
            Tk::Ident if &*t.text == "select" => {
                self.ts.next_raw();
                self.select_value()
            }
            Tk::Ident if &*t.text == "instantiate" => {
                self.ts.next_raw();
                let of = Box::new(self.unwrap_unary()?);
                if !self.word("with") {
                    self.error_here("expected `with <field>`: `instantiate expression with type_argument`");
                    return None;
                }
                let arguments = self.name_path("the field holding the type arguments")?;
                Some(Unwrap::Instantiate { of, arguments })
            }
            Tk::Ident if &*t.text == "unknown" => {
                self.ts.next_raw();
                Some(Unwrap::Unknown)
            }
            Tk::Ident if &*t.text == "product" => {
                self.ts.next_raw();
                self.product_value()
            }
            Tk::Ident if &*t.text == "modified" => {
                self.ts.next_raw();
                self.modified_value()
            }
            Tk::Ident if &*t.text == "trait" => {
                self.ts.next_raw();
                self.traits_value()
            }
            Tk::Ident if t.is_ident("globals") && self.ts.peek_raw(1).is_some_and(|token| token.is_ident("in")) => {
                self.ts.next_raw();
                self.ts.next_raw();
                Some(Unwrap::Globals { class: self.ident("a declaration class")? })
            }
            Tk::Ident if t.is_ident("keys") && self.ts.peek_raw(1).is_some_and(|token| token.is_ident("of")) => {
                self.ts.next_raw();
                if !self.word("of") {
                    self.error_here("expected `keys of <value>`");
                    return None;
                }
                Some(Unwrap::Keys { of: Box::new(self.unwrap_value()?) })
            }
            Tk::Ident if t.is_ident("argument") && self.ts.peek_raw(1).is_some_and(|token| token.kind == Tk::Num)
                && self.ts.peek_raw(2).is_some_and(|token| token.is_ident("of")) => {
                self.ts.next_raw();
                let index = self.ts.next_raw()?;
                let Ok(index) = index.text.parse::<u32>() else {
                    self.error_here("expected a type argument index: `argument 0 of <value>`");
                    return None;
                };
                self.ts.next_raw();
                Some(Unwrap::Argument { index, of: Box::new(self.unwrap_unary()?) })
            }
            Tk::Ident if t.is_ident("returned") && self.ts.peek_raw(1).is_some_and(|token| token.is_ident("default")) => {
                self.ts.next_raw();
                self.returned_value()
            }
            Tk::Ident if &*t.text == "from" => {
                self.ts.next_raw();
                let of = self.unwrap_unary()?;
                if !self.word("at") {
                    self.error_here("expected `at <key>`: `from object at property`");
                    return None;
                }
                let key = self.unwrap_primary()?;
                let classes = if self.word("in") { self.name_list("a scope class") } else { Vec::new() };
                Some(Unwrap::From(Box::new(of), Box::new(key), classes))
            }
            Tk::Ident if &*t.text == "scope" => {
                self.ts.next_raw();
                let classes = self.name_list("a scope class");
                if classes.is_empty() || !self.word("from") {
                    self.error_here("expected `scope <class> from <value>`: `scope members from name.definition`");
                    return None;
                }
                let from = Box::new(self.unwrap_unary()?);
                Some(Unwrap::Scope { classes, from })
            }
            Tk::Ident if matches!(&*t.text, "includes" | "has") => {
                self.ts.next_raw();
                let what = Box::new(self.unwrap_unary()?);
                let from = if self.word("from") { Some(Box::new(self.unwrap_unary()?)) } else { None };
                Some(if &*t.text == "includes" {
                    // `static` spells the default, for macros choosing either.
                    let dynamic = self.word("dynamic");
                    if !dynamic { self.word("static"); }
                    Unwrap::Includes { value: what, from, dynamic }
                } else {
                    Unwrap::Has { key: what, from }
                })
            }
            Tk::Ident if &*t.text == "excludes" => {
                self.ts.next_raw();
                let traits = self.name_list("a trait name");
                if traits.is_empty() {
                    return None;
                }
                let at = if self.word("at") { Some(Box::new(self.unwrap_unary()?)) } else { None };
                let from = if self.word("from") { Some(Box::new(self.unwrap_unary()?)) } else { None };
                if at.is_some() && from.is_none() {
                    self.error_here("`excludes ... at <key>` reads the alternatives of a value: add `from <value>`");
                    return None;
                }
                Some(Unwrap::Excludes { traits, at, from })
            }
            Tk::Ident if t.is_ident("self") => {
                self.bump();
                Some(Unwrap::Current)
            }
            Tk::Ident => Some(Unwrap::Path(self.name_path("a field")?)),
            _ => {
                self.error_here(format!("expected a value, found {}", t.describe()));
                None
            }
        }
    }

    /// The next token on this line is `kind`.
    fn on_line(&mut self, kind: Tk) -> bool {
        self.skip(false, true);
        self.ts.peek_raw(0).is_some_and(|t| t.kind == kind)
    }

    /// `in <field>[.<field>] propagates|catches|runs ...`: an item about a
    /// field of the node, not a context.
    fn field_item_ahead(&mut self) -> bool {
        let mut at = 1;
        loop {
            match self.ts.peek_raw(at) {
                Some(t) if t.kind == Tk::Ident && at > 1 && ["propagates", "catches", "runs", "expects"].iter().any(|w| t.is_ident(w)) => return true,
                Some(t) if t.kind == Tk::Ident || t.kind == Tk::Dot => at += 1,
                _ => return false,
            }
        }
    }

    /// Records a name item on the context's layers.
    fn name_def(&mut self, ctx: Option<&Context>, kw: Span, what: &str, item: NameItem) {
        let targets: Vec<Name> = ctx
            .filter(|c| c.layer.is_none())
            .map(|c| {
                c.parents
                    .iter()
                    .filter_map(|(p, f)| match (p, f) {
                        (Parent::Matcher(n), None) => Some(n.clone()),
                        _ => {
                            self.errors.push(ConfigError::new(p.span(), format!("`{what}` belongs to layers, not fields or languages")));
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        if targets.is_empty() {
            if ctx.is_none_or(|c| c.layer.is_some()) {
                self.errors.push(ConfigError::new(kw, format!("`{what}` needs a layer: `in <layer> {{ {what} ... }}`")));
            }
            return;
        }
        let when = self.condition();
        self.config.names.push(NameDef { targets, item, when, mentions: Default::default() }.into());
    }

    /// `when cond { items }` in a layer block: the name items inside apply
    /// where `cond` holds on the node.
    fn when_block(&mut self, ctx: &Context) {
        let kw = self.bump().expect("peeked");
        if self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::LBrace) {
            self.ts.next_raw();
            return self.when_item_arms(ctx, &kw, |p, _| p.expr());
        }
        if self.subject_arms_ahead() {
            let Some(subject) = self.e_join() else { return };
            self.skip(false, true);
            self.ts.next_raw();
            self.skip(false, true);
            self.ts.next_raw();
            return self.when_item_arms(ctx, &kw, |p, t| {
                let names = p.is_names(t)?;
                let span = t.span.to(p.ts.last_span.unwrap_or(t.span));
                Some(Expr { kind: ExprKind::Is(Box::new(subject.clone()), names), span })
            });
        }
        let Some(cond) = self.expr() else { return };
        self.conditional_items(ctx, &kw, cond, "expected `{` after the condition: `when cond { declares ... }`");
    }

    /// Whether the line ahead is `when x is { ...`: `is` right before the
    /// first `{` (a condition `x is ts_a {` names a kind there instead).
    fn subject_arms_ahead(&mut self) -> bool {
        let mut previous_is = false;
        for n in 0.. {
            let Some(t) = self.ts.peek_raw(n) else { return false };
            match t.kind {
                Tk::LBrace => return previous_is,
                Tk::Newline | Tk::RBrace => return false,
                _ => previous_is = t.is_ident("is"),
            }
        }
        false
    }

    /// `when { a then { items } ... else then { items } }` after its `{`
    /// (or `when x is { ts_a then { items } ... }`, `condition` reading an
    /// arm's test from its first token): each arm's items hold where its
    /// condition does and no earlier arm's.
    fn when_item_arms(&mut self, ctx: &Context, kw: &Token, condition: impl Fn(&mut Self, &Token) -> Option<Expr>) {
        let open = kw.clone();
        let not = |cond: &Expr| Expr { kind: ExprKind::Unary(UnOp::Not, Box::new(cond.clone())), span: cond.span };
        let and = |a: Expr, b: Expr| {
            let span = a.span.to(b.span);
            Expr { kind: ExprKind::Binary(BinOp::And, Box::new(a), Box::new(b)), span }
        };
        let mut earlier: Option<Expr> = None;
        let mut closed = false;
        loop {
            self.skip(true, true);
            let Some(t) = self.ts.peek_raw(0).cloned() else {
                self.errors.push(ConfigError::new(open.span, "unclosed `when { ... }`"));
                return;
            };
            if t.kind == Tk::RBrace {
                self.ts.next_raw();
                return;
            }
            if closed {
                self.errors.push(ConfigError::new(t.span, "`else then` is the last arm of a `when { ... }`"));
                return self.recover();
            }
            let cond = if t.is_ident("else") {
                self.ts.next_raw();
                closed = true;
                None
            } else {
                let Some(cond) = condition(self, &t) else { return };
                Some(cond)
            };
            self.skip(false, true);
            if !self.ts.peek_raw(0).is_some_and(|t| t.is_ident("then")) {
                self.error_here("expected `then { ... }` after a `when { ... }` arm's condition");
                return;
            }
            self.ts.next_raw();
            let guard = match (earlier.clone(), cond.clone()) {
                (Some(earlier), Some(cond)) => and(earlier, cond),
                (Some(earlier), None) => earlier,
                (None, Some(cond)) => cond,
                (None, None) => Expr { kind: ExprKind::Bool(true), span: t.span },
            };
            if let Some(cond) = &cond {
                earlier = Some(match earlier.take() {
                    Some(earlier) => and(earlier, not(cond)),
                    None => not(cond),
                });
            }
            self.conditional_items(ctx, kw, guard, "expected `{` after `then` in a `when { ... }` arm");
        }
    }

    /// `{ items }` after a `when` condition: name and type items that hold
    /// only where `cond` does.
    fn conditional_items(&mut self, ctx: &Context, kw: &Token, cond: Expr, missing_open: &str) {
        self.skip(false, true);
        let Some(open) = self.ts.peek_raw(0).cloned().filter(|t| t.kind == Tk::LBrace) else {
            self.error_here(missing_open);
            return;
        };
        self.ts.next_raw();
        self.conditions.push(cond);
        loop {
            match self.peek() {
                None => {
                    self.errors.push(ConfigError::new(open.span, "unclosed `{`"));
                    break;
                }
                Some(t) if t.kind == Tk::RBrace => {
                    self.bump();
                    break;
                }
                Some(t) if t.kind == Tk::Ident && (&*t.text == "when" || NAME_ITEMS.contains(&&*t.text) || &*t.text == "in" && self.field_item_ahead()) => {
                    self.item(Some(ctx))
                }
                Some(t) => {
                    self.errors.push(
                        ConfigError::new(t.span, format!("only name and type items (`scope`, `declares`, `resolves`, `targets`, `unwraps`, `fits`, `in .. propagates`) can be conditional, found {}", t.describe()))
                            .related(kw.span, "in this `when`"),
                    );
                    self.recover();
                }
            }
        }
        self.conditions.pop();
    }

    /// The conditions of the `when` blocks around the current item, joined.
    fn condition(&self) -> Option<Expr> {
        self.conditions.iter().cloned().reduce(|a, b| {
            let span = a.span.to(b.span);
            Expr { kind: ExprKind::Binary(BinOp::And, Box::new(a), Box::new(b)), span }
        })
    }

    /// `a, b, c` on the current line.
    fn name_list(&mut self, what: &str) -> Vec<Name> {
        let mut out = Vec::new();
        loop {
            self.skip(false, true);
            let Some(name) = self.ident(what) else { return Vec::new() };
            out.push(name);
            self.skip(false, true);
            if self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::Comma) {
                self.ts.next_raw();
                continue;
            }
            return out;
        }
    }

    /// `field.field...`.
    fn name_path(&mut self, what: &str) -> Option<Vec<Name>> {
        self.skip(false, true);
        let mut path = vec![self.ident(what)?];
        // `a.[key]` and `a.?[key]` are lookups after the path, not part of it.
        while self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::Dot)
            && !self.ts.peek_raw(1).is_some_and(|t| matches!(t.kind, Tk::LBrack | Tk::Question))
        {
            self.ts.next_raw();
            path.push(self.ident(what)?);
        }
        Some(path)
    }

    /// Takes `word` if it comes next on the line.
    fn word(&mut self, word: &str) -> bool {
        self.skip(false, true);
        let next = self.ts.peek_raw(0).is_some_and(|t| t.is_ident(word));
        if next {
            self.ts.next_raw();
        }
        next
    }

    fn forward(&mut self, ctx: Option<&Context>) {
        let kw = self.bump().expect("peeked");
        let mut attrs = Vec::new();
        loop {
            // A macro may name the attributes.
            self.skip(false, true);
            if self.ts.expand(&mut self.errors) {
                continue;
            }
            let Some(attr) = self.ident("an attribute to forward") else { return };
            attrs.push(attr);
            self.skip(false, true);
            if self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::Comma) {
                self.ts.next_raw();
                continue;
            }
            break;
        }
        if !self.ts.peek_raw(0).is_some_and(|t| t.is_ident("from")) {
            self.error_here("expected `from <field>`: `forward attribute, ... from field`");
            return;
        }
        self.ts.next_raw();
        let Some(field) = self.ident("the field to forward from") else { return };
        self.end_of_item();
        let targets: Vec<Name> = match ctx {
            Some(c) if c.layer.is_none() => c
                .parents
                .iter()
                .filter_map(|(p, f)| match (p, f) {
                    (Parent::Matcher(n), None) => Some(n.clone()),
                    _ => {
                        self.errors.push(ConfigError::new(p.span(), "`forward` belongs to layers, not fields or languages"));
                        None
                    }
                })
                .collect(),
            _ => {
                self.errors.push(ConfigError::new(kw.span, "`forward` needs a layer: `in <layer> forward attribute from field`"));
                return;
            }
        };
        if !targets.is_empty() {
            self.config.forwards.push(ForwardDef { targets, attrs, field, library: self.defining > 0 });
        }
    }

    /// `native ts`
    fn native(&mut self) {
        self.bump();
        let Some(name) = self.ident("a native front end name (`ts`)") else { return };
        self.end_of_item();
        // `<name>_node`: every syntax layer of the front end (tokens aside);
        // `<name>_code`: those whose text is code (literal text aside). The
        // declared parser of that name is the front end, as the grammar
        // takes it (`Grammar::build`).
        let nodes: Option<Vec<(String, bool)>> = self.config.parsers.iter().rfind(|parser| parser.name.text == name.text)
            // A node a visible token kind names is a token layer.
            .map(|parser| parser.definition.nodes.iter()
                .filter(|node| !parser.definition.tokens.iter().any(|token| token.visible_kind.as_deref() == Some(node.name.as_str())))
                .map(|node| (node.name.clone(), node.literal_text)).collect());
        if let (Some(nodes), false) = (nodes, self.config.natives.iter().any(|n| n.text == name.text)) {
            let group = |suffix: &str, keep: &dyn Fn(bool) -> bool| GroupDef {
                name: Name { text: format!("{}_{suffix}", name.text), span: name.span },
                parents: nodes.iter().filter(|(_, literal)| keep(*literal))
                    .map(|(kind, _)| Parent::Matcher(Name { text: kind.clone(), span: name.span }))
                    .collect(),
                library: true,
            };
            self.config.groups.push(group("node", &|_| true));
            self.config.groups.push(group("code", &|literal| !literal));
        }
        self.config.natives.push(name);
    }

    /// After an item's head: its `{ ... }` block in `ctx`, or the end of the line.
    fn block_or_end(&mut self, ctx: Context) {
        self.skip(false, true);
        match self.ts.peek_raw(0).cloned() {
            Some(t) if t.kind == Tk::LBrace => {
                self.ts.next_raw();
                self.block(&ctx, t.span);
            }
            _ => self.end_of_item(),
        }
    }

    fn recover_if_mid_line(&mut self) {
        if self.ts.peek_raw(0).is_some_and(|t| t.kind != Tk::Newline) {
            self.recover();
        }
    }

    /// `import .ts` (a built-in language), `import rules:recommended` (a
    /// built-in ruleset), or `import some/path` (a file, relative to this
    /// one; quotes optional). `import with commands some/path` also lets the
    /// file declare commands and servers.
    fn import(&mut self) {
        // The head counts only for `with commands`, which changes what loads.
        let outer = self.ts.apart();
        let head = self.import_head();
        self.ts.rejoin(outer, head.as_ref().is_some_and(|(_, with_commands, _, _)| *with_commands));
        let Some((kw, with_commands, path, span)) = head else { return };

        if let Some(name) = path.strip_prefix("std/") {
            self.errors.push(
                ConfigError::new(span, format!("built-in languages are imported as `.{name}` now"))
                    .note(format!("write `import .{}`", std_lib::short_name(name))),
            );
            return;
        }
        let builtin = match path.strip_prefix('.') {
            Some(name) if name.starts_with(|c: char| c.is_ascii_alphabetic()) => Some(("std", std_lib::long_name(name))),
            _ => path.split_once(':').map(|(ns, name)| (ns, name.to_string())),
        };
        if with_commands {
            if builtin.is_some() {
                self.errors.push(ConfigError::new(span, "`with commands` imports a file of yours: built-in imports declare no commands"));
                return;
            }
            if !self.may_run(kw.span.file) {
                self.errors.push(ConfigError::new(kw.span.to(span), "only a file that may declare commands can import `with commands`")
                    .note("the root config grants it: `import with commands` there, or in a file it imports that way"));
                return;
            }
        }
        if let Some((namespace, name)) = builtin {
            let (key, text) = match namespace {
                "std" => (format!("std/{name}"), std_lib::get(&name)),
                "rules" => (format!("rules/{name}"), std_lib::ruleset(&name)),
                other => {
                    self.errors.push(ConfigError::new(span, format!("unknown import namespace `{other}:`")).note("built-in rulesets are `rules:<name>`"));
                    return;
                }
            };
            if self.scope.is_some() && namespace == "std" {
                self.errors.push(ConfigError::new(span, "a `files` block cannot import a language").note("import it at the top of the config; inside, import rulesets (`rules:<name>`) or settings files"));
                return;
            }
            if !self.imported.insert(self.scoped_key(&key)) {
                self.record_import(span, |f| f.name == key);
                return;
            }
            match text {
                Some(text) if self.items_started == self.before_entry.0 + 1 && self.errors.is_empty() && self.ts.macros.is_empty()
                    && self.sources.files().count() == self.before_entry.1 + 1 => {
                    self.library_import(key, text, span);
                }
                Some(text) => {
                    let id = self.push_source(key, None, text.to_string());
                    self.config.uses.push(Use::Import(span, id));
                }
                None if std_lib::root().is_none() => self.errors.push(
                    ConfigError::new(span, format!("cannot import `{path}`: no built-in library found"))
                        .note("dxlint reads `std/` and `rules/` from beside its executable (or a directory above it), or from `DXLINT_LIBRARY`"),
                ),
                None if namespace == "std" => self.errors.push(
                    ConfigError::new(span, format!("unknown built-in language `{path}`"))
                        .suggest(&name, std_lib::names().filter(|n| !n.contains('/'))),
                ),
                None => self.errors.push(ConfigError::new(span, format!("unknown ruleset `{path}`")).suggest(&name, std_lib::rulesets())),
            }
            return;
        }

        let base = self.sources.get(kw.span.file).path.as_ref().and_then(|p| p.parent().map(Path::to_path_buf));
        let Some(base) = base else {
            self.errors.push(ConfigError::new(span, "relative imports need the importing file to live on disk"));
            return;
        };
        let mut full = base.join(&path);
        // `.dx` (a config file) is a whole name, not an extension.
        if full.extension().is_none() && full.file_name().is_some_and(|n| n != super::CONFIG_NAME) {
            full.set_extension("dx");
        }
        let full = normalize_path(&full);
        let key = full.to_string_lossy().into_owned();
        if self.parent_files.contains(&key) {
            if let Some(head) = &mut self.fold_head {
                head.parent_imported = true;
            }
            self.record_import(span, |f| f.path.as_deref() == Some(full.as_path()));
            return;
        }
        if !self.imported.insert(self.scoped_key(&key)) {
            self.record_import(span, |f| f.path.as_deref() == Some(full.as_path()));
            return;
        }
        match self.provider.read(&full) {
            Ok(text) => {
                let id = self.push_source(full.display().to_string(), Some(full), text);
                self.config.uses.push(Use::Import(span, id));
                if with_commands {
                    self.command_files.insert(id);
                    self.config.command_imports.push((kw.span.to(span), path));
                }
            }
            Err(e) => self.errors.push(ConfigError::new(span, format!("cannot import `{}`: {e}", full.display()))),
        }
    }

    /// `import [with commands] path` up to its line end: the keyword, whether
    /// it grants commands, and the path as written.
    fn import_head(&mut self) -> Option<(Token, bool, String, Span)> {
        let kw = self.bump().expect("peeked");
        self.skip(false, true);
        let with_commands = self.ts.peek_raw(0).is_some_and(|t| t.is_ident("with"));
        if with_commands {
            // The lexer splits off `with` only when `commands` follows.
            for _ in ["with", "commands"] {
                self.ts.next_raw();
                self.skip(false, true);
            }
        }
        let (path, span) = match self.ts.peek_raw(0).cloned() {
            Some(t) if t.kind == Tk::Path => {
                self.ts.next_raw();
                (t.text.to_string(), t.span)
            }
            _ => self.string("what to import: `.ts`, `rules:recommended` or a relative path")?,
        };
        self.end_of_item();
        Some((kw, with_commands, path, span))
    }

    /// A built-in import that is the configuration's first item (nothing
    /// before it can change how it parses): parsed to its end once per
    /// thread, then replayed ([`LibraryParse`]).
    fn library_import(&mut self, key: String, text: &str, span: Span) {
        let at = (key.clone(), self.ts.position());
        let parsed = match LIBRARY_PARSES.with(|parses| parses.get(&at)) {
            Some(parsed) => parsed,
            None => {
                let (first, imported, depth) = (self.sources.files().count(), self.imported.clone(), self.ts.depth());
                let id = self.push_source(key, None, text.to_string());
                while self.ts.more_above(depth) {
                    self.item(None);
                }
                if LIBRARY_PARSES.with(|parses| parses.capacity() == 0) {
                    self.config.uses.push(Use::Import(span, id));
                    return;
                }
                let parsed = Rc::new(LibraryParse {
                    config: self.config.clone(),
                    stream: self.ts.state(),
                    imported: self.imported.difference(&imported).cloned().collect(),
                    errors: self.errors.clone(),
                    files: self.sources.files().skip(first).map(|(_, file)| (file.name.clone(), file.path.clone(), file.text.clone())).collect(),
                    id,
                });
                LIBRARY_PARSES.with(|parses| parses.insert(at, parsed));
                self.config.uses.push(Use::Import(span, id));
                return;
            }
        };
        for (name, path, text) in &parsed.files {
            self.sources.add(name.clone(), path.clone(), text.clone());
        }
        self.config = parsed.config.clone();
        self.ts.restore(parsed.stream.clone());
        self.imported.extend(parsed.imported.iter().cloned());
        self.errors.extend(parsed.errors.iter().cloned());
        self.config.uses.push(Use::Import(span, parsed.id));
    }

    /// What `imported` records a file under: inside a `files` block, a file
    /// read before (outside it, or in another block) is read again for it.
    fn scoped_key(&self, key: &str) -> String {
        match self.scope {
            Some(scope) => format!("{key}#files{scope}"),
            None => key.to_string(),
        }
    }

    /// `files "glob" "!glob" { ... }`: rule lines, `severity` and ruleset
    /// imports for those files only.
    fn files_block(&mut self) {
        let kw = self.bump().expect("peeked");
        let globs = self.globs("a path glob");
        if globs.is_empty() {
            return;
        }
        self.skip(false, true);
        if !self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::LBrace) {
            self.error_here("expected `{` after the globs: `files \"src/**\" { rule ... }`".to_string());
            return;
        }
        self.ts.next_raw();
        let span = kw.span.to(globs.last().map_or(kw.span, |(_, s)| *s));
        self.config.scopes.push(FilesScope { globs, span });
        self.scope = Some(self.config.scopes.len() - 1);
        loop {
            match self.peek() {
                None => {
                    self.errors.push(ConfigError::new(kw.span, "unclosed `files` block"));
                    break;
                }
                Some(t) if t.kind == Tk::RBrace => {
                    self.bump();
                    break;
                }
                Some(_) => self.item(None),
            }
        }
        self.scope = None;
    }

    /// An import of a file already loaded: still a link to it.
    fn record_import(&mut self, span: Span, is: impl Fn(&super::source::SourceFile) -> bool) {
        if let Some((id, _)) = self.sources.files().find(|(_, f)| is(f)) {
            self.config.uses.push(Use::Import(span, id));
        }
    }

    /// `fn name(a, b) = body`. The parameters touch the name, as a call's
    /// arguments do.
    /// `fn name(a, b) = expr`; `override fn` replaces an earlier one in place.
    fn fn_def(&mut self) {
        let overriding = self.overriding.take();
        self.bump();
        let Some(name) = self.ident("a function name") else { return };
        let mut params = Vec::new();
        if self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::LParen && t.span.start == name.span.end) {
            self.ts.next_raw();
            loop {
                match self.ts.next_raw() {
                    Some(t) if t.kind == Tk::RParen => break,
                    Some(t) if t.kind == Tk::Comma || t.kind == Tk::Newline => {}
                    Some(t) if t.kind == Tk::Ident => params.push(Name { text: t.text.to_string(), span: t.span }),
                    other => {
                        let span = other.map(|t| t.span).or(self.ts.last_span);
                        self.errors.push(ConfigError::new(span, "expected parameter names in `fn name(a, b) = ...`"));
                        return;
                    }
                }
            }
        }
        if self.expect(Tk::Eq, "`=` before the function's body").is_none() {
            return;
        }
        let Some(body) = self.expr() else { return };
        let def = FnDef { name, params, body: body.into(), mentions: Default::default() };
        match overriding.map(|_| self.config.functions.iter().position(|f| f.name.text == def.name.text)) {
            Some(Some(i)) => self.config.functions[i] = def.into(),
            Some(None) => self.errors.push(ConfigError::new(def.name.span, format!("nothing to override: no function `{}`", def.name.text))),
            None => self.config.functions.push(def.into()),
        }
        self.end_of_item();
    }

    /// `protocol name { method m (params) = expr ... }`: each method a `fn`.
    fn protocol(&mut self) {
        let start = self.bump().expect("protocol item").span;
        let Some(name) = self.ident("a protocol name") else { return };
        self.skip(false, true);
        if self.expect(Tk::LBrace, "`{` after the protocol name").is_none() { return }
        let mut methods: Vec<(Name, String)> = Vec::new();
        loop {
            let Some(token) = self.peek() else {
                self.errors.push(ConfigError::new(start, "unclosed protocol"));
                break;
            };
            if token.kind == Tk::RBrace {
                self.bump();
                break;
            }
            let before = self.errors.len();
            if !token.is_ident("method") {
                self.errors.push(ConfigError::new(token.span, "protocol items are `method name (params) = expr`"));
                self.bump();
            } else {
                self.bump();
                // LSP's method names hold `/`: those are written as strings.
                let method = match self.peek() {
                    Some(t) if t.kind == Tk::Ident => self.ident("a method name"),
                    _ => self.string("a method name").map(|(text, span)| Name { text, span }),
                };
                if let Some(method) = method {
                    let params = (self.expect(Tk::LParen, "`(` and the request's parameter name").is_some())
                        .then(|| self.ident("the request's parameter name")).flatten();
                    let body = params.as_ref().and_then(|_| self.expect(Tk::RParen, "`)`"))
                        .and_then(|_| self.expect(Tk::Eq, "`=` before the method's answer"))
                        .and_then(|_| self.expr());
                    if let (Some(param), Some(body)) = (params, body) {
                        if methods.iter().any(|(known, _)| known.text == method.text) {
                            self.errors.push(ConfigError::new(method.span, format!("method `{}` is answered twice", method.text)));
                        }
                        let function = Protocol::function_name(&name.text, &method.text);
                        self.config.functions.push(FnDef { name: Name { text: function.clone(), span: method.span }, params: vec![param], body: body.into(), mentions: Default::default() }.into());
                        methods.push((method, function));
                    }
                }
            }
            if self.errors.len() > before { self.recover(); } else { self.end_of_item(); }
        }
        self.config.protocols.push(Protocol { name, methods });
    }

    /// `@macro name ...`; returns the name when it was defined.
    fn macro_def(&mut self) -> Option<Rc<str>> {
        let overriding = self.overriding.take();
        let kw = self.bump().expect("peeked");
        let name = self.ident("a macro name")?;
        if RESERVED.contains(&name.text.as_str()) {
            self.errors.push(ConfigError::new(name.span, format!("`{}` is a keyword and cannot name a macro", name.text)));
            return None;
        }
        let mut params: Vec<Rc<str>> = Vec::new();
        // Parameters are glued to the name: `macro f(a, b) ...`. A spaced
        // `(` starts a one-line body: `macro nl (if ... )`.
        if self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::LParen && t.span.start == name.span.end) {
            self.ts.next_raw();
            loop {
                match self.ts.next_raw() {
                    Some(t) if t.kind == Tk::RParen => break,
                    Some(t) if t.kind == Tk::Comma || t.kind == Tk::Newline => {}
                    Some(t) if t.kind == Tk::Ident => params.push(t.text.clone()),
                    Some(t) => {
                        self.errors.push(ConfigError::new(t.span, "macro parameters must be plain names"));
                        self.recover();
                        return None;
                    }
                    None => {
                        self.error_here("unclosed macro parameter list");
                        return None;
                    }
                }
            }
        }

        let mut body = Vec::new();
        let mut depth = 0usize;
        match self.ts.peek_raw(0).map(|t| t.kind) {
            // A block of lines.
            Some(Tk::LBrace) => {
                self.ts.next_raw();
                loop {
                    let Some(t) = self.ts.next_raw() else {
                        self.errors.push(ConfigError::new(name.span, format!("unclosed body of macro `{}`", name.text)));
                        return None;
                    };
                    match t.kind {
                        Tk::LParen | Tk::LBrace | Tk::LBrack | Tk::InvOpen => depth += 1,
                        Tk::RBrace if depth == 0 => break,
                        Tk::RParen | Tk::RBrace | Tk::RBrack | Tk::InvClose => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                    body.push(t);
                }
            }
            None | Some(Tk::Newline) => {
                self.errors.push(ConfigError::new(name.span, format!("macro `{}` needs a body after its name", name.text)));
                return None;
            }
            // The rest of the line.
            _ => while let Some(t) = self.ts.peek_raw(0).cloned() {
                if t.kind == Tk::Newline && depth == 0 {
                    break;
                }
                match t.kind {
                    Tk::LParen | Tk::LBrace | Tk::LBrack | Tk::InvOpen => depth += 1,
                    Tk::RParen | Tk::RBrace | Tk::RBrack | Tk::InvClose => {
                        if depth == 0 {
                            break;
                        }
                        depth -= 1;
                    }
                    _ => {}
                }
                self.ts.next_raw();
                body.push(t);
            },
        }
        let def = MacroDef { name: Rc::from(name.text.as_str()), span: name.span, params, body: body.into() };
        self.config.macros.push(MacroInfo {
            name: name.clone(),
            params: def.params.iter().map(|p| p.to_string()).collect(),
            span: kw.span.to(self.ts.last_span.unwrap_or(name.span)),
        });
        let first = self.ts.macros.get(&def.name).map(|m| m.span);
        match (first, overriding) {
            (Some(first), None) => {
                self.errors.push(
                    ConfigError::new(name.span, format!("macro `{}` is defined twice", name.text))
                        .related(first, "first defined here")
                        .note(format!("`override macro {} ...` replaces it", name.text)),
                );
                return None;
            }
            (None, Some(_)) => {
                self.errors.push(
                    ConfigError::new(name.span, format!("nothing to override: no macro `{}`", name.text))
                        .suggest(&name.text, self.ts.macros.keys().map(|k| &**k)),
                );
            }
            _ => {}
        }
        let name = def.name.clone();
        self.ts.macros.insert(name.clone(), Rc::new(def));
        Some(name)
    }

    fn group(&mut self) {
        let overriding = self.overriding.take();
        self.bump();
        let Some(name) = self.ident("a group name") else { return };
        self.skip(false, true);
        let parents = if self.ts.peek_raw(0).is_none_or(|t| matches!(t.kind, Tk::Newline | Tk::RBrace)) {
            Vec::new()
        } else {
            self.parent_list()
        };
        self.end_of_item();
        if overriding.is_some() {
            let before = self.config.groups.len();
            self.config.groups.retain(|g| g.name.text != name.text);
            if self.config.groups.len() == before {
                self.errors.push(ConfigError::new(name.span, format!("nothing to override: no group `{}`", name.text)));
            }
        }
        self.config.groups.push(GroupDef { name, parents, library: self.defining > 0 });
    }

    fn lang(&mut self) {
        self.bump();
        let Some(name) = self.ident("a language name") else { return };
        let globs = self.globs("a file glob like \"*.rs\"");
        if globs.is_empty() {
            return;
        }
        let root = Parent::Lang(name.clone());
        self.config.langs.push(LangDef { name, globs });
        self.block_or_end(Context { parents: vec![(root, None)], layer: None });
    }

    /// One or more globs, side by side on the line: `"*.rs" "*.rs.in"`.
    fn globs(&mut self, what: &str) -> Vec<(String, Span)> {
        let mut globs = Vec::new();
        loop {
            match self.string(what) {
                Some(glob) => globs.push(glob),
                None => return Vec::new(),
            }
            self.skip(false, true);
            if !self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::Str) {
                return globs;
            }
        }
    }

    /// Eats the `,` between two layers of a list; the list may continue on
    /// the next line after it. An `or` there is the old spelling.
    fn eat_comma(&mut self) -> bool {
        self.skip(false, true);
        match self.ts.peek_raw(0).cloned() {
            Some(t) if t.kind == Tk::Comma => {
                self.ts.next_raw();
                self.skip(true, true);
                true
            }
            Some(t) if t.is_ident("or") => {
                self.errors.push(
                    ConfigError::new(t.span, "layer lists are separated by `,`").note("write `in a, b` instead of `in a or b`"),
                );
                self.ts.next_raw();
                true
            }
            _ => false,
        }
    }

    /// A parent list where fields are an error (only `indent` takes them).
    fn parent_list(&mut self) -> Vec<Parent> {
        let items = self.parent_items();
        self.no_fields(items)
    }

    fn no_fields(&mut self, items: Vec<(Parent, Option<Name>)>) -> Vec<Parent> {
        items
            .into_iter()
            .map(|(p, field)| {
                if let Some(f) = field {
                    self.errors.push(ConfigError::new(f.span, "only rules and `indent` can use a field (`in layer.field rule ...`)"));
                }
                p
            })
            .collect()
    }

    /// `a or .lang or b.field`: parents, each maybe narrowed to a field.
    fn parent_items(&mut self) -> Vec<(Parent, Option<Name>)> {
        let mut parents: Vec<(Parent, Option<Name>)> = Vec::new();
        loop {
            self.skip(false, true);
            let Some(t) = self.ts.peek_raw(0).cloned() else { break };
            if t.kind == Tk::Dot {
                self.ts.next_raw();
                let next = self.ts.peek_raw(0).cloned();
                match next {
                    Some(n) if n.kind == Tk::Ident && t.touches(&n) => {
                        self.ts.next_raw();
                        parents.push((Parent::Lang(Name { text: n.text.to_string(), span: t.span.to(n.span) }), None));
                    }
                    Some(n) if n.kind == Tk::Star && t.touches(&n) => {
                        self.ts.next_raw();
                        parents.push((Parent::AnyLang(t.span.to(n.span)), None));
                    }
                    _ => {
                        self.errors.push(ConfigError::new(
                            t.span,
                            "expected a language name right after `.`, like `.rust` (or `.*` for every language)",
                        ));
                        return parents;
                    }
                }
            } else if t.kind == Tk::Ident {
                if self.ts.expand(&mut self.errors) {
                    continue;
                }
                self.ts.next_raw();
                let layer = Name { text: t.text.to_string(), span: t.span };
                let dot_glued = self.ts.peek_raw(0).is_some_and(|d| d.kind == Tk::Dot && d.span.start == t.span.end);
                let field = if dot_glued {
                    self.ts.next_raw();
                    match self.ident("a field name after `.`") {
                        Some(f) => Some(f),
                        None => return parents,
                    }
                } else {
                    None
                };
                parents.push((Parent::Matcher(layer), field));
            } else {
                self.errors.push(ConfigError::new(t.span, format!("expected a parent layer, found {}", t.describe())));
                return parents;
            }
            if !self.eat_comma() {
                break;
            }
        }
        parents
    }

    /// `match name [like base] [pattern] [{ block }]`, with its parents from
    /// the context. Without a pattern it attaches an existing matcher.
    fn matcher(&mut self, ctx: Option<&Context>) {
        let overriding = self.overriding.take();
        self.bump();
        let (parents, layer) = match ctx {
            Some(c) => (self.no_fields(c.parents.clone()), c.layer.clone()),
            None => (Vec::new(), None),
        };
        let Some(name) = self.ident("a matcher name") else { return };
        if RESERVED.contains(&name.text.as_str()) {
            self.errors.push(ConfigError::new(name.span, format!("`{}` is a keyword and cannot name a matcher", name.text)));
        }
        self.skip(false, true);
        let like = if self.ts.peek_raw(0).is_some_and(|t| t.is_ident("like")) {
            self.ts.next_raw();
            match self.ident("the matcher this one specialises") {
                Some(base) => Some(base),
                None => return,
            }
        } else {
            None
        };
        self.skip(false, true);
        let has_pattern = !matches!(self.ts.peek_raw(0).map(|t| t.kind), None | Some(Tk::Newline | Tk::LBrace | Tk::RBrace));
        let pattern = if has_pattern {
            match self.pattern_line() {
                Some(p) => Some(p),
                // Still declare the name (matching nothing), so a typo in one
                // pattern is one error, not one per use of the matcher.
                None => Some((Pat::Class(CharClass::new(Vec::new(), Vec::new(), false)), name.span)),
            }
        } else {
            if parents.is_empty() {
                self.errors.push(
                    ConfigError::new(name.span, format!("matcher `{}` needs a pattern", name.text))
                        .note("write `match name /regex/ ...`, or `in parent match name` to attach an existing matcher"),
                );
                return;
            }
            None
        };
        if like.is_some() && pattern.is_none() {
            self.errors.push(ConfigError::new(name.span, "`like` belongs on the definition (`match name like base /regex/ ...`)"));
            return;
        }
        let own = Parent::Matcher(name.clone());
        let def = MatcherDef { name, parents, layer, pattern, like, library: self.defining > 0, mentions: Default::default() };
        match overriding {
            Some(kw) if def.pattern.is_none() => {
                self.errors.push(ConfigError::new(kw, "`override match` needs the new pattern: `override match name pattern`"));
            }
            // In place, so ties between matchers resolve as before.
            Some(_) => match self.config.matchers.iter().position(|m| m.name.text == def.name.text && m.pattern.is_some()) {
                Some(i) => self.config.matchers[i] = def,
                None => {
                    self.errors.push(ConfigError::new(def.name.span, format!("nothing to override: no matcher `{}`", def.name.text)));
                    self.config.matchers.push(def);
                }
            },
            None => self.config.matchers.push(def),
        }
        self.block_or_end(Context { parents: vec![(own, None)], layer: None });
    }

    /// `rule name [severity [message]] [fix as expr] [{ clauses }]`, checking the
    /// context's layers.
    fn rule(&mut self, ctx: Option<&Context>) {
        let overriding = self.overriding.take();
        let kw = self.bump().expect("peeked");
        let Some(ctx) = ctx else {
            if let Some(o) = overriding {
                self.errors.push(ConfigError::new(o, "`override` replaces definitions: `override in <layer> rule name ...`"));
            }
            return self.configure(kw);
        };
        let Some(name) = self.glued_name("a rule name", false) else { return };
        let targets: Vec<Target> = ctx.parents.iter().map(target_of).collect();
        let mut def = RuleDef::new(name, targets);
        if kw.is_ident("transform") {
            def.kind = RuleKind::Transform;
        } else if kw.is_ident("highlight") {
            self.skip(false, true);
            // A token type, or a TextMate scope (`punctuation.definition.block`).
            let Some(path) = self.name_path("a token type or scope: `keyword`, `string`, `entity.name.function`, ...") else { return };
            let span = path[0].span.to(path[path.len() - 1].span);
            let text: Vec<&str> = path.iter().map(|part| part.text.as_str()).collect();
            let token_type = Name { text: text.join("."), span };
            // Its diagnostics carry the token type.
            def.message = Some(Expr { kind: ExprKind::Str(token_type.text.clone()), span: token_type.span });
            def.kind = RuleKind::Highlight(token_type);
        } else if kw.is_ident("hover") {
            self.skip(false, true);
            let Some(word) = self.ident("`as`, then the markdown it shows") else { return };
            if &*word.text != "as" {
                self.errors.push(ConfigError::new(word.span, "a hover is `in <layer> hover name as <markdown>`"));
                return;
            }
            self.skip(false, true);
            // Its diagnostics carry the markdown.
            let Some(text) = self.expr() else { return };
            def.message = Some(text);
            def.kind = RuleKind::Hover;
        } else if kw.is_ident("lens") || kw.is_ident("inlay") {
            let lens = kw.is_ident("lens");
            let places: [&str; 2] = if lens { ["before", "after"] } else { ["start", "end"] };
            let shape = if lens { "`in <layer> lens name before|after as <parts>`" } else { "`in <layer> inlay name start|end as <parts>`" };
            self.skip(false, true);
            let Some(place) = self.ident(if lens { "`before` or `after`: which side of its line" } else { "`start` or `end`: which end of its node" }) else { return };
            if !places.contains(&&*place.text) {
                self.errors.push(ConfigError::new(place.span, format!("expected `{}` or `{}`", places[0], places[1])).note(shape));
                return;
            }
            self.skip(false, true);
            let Some(word) = self.ident("`as`, then the parts it shows") else { return };
            if &*word.text != "as" {
                self.errors.push(ConfigError::new(word.span, format!("a {} is {shape}", kw.text)));
                return;
            }
            self.skip(false, true);
            // Its diagnostics carry the parts, as JSON.
            let Some(parts) = self.expr() else { return };
            let span = parts.span;
            def.message = Some(Expr { kind: ExprKind::Call(Name { text: "json_text".into(), span }, vec![parts]), span });
            let place = Name { text: place.text.to_string(), span: place.span };
            def.kind = if lens { RuleKind::Lens(place) } else { RuleKind::Inlay(place) };
        } else if kw.is_ident("index") {
            let shape = "`in <layer> index name by <keys> [as <label>]`";
            self.skip(false, true);
            let Some(word) = self.ident("`by`, then the keys its nodes are filed under") else { return };
            if &*word.text != "by" {
                self.errors.push(ConfigError::new(word.span, format!("an index is {shape}")));
                return;
            }
            self.skip(false, true);
            let Some(keys) = self.expr() else { return };
            // `as` on the same line: the next line is the next item.
            self.skip(false, true);
            let label = if self.ts.peek_raw(0).is_some_and(|t| t.is_ident("as")) {
                self.bump();
                self.skip(false, true);
                let Some(label) = self.expr() else { return };
                label
            } else {
                Expr { kind: ExprKind::Null, span: keys.span }
            };
            // Its diagnostics carry `[keys, label]`, as JSON.
            let span = keys.span;
            def.message = Some(Expr { kind: ExprKind::Call(Name { text: "json_text".into(), span }, vec![Expr { kind: ExprKind::List(vec![keys, label]), span }]), span });
            def.kind = RuleKind::Index;
        } else if kw.is_ident("definition") || kw.is_ident("references") {
            let is_def = kw.is_ident("definition");
            let shape = if is_def { "`in <layer> definition name as <places>`" } else { "`in <layer> references name as <places>`" };
            self.skip(false, true);
            let Some(word) = self.ident("`as`, then the places it navigates to") else { return };
            if &*word.text != "as" {
                self.errors.push(ConfigError::new(word.span, format!("a {} is {shape}", kw.text)));
                return;
            }
            self.skip(false, true);
            let Some(places) = self.expr() else { return };
            let span = places.span;
            def.message = Some(Expr { kind: ExprKind::Call(Name { text: "json_text".into(), span }, vec![places]), span });
            def.kind = if is_def { RuleKind::Definition } else { RuleKind::References };
        }
        def.defined_only = self.defining > 0;
        self.rule_tail(&mut def, None);
        if let (RuleKind::Highlight(token_type), Some(_)) = (&def.kind, def.severity) {
            self.errors.push(ConfigError::new(token_type.span, "a highlight only colours its nodes: no severity or message")
                .note("`in <layer> highlight name <token type>`; `rule name off` turns it off"));
        }
        if let (RuleKind::Hover | RuleKind::Lens(_) | RuleKind::Inlay(_) | RuleKind::Index | RuleKind::Definition | RuleKind::References, Some(_)) = (&def.kind, def.severity) {
            self.errors.push(ConfigError::new(def.name.span, format!("a {} only describes its nodes: no severity", def.kind.keyword()))
                .note(format!("`in <layer> {} name ...`; `rule name off` turns it off", def.kind.keyword())));
        }
        let existing = self.config.rules.iter().position(|r| r.name.text == def.name.text);
        match (existing, overriding) {
            (Some(i), Some(_)) => {
                // Configuration above went to the old rule.
                self.forget_configs(&def.name.text);
                self.replaced.push(def.name.text.clone());
                self.config.rules[i] = def.into();
            }
            (Some(i), None) => {
                let first = self.config.rules[i].name.span;
                self.errors.push(
                    ConfigError::new(def.name.span, format!("rule `{}` is defined twice", def.name.text))
                        .related(first, "first defined here")
                        .note(format!(
                            "`override in <layer> rule {0} ...` replaces it; `rule {0} {{ ... }}` (no `in`) configures it",
                            def.name.text
                        )),
                );
            }
            (None, Some(_)) => {
                self.errors.push(
                    ConfigError::new(def.name.span, format!("nothing to override: no rule `{}`", def.name.text))
                        .suggest(&def.name.text, self.config.rules.iter().map(|r| r.name.text.as_str())),
                );
                self.config.rules.push(def.into());
            }
            (None, None) => self.config.rules.push(def.into()),
        }
    }

    /// `rule name [severity [message]] [{ ... }]` without a context: turns
    /// existing rules on and configures them.
    fn configure(&mut self, kw: Token) {
        let Some(name) = self.glued_name("a rule name or glob", true) else { return };
        self.skip(false, true);
        if self.ts.peek_raw(0).is_some_and(|t| t.is_ident("extends")) {
            self.ts.next_raw();
            self.skip(false, true);
            let Some(base) = self.glued_name("the rule it extends", false) else { return };
            if self.scope.is_some() {
                self.errors.push(ConfigError::new(name.span, "a `files` block sets severity and options only")
                    .note("write `rule name extends base` outside the block, then configure `name` inside it"));
            }
            if name.text.contains(['*', ':']) {
                self.errors.push(ConfigError::new(name.span, "a rule that extends another needs a plain name")
                    .note("its variants follow the base's: `name:variant`"));
            }
            self.config.extensions.push((name.clone(), base));
        }
        let mut patch = RuleDef::new(name, Vec::new());
        let mut settings = Settings::default();
        self.rule_tail(&mut patch, Some(&mut settings));
        let Settings { options, value } = settings;
        if !patch.options.is_empty() {
            self.errors.push(
                ConfigError::new(patch.options[0].name.span, "`option` declares options in a definition")
                    .note("in `rule name { ... }`, `set option value` sets them"),
            );
        }
        if self.scope.is_some() && !patch.settings_only() {
            self.errors.push(
                ConfigError::new(patch.name.span, "a `files` block sets severity and options only")
                    .note("define a rule outside the block for different checks, messages or fixes"),
            );
        }
        // Built-in rulesets name rules of every language; only the imported
        // ones exist.
        let soft = self.sources.get(kw.span.file).name.starts_with("rules/");
        self.config.configs.push(RuleConfig { patch, options, value, soft, on_only: false, scope: self.scope });
    }

    /// `severity <level>`: every rule on at this point gets `level`; rules
    /// that are off stay off, and later lines can change it again.
    fn severity_item(&mut self) {
        let kw = self.bump().expect("peeked");
        self.skip(false, true);
        let level = self.ts.peek_raw(0).filter(|t| t.kind == Tk::Ident).and_then(|t| Severity::parse(&t.text));
        let Some(level) = level.filter(|level| *level != Severity::Off) else {
            let mut error = ConfigError::new(kw.span, "expected `severity hint`, `info`, `warn` or `error`");
            if self.ts.peek_raw(0).is_some_and(|t| t.is_ident("off")) {
                error = error.note("`rule * off` turns every rule off");
            }
            self.errors.push(error);
            return;
        };
        let word = self.ts.next_raw().expect("peeked");
        let mut patch = RuleDef::new(Name { text: "*".into(), span: kw.span.to(word.span) }, Vec::new());
        patch.severity = Some(level);
        self.config.configs.push(RuleConfig { patch, options: Vec::new(), value: None, soft: true, on_only: true, scope: self.scope });
    }

    /// `define { ... }`: rules inside are defined but stay off until a
    /// `rule name` line turns them on.
    fn define_block(&mut self) {
        let kw = self.bump().expect("peeked");
        self.skip(false, true);
        if !self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::LBrace) {
            self.error_here("expected `{` after `define`: `define { ... }`");
            return;
        }
        self.ts.next_raw();
        self.defining += 1;
        loop {
            match self.peek() {
                None => {
                    self.errors.push(ConfigError::new(kw.span, "unclosed `define {`"));
                    break;
                }
                Some(t) if t.kind == Tk::RBrace => {
                    self.bump();
                    break;
                }
                Some(_) => self.item(None),
            }
        }
        self.defining -= 1;
    }

    /// `set` outside a rule block: the old spelling of `rule`.
    fn old_set(&mut self) {
        let kw = self.bump().expect("peeked");
        let target = self.glued_name("a rule name or glob", true);
        let hint = match target {
            Some(t) if self.ts.peek_raw(0).is_some_and(|d| d.kind == Tk::Dot) => {
                format!("write `rule {} {{ set option value }}`", t.text)
            }
            Some(t) => format!("write `rule {} <severity>`", t.text),
            None => "write `rule name <severity>` or `rule name { set option value }`".into(),
        };
        // The item loop skips the rest of the line.
        self.errors.push(ConfigError::new(kw.span, "`set` only sets options inside `rule name { ... }`").note(hint));
    }

    /// Everything after a rule's name: `[severity [message]] [set value]
    /// [fix as expr] [{ clauses }]`, severity and `set` in either order. Marks
    /// the rule broken when any of it fails to parse. `config` takes `set
    /// name value` lines and the line's `set value` (configuring, not
    /// defining).
    fn rule_tail(&mut self, def: &mut RuleDef, mut config: Option<&mut Settings>) {
        let before = self.errors.len();
        loop {
            self.skip(false, true);
            if def.severity.is_none() {
                if let Some(severity) = self.peek_severity() {
                    self.ts.next_raw();
                    def.severity = Some(severity);
                    self.message_after_severity(def);
                    continue;
                }
            }
            let Some(set) = self.ts.peek_raw(0).filter(|t| t.is_ident("set")).cloned() else { break };
            self.ts.next_raw();
            match config.as_deref_mut().map(|c| &mut c.value) {
                Some(slot @ None) => *slot = self.operand(),
                Some(Some(_)) => self.errors.push(ConfigError::new(set.span, "the rule line already sets its default option")),
                None => self.errors.push(
                    ConfigError::new(set.span, "`set` on the rule line configures an existing rule: `rule name set <value>`")
                        .note("a definition declares the option it sets with `default option name <schema> = <default>`"),
                ),
            }
        }
        self.skip(false, true);
        if let Some(word) = self.ts.peek_raw(0).filter(|t| t.is_ident("fix") || t.is_ident("rewrite")).cloned() {
            self.ts.next_raw();
            if self.edit_clause_fits(def, &word) { def.fix = self.fix_def(false); }
        }
        if self.errors.len() == before {
            self.skip(false, true);
            if self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::LBrace) {
                self.ts.next_raw();
                self.rule_body(def, config.map(|c| &mut c.options));
            } else {
                self.end_of_item();
            }
        }
        // After a broken head, the caller skips the rest of the line, body
        // included.
        def.broken |= self.errors.len() > before;
    }

    /// Whether `word` (`fix` or `rewrite`) is the edit clause `def` takes: a
    /// rule's `fix` repairs code; a transform's `rewrite` is what the file
    /// maps to. Reports the other.
    fn edit_clause_fits(&mut self, def: &RuleDef, word: &Token) -> bool {
        match (&def.kind, &*word.text) {
            (RuleKind::Transform, "fix") => self.errors.push(ConfigError::new(word.span, "a transform says what the file maps to with `rewrite`, not `fix`")
                .note("`rewrite { at <span> as \"text\" }`; `fix` belongs to rules, which repair code")),
            (RuleKind::Check, "rewrite") => self.errors.push(ConfigError::new(word.span, "`rewrite` belongs to transforms; a rule repairs code with `fix`")),
            (RuleKind::Highlight(_), _) => self.errors.push(ConfigError::new(word.span, format!("a highlight only colours its nodes: no `{}`", word.text))),
            (RuleKind::Hover | RuleKind::Lens(_) | RuleKind::Inlay(_) | RuleKind::Index | RuleKind::Definition | RuleKind::References, _) => self.errors.push(ConfigError::new(word.span, format!("a {} only describes its nodes: no `{}`", def.kind.keyword(), word.text))),
            _ => return true,
        }
        false
    }

    /// A rule was replaced or dropped: configuration naming it exactly went
    /// to the old one and goes; globs stay, and may now match nothing.
    fn forget_configs(&mut self, rule: &str) {
        self.config.configs.retain(|c| c.patch.name.text != rule);
        for c in &mut self.config.configs {
            if dx_core::path_globs::wildcard(&c.patch.name.text, rule) {
                c.soft = true;
            }
        }
    }

    /// `override <definition>`: the definition replaces the existing one of
    /// its name, in its place.
    fn override_item(&mut self, ctx: Option<&Context>) {
        let kw = self.bump().expect("peeked");
        self.overriding = Some(kw.span);
        // [`Parser::item`] already counted it as what it overrides.
        self.any_item(ctx);
        if self.overriding.take().is_some() {
            self.errors.push(ConfigError::new(kw.span, "`override` goes before a definition: `rule`, `match`, `let`, `fn`, `macro`, `group` or `schema`"));
        }
    }

    /// `drop rule name`, `drop match x`, `drop in a, b match x`, `drop let x`,
    /// `drop in a let x`, `drop macro m`, `drop group g [members]`,
    /// `drop ignore "glob"`.
    fn drop_item(&mut self) {
        let kw = self.bump().expect("peeked");
        self.skip(false, true);
        let Some(what) = self.ts.peek_raw(0).cloned().filter(|t| t.kind == Tk::Ident) else {
            self.error_here("expected what to drop: `rule`, `match`, `let`, `macro`, `group`, `ignore` or `in <layer> match/let`");
            return;
        };
        self.ts.next_raw();
        match &*what.text {
            "rule" => {
                let Some(name) = self.glued_name("a rule name or glob", true) else { return };
                let span = kw.span.to(name.span);
                let gone: Vec<String> = self
                    .config
                    .rules
                    .iter()
                    .filter(|r| dx_core::path_globs::wildcard(&name.text, &r.name.text))
                    .map(|r| r.name.text.clone())
                    .collect();
                if gone.is_empty() {
                    self.errors.push(
                        ConfigError::new(name.span, format!("nothing to drop: no rule matches `{}`", name.text))
                            .suggest(&name.text, self.config.rules.iter().map(|r| r.name.text.as_str())),
                    );
                }
                self.config.rules.retain(|r| !gone.contains(&r.name.text));
                for rule in gone {
                    self.forget_configs(&rule);
                    self.config.dropped.push(Dropped { name: rule, span });
                }
            }
            "match" => {
                let Some(name) = self.ident("a matcher name") else { return };
                let before = self.config.matchers.len();
                // The definition and every attachment of it.
                self.config.matchers.retain(|m| m.name.text != name.text);
                if self.config.matchers.len() == before {
                    self.errors.push(
                        ConfigError::new(name.span, format!("nothing to drop: no matcher `{}`", name.text))
                            .note("native layers cannot be dropped"),
                    );
                } else {
                    self.config.dropped.push(Dropped { name: name.text, span: kw.span.to(name.span) });
                }
            }
            "let" => {
                let Some(name) = self.ident("an attribute name") else { return };
                let before = self.config.attrs.len();
                self.config.attrs.retain(|a| a.name.text != name.text);
                if self.config.attrs.len() == before {
                    self.errors.push(ConfigError::new(name.span, format!("nothing to drop: no attribute `{}`", name.text)));
                } else {
                    self.config.dropped.push(Dropped { name: name.text, span: kw.span.to(name.span) });
                }
            }
            "macro" => {
                let Some(name) = self.ident("a macro name") else { return };
                if self.ts.macros.remove(name.text.as_str()).is_none() {
                    self.errors.push(ConfigError::new(name.span, format!("nothing to drop: no macro `{}`", name.text)));
                } else {
                    self.config.dropped.push(Dropped { name: name.text, span: kw.span.to(name.span) });
                }
            }
            "group" => {
                let Some(name) = self.ident("a group name") else { return };
                if !self.config.groups.iter().any(|g| g.name.text == name.text) {
                    self.errors.push(ConfigError::new(name.span, format!("nothing to drop: no group `{}`", name.text)));
                    self.recover_if_mid_line();
                    return;
                }
                self.skip(false, true);
                let members_follow = self.ts.peek_raw(0).is_some_and(|t| !matches!(t.kind, Tk::Newline | Tk::RBrace));
                if !members_follow {
                    self.config.groups.retain(|g| g.name.text != name.text);
                    self.config.dropped.push(Dropped { name: name.text, span: kw.span.to(name.span) });
                } else {
                    for member in self.parent_list() {
                        let text = member.text();
                        let mut found = false;
                        for g in self.config.groups.iter_mut().filter(|g| g.name.text == name.text) {
                            let before = g.parents.len();
                            g.parents.retain(|p| p.text() != text);
                            found |= g.parents.len() != before;
                        }
                        if !found {
                            self.errors.push(ConfigError::new(member.span(), format!("`{text}` is not in group `{}`", name.text)));
                        }
                    }
                }
            }
            "ignore" => {
                for (glob, span) in self.globs("a path glob") {
                    let before = self.config.ignores.len();
                    self.config.ignores.retain(|(g, _)| *g != glob);
                    if self.config.ignores.len() == before {
                        self.errors.push(ConfigError::new(span, format!("nothing to drop: no `ignore \"{glob}\"`")));
                    }
                }
            }
            "in" => {
                let parents = self.parent_items();
                let layers = self.no_fields(parents);
                self.skip(false, true);
                let kind = self.ts.next_raw().filter(|t| t.is_ident("match") || t.is_ident("let"));
                let Some(kind) = kind else {
                    self.error_here("expected `match name` or `let name` after `drop in <layers>`");
                    return;
                };
                let Some(name) = self.ident("a name") else { return };
                let wanted: Vec<String> = layers.iter().map(Parent::text).collect();
                let removed = if kind.is_ident("match") {
                    let mut removed = 0;
                    for m in self.config.matchers.iter_mut().filter(|m| m.name.text == name.text) {
                        let before = m.parents.len();
                        m.parents.retain(|p| !wanted.contains(&p.text()));
                        removed += before - m.parents.len();
                    }
                    // Attachments with no parents left attach nothing.
                    self.config.matchers.retain(|m| m.pattern.is_some() || !m.parents.is_empty());
                    removed
                } else {
                    let targets: Vec<Name> = layers
                        .iter()
                        .filter_map(|p| match p {
                            Parent::Matcher(n) => Some(n.clone()),
                            _ => None,
                        })
                        .collect();
                    self.remove_attr_targets(&name.text, &targets)
                };
                if removed == 0 {
                    self.errors.push(ConfigError::new(
                        name.span,
                        format!("nothing to drop: `{}` is not {} `{}`", name.text, if kind.is_ident("match") { "inside" } else { "defined on" }, wanted.join("`, `")),
                    ));
                }
            }
            other => {
                self.errors.push(
                    ConfigError::new(what.span, format!("cannot drop `{other}`"))
                        .note("`drop` takes `rule`, `match`, `let`, `macro`, `group`, `ignore` or `in <layer> match/let`"),
                );
                return;
            }
        }
        self.end_of_item();
    }

    /// After `fix` or `suggest "title"`: `[target] [if cond] as expr`, or, in a
    /// rule body, `[if cond] { [target] as expr ... }` (regions rewritten
    /// together). A target is `space_before`, `space_after`, `file` (the
    /// file's path) or `at expr`.
    fn fix_def(&mut self, block: bool) -> Option<FixDef> {
        let target = self.fix_target();
        let when = if self.ts.peek_raw(0).is_some_and(|t| t.is_ident("if")) {
            self.ts.next_raw();
            let cond = self.expr();
            self.skip(false, true);
            cond
        } else {
            None
        };
        let open = self.ts.peek_raw(0).filter(|t| t.kind == Tk::LBrace).cloned();
        let Some(open) = open.filter(|_| block && target.0 == FixTarget::Node && target.1.is_none()) else {
            let text = self.fix_text()?;
            return Some(FixDef { when, parts: vec![FixPart { target: target.0, at: target.1, text }] });
        };
        self.ts.next_raw();
        let mut parts = Vec::new();
        loop {
            match self.peek() {
                None => {
                    self.errors.push(ConfigError::new(open.span, "unclosed fix block"));
                    return None;
                }
                Some(t) if t.kind == Tk::RBrace => {
                    self.bump();
                    break;
                }
                Some(_) => {
                    let before = self.errors.len();
                    let (target, at) = self.fix_target();
                    if let Some(text) = self.fix_text() {
                        parts.push(FixPart { target, at, text });
                    }
                    if self.errors.len() > before { self.recover_if_mid_line() } else { self.end_of_item() }
                }
            }
        }
        if parts.is_empty() {
            self.errors.push(ConfigError::new(open.span, "a fix block needs `as` lines: `{ at <span> as <text> }`"));
            return None;
        }
        if parts.iter().filter(|part| part.target == FixTarget::File).count() > 1 {
            self.errors.push(ConfigError::new(open.span, "a fix moves its file once: one `file as <path>` line"));
            return None;
        }
        Some(FixDef { when, parts })
    }

    /// `space_before`, `space_after`, `file`, `at expr` or nothing (the node).
    fn fix_target(&mut self) -> (FixTarget, Option<Expr>) {
        self.skip(false, true);
        let as_next = self.ts.peek_raw(1).is_some_and(|next| next.is_ident("as"));
        let target = match self.ts.peek_raw(0) {
            Some(t) if t.is_ident("space_before") => FixTarget::SpaceBefore,
            Some(t) if t.is_ident("space_after") => FixTarget::SpaceAfter,
            Some(t) if t.is_ident("file") && as_next => FixTarget::File,
            _ => FixTarget::Node,
        };
        if target != FixTarget::Node {
            self.ts.next_raw();
            self.skip(false, true);
            return (target, None);
        }
        if !self.ts.peek_raw(0).is_some_and(|t| t.is_ident("at")) {
            return (target, None);
        }
        self.ts.next_raw();
        let at = self.expr();
        self.skip(false, true);
        // A long span may leave its `as` for the next line.
        if self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::Newline) {
            let mut i = 0;
            while self.ts.peek_raw(i).is_some_and(|t| matches!(t.kind, Tk::Newline | Tk::InvOpen | Tk::InvClose)) { i += 1 }
            if self.ts.peek_raw(i).is_some_and(|t| t.is_ident("as")) { self.skip(true, true) }
        }
        (target, at)
    }

    /// `as expr`: what the region should look like.
    fn fix_text(&mut self) -> Option<Expr> {
        match self.ts.peek_raw(0).cloned() {
            Some(t) if t.is_ident("as") => {
                self.ts.next_raw();
                self.expr()
            }
            other => {
                let span = other.map(|t| t.span).or(self.ts.last_span);
                self.errors.push(
                    ConfigError::new(span, "expected `as`: `fix as <what the text should be>`")
                        .note("`fix space_before as \" \"` / `fix space_after as \"\"` rewrite adjacent whitespace; `fix at <span> as ...` rewrites explicit bytes; `fix file as <path>` moves the file; `fix if <cond> as ...` fixes only when cond holds; `fix { at <span> as ... }` rewrites several regions together"),
                );
                None
            }
        }
    }

    /// A severity keyword (`off hint info warn error`) next on the line.
    fn peek_severity(&mut self) -> Option<Severity> {
        let t = self.ts.peek_raw(0).filter(|t| t.kind == Tk::Ident)?;
        Severity::NAMES.contains(&&*t.text).then(|| Severity::parse(&t.text)).flatten()
    }

    /// The optional message after a severity keyword: the rest of the line,
    /// up to a `fix` or a rule-clause `{`; pipeline blocks are messages.
    fn message_after_severity(&mut self, def: &mut RuleDef) {
        self.skip(false, true);
        let pipeline = self.ts.peek_raw(0).is_some_and(|token| token.kind == Tk::LBrace)
            && self.pipeline_marker_at(1);
        let ends = match self.ts.peek_raw(0) {
            None => true,
            Some(t) => matches!(t.kind, Tk::Newline | Tk::RBrace)
                || t.kind == Tk::LBrace && !pipeline || t.is_ident("fix") || t.is_ident("rewrite") || t.is_ident("set"),
        };
        if !ends {
            def.message = self.expr();
        }
    }

    fn pipeline_marker_at(&mut self, mut at: usize) -> bool {
        while self.ts.peek_raw(at).is_some_and(|token| token.kind == Tk::Newline) { at += 1; }
        self.ts.peek_raw(at).is_some_and(|token| token.is_ident("value"))
            && !self.ts.peek_raw(at + 1).is_some_and(|token| token.kind == Tk::Colon)
    }

    /// A rule's `{ ... }` lines; macros defined there are visible only there.
    fn rule_body(&mut self, def: &mut RuleDef, options: Option<&mut Vec<(Name, Expr)>>) {
        let outer = std::mem::take(&mut self.local_macros);
        self.rule_lines(def, options);
        for name in std::mem::replace(&mut self.local_macros, outer) {
            self.ts.macros.remove(&name);
        }
    }

    fn rule_lines(&mut self, def: &mut RuleDef, mut options: Option<&mut Vec<(Name, Expr)>>) {
        loop {
            let Some(t) = self.peek() else {
                self.errors.push(ConfigError::new(def.name.span, format!("unclosed body of rule `{}`", def.name.text)));
                return;
            };
            if t.kind == Tk::RBrace {
                self.bump();
                return;
            }
            let before = self.errors.len();
            match (t.kind, &*t.text) {
                // `set name value`: an option value (configuring only).
                (Tk::Ident, "set") => {
                    self.bump();
                    match options.as_deref_mut() {
                        Some(list) => {
                            if let Some(name) = self.ident("an option name") {
                                if let Some(value) = self.expr() {
                                    list.push((name, value));
                                }
                            }
                        }
                        None => self.errors.push(
                            ConfigError::new(t.span, "`set` sets options of an existing rule: `rule name { set option value }`")
                                .note("a definition declares them with `option name <schema> = <default> \"description\"`"),
                        ),
                    }
                }
                (Tk::Ident, "option") => {
                    self.bump();
                    if let Some(opt) = self.option_line() {
                        def.options.push(opt);
                    }
                }
                // `default option name ...`: what `rule name set <value>` sets.
                (Tk::Ident, "default") if self.ts.peek_raw(1).is_some_and(|n| n.is_ident("option")) => {
                    self.bump();
                    self.bump();
                    if let Some(mut opt) = self.option_line() {
                        if def.options.iter().any(|o| o.primary) {
                            self.errors.push(ConfigError::new(opt.name.span, format!("rule `{}` already has a default option", def.name.text)));
                        }
                        // `rule x off` must stay a severity.
                        let named = |name: &str| self.config.schemas.iter().find(|s| s.name.text == name).map(|s| &s.schema);
                        if let Some(word) = Severity::NAMES.iter().find(|w| opt.schema.takes_word(w, &named)) {
                            self.errors.push(
                                ConfigError::new(opt.name.span, format!("a default option cannot take `{word}`: it is a severity on the rule line"))
                                    .note("make it a normal option, set with `rule name { set option value }`"),
                            );
                        }
                        opt.primary = true;
                        def.options.push(opt);
                    }
                }
                (Tk::Ident, word) if Severity::NAMES.contains(&word) => {
                    self.bump();
                    if def.severity.is_some() {
                        self.errors.push(ConfigError::new(t.span, format!("rule `{}` already has a severity", def.name.text)));
                    } else {
                        def.severity = Severity::parse(word);
                        self.message_after_severity(def);
                    }
                }
                (Tk::Ident, "fix" | "rewrite") => {
                    self.bump();
                    if !self.edit_clause_fits(def, &t) {
                        // Reported; the loop skips the clause.
                    } else if def.fix.is_some() {
                        self.errors.push(
                            ConfigError::new(t.span, format!("rule `{}` already has a fix", def.name.text))
                                .note("a rule has at most one fix: the expression saying what the text should be"),
                        );
                    } else {
                        def.fix = self.fix_def(true);
                    }
                }
                // `suggest "title" ...`: a fix offered as a choice.
                (Tk::Ident, "suggest") if !matches!(def.kind, RuleKind::Check) => {
                    self.bump();
                    let message = match def.kind {
                        RuleKind::Transform => "a transform offers no suggestions: its `rewrite` is what the file maps to".to_string(),
                        _ => format!("a {} only describes its nodes: no suggestions", def.kind.keyword()),
                    };
                    self.errors.push(ConfigError::new(t.span, message));
                }
                (Tk::Ident, "suggest") => {
                    self.bump();
                    self.skip(false, true);
                    if let Some(title) = self.e_primary() {
                        if let Some(fix) = self.fix_def(true) {
                            def.suggestions.push(SuggestDef { title, fix });
                        }
                    }
                }
                (Tk::Ident, "@macro") => {
                    if let Some(name) = self.macro_def() { self.local_macros.push(name) }
                }
                (Tk::Ident, "when") => {
                    self.bump();
                    if let Some(e) = self.expr() {
                        if self.item_block { def.item_when.push(e) } else { def.when.push(e) }
                    }
                }
                // A rule-local value: computed once per node, or per item
                // inside an `each` block.
                (Tk::Ident, "let") => {
                    self.bump();
                    if let Some(name) = self.ident("a name for the value") {
                        self.let_equals();
                        if def.locals.iter().chain(&def.item_locals).any(|(n, _)| n.text == name.text) {
                            self.errors.push(ConfigError::new(name.span, format!("`{}` is already a `let` of this rule", name.text)));
                        } else if let Some(e) = self.expr() {
                            if self.item_block { def.item_locals.push((name, e)) } else { def.locals.push((name, e)) }
                        }
                    }
                }
                (Tk::Ident, "report") => {
                    self.bump();
                    if let Some(what) = self.ident("`node`, `change`, `end` or `at`") {
                        match what.text.as_str() {
                            "node" => def.report = Some(Report::Node),
                            "change" => def.report = Some(Report::Change),
                            "end" => def.report = Some(Report::End),
                            "at" => def.report_at = self.expr(),
                            other => self.errors.push(
                                ConfigError::new(what.span, format!("unknown report target `{other}`")).note(
                                    "`report node` points at the whole node, `report change` at what the fix changes, `report end` at the node's end, `report at <offset>` at a byte offset",
                                ),
                            ),
                        }
                    }
                }
                // `each name in list`: once per item. `@each`: the list is
                // the rule's options, known when the config loads.
                (Tk::Ident, at @ ("each" | "@each")) => {
                    def.each_options = at == "@each";
                    self.bump();
                    if let Some(name) = self.ident("a name for each item") {
                        self.skip(false, true);
                        if !self.ts.peek_raw(0).is_some_and(|t| t.is_ident("in")) {
                            self.error_here(format!("expected `in`: `each {} in <list>`", name.text));
                        } else {
                            self.ts.next_raw();
                            if def.each.is_some() {
                                self.errors.push(ConfigError::new(name.span, format!("rule `{}` already has an `each`", def.name.text)));
                            } else if let Some(list) = self.expr() {
                                def.each = Some((name, list));
                                if self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::LBrace) {
                                    self.ts.next_raw();
                                    def.each_block = true;
                                    self.item_block = true;
                                    self.rule_body(def, options.as_deref_mut());
                                    self.item_block = false;
                                }
                            }
                        }
                    }
                }
                // `indent [in] a, b.field [by levels]` (or `dedent`): this
                // rule's indentation structure.
                (Tk::Ident, word @ ("indent" | "dedent")) => {
                    let dedent = word == "dedent";
                    self.bump();
                    self.skip(false, true);
                    if self.ts.peek_raw(0).is_some_and(|t| t.is_ident("reset")) {
                        self.ts.next_raw();
                        let reset = self.expr();
                        if dedent {
                            self.error_here("use `indent reset`, not `dedent reset`".to_string());
                        } else if def.indent_reset.is_some() {
                            self.error_here("a rule can declare `indent reset` only once".to_string());
                        } else {
                            def.indent_reset = reset;
                        }
                        continue;
                    }
                    let inside = self.ts.peek_raw(0).is_some_and(|t| t.is_ident("in"));
                    if inside {
                        self.ts.next_raw();
                    }
                    let targets = self.parent_items();
                    // `from <offset>`, `by <levels>` and `class <name>`, any order.
                    let (mut from, mut by, mut class) = (None, None, None);
                    loop {
                        self.skip(false, true);
                        match self.ts.peek_raw(0) {
                            Some(t) if t.is_ident("from") && from.is_none() => {
                                self.ts.next_raw();
                                from = self.expr();
                            }
                            Some(t) if t.is_ident("by") && by.is_none() => {
                                self.ts.next_raw();
                                by = self.expr();
                            }
                            Some(t) if t.is_ident("class") && class.is_none() => {
                                self.ts.next_raw();
                                self.skip(false, true);
                                match self.ts.peek_raw(0) {
                                    Some(name) if name.kind == Tk::Ident => {
                                        class = Some(name.text.to_string());
                                        self.ts.next_raw();
                                    }
                                    _ => {
                                        self.error_here("expected a class name after `class`: `indent in ts_variable_declaration class declarators`".to_string());
                                        break;
                                    }
                                }
                            }
                            _ => break,
                        }
                    }
                    if targets.is_empty() {
                        self.error_here("expected layers after `indent`: `indent in braces`, `indent ts_switch.case by 1`".to_string());
                    } else {
                        def.indents.push(IndentDecl { inside, dedent, targets, by, from, class });
                    }
                }
                (Tk::Ident, kw @ ("files" | "ignore")) if options.is_none() => {
                    let kw = kw.to_string();
                    self.bump();
                    let globs = self.globs("a path glob");
                    if kw == "files" {
                        def.files.extend(globs);
                    } else {
                        def.ignore.extend(globs);
                    }
                }
                (Tk::Ident, "requires") => {
                    self.bump();
                    self.skip(false, true);
                    match self.ts.next_raw() {
                        Some(regex) if regex.kind == Tk::Regex => def.requires.push((regex.text.to_string(), regex.span)),
                        other => self.errors.push(ConfigError::new(other.map(|t| t.span), "expected a regex the file must match: `requires /\\bpure\\b/`")),
                    }
                }
                (Tk::Ident, "defer") => {
                    self.bump();
                    if !matches!(def.kind, RuleKind::Check) {
                        self.errors.push(ConfigError::new(t.span, "only a rule defers: a transform's rewrite and a highlight's colour always apply"));
                    }
                    if !self.word("to") {
                        self.error_here("expected `to` and rule names: `defer to wts-do-*, other-rule`");
                    } else {
                        loop {
                            let Some(name) = self.glued_name("a rule name or glob", true) else { break };
                            def.defers.push(name);
                            self.skip(false, true);
                            if !self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::Comma) {
                                break;
                            }
                            self.ts.next_raw();
                        }
                    }
                }
                // A macro of clauses: its lines are read as clauses.
                (Tk::Ident, _) if self.ts.expand(&mut self.errors) => continue,
                _ => {
                    self.errors.push(
                        ConfigError::new(t.span, format!("expected a rule clause, found {}", t.describe()))
                            .note("rule clauses: a severity and message (`warn \"...\"`), when, let, each, fix, suggest, indent, option (or set, when configuring), files, ignore, requires, defer, report"),
                    );
                    self.bump();
                }
            }
            if self.errors.len() > before {
                self.recover_if_mid_line();
            } else {
                self.end_of_item();
            }
        }
    }

    fn ignore(&mut self) {
        self.bump();
        let globs = self.globs("a path glob");
        if globs.is_empty() {
            return;
        }
        self.config.ignores.extend(globs);
        self.end_of_item();
    }

    /// Whether items of `file` may run programs: the root config (the file
    /// loading starts from) and files it imports `with commands`, outside
    /// `define { }`. Never a plain import, a library file or a folded nested
    /// config.
    fn may_run(&self, file: super::source::FileId) -> bool {
        self.defining == 0 && (Some(file) == self.root || self.command_files.contains(&file))
    }

    /// `command name [batch] "program args"`, where [`Self::may_run`].
    fn command(&mut self) {
        let kw = self.bump().expect("peeked");
        let Some(name) = self.ident("a command name") else { return };
        self.skip(false, true);
        let batch = self.ts.peek_raw(0).is_some_and(|t| t.is_ident("batch"));
        if batch { self.ts.next_raw(); }
        let Some((line, line_span)) = self.string("the command line") else { return };
        let span = kw.span.to(line_span);
        if !self.may_run(kw.span.file) {
            self.errors.push(ConfigError::new(span, "only the root config, or a file it imports `with commands`, can declare commands")
                .note("commands run programs, so the `.dx` linting starts from opts in to each file declaring them"));
            return;
        }
        if let Some(first) = self.config.commands.iter().find(|c| c.name.text == name.text) {
            self.errors.push(ConfigError::new(name.span, format!("command `{}` is already declared", name.text)).related(first.name.span, "first declared here"));
            return;
        }
        let argv = split_command_line(&line);
        if argv.is_empty() {
            self.errors.push(ConfigError::new(line_span, "a command needs a program to run"));
            return;
        }
        self.skip(false, true);
        let reads = if self.ts.peek_raw(0).is_some_and(|t| t.is_ident("reads")) {
            self.ts.next_raw();
            let reads: Vec<String> = self.globs("a file the program reads, from the root").into_iter().map(|(path, _)| path).collect();
            if reads.is_empty() { return }
            reads
        } else { Vec::new() };
        self.config.commands.push(CommandDef { name, argv, batch, reads, span });
        self.end_of_item();
    }

    /// `server name { run "..." [files "glob"...] [options "json"]
    /// [settings "section", ... [merged]] [command "Title" source_action|locations "x"] }`.
    /// Where [`Self::may_run`], like `command`: editors run the program. One
    /// without `files` no editor attaches to: `.dx` asks it (`ask_server`).
    fn server(&mut self) {
        let kw = self.bump().expect("peeked");
        let Some(name) = self.ident("a server name") else { return };
        self.skip(false, true);
        if self.expect(Tk::LBrace, "`{` after the server name").is_none() { return }
        let mut server = ServerDef {
            name, argv: Vec::new(), run_computed: None, lines: false, files: Vec::new(), options: None, settings: Vec::new(), merged_settings: false,
            commands: Vec::new(), documents: Vec::new(), document_sets: Vec::new(), protocol: None, methods: Vec::new(), span: kw.span,
        };
        loop {
            let Some(token) = self.peek() else {
                self.errors.push(ConfigError::new(kw.span, "unclosed server"));
                break;
            };
            if token.kind == Tk::RBrace {
                server.span = kw.span.to(token.span);
                self.bump();
                break;
            }
            let before = self.errors.len();
            self.server_line(&mut server, &token);
            if self.errors.len() > before { self.recover(); } else { self.end_of_item(); }
        }
        if !self.may_run(kw.span.file) {
            self.errors.push(ConfigError::new(server.span, "only the root config, or a file it imports `with commands`, can declare servers")
                .note("editors run a server's program, so the `.dx` linting starts from opts in to each file declaring one"));
            return;
        }
        if (server.run_computed.is_some() || server.lines) && !server.files.is_empty() {
            self.errors.push(ConfigError::new(server.name.span, "`run as` and `framing lines` are for helper servers (no `files`): editors start their own servers"));
            return;
        }
        if server.argv.is_empty() && server.run_computed.is_none() {
            self.errors.push(ConfigError::new(server.name.span, "a server needs `run \"program args\"` (or `run as <expression>`)"));
            return;
        }
        if let Some(first) = self.config.servers.iter().find(|s| s.name.text == server.name.text) {
            self.errors.push(ConfigError::new(server.name.span, format!("server `{}` is already declared", server.name.text)).related(first.name.span, "first declared here"));
            return;
        }
        self.config.servers.push(server);
    }

    /// `search prefix "title" from index, ... [default] [with <expr>]`.
    fn search(&mut self) {
        self.bump();
        let Some(prefix) = self.ident("the search's prefix (what a query starts `prefix:` with)") else { return };
        self.skip(false, true);
        let Some((title, _)) = self.string("what it finds, as editors list it") else { return };
        self.skip(false, true);
        let Some(from) = self.ident("`from`") else { return };
        if from.text != "from" {
            self.errors.push(ConfigError::new(from.span, "a search is `search prefix \"title\" from index, ...`"));
            return;
        }
        let mut indexes = Vec::new();
        loop {
            self.skip(false, true);
            let Some(index) = self.ident("an `index` rule's name") else { return };
            indexes.push(index);
            if !self.eat_comma() { break }
        }
        self.skip(false, true);
        let default = self.ts.peek_raw(0).is_some_and(|t| t.is_ident("default"));
        if default { self.ts.next_raw(); }
        self.skip(false, true);
        let data = match self.ts.peek_raw(0).filter(|t| t.is_ident("with")).cloned() {
            Some(with) => {
                self.ts.next_raw();
                let function = SearchDef::data_function_name(&prefix.text);
                if self.computed(function.clone(), with.span).is_none() { return }
                Some(function)
            }
            None => None,
        };
        if let Some(first) = self.config.searches.iter().find(|s| s.prefix.text == prefix.text) {
            self.errors.push(ConfigError::new(prefix.span, format!("search `{}` is already declared", prefix.text)).related(first.prefix.span, "first declared here"));
            return;
        }
        if let Some(first) = self.config.searches.iter().find(|s| default && s.default) {
            self.errors.push(ConfigError::new(prefix.span, "only one search is the default").related(first.prefix.span, "the default already"));
            return;
        }
        self.config.searches.push(SearchDef { prefix, title, indexes, default, data });
        self.end_of_item();
    }

    /// One line of a `server` block.
    fn server_line(&mut self, server: &mut ServerDef, token: &Token) {
        if token.kind != Tk::Ident {
            self.errors.push(ConfigError::new(token.span, SERVER_LINES));
            return;
        }
        self.bump();
        match &*token.text {
            "run" => {
                self.skip(false, true);
                if self.ts.peek_raw(0).is_some_and(|t| t.is_ident("as")) {
                    let how = self.ts.next_raw().expect("peeked");
                    let function = ServerDocument::function_name(&server.name.text, "(run)");
                    let Some(expression) = self.computed(function.clone(), how.span) else { return };
                    server.run_computed = Some((function, expression));
                    return;
                }
                let Some((line, span)) = self.string("the program and its arguments") else { return };
                server.argv = split_command_line(&line);
                if server.argv.is_empty() {
                    self.errors.push(ConfigError::new(span, "a server needs a program to run"));
                }
            }
            "files" => server.files.extend(self.globs("a path glob").into_iter().map(|(glob, _)| glob)),
            "options" => {
                let Some((json, span)) = self.string("its initialization options as JSON") else { return };
                if let Err(e) = serde_json::from_str::<serde_json::Value>(&json) {
                    self.errors.push(ConfigError::new(span, format!("server options are not JSON: {e}")));
                    return;
                }
                server.options = Some(json);
            }
            "settings" => loop {
                let Some((section, _)) = self.string("an editor settings section") else { return };
                server.settings.push(section);
                self.skip(false, true);
                match self.ts.peek_raw(0).cloned() {
                    Some(t) if t.kind == Tk::Comma => { self.ts.next_raw(); }
                    Some(t) if t.is_ident("merged") => {
                        self.ts.next_raw();
                        server.merged_settings = true;
                        return;
                    }
                    _ => return,
                }
            },
            "command" => {
                let Some((title, _)) = self.string("the command's title") else { return };
                self.skip(false, true);
                let Some(kind) = self.ident("`source_action` or `locations`") else { return };
                let action = match &*kind.text {
                    "source_action" => self.string("a code action kind").map(|(k, _)| ServerAction::SourceAction(k)),
                    "locations" => self.string("the request method").map(|(m, _)| ServerAction::Locations(m)),
                    _ => {
                        self.errors.push(ConfigError::new(kind.span, "a server command is `source_action \"kind\"` or `locations \"method\"`"));
                        None
                    }
                };
                if let Some(action) = action {
                    server.commands.push(ServerCommand { title, action });
                }
            }
            "protocol" => server.protocol = self.ident("the protocol answering the editor's requests"),
            "framing" => {
                let Some(kind) = self.ident("`lines`") else { return };
                if &*kind.text == "lines" { server.lines = true } else {
                    self.errors.push(ConfigError::new(kind.span, "a server's framing is `framing lines` (one JSON value per line); without it, JSON-RPC with LSP's framing"));
                }
            }
            "document" => {
                let Some((path, _)) = self.string("where it opens, relative to the root config's folder") else { return };
                self.skip(false, true);
                let Some(how) = self.ident("`from` or `as`") else { return };
                match &*how.text {
                    "from" => {
                        let Some((file, span)) = self.string("the file it holds: a library file or a path") else { return };
                        if let Some(text) = self.document_text(&file, span) {
                            server.documents.push(ServerDocument { path, source: DocumentSource::Text(text) });
                        }
                    }
                    "as" => {
                        let function = ServerDocument::function_name(&server.name.text, &path);
                        let Some(expression) = self.computed(function.clone(), how.span) else { return };
                        server.documents.push(ServerDocument { path, source: DocumentSource::Computed { function, expression } });
                    }
                    _ => self.errors.push(ConfigError::new(how.span, "a server document is `document \"path\" from \"file\"` or `document \"path\" as <expression>`")),
                }
            }
            "documents" => {
                self.skip(false, true);
                let Some(how) = self.ident("`as`") else { return };
                if &*how.text != "as" {
                    self.errors.push(ConfigError::new(how.span, "server documents an expression lists are `documents as <expression>`"));
                    return;
                }
                let function = ServerDocument::function_name(&server.name.text, &format!("*{}", server.document_sets.len()));
                let Some(expression) = self.computed(function.clone(), how.span) else { return };
                server.document_sets.push((function, expression));
            }
            word => self.errors.push(ConfigError::new(token.span, format!("`{word}` is not a server line")).note(SERVER_LINES)),
        }
    }

    /// A `document` line's text: `.rs/x` is the library's `std/rust/x`, any
    /// other path is relative to the file declaring it.
    /// An expression the language server works out: kept as the `fn` `function`
    /// (no parameters); its source text, so an edit to it changes the server.
    fn computed(&mut self, function: String, span: Span) -> Option<String> {
        let start = self.peek().map(|t| t.span);
        let body = self.expr()?;
        let end = self.ts.peek_raw(0).map(|t| t.span);
        let expression = match (start, end) {
            (Some(start), Some(end)) if start.file == end.file => {
                let text = &self.sources.get(start.file).text;
                text.get(start.start as usize..end.start as usize).unwrap_or_default().trim().to_owned()
            }
            _ => format!("{body:?}"),
        };
        self.config.functions.push(FnDef { name: Name { text: function, span }, params: Vec::new(), body: body.into(), mentions: Default::default() }.into());
        Some(expression)
    }

    fn document_text(&mut self, file: &str, span: Span) -> Option<String> {
        if let Some(name) = file.strip_prefix('.').filter(|name| name.starts_with(|c: char| c.is_ascii_alphabetic())) {
            let text = name.split_once('/').and_then(|(language, rest)| std_lib::file(&format!("{}/{rest}", std_lib::long_name(language))));
            if text.is_none() {
                self.errors.push(ConfigError::new(span, format!("no library file `{file}`")));
            }
            return text.map(str::to_owned);
        }
        let Some(base) = self.sources.get(span.file).path.as_ref().and_then(|p| p.parent().map(Path::to_path_buf)) else {
            self.errors.push(ConfigError::new(span, "a document path needs the declaring file to live on disk"));
            return None;
        };
        let full = normalize_path(&base.join(file));
        match self.provider.read(&full) {
            Ok(text) => Some(text),
            Err(e) => {
                self.errors.push(ConfigError::new(span, format!("cannot read `{}`: {e}", full.display())));
                None
            }
        }
    }
}

const SERVER_LINES: &str = "server lines are `run`, `files`, `options`, `settings`, `command`, `document`, `documents`, `protocol` or `framing`";

/// Words of a command line: whitespace separates them, double quotes keep
/// one together (no other expansion happens).
fn split_command_line(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                word.get_or_insert_with(String::new);
            }
            c if c.is_whitespace() && !quoted => words.extend(word.take()),
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    words
}

#[cfg(test)]
pub(crate) fn parse_str(src: &str) -> (Config, Vec<ConfigError>, SourceMap) {
    let mut sources = SourceMap::default();
    let provider = super::source::Disk;
    let mut p = Parser::new(&mut sources, &provider);
    p.parse_text("test.dx", src);
    let (config, errors) = (std::mem::take(&mut p.config), std::mem::take(&mut p.errors));
    (config, errors, sources)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dx_pattern::Pat;

    fn ok(src: &str) -> Config {
        let (config, errors, _) = parse_str(src);
        assert!(errors.is_empty(), "{errors:#?}");
        config
    }

    #[test]
    fn commands_split_like_a_shell_and_stay_out_of_definitions() {
        let (config, errors, _) = parse_str("command gen \"node \\\"a b.mjs\\\" --x\"\ndefine {\n  command inner \"x\"\n}\ncommand gen \"y\"\ncommand all batch \"z\"\n");
        assert_eq!(config.commands.len(), 2);
        assert_eq!(config.commands[0].argv, ["node", "a b.mjs", "--x"]);
        assert!(!config.commands[0].batch && config.commands[1].batch);
        assert!(errors.iter().any(|e| e.message.contains("only the root config")), "{errors:#?}");
        assert!(errors.iter().any(|e| e.message.contains("already declared")), "{errors:#?}");
    }

    #[test]
    fn servers_hold_their_lines_and_stay_out_of_definitions() {
        let config = ok(concat!(
            "server ts {\n  run \"bin/ls --lsp\"\n  files \"**/*.ts\" \"**/*.js\"\n  options \"{ \\\"a\\\": true }\"\n",
            "  settings \"x\", \"y\" merged\n  command \"Sort\" source_action \"source.sort\"\n",
            "  command \"Source\" locations \"custom/source\"\n  protocol editor\n}\n",
            "protocol editor {\n  method \"textDocument/hover\" (params) = params\n  method initialize (params) = null\n}\n",
        ));
        let [server] = &config.servers[..] else { panic!("{:#?}", config.servers) };
        assert_eq!(server.protocol.as_ref().map(|p| p.text.as_str()), Some("editor"));
        let methods: Vec<&str> = config.protocols[0].methods.iter().map(|(name, _)| name.text.as_str()).collect();
        assert_eq!(methods, ["textDocument/hover", "initialize"]);
        assert_eq!((server.argv.as_slice(), server.files.len(), server.options.as_deref()), (&["bin/ls".to_string(), "--lsp".into()][..], 2, Some("{ \"a\": true }")));
        assert!(server.merged_settings && server.settings == ["x", "y"]);
        assert!(matches!(&server.commands[..], [ServerCommand { action: ServerAction::SourceAction(_), .. }, ServerCommand { action: ServerAction::Locations(_), .. }]));

        let (config, errors, _) = parse_str("define {\n  server a {\n    run \"x\"\n    files \"*\"\n  }\n}\nserver b {\n  files \"*\"\n}\nserver c {\n  run \"x\"\n  files \"*\"\n  options \"{nope\"\n}\n");
        assert_eq!(config.servers.len(), 1, "{:#?}", config.servers);
        for expected in ["only the root config", "needs `run", "not JSON"] {
            assert!(errors.iter().any(|e| e.message.contains(expected)), "{expected}: {errors:#?}");
        }
    }

    #[test]
    fn server_documents_hold_their_file_text() {
        struct Files(Vec<(PathBuf, String)>);
        impl SourceProvider for Files {
            fn read(&self, path: &Path) -> std::io::Result<String> {
                let path = normalize_path(path);
                self.0.iter().find(|(name, _)| *name == path).map(|(_, text)| text.clone())
                    .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no such file"))
            }
        }
        let config = concat!(
            "command meta \"cargo metadata\" reads \"Cargo.lock\" \"Cargo.toml\"\n",
            "server s {\n  run \"x\"\n  files \"*\"\n  document \"tsconfig.json\" from \"editor/project.json\"\n",
            "  document \"d.json\" as \"[\" \"]\"\n  documents as []\n",
            "  document \"b.json\" from \"missing.json\"\n  document \"c.json\" from \".nope/x.json\"\n}\n",
        );
        let provider = Files([(".dx", config), ("editor/project.json", "{ \"a\": 1 }")]
            .into_iter().map(|(name, text)| (normalize_path(&Path::new("/p").join(name)), text.to_string())).collect());
        let mut sources = SourceMap::default();
        let mut parser = Parser::new(&mut sources, &provider);
        parser.parse_entry(Path::new("/p/.dx"));
        let [server] = &parser.config.servers[..] else { panic!("{:#?}", parser.errors) };
        assert!(matches!(&server.documents[..], [
            ServerDocument { path, source: DocumentSource::Text(text) },
            ServerDocument { path: computed, source: DocumentSource::Computed { function, expression } },
        ] if path == "tsconfig.json" && text == "{ \"a\": 1 }" && computed == "d.json" && expression == "\"[\" \"]\""
            && parser.config.functions.iter().any(|f| f.name.text == *function && f.params.is_empty())), "{:#?}", server.documents);
        assert_eq!(parser.config.commands[0].reads, ["Cargo.lock", "Cargo.toml"]);
        assert!(matches!(&server.document_sets[..], [(function, expression)] if expression == "[]"
            && parser.config.functions.iter().any(|f| f.name.text == *function)), "{:#?}", server.document_sets);
        for expected in ["cannot read", "no library file"] {
            assert!(parser.errors.iter().any(|e| e.message.contains(expected)), "{expected}: {:#?}", parser.errors);
        }
    }

    #[test]
    fn only_imports_with_commands_may_declare_programs() {
        struct Files(Vec<(PathBuf, String)>);
        impl SourceProvider for Files {
            fn read(&self, path: &Path) -> std::io::Result<String> {
                let path = normalize_path(path);
                self.0.iter().find(|(name, _)| *name == path).map(|(_, text)| text.clone())
                    .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no such file"))
            }
        }
        let programs = |name: &str| format!("command {name} \"x\"\nserver {name} {{\n  run \"x\"\n  files \"*\"\n}}\n");
        let provider = Files([
            (".dx", "import with commands granted\nimport plain\n".to_string()),
            ("granted.dx", format!("import with commands deeper\nimport refused\n{}", programs("granted"))),
            ("deeper.dx", programs("deeper")),
            ("refused.dx", programs("refused")),
            ("plain.dx", "import with commands sneaky\nimport with commands .ts\n".to_string()),
            ("sneaky.dx", programs("sneaky")),
        ].into_iter().map(|(name, text)| (normalize_path(&Path::new("/p").join(name)), text)).collect());
        let mut sources = SourceMap::default();
        let mut parser = Parser::new(&mut sources, &provider);
        parser.parse_entry(Path::new("/p/.dx"));
        let mut commands: Vec<_> = parser.config.commands.iter().map(|c| c.name.text.as_str()).collect();
        let mut servers: Vec<_> = parser.config.servers.iter().map(|s| s.name.text.as_str()).collect();
        commands.sort();
        servers.sort();
        assert_eq!((commands, servers), (vec!["deeper", "granted"], vec!["deeper", "granted"]), "{:#?}", parser.errors);
        let refusals = |what: &str| parser.errors.iter().filter(|e| e.message.ends_with(&format!("can declare {what}"))).count();
        // `refused` (a plain import); `sneaky` is not read: its grant came from a file without the right.
        assert_eq!((refusals("commands"), refusals("servers")), (1, 1), "{:#?}", parser.errors);
        assert!(parser.errors.iter().any(|e| e.message.contains("only a file that may declare commands")), "{:#?}", parser.errors);
        assert!(parser.errors.iter().any(|e| e.message.contains("built-in imports")), "{:#?}", parser.errors);
        let granted: Vec<_> = parser.config.command_imports.iter().map(|(_, path)| path.as_str()).collect();
        assert_eq!(granted, ["granted", "deeper"]);
    }

    #[test]
    fn library_imports_replay_what_parsing_them_in_place_gives() {
        let library = |src: &str| {
            let (config, errors, sources) = parse_str(src);
            assert!(errors.is_empty(), "{errors:#?}");
            let names: Vec<_> = sources.files().map(|(_, file)| file.name.clone()).collect();
            (format!("{:?}", (&config.matchers, &config.rules, &config.functions, &config.attrs, &config.names, &config.macros)), names)
        };
        LIBRARY_PARSES.with(|parses| parses.clear());
        // Parsed where it stands (an item before it), then parsed for the
        // cache, then replayed from it.
        let in_place = library("ignore \"x\"\nimport .core\n");
        let cached = library("import .core\nignore \"x\"\n");
        let replayed = library("import .core\nignore \"x\"\n");
        assert_eq!(cached, in_place);
        assert_eq!(replayed, in_place);
    }

    #[test]
    fn library_imports_right_after_the_prelude_replay() {
        LIBRARY_PARSES.with(|parses| parses.clear());
        let parse = || {
            let mut sources = SourceMap::default();
            let mut parser = Parser::new(&mut sources, &super::super::source::Disk);
            parser.parse_prelude();
            parser.parse_text("test.dx", "import .core\nignore \"x\"\n");
            assert!(parser.errors.is_empty(), "{:#?}", parser.errors);
        };
        let kept = || LIBRARY_PARSES.with(|parses| parses.len());
        parse();
        assert_eq!(kept(), 2, "the prelude's import and the config's first import are kept");
        parse();
        assert_eq!(kept(), 2, "a second config replays both");
    }

    fn parents(m: &MatcherDef) -> Vec<String> {
        m.parents
            .iter()
            .map(|p| match p {
                Parent::Lang(n) => format!(".{}", n.text),
                Parent::AnyLang(_) => ".*".into(),
                Parent::Matcher(n) => n.text.clone(),
            })
            .collect()
    }

    #[test]
    fn parses_the_design_sketch() {
        let c = ok(r#"
            lang rust "*.rs"
            match ws /\s+/
            in .rust match dstr /"/ until /"/
            in dstr, sstr match escape /\\(.)/
            in .rust match sstr /'/ until /'/
            match params /\(/ until /\)/
            in params match params
            in .rust match fn /fn/ ws name:/\w+/ ws? :params
            in .rust layer lines match line /^.*$/
            in .rust match either (/a/ or "b") until /c/
        "#);
        assert_eq!(c.langs.len(), 1);
        assert_eq!(c.matchers.len(), 9);
        let fun = c.matchers.iter().find(|m| m.name.text == "fn").unwrap();
        assert_eq!(fun.pattern.as_ref().unwrap().0.labels(), vec!["name", "params"]);
        assert_eq!(c.matchers.iter().find(|m| m.name.text == "line").unwrap().layer.as_ref().map(|l| l.text.as_str()), Some("lines"));
        assert!(c.matchers.iter().any(|m| m.name.text == "params" && m.pattern.is_none()));
        let either = &c.matchers.iter().find(|m| m.name.text == "either").unwrap().pattern.as_ref().unwrap().0;
        assert!(matches!(either, Pat::Seq(items) if matches!(items[0], Pat::Alt(_)) && matches!(items[1], Pat::Skip)), "{either:?}");
    }

    #[test]
    fn rules_in_one_line_or_with_a_body() {
        let c = ok(r#"
            in fn.name rule fn-snake warn "names are snake_case" fix as snake_case(text)
            in line rule line-length {
              option max int(1..) = 100 "max chars"
              error "lines under {max}"
              when len(text) > max
            }
            in todo, .md rule todo-note info "{text} left"
            in x rule quiet
            rule line-length { set max 120 }
            rule * warn
        "#);
        assert_eq!(c.rules.len(), 4);
        assert!(matches!(c.rules[0].targets[..], [Target::Field(..)]));
        assert!(c.rules[0].fix.is_some() && c.rules[0].message.is_some());
        assert_eq!(c.rules[1].options.len(), 1);
        assert_eq!(c.rules[1].severity, Some(Severity::Error));
        assert!(matches!(c.rules[2].targets[..], [Target::Matcher(_), Target::Lang(_)]));
        assert_eq!(c.rules[2].severity, Some(Severity::Info));
        assert!(c.rules[3].severity.is_none() && c.rules[3].message.is_none());
        assert_eq!(c.configs.len(), 2);
        assert_eq!(c.configs[0].options.len(), 1);
        assert_eq!(c.configs[1].patch.name.text, "*");
        assert_eq!(c.configs[1].patch.severity, Some(Severity::Warn));
    }

    #[test]
    fn context_blocks_apply_to_every_line() {
        let c = ok(r#"
            lang t "*.t" {
              match brace /\{/ until /\}/ {
                match inner /x/
                rule braces warn "brace" { when true }
              }
            }
            in .t, brace layer lines {
              match line /^.+/
            }
            in brace { in .t match back /y/ }
            in line rule depth {
              indent in brace
              indent brace.body by 2
              fix if false as ""
            }
        "#);
        let by_name = |n: &str| c.matchers.iter().find(|m| m.name.text == n).unwrap();
        assert_eq!(parents(by_name("brace")), vec![".t"]);
        assert_eq!(parents(by_name("inner")), vec!["brace"]);
        assert_eq!(parents(by_name("line")), vec![".t", "brace"]);
        assert!(by_name("line").layer.is_some() && by_name("inner").layer.is_none());
        // A nested `in` replaces the block's context.
        assert_eq!(parents(by_name("back")), vec![".t"]);
        assert!(matches!(&c.rules[0].targets[..], [Target::Matcher(n)] if n.text == "brace"));
        let depth = &c.rules[1];
        assert_eq!(depth.indents.len(), 2);
        assert!(depth.indents[0].inside && !depth.indents[1].inside && depth.indents[1].by.is_some());
        assert!(matches!(&depth.indents[1].targets[..], [(Parent::Matcher(_), Some(f))] if f.text == "body"));
        assert!(depth.fix.as_ref().is_some_and(|fix| fix.when.is_some() && fix.parts.len() == 1));
    }

    #[test]
    fn groups_add_on_every_line() {
        let c = ok("group code .t, paren\ngroup code brace\n");
        assert_eq!(c.groups.len(), 2);
        assert_eq!(c.groups[1].parents.len(), 1);
    }

    #[test]
    fn rules_without_a_context_configure_and_matchers_take_no_fields() {
        let (c, errors, _) = parse_str("set x off\nrule lonely warn \"x\"\nin a.b match c /x/\nin a indent extra\n");
        let all: Vec<&str> = errors.iter().map(|e| e.message.as_str()).collect();
        // `rule` without `in` configures an existing rule; `set` outside one
        // says how it is written.
        assert_eq!((c.rules.len(), c.configs.len()), (0, 1));
        assert_eq!(errors.len(), 3, "{all:#?}");
        assert!(all[0].contains("`set` only sets options") && all[1].contains("can use a field"), "{all:#?}");
        assert!(errors[0].notes.iter().any(|n| n.contains("rule x <severity>")), "{:#?}", errors[0]);
    }

    #[test]
    fn macros_generate_items() {
        let c = ok(r#"
            @macro forbid(name, pat, why) {
              in .rust match name pat {
                rule name error why
              }
            }
            @forbid(dbg, "dbg!" /\(/, "no dbg")
        "#);
        assert_eq!(c.matchers[0].name.text, "dbg");
        assert_eq!(c.rules[0].name.text, "dbg");
        assert_eq!(c.rules[0].severity, Some(Severity::Error));
        assert!(c.rules[0].message.is_some());
    }

    #[test]
    fn macros_expand_to_rule_clauses_and_messages() {
        let c = ok(r#"
            @macro nl (if true then "a" else "b")
            @macro strict {
              when true
              fix as @nl "!" @nl
            }
            in x rule f warn @nl {
              @strict
            }
        "#);
        assert_eq!(c.rules[0].when.len(), 1);
        assert!(matches!(c.rules[0].fix.as_ref().map(|f| &f.parts[0].text.kind), Some(ExprKind::Binary(BinOp::Join, ..))));
        assert!(c.rules[0].message.is_some());
    }

    #[test]
    fn values_side_by_side_join_until_a_keyword_or_the_line_ends() {
        let c = ok(r#"
            in x rule a warn "{text}" "!" fix as if c then text "=" else (text
              "-") {
              option max number = 100 "max chars"
              when len(text) + 1 "px" == "4px"
              files "src/**" "lib/**"
              ignore "a" "b"
            }
            lang l "*.l" "*.ll"
            ignore "x" "y"
        "#);
        let rule = &c.rules[0];
        let join = |e: &Expr| matches!(e.kind, ExprKind::Binary(BinOp::Join, ..));
        assert!(join(rule.message.as_ref().unwrap()));
        let Some(ExprKind::If(_, then, other)) = rule.fix.as_ref().map(|f| &f.parts[0].text.kind) else { panic!("{:?}", rule.fix) };
        assert!(join(then) && join(other));
        assert!(rule.options[0].default == dx_ir::value::Value::Num(100.0) && rule.options[0].description.is_some());
        // `len(text) + 1` is one side of the join; the join is one side of `==`.
        let ExprKind::Binary(BinOp::Eq, lhs, _) = &rule.when[0].kind else { panic!("{:?}", rule.when[0]) };
        assert!(matches!(&lhs.kind, ExprKind::Binary(BinOp::Join, sum, _) if matches!(sum.kind, ExprKind::Binary(BinOp::Add, ..))));
        assert_eq!((rule.files.len(), rule.ignore.len(), c.langs[0].globs.len(), c.ignores.len()), (2, 2, 2, 2));
    }

    /// A comma slot holds one value: a join there (a forgotten comma reads the
    /// same) is an error whose fix writes the parentheses.
    #[test]
    fn joins_in_comma_slots_need_parentheses() {
        let source = "in x rule a { when f(\"a\" b, c) && [\"x\" \"y\"] != [] }\n";
        let (_, errors, _) = parse_str(source);
        let mut fixed = source.to_string();
        let mut edits: Vec<_> = errors.iter().flat_map(|e| e.fix.iter()).collect();
        edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
        for (span, text) in edits {
            fixed.replace_range(span.start as usize..span.end as usize, text);
        }
        assert_eq!((errors.len(), fixed.as_str()), (2, "in x rule a { when f((\"a\" b), c) && [(\"x\" \"y\")] != [] }\n"));
        // Parentheses, lambda bodies, pipeline steps and a value's own top
        // level take joins.
        ok("in x rule a { when f((\"a\" b)) && map(xs, x => \"a\" x) != [] && { value xs; map (x) \"a\" x; first } == \"a\" }\n");
    }

    #[test]
    fn spreads_and_touching_brackets() {
        let c = ok("in x rule a { let l = [a, ...b, c]; let v = [...b]; let r = { ...q, k: 1 }; let i = xs[0]; let j = \"{xs [0]}\" }\n");
        let value = |name: &str| &c.rules[0].locals.iter().find(|(local, _)| local.text == name).expect("let").1.kind;
        let concat = |e: &ExprKind| matches!(e, ExprKind::Binary(BinOp::Concat, ..));
        let ExprKind::Binary(BinOp::Concat, front, tail) = value("l") else { panic!("{:?}", value("l")) };
        assert!(concat(&front.kind) && matches!(&tail.kind, ExprKind::List(items) if items.len() == 1));
        assert!(matches!(value("v"), ExprKind::Binary(BinOp::Concat, empty, _) if matches!(&empty.kind, ExprKind::List(items) if items.is_empty())));
        assert!(matches!(value("r"), ExprKind::Binary(BinOp::Merge, _, fields) if matches!(&fields.kind, ExprKind::Record(entries) if entries.len() == 1)));
        assert!(matches!(value("i"), ExprKind::Index(..)));
        let ExprKind::Template(parts) = value("j") else { panic!("{:?}", value("j")) };
        assert!(matches!(&parts[0], TemplatePart::Expr(e, _) if matches!(e.kind, ExprKind::Binary(BinOp::Join, ..))), "a spaced `[` is the next value");
        let (_, errors, _) = parse_str("in x rule a { when f(...xs) }\n");
        assert_eq!(errors.len(), 1, "a call takes no spread");
    }

    #[test]
    fn plus_adds_numbers_and_fix_needs_as() {
        let (_, errors, _) = parse_str("in x rule a fix as text + \"!\"\nin x rule b fix text\nin x rule c { fix as [a] + 1 }\n");
        let all: Vec<&str> = errors.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(all, vec!["`+` adds numbers", "expected `as`: `fix as <what the text should be>`", "`+` adds numbers"]);
    }

    #[test]
    fn dashed_names_work_anywhere_and_binary_operators_need_spaces() {
        let c = ok("@macro m(rule-id) {\n  in x rule rule-id warn \"a\" { when -1 < len(text) - 2 * 3 && !false }\n}\n@m(no-dbg)\n");
        assert_eq!(c.rules[0].name.text, "no-dbg");
        let (_, errors, _) = parse_str("in x rule a {\n  when 1+2 > 0\n  when 1 -2 == -1\n  when 1 <=2\n  when text~ /x/\n}\n");
        let all: Vec<&str> = errors.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(all, vec!["put spaces around `+`", "put spaces around `-`", "put spaces around `<=`", "put spaces around `~`"]);
    }

    /// Long arithmetic breaks at its operators: a trailing one, or a line
    /// starting with one; a long fix span leaves `as` for the next line.
    #[test]
    fn expressions_and_fix_spans_continue_across_lines() {
        let c = ok("fn f(a, b) = if a > 0 then a +\n  b else a\n  - b\n  * 2\nin x rule r {\n  fix at { start: offset, end: end_offset }\n    as \"x\"\n}\n");
        let sum = |e: &Expr| matches!(e.kind, ExprKind::Binary(BinOp::Add | BinOp::Sub, ..));
        let ExprKind::If(_, then, other) = &c.functions[0].body.kind else { panic!("{:?}", c.functions[0].body) };
        assert!(sum(then) && sum(other), "{then:?} {other:?}");
        let part = &c.rules[0].fix.as_ref().expect("fix").parts[0];
        assert!(part.at.is_some() && matches!(part.text.kind, ExprKind::Str(..) | ExprKind::Template(..)), "{part:?}");
    }

    #[test]
    fn several_layers_after_is_go_in_parentheses() {
        let (_, errors, _) = parse_str("in x rule a { when layer is [a, b] }\n");
        assert_eq!(errors.iter().map(|e| e.message.as_str()).collect::<Vec<_>>(), ["several layers go in parentheses: `is (a, b)`"]);
    }

    #[test]
    fn only_at_names_expand_so_macros_hide_nothing() {
        // `text` stays the fact; `@text` is the macro.
        let c = ok("@macro text \"x\"\nin x rule a warn @text { when text == \"y\" }\n");
        assert!(matches!(c.rules[0].message.as_ref().map(|e| &e.kind), Some(ExprKind::Str(_))), "{:?}", c.rules[0].message);
        assert!(matches!(&c.rules[0].when[0].kind, ExprKind::Binary(_, l, _) if matches!(l.kind, ExprKind::Var(_))), "{:?}", c.rules[0].when);
    }

    #[test]
    fn template_holes_take_trait_tests() {
        let (c, errors, _) = parse_str("in x rule a info \"{ node always marked }\"\nin x rule b info \"{ node could (marked, other) } and on\"\n");
        assert!(errors.is_empty(), "{errors:#?}");
        let messages: Vec<String> = c.rules.iter().map(|rule| format!("{:?}", rule.message)).collect();
        assert!(messages.len() == 2 && messages.iter().all(|m| m.contains("Trait(")), "{messages:#?}");
    }

    #[test]
    fn macro_expansions_act_as_groups() {
        let c = ok("@macro digits /\\d/+\nmatch x \"a\" @digits?\n");
        let Some((Pat::Seq(items), _)) = &c.matchers[0].pattern else { panic!("{:?}", c.matchers[0].pattern) };
        assert!(
            matches!(&items[1], Pat::Repeat { min: 0, max: Some(1), inner, .. } if matches!(**inner, Pat::Repeat { min: 1, .. })),
            "{items:?}"
        );
    }

    #[test]
    fn errors_point_at_the_problem_and_recover() {
        let (c, errors, _) = parse_str("match /x/\nmatch ok /y/\nmatch bad /(/\nin ok {\n  match bad2 /(/\n  match after /z/\n}\nmatch last /w/\n");
        assert_eq!(errors.len(), 3, "{errors:#?}");
        // `bad` stays declared (matching nothing) so its uses don't cascade,
        // and an error inside a block leaves the block's `}` alone.
        let names: Vec<&str> = c.matchers.iter().map(|m| m.name.text.as_str()).collect();
        assert_eq!(names, vec!["ok", "bad", "bad2", "after", "last"]);
        assert!(c.matchers[4].parents.is_empty());
    }
}
