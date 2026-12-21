//! Parsed (macro-expanded, import-flattened) configuration.

use super::schema::{Schema, SchemaDef};
use super::source::Span;
use dx_ir::value::Value;
use dx_pattern::Pat;

pub mod calls;
pub mod effects;
pub mod modules;
pub mod syntax;
pub mod values;
pub use syntax::ParserDecl;
pub use values::{Exclusive, Unwrap};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Name {
    pub text: String,
    pub span: Span,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct CommandDef {
    pub name: Name,
    /// The program and its arguments, split like a shell would (no
    /// expansion).
    pub argv: Vec<String>,
    /// `command name batch "..."`: one run, without arguments, prints a
    /// section per argument list.
    pub batch: bool,
    /// `reads "path"...`: a program that doesn't print `dxlint-input`
    /// lines; all its output is the payload, and these files (from the
    /// root) are its inputs.
    pub reads: Vec<String>,
    pub span: Span,
}

/// `search prefix "title" from a, b`: what a search starting `prefix:`
/// looks through, the entries `index` rules `a` and `b` file.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SearchDef {
    pub prefix: Name,
    pub title: String,
    pub indexes: Vec<Name>,
    /// `... default`: the search editors open on when nothing else is asked.
    pub default: bool,
    /// `... with <expr>`: the `fn` working out join records merged into the
    /// filings' labels, worked out outside lint (it may run commands).
    pub data: Option<String>,
}

impl SearchDef {
    pub fn data_function_name(prefix: &str) -> String {
        format!("search:{prefix}:data")
    }
}

/// `server name { ... }`: a language server editors run for the project.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ServerDef {
    pub name: Name,
    /// `run "program args"`, split like a command line.
    pub argv: Vec<String>,
    /// `run as <expr>`: the `fn` working out `{ program, args, env }` (for a
    /// helper the language server starts) and the expression's source.
    pub run_computed: Option<(String, String)>,
    /// `framing lines`: a helper speaking one JSON value per line (asked
    /// `{ "Method": params }`, answering a line) instead of JSON-RPC with
    /// LSP's framing.
    pub lines: bool,
    /// `files "glob"...`: the files the editor attaches to it.
    pub files: Vec<String>,
    /// `options "json"`: its initialization options (a JSON value).
    pub options: Option<String>,
    /// `settings "section"... [merged]`: editor settings it is sent;
    /// `merged`: all sections merged, sent under each section's name.
    pub settings: Vec<String>,
    pub merged_settings: bool,
    pub commands: Vec<ServerCommand>,
    /// `document "path" from "file"`: documents opened unsaved for it.
    pub documents: Vec<ServerDocument>,
    /// `documents as <expr>`: more of them, as many as the expression lists
    /// (`{ path, parts }`, a part being text or `{ file }`): the `fn`
    /// computing them and the expression's source.
    pub document_sets: Vec<(String, String)>,
    /// `protocol name`: the `protocol` whose methods answer the editor's
    /// requests (`forward` asks the server); the rest pass to the server.
    pub protocol: Option<Name>,
    /// That protocol's methods (request method, the `fn` answering it),
    /// filled in when the config builds.
    pub methods: Vec<(String, String)>,
    pub span: Span,
}

/// `document "path" from "file"` or `document "path" as <expr>` in a
/// `server` block: opened unsaved for the server at `path` under the root
/// config's folder unless a real file is there (a project config it finds by
/// walking up).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ServerDocument {
    pub path: String,
    pub source: DocumentSource,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum DocumentSource {
    /// `from "file"`: that file's text, read with the config.
    Text(String),
    /// `as <expr>`: what the `fn` named `function` (no parameters) gives,
    /// computed by the language server; `expression` is its source, so an edit to
    /// it changes the server.
    Computed { function: String, expression: String },
}

impl ServerDocument {
    /// The name of the `fn` computing `server`'s document at `path`: no `fn`
    /// a config writes can have it.
    pub fn function_name(server: &str, path: &str) -> String {
        format!("server:{server}:document:{path}")
    }
}

/// `command "Title" ...` in a `server` block: an editor command.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ServerCommand {
    pub title: String,
    pub action: ServerAction,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum ServerAction {
    /// `source_action "kind"`: applies the server's first code action of
    /// that kind.
    SourceAction(String),
    /// `locations "method"`: asks the request at the cursor and shows the
    /// locations it answers.
    Locations(String),
}

#[derive(Clone, Default, Debug, serde::Serialize, serde::Deserialize)]
pub struct Config {
    /// Joins read from a macro's expansion: their spans point into its
    /// definition, so no edit (`ConfigError::fix`) may rewrite them there.
    pub macro_joins: Vec<crate::source::Span>,
    pub langs: Vec<LangDef>,
    pub language_options: Vec<LanguageOptions>,
    pub matchers: Vec<MatcherDef>,
    /// Shared: every configuration replaying a library import copies the
    /// list, and only rules its own lines touch get their own copy.
    pub rules: Vec<std::sync::Arc<RuleDef>>,
    /// `rule name ...` without a context, in source order.
    pub configs: Vec<RuleConfig>,
    /// `rule name extends base`: `name` starts as a copy of `base`'s
    /// definition (its variants too), in order.
    pub extensions: Vec<(Name, Name)>,
    /// Items that only define or configure rules, in order, which the
    /// config's fingerprint leaves out: editing one affects those rules alone.
    pub rule_items: Vec<RuleItem>,
    /// Top-level `fn`s and direct `in x let`s no other item needs: editing
    /// one affects only the rules reaching it.
    pub helpers: Vec<RuleHelper>,
    /// Every other item, each with its share of the fingerprint, so a cache
    /// made for another fingerprint can tell which items changed.
    pub shared_items: Vec<SharedItem>,
    /// Items that touch only the files their globs match, which the
    /// fingerprint leaves out ([`ScopedItem`]).
    pub scoped_items: Vec<ScopedItem>,
    /// One-line `match` items, which the fingerprint leaves out: the build
    /// scopes each to the languages its matcher can reach.
    pub layer_items: Vec<LayerItem>,
    /// Global `ignore "glob"` items: files never linted.
    pub ignores: Vec<(String, Span)>,
    /// `command name "program args"`: programs rules may run
    /// (`command_output`), declared only in the root config or a file it
    /// imports `with commands`.
    pub commands: Vec<CommandDef>,
    /// `server name { ... }`: language servers editors run, declared where
    /// `command`s may be.
    pub servers: Vec<ServerDef>,
    /// `search prefix "title" from ...`: searches editors and `dxlint search`
    /// offer; no lint reads them.
    pub searches: Vec<SearchDef>,
    /// `import with commands path`: each such line, letting its file declare
    /// commands and servers, with the path as written.
    pub command_imports: Vec<(Span, String)>,
    /// `files "glob" { ... }` blocks (and nested configs folded into this
    /// one): the files their `RuleConfig`s apply to.
    pub scopes: Vec<FilesScope>,
    pub groups: Vec<GroupDef>,
    /// `native ts`: native front ends whose node kinds become layers.
    pub natives: Vec<Name>,
    /// Shared like `rules`.
    pub attrs: Vec<std::sync::Arc<AttrDef>>,
    pub forwards: Vec<ForwardDef>,
    /// Name and type-layer items (`scope`, `declares`, `unwraps`, ...);
    /// shared like `rules`.
    pub names: Vec<std::sync::Arc<NameDef>>,
    /// `parser name in lang { ... }`: structured grammars; shared like `rules`.
    pub parsers: Vec<std::sync::Arc<ParserDecl>>,
    /// `protocol name { method m (params) = expr }`: protocols `dxlint map`
    /// serves; each method is a `fn` of `params`.
    pub protocols: Vec<Protocol>,
    /// `exclusive a, b, ...`: traits no possible value has together.
    pub exclusive: Vec<Exclusive>,
    /// `trait a implies b, c`: every value fitting `a` fits `b` and `c` too.
    pub implications: Vec<(Name, Vec<Name>)>,
    pub top: Vec<Name>,
    pub dynamic: Vec<Name>,
    /// `skip narrowing, selection`: semantic work a config turns off (reads
    /// keep their declared value; conditional selections are unknown).
    pub skips: Vec<Name>,
    pub key_domains: Vec<(values::KeyDomain, Vec<Name>)>,
    /// `keys truthiness <truthy> <falsy>`: the traits a key literal fits by
    /// its identity's truthiness.
    pub key_truthiness: Option<(Name, Name)>,
    pub products: Vec<values::ProductShape>,
    pub apparent: Vec<values::Apparent>,
    pub spells: Vec<values::Spells>,
    /// `module_resolution name { ... }`: how module specifiers find files.
    pub module_resolutions: Vec<modules::Definition>,
    /// `schema name T`: option schemas rules share.
    pub schemas: Vec<SchemaDef>,
    /// Names removed by `drop`: anything still using one is an error at
    /// the `drop`.
    pub dropped: Vec<Dropped>,
    /// Every macro definition, overridden ones included (for tooling).
    pub macros: Vec<MacroInfo>,
    /// `fn name(params) = body`: pure functions rules call; shared like `rules`.
    pub functions: Vec<std::sync::Arc<FnDef>>,
    /// Uses only the parser sees (for tooling).
    pub uses: Vec<Use>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OperandOf {
    Item(usize),
    Mode { definition: usize, mode: usize },
}

impl Config {
    pub fn operand(&self, of: OperandOf, part: u8) -> Option<&Expr> {
        match of {
            OperandOf::Item(item) => self.names.get(item)?.item.operand(part),
            OperandOf::Mode { definition, mode } => Some(&self.module_resolutions.get(definition)?.modes.get(mode)?.when),
        }
    }

    pub fn operand_parameter(&self, of: OperandOf) -> Option<&'static str> {
        match of {
            OperandOf::Mode { .. } => Some("resolution"),
            OperandOf::Item(item) => match &self.names.get(item)?.item {
                NameItem::Declares { keyed, filter, .. } if keyed.is_some() || filter.is_some() => Some("it"),
                NameItem::Resolves { keyed, outside, .. } if keyed.is_some() || outside.is_some() => Some("it"),
                _ => None,
            },
        }
    }
}

/// `fn name(a, b) = body`: computes a value from its arguments alone.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct FnDef {
    pub name: Name,
    pub params: Vec<Name>,
    /// Shared: every configuration replaying a library import copies it.
    pub body: std::sync::Arc<Expr>,
    pub mentions: Mentions,
}

/// The names an item's fixed parts mention, as the engine's pruning reads
/// them: found once and shared by every copy (configurations replaying a
/// library import).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Mentions(#[serde(with = "shared_once")] std::sync::Arc<std::sync::OnceLock<Box<[Box<str>]>>>);

/// [`Mentions`]' shared cell as what it found, if anything.
mod shared_once {
    use std::sync::{Arc, OnceLock};

    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer, T: serde::Serialize>(cell: &Arc<OnceLock<T>>, s: S) -> Result<S::Ok, S::Error> {
        dx_core::serial::once_lock::serialize(cell, s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: serde::Deserialize<'de>>(d: D) -> Result<Arc<OnceLock<T>>, D::Error> {
        dx_core::serial::once_lock::deserialize(d).map(Arc::new)
    }
}

impl Mentions {
    pub fn get_or_init(&self, find: impl FnOnce() -> Vec<Box<str>>) -> &[Box<str>] {
        self.0.get_or_init(|| find().into_boxed_slice())
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Protocol {
    pub name: Name,
    /// Each request method and the `fn` answering it.
    pub methods: Vec<(Name, String)>,
}

impl Protocol {
    /// The name of the `fn` answering `method` of protocol `protocol`: no
    /// `fn` a config writes can have it.
    pub fn function_name(protocol: &str, method: &str) -> String {
        format!("protocol:{protocol}:{method}")
    }
}

/// `macro name(params) body`, as written.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MacroInfo {
    pub name: Name,
    pub params: Vec<String>,
    /// From `macro` to the end of the body.
    pub span: Span,
}

/// A name the parser resolved itself.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum Use {
    /// A macro call.
    Macro(Name),
    /// A layer named inside a pattern (`name:ident`, `:params`, `paren`).
    Layer(Name),
    /// An import's path string and the file it loaded.
    Import(Span, super::source::FileId),
    /// A named schema in an option's schema.
    Schema(Name),
}

/// What `drop` removed.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Dropped {
    pub name: String,
    /// The `drop` item.
    pub span: Span,
}

impl Dropped {
    /// The tombstone for `name`, if it was dropped.
    pub fn find<'a>(dropped: &'a [Dropped], name: &str) -> Option<&'a Dropped> {
        dropped.iter().rev().find(|d| d.name == name)
    }

    /// "`name` was dropped, but this still uses it": reported at the `drop`,
    /// pointing at the use.
    pub fn still_used(&self, use_span: impl Into<Option<Span>>) -> crate::error::ConfigError {
        crate::error::ConfigError::new(self.span, format!("`{}` is dropped here, but it is still used", self.name))
            .related(use_span, "still used here")
            .note("drop or override what uses it too")
    }
}

/// `in a or b let name expr`: a value computed for every node of these
/// layers, readable as `name` on the node and `field.name` from its parent.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct AttrDef {
    pub name: Name,
    pub targets: Vec<Name>,
    /// Shared: every configuration replaying a library import copies it.
    pub expr: std::sync::Arc<Expr>,
    /// Written inside `define { ... }`: kept only while something needs it.
    pub library: bool,
    /// Of `expr`.
    pub mentions: Mentions,
}

/// A name item on the nodes of `targets`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct NameDef {
    pub targets: Vec<Name>,
    pub item: NameItem,
    /// `when cond { ... }` around the item: it applies to nodes where the
    /// condition holds.
    pub when: Option<Expr>,
    pub mentions: Mentions,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum NameItem {
    /// `scope block, function [within field, ...]`: the node opens a scope
    /// of these classes, covering only those fields when given (a
    /// conditional type's `infer` names reach its true branch, not `else`).
    Scope { classes: Vec<Name>, within: Vec<Name> },
    /// `declares value, type name in nearest block [hoisted]`; `in enclosing
    /// block` skips the scopes the node opens itself. A text instead of a
    /// field (`declares value "arguments" ...`) declares that name
    /// implicitly, with the node itself as its declaration.
    Declares { classes: Vec<Name>, path: Vec<Name>, implicit: Option<String>, nearest: Vec<Name>, enclosing: bool, hoisted: bool, keyed: Option<Expr>, filter: Option<Expr> },
    /// `resolves value [path]`: the node (or what `path` leads to) uses a
    /// name.
    Resolves { classes: Vec<Name>, path: Vec<Name>, keyed: Option<Expr>, outside: Option<Expr> },
    /// `exports`, `globals`, `uses module_resolution`, `scope .. named`,
    /// `resolves .. in module`: module publications ([`modules`]).
    Module(modules::Item),
    /// `signature`, `calls`, `constructs`, `in <field> expects`, `discards
    /// result`, `identity`, `optional`, `variance`: calls and structural
    /// comparison ([`calls`]).
    Calls(calls::Item),
    /// `generics <path>`: the declaration's ordered formal type parameters
    /// (what inferred and explicit instantiations bind by position).
    Generics(Vec<Name>),
    Arguments(Vec<Name>),
    /// `opaque <field> [when <syntax condition>]`: other files never read
    /// inside what the field leads to (a body under a declared return type):
    /// edits there concern nobody else, and their trees leave it empty.
    Opaque(Vec<Name>),
    /// `runtime`: a member read at runtime that is no key of the type
    /// (`keys of` skips it): a numeric enum's reverse map.
    Indexed { path: Vec<Name>, mode: values::IndexedMode, value: Option<Unwrap>, views: Vec<Name>, runtime: bool },
    /// `unwraps <value>` or `unwraps [maybe] <effect> [<value>] [nearest
    /// <scope>]`: what the node stands for, or what evaluating it does
    /// (`maybe`: possibly, beside completing normally).
    Unwraps { effect: Option<Name>, possible: bool, value: Option<Unwrap>, nearest: Vec<Name>, classes: Vec<Name> },
    Widens { value: Unwrap },
    Defines { value: Unwrap },
    /// `refers <path>` or `refers <path>.[<key>]`: the place a reference
    /// names (narrowing, writes), read from syntax alone.
    Refers { value: Unwrap },
    Constrains { value: Unwrap },
    /// `defaults <value>` (on a generic formal): what a call binds it to
    /// when inference leaves it unbound.
    Defaults { value: Unwrap },
    /// `enumerates <value> [in <scope classes>]`: the finite alternatives a
    /// value stands for where something enumerates them (mapped keys, case
    /// arms); elsewhere it stays one value.
    Enumerates { value: Unwrap, views: Vec<Name> },
    Pack(Name),
    /// `runs`, `labels`, `in <field> catches|runs after ...`: execution
    /// shapes ([`effects`]).
    Execution(effects::Item),
    /// `fits trait, ...`: the node directly has these traits.
    Fits { traits: Vec<Name>, views: Vec<Name>, open: bool },
    /// `carries [<arguments> [using <value>] [spelled <texts>] [family <value>]] as <description>`:
    /// `spelled` gives the fixed texts around the arguments, one more than
    /// there are arguments (a template literal type). Carriers of one
    /// `family` infer their arguments from each other whatever declares them
    /// (type predicates guarding the same parameter).
    Carries { description: Expr, arguments: Option<Vec<Name>>, value: Option<Unwrap>, spelled: Option<Expr>, family: Option<Expr> },
    /// `members <scope class>, ... [inherits <value>]`: where `from x at key`
    /// looks on this kind's nodes by default, then in the members of what
    /// `inherits` unwraps to.
    Members { classes: Vec<Name>, closed: bool, inherits: Option<Unwrap> },
    /// `member <scope class> <key> unwraps <value>`: a member the kind's
    /// scope of that class has without declaring it (`prototype`).
    Member { classes: Vec<Name>, key: Unwrap, value: Unwrap },
    /// `in <field> propagates <value>`: the value's `truthy` effects (or the
    /// value itself) hold throughout that field's subtree.
    Propagates { field: Vec<Name>, value: Unwrap },
    /// `targets a ?? b, c`: a node a `declares` or effect targets (a
    /// pattern, a destructuring literal) passes it on to these fields; per
    /// comma-separated group, the first path that leads anywhere.
    Targets(Vec<Vec<Vec<Name>>>),
}

impl NameItem {
    pub const KEY_OPERAND: u8 = 0;
    pub const FILTER_OPERAND: u8 = 1;
    pub const OUTSIDE_OPERAND: u8 = 2;
    pub const CARRIER_DESCRIPTION: u8 = 0;
    pub const CARRIER_SPELLING: u8 = 1;
    pub const CARRIER_FAMILY: u8 = 2;

    /// Expression `part` the item evaluates on its nodes
    /// (`names::Operand`).
    pub fn operand(&self, part: u8) -> Option<&Expr> {
        match self {
            NameItem::Declares { keyed, .. } | NameItem::Resolves { keyed, .. } if part == Self::KEY_OPERAND => keyed.as_ref(),
            NameItem::Declares { filter, .. } if part == Self::FILTER_OPERAND => filter.as_ref(),
            NameItem::Resolves { outside, .. } if part == Self::OUTSIDE_OPERAND => outside.as_ref(),
            NameItem::Calls(item) => item.operand(part),
            NameItem::Carries { description, .. } if part == Self::CARRIER_DESCRIPTION => Some(description),
            NameItem::Carries { spelled, .. } if part == Self::CARRIER_SPELLING => spelled.as_ref(),
            NameItem::Carries { family, .. } if part == Self::CARRIER_FAMILY => family.as_ref(),
            NameItem::Module(item) => item.operand(part),
            _ => None,
        }
    }
}

/// A rule's `indent X by n` / `indent in X by n`: the indentation structure
/// its `indented`, `indent_level` and `indent_anchor` read.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct IndentDecl {
    /// `in`: X's inside (its `until`, or its text after its first line),
    /// anchored at X's line; else X itself when it starts its own line,
    /// anchored at its owner's line.
    pub inside: bool,
    /// `dedent`: the levels count back from the anchor.
    pub dedent: bool,
    /// Layers or groups, each maybe narrowed to a field.
    pub targets: Vec<(Parent, Option<Name>)>,
    /// `by n`: levels (default 1), read on X; may use the rule's options.
    pub by: Option<Expr>,
    /// `from offset`: the anchor line is the line of this offset (or
    /// node), read on X, instead of X's (or its owner's) first line.
    pub from: Option<Expr>,
    /// `class name`: levels opened on one line collapse to one within a
    /// class (the unnamed one by default); different classes add up.
    pub class: Option<String>,
}

/// `group name a or b`: adds members to a named, open list of layers. Every
/// `group name ...` line adds; `in name match x` reaches all of them.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct GroupDef {
    pub name: Name,
    pub parents: Vec<Parent>,
    pub library: bool,
}

/// `lang rust "*.rs" "*.rs.in"`
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct LangDef {
    pub name: Name,
    pub globs: Vec<(String, Span)>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct LanguageOptions {
    pub language: Name,
    pub options: Vec<OptionDef>,
    pub settings: Vec<(Name, Expr)>,
    pub files: Vec<(String, Span)>,
    pub ignore: Vec<(String, Span)>,
    pub span: Span,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum Parent {
    /// `.rust`: the root layer of a language.
    Lang(Name),
    /// `.*`: the root layer of every language.
    AnyLang(Span),
    Matcher(Name),
}

impl Parent {
    /// As written: `name`, `.lang` or `.*`.
    pub fn text(&self) -> String {
        match self {
            Parent::Lang(n) => format!(".{}", n.text),
            Parent::AnyLang(_) => ".*".into(),
            Parent::Matcher(n) => n.text.clone(),
        }
    }

    pub fn span(&self) -> Span {
        match self {
            Parent::Lang(n) | Parent::Matcher(n) => n.span,
            Parent::AnyLang(s) => *s,
        }
    }
}

/// `[in A or B [layer L]] match name [pattern]`. Without a pattern it
/// attaches an existing matcher to more parents.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MatcherDef {
    pub name: Name,
    pub parents: Vec<Parent>,
    /// `layer L`: its nodes form (part of) the named layer `L`, a tree of
    /// its own over the same text, found anywhere in the parents' text.
    pub layer: Option<Name>,
    pub pattern: Option<(Pat, Span)>,
    /// `match name like base ...`: a specialisation of `base`. It gets all
    /// of `base`'s children and overlays, wins ties against it, and counts as
    /// a `base` for rules and ancestor lookups.
    pub like: Option<Name>,
    /// Written inside `define { ... }`: a library layer, which only takes
    /// part in parsing while something needs it (see `engine::prune`).
    pub library: bool,
    /// Of `pattern`.
    pub mentions: Mentions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Off,
    Hint,
    Info,
    Warn,
    Error,
}

impl Severity {
    pub fn parse(s: &str) -> Option<Severity> {
        Some(match s {
            "off" => Severity::Off,
            "hint" => Severity::Hint,
            "info" => Severity::Info,
            "warn" | "warning" => Severity::Warn,
            "error" => Severity::Error,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Off => "off",
            Severity::Hint => "hint",
            Severity::Info => "info",
            Severity::Warn => "warn",
            Severity::Error => "error",
        }
    }

    pub const NAMES: &'static [&'static str] = &["off", "hint", "info", "warn", "error"];
}

/// What a rule applies to (the context it is declared in).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum Target {
    /// Every node of a matcher, or of each member of a group: `in fn rule`.
    Matcher(Name),
    /// A labelled field of a matcher: `in fn.name rule`.
    Field(Name, Name),
    /// The whole file of a language: `in .rust rule`; `.*` for every language.
    Lang(Name),
}

/// `option name schema = default "description"`
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct OptionDef {
    pub name: Name,
    pub schema: Schema,
    pub default: Value<'static>,
    pub default_span: Span,
    pub description: Option<String>,
    /// `default option ...`: the one a `rule name set <value>` line sets.
    pub primary: bool,
}

/// What a definition written like a rule does.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum RuleKind {
    /// `in <layer> rule name`: reports problems.
    Check,
    /// `in <layer> transform name`: its edits are what a file maps to.
    Transform,
    /// `in <layer> highlight name <token type>`: how editors colour its nodes.
    Highlight(Name),
    /// `in <layer> hover name as <markdown>`: what editors show for its nodes
    /// (its message), hovering them or a use of them.
    Hover,
    /// `in <layer> lens name before|after as <parts>`: a line of clickable
    /// parts editors show beside its nodes' line.
    Lens(Name),
    /// `in <layer> inlay name start|end as <parts>`: parts editors show at
    /// that end of its nodes, inside the line.
    Inlay(Name),
    /// `in <layer> index name by <keys> [as <label>]`: its nodes, filed under
    /// each key, for `indexed(name, key)` to find in any project file.
    Index,
    /// `in <layer> definition name as <places>`: where editors jump when going
    /// to the definition of its nodes.
    Definition,
    /// `in <layer> references name as <places>`: references (or cross-file
    /// reference search descriptor) for its nodes.
    References,
}

impl RuleKind {
    /// The word that defines it.
    pub fn keyword(&self) -> &'static str {
        match self {
            RuleKind::Check => "rule",
            RuleKind::Transform => "transform",
            RuleKind::Highlight(_) => "highlight",
            RuleKind::Hover => "hover",
            RuleKind::Lens(_) => "lens",
            RuleKind::Inlay(_) => "inlay",
            RuleKind::Index => "index",
            RuleKind::Definition => "definition",
            RuleKind::References => "references",
        }
    }
}

/// `in target rule name [severity [message]] [fix as expr] [{ clauses }]`
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RuleDef {
    pub kind: RuleKind,
    pub name: Name,
    /// `in a or b`: every layer (or field, language, group) it applies to.
    pub targets: Vec<Target>,
    /// The severity keyword (`warn`, ...); the message follows it.
    pub severity: Option<Severity>,
    pub message: Option<Expr>,
    pub options: Vec<OptionDef>,
    pub files: Vec<(String, Span)>,
    pub ignore: Vec<(String, Span)>,
    /// `requires /re/`: regexes the file's text must all match for the rule
    /// to run there (a file no transform passes is mapped without parsing).
    pub requires: Vec<(String, Span)>,
    /// `defer to a, b-*`: rule names or globs. Its problems are dropped where
    /// they overlap a problem those rules report.
    pub defers: Vec<Name>,
    pub when: Vec<Expr>,
    /// `fix ... as expr`: what the selected regions should look like.
    /// Different text => diagnostic + fix.
    pub fix: Option<FixDef>,
    /// `suggest "title" ... as expr`: fixes applied only on request.
    pub suggestions: Vec<SuggestDef>,
    /// `let name expr` clauses: values computed once per node, usable in
    /// the rule's other clauses (and later `let`s).
    pub locals: Vec<(Name, Expr)>,
    /// `indent [in] X by n` lines.
    pub indents: Vec<IndentDecl>,
    /// `indent reset expr`: preserve a winning candidate's physical indent.
    pub indent_reset: Option<Expr>,
    /// Where diagnostics point (`report node | change | end`); the whole
    /// node when not given.
    pub report: Option<Report>,
    /// `report at <offset>`: where the diagnostic starts instead (a byte
    /// offset, such as an ancestor's `offset`).
    pub report_at: Option<Expr>,
    /// `each name in list`: the rule runs once per item, with `name` bound
    /// to it in `when`, the message, `fix` and `report at`.
    pub each: Option<(Name, Expr)>,
    /// `@each`: the list reads only the rule's options.
    pub each_options: bool,
    /// `each name in list { ... }`: the lines inside run per item; the
    /// rule's other `let`s and `when`s run per node and cannot read it.
    pub each_block: bool,
    /// `let`s inside the `each` block: per item, reading it.
    pub item_locals: Vec<(Name, Expr)>,
    /// `when`s inside the `each` block.
    pub item_when: Vec<Expr>,
    /// Part of the rule failed to parse: running the rest would check
    /// something else than what was written.
    pub broken: bool,
    /// Defined inside `define { ... }`: off until a `rule name` line turns
    /// it on.
    pub defined_only: bool,
    /// The severity a `rule name severity` line gave it (its definition's
    /// severity stays the default).
    pub configured: Option<Severity>,
    /// Off, and reads library layers nothing else needs: not compiled (see
    /// `engine::prune`), only listed.
    pub inert: bool,
    /// A `files` block turns it on for some files.
    pub scoped_on: bool,
}

impl RuleDef {
    /// On after its configuration, outside every `files` block.
    pub fn enabled(&self) -> bool {
        match self.configured {
            Some(s) => s != Severity::Off,
            None => !self.defined_only && self.severity.unwrap_or(Severity::Warn) != Severity::Off,
        }
    }

    /// On for some file: compiled and its layers kept.
    pub fn live(&self) -> bool {
        self.enabled() || self.scoped_on
    }
}

impl RuleDef {
    /// A configuring line that changes only severity (and, beside it,
    /// options): what a `files` block may hold.
    pub fn settings_only(&self) -> bool {
        self.message.is_none() && self.fix.is_none() && self.suggestions.is_empty()
            && self.locals.is_empty() && self.when.is_empty() && self.item_locals.is_empty() && self.item_when.is_empty()
            && self.indents.is_empty() && self.indent_reset.is_none() && self.report.is_none() && self.report_at.is_none()
            && self.each.is_none() && self.files.is_empty() && self.ignore.is_empty() && self.requires.is_empty() && self.defers.is_empty()
    }

    /// A rule with nothing but its name and targets.
    pub fn new(name: Name, targets: Vec<Target>) -> Self {
        RuleDef {
            kind: RuleKind::Check,
            defined_only: false,
            configured: None,
            inert: false,
            scoped_on: false,
            name,
            targets,
            severity: None,
            message: None,
            options: Vec::new(),
            files: Vec::new(),
            ignore: Vec::new(),
            requires: Vec::new(),
            defers: Vec::new(),
            when: Vec::new(),
            fix: None,
            suggestions: Vec::new(),
            locals: Vec::new(),
            indents: Vec::new(),
            indent_reset: None,
            report: None,
            report_at: None,
            each: None,
            each_options: false,
            each_block: false,
            item_locals: Vec::new(),
            item_when: Vec::new(),
            broken: false,
        }
    }
}

/// `in a, b forward x, y from field`: these attributes, where the layers do
/// not define them, are read from that field's node (transparent wrappers).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ForwardDef {
    pub targets: Vec<Name>,
    pub attrs: Vec<Name>,
    pub field: Name,
    pub library: bool,
}

/// `fix [if cond] [target] as expr`, or `fix [if cond] { [target] as expr ... }`:
/// regions rewritten together.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct FixDef {
    /// Only then is the fix attached; otherwise the diagnostic is reported
    /// without it (a suggestion is left out).
    pub when: Option<Expr>,
    pub parts: Vec<FixPart>,
}

/// One region of a fix and what it should look like.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct FixPart {
    pub target: FixTarget,
    /// `at expr`: an explicit UTF-8 byte span instead of the target.
    pub at: Option<Expr>,
    pub text: Expr,
}

impl FixDef {
    pub fn exprs(&self) -> impl Iterator<Item = &Expr> {
        self.when.iter().chain(self.parts.iter().flat_map(|part| part.at.iter().chain([&part.text])))
    }
}

/// `suggest "title" ...`: a fix offered as a choice, never applied by `--fix`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SuggestDef {
    pub title: Expr,
    pub fix: FixDef,
}

impl SuggestDef {
    pub fn exprs(&self) -> impl Iterator<Item = &Expr> {
        [&self.title].into_iter().chain(self.fix.exprs())
    }
}

/// `fix as`, `fix space_before as`, `fix space_after as`, `fix file as`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FixTarget {
    #[default]
    Node,
    /// The whitespace right before the node (up to a comment or token).
    SpaceBefore,
    /// The whitespace right after the node.
    SpaceAfter,
    /// The file's path: its text is where the file should be, relative to
    /// the config.
    File,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Report {
    /// The whole node.
    #[default]
    Node,
    /// The part of the node the fix changes.
    Change,
    /// The (empty) end of the node: "missing X after", "too much before X".
    End,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RuleItem {
    /// The rule names or globs it touches.
    pub names: Vec<String>,
    /// Its tokens' hash and words ([`crate::stream::word_hash`]).
    pub hash: u64,
    /// Shared: every configuration replaying a library import copies it.
    pub words: std::sync::Arc<dx_core::fx_hash::FxHashSet<u64>>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RuleHelper {
    /// [`crate::stream::word_hash`] of each name it defines: reaching any one
    /// reaches it.
    pub names: Box<[u64]>,
    pub hash: u64,
    /// Shared: every configuration replaying a library import copies it.
    pub words: std::sync::Arc<dx_core::fx_hash::FxHashSet<u64>>,
    /// Its first token, should something outside rules reach it.
    pub at: Span,
}

/// A top-level item the config's fingerprint counts, with its share of it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SharedItem {
    /// Its first token.
    pub at: Span,
    pub hash: u64,
    pub kind: SharedKind,
    /// [`crate::stream::word_hash`] of each word in it: the helpers it may reach.
    pub words: std::sync::Arc<dx_core::fx_hash::FxHashSet<u64>>,
}

impl SharedItem {
    pub fn plain(at: Span, hash: u64, words: dx_core::fx_hash::FxHashSet<u64>) -> SharedItem {
        SharedItem { at, hash, kind: SharedKind::Plain, words: words.into() }
    }
}

/// What a shared item can shape: a kept mapping depends on every item that
/// can shape its file's parse or its transforms' run, and on no other.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SharedKind {
    /// Anything lint or mapping may read.
    Plain,
    /// `protocol`, `server` and `command` items: what editors and command
    /// runs read, never a file's lint or mapping.
    Host,
    /// `parser name in lang`: only that language's files parse with it.
    Parser { lang: String },
    /// `extend parser name` (ungated): only the files of `name`'s language.
    Extends { parser: String },
    /// A helper something outside rules reaches ([`RuleHelper`]): it counts
    /// where an item reaching one of its names does.
    Helper { names: Box<[u64]> },
}

/// An item that touches only the files its globs (config-relative) match.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScopedItem {
    pub kind: ScopedKind,
    pub globs: Vec<String>,
    pub hash: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ScopedKind {
    /// An `extend parser` block whose every edit holds only in the files its
    /// `files` match: elsewhere files parse as without it.
    Parse,
    /// An `ignore` line: the files it matches are not linted.
    Ignore,
    /// A `lang` line or a layer: the files it matches are read anew, and so
    /// are what other files read of them.
    Layer,
}

/// A one-line `match` item: the matcher it defines or attaches, and its
/// share of what the config parsed.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct LayerItem {
    pub matcher: String,
    pub hash: u64,
    /// Its first token.
    pub at: Span,
}

/// `rule name [severity [message]] [{ set option value; clauses }]`
/// without a context: turns existing rules on (at their default severity
/// unless one is given), sets options and adds clauses. `name` may glob.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RuleConfig {
    /// The name or glob in `patch.name`; the severity, message, `fix` and
    /// `report` replace the rule's own, `when`/`let`/`files`/`ignore` add.
    pub patch: RuleDef,
    /// `set name value` lines, in order.
    pub options: Vec<(Name, Expr)>,
    /// `rule name set <value>`: a value for each matching rule's default
    /// option.
    pub value: Option<Expr>,
    /// Matching nothing is not a mistake: built-in rulesets name rules of
    /// languages that may not be imported, and a glob may have lost its
    /// rules to a later `drop`.
    pub soft: bool,
    /// `severity <level>`: only rules already on at this point; turns none on.
    pub on_only: bool,
    /// Inside `files "glob" { ... }`: an index into `Config::scopes`; the
    /// line sets severity and options for those files only.
    pub scope: Option<usize>,
}

/// `files "glob" "!glob" { ... }`, or a nested config folded into this one.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct FilesScope {
    pub globs: Vec<(String, Span)>,
    pub span: Span,
}

pub use dx_ir::ops::{BinOp, Quantifier, UnOp};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum TemplatePart {
    Lit(String),
    /// A `{...}` hole and its source text.
    Expr(Expr, String),
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum ExprKind {
    Str(String),
    Template(Vec<TemplatePart>),
    Num(f64),
    Bool(bool),
    Null,
    List(Vec<Expr>),
    /// `{ key: value, ... }`
    Record(Vec<(Name, Expr)>),
    /// `x => body` or `(a, b) => body`, as a function argument.
    Lambda(Vec<Name>, Box<Expr>),
    /// `value.key` after a call or parentheses: a record's value.
    Key(Box<Expr>, Name),
    /// `xs[i]`, `r["key"]`: a list's item or a record's value (null when
    /// missing); `[` touches what it indexes.
    Index(Box<Expr>, Box<Expr>),
    /// `name` or `layer.field`.
    Var(Vec<Name>),
    Call(Name, Vec<Expr>),
    /// `a.b.fact(args)`: a native fact asked about the node `a.b` leads to;
    /// the arguments are evaluated where the call is written.
    NodeCall(Box<Expr>, Name, Vec<Expr>),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    /// Null-only, lazy fallback.
    Nullish(Box<Expr>, Box<Expr>),
    Pipeline(Vec<PipelineStep>),
    If(Box<Expr>, Box<Expr>, Box<Expr>),
    /// `value ~ pattern`: does the whole value match?
    Test(Box<Expr>, Box<Pat>),
    /// `is a`, `parent is (a, b)`, `is a.field`, `n is layer lines`,
    /// `is .rust`: does the node pass one of these tests?
    Is(Box<Expr>, Vec<IsName>),
    Trait(Box<Expr>, Quantifier, Vec<Name>),
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PipelineStep {
    pub label: Option<Name>,
    pub stage: PipelineStage,
    pub span: Span,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum PipelineStage {
    Value(Expr),
    Call(Name, Vec<Expr>),
    Then(Name, Expr),
}

/// One alternative of an `is` test.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum IsName {
    /// Of this kind (a specialisation, a group member).
    Kind(Name),
    /// `a.field`: in that field of a node of kind `a`.
    Field(Name, Name),
    /// `layer name`: in that named layer.
    Layer(Name),
    /// `.lang`: in a file of that language.
    Lang(Name),
}

impl IsName {
    /// The kind or group named, if any.
    pub fn kind(&self) -> Option<&Name> {
        match self {
            IsName::Kind(n) | IsName::Field(n, _) => Some(n),
            IsName::Layer(_) | IsName::Lang(_) => None,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}
