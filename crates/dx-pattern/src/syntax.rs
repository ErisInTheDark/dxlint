//! Language-neutral structured grammars. Language policy lives in declarations.

use super::Pat;

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Definition {
    pub name: String,
    pub trivia: Vec<Pat>,
    pub line_break: Pat,
    pub tokens: Vec<Token>,
    pub goals: Vec<Goal>,
    pub flags: Vec<String>,
    pub nodes: Vec<Node>,
    pub productions: Vec<Production>,
    pub root: String,
    /// Brackets (`pair open close`) a region skipped by `recover` stays
    /// balanced over.
    pub pairs: Vec<(TokenMatch, TokenMatch)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Token {
    pub name: String,
    pub pattern: Pat,
    /// Public token kind, when token nodes are requested.
    pub visible_kind: Option<String>,
    /// `lines`: content laid out by its own lines (JSX text), so a line
    /// starting inside it is no line inside one token.
    pub lines: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Goal {
    pub name: String,
    /// Longest match wins; declaration order breaks ties.
    pub tokens: Vec<String>,
    pub trivia: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Node {
    pub name: String,
    pub fields: Vec<Field>,
    pub literal_text: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Field {
    pub name: String,
    pub kinds: Vec<String>,
    pub text: bool,
    pub optional: bool,
    pub repeated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Production {
    pub name: String,
    pub body: Expr,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct TokenMatch {
    pub token: String,
    pub text: Option<String>,
    /// Omitted: plain text, usable as an operator or modifier field.
    pub emit: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ContextChange {
    pub goal: Option<String>,
    pub set: Vec<String>,
    pub clear: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Expr {
    Token(TokenMatch),
    TokenPattern { pattern: Pat, emit: Option<String> },
    Call { production: String, min_binding_power: u16 },
    Seq(Vec<Expr>),
    Choice(Vec<Expr>),
    Repeat { inner: Box<Expr>, min: u32, max: Option<u32> },
    /// `recover(inner, until, kind)`: `inner*` that, in a file that does not
    /// parse, skips what it cannot read as a `kind` node and carries on.
    Recover(Box<Recover>),
    Bind { field: String, inner: Box<Expr> },
    Emit { kind: String, inner: Box<Expr> },
    Context { change: ContextChange, inner: Box<Expr> },
    Flag { name: String, yes: Box<Expr>, no: Box<Expr> },
    Look { inner: Box<Expr>, negative: bool },
    Try(Box<Expr>),
    Discard(Box<Expr>),
    Text(Box<Expr>),
    Scope { capture: String, header: Box<Expr>, body: Box<Expr> },
    Reuse(String),
    Cut,
    SameLine,
    SameText { left: String, right: String, ignore: Option<Pat> },
    Terminator {
        explicit: TokenMatch,
        before: Vec<TokenMatch>,
        newline: bool,
        eof: bool,
    },
    End,
    Pratt(Precedence),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Recover {
    pub inner: Expr,
    /// The list ends before one of these tokens, or at the end of the text.
    pub before: Vec<TokenMatch>,
    /// The node a skipped region becomes, bound to `field` when given.
    pub kind: String,
    pub field: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Precedence {
    pub atom: Box<Expr>,
    pub prefix: Vec<Prefix>,
    pub rows: Vec<Operator>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Prefix {
    pub operator: Expr,
    pub binding_power: u16,
    pub kind: String,
    pub operator_field: Option<String>,
    pub argument: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Operator {
    pub operator: Expr,
    pub binding_power: u16,
    pub right_associative: bool,
    /// False for suffixes: arguments and other fields come from `operator`.
    pub operand: bool,
    pub kind: String,
    pub left: String,
    pub operator_field: Option<String>,
    pub right: Option<String>,
    pub flatten: bool,
}
