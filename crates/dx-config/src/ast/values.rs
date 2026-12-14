use super::Name;
use crate::source::Span;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum KeyDomain { Text, Ordinal, Symbol }

impl KeyDomain {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "text" => Some(Self::Text),
            "ordinal" => Some(Self::Ordinal),
            "symbol" => Some(Self::Symbol),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum IndexedMode {
    Slots { repeated: bool, strings: bool },
    Domain(KeyDomain),
    Keyed(Unwrap),
    /// One member per key the path's values hold (an indexer per key
    /// domain), with `bind`'s formal bound to that key.
    Keys { bind: Option<Vec<Name>> },
}

/// Traits that cannot occur together in one possible value.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Exclusive {
    pub traits: Vec<Name>,
    pub span: Span,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ProductShape {
    pub name: Name,
    pub items: Name,
    pub traits: Vec<Name>,
    pub description: dx_ir::value::Value<'static>,
    pub inherits: Option<Unwrap>,
    pub readonly_inherits: Option<Unwrap>,
    pub optional: Option<Unwrap>,
    /// `count "<key>"`: the member a fixed product reads its element count
    /// from (a tuple's `length`).
    pub count: Option<String>,
}

/// `apparent <trait> inherits <value>`: the members values with the trait
/// read through (a primitive's object wrapper), without becoming their own.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Apparent {
    pub name: Name,
    pub inherits: Unwrap,
}

/// `spells <trait> [/regex/]`: the texts a value with the trait prints as,
/// where a spelled value (`carries ... spelled`) holds one in a hole; no
/// pattern takes any text.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Spells {
    pub name: Name,
    pub pattern: Option<(String, Span)>,
}

/// Declarative value expansion, member projection and truth constraints.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum Unwrap {
    Current,
    Unknown,
    Path(Vec<Name>),
    Text(String),
    Traits(Vec<Name>),
    Returned { default: Box<Unwrap> },
    /// The first value that exists; unknown is not absence.
    Either(Box<Unwrap>, Box<Unwrap>),
    Union(Vec<Unwrap>),
    Intersection(Vec<Unwrap>),
    Spread { intersection: bool, path: Vec<Name>, value: Option<Box<Unwrap>> },
    From(Box<Unwrap>, Box<Unwrap>, Vec<Name>),
    /// `a.?[key]`: the member at `key` of those alternatives of `a` that
    /// have it (a contextual member: `{ a } | { b }` gives `a`'s type for `a`).
    Present(Box<Unwrap>, Box<Unwrap>),
    /// `instantiate <value> with <field>`: the value's generic declarations
    /// bound to the field's nodes, in order (`take<Callback>`).
    Instantiate { of: Box<Unwrap>, arguments: Vec<Name> },
    /// Project owned scopes without unwrapping the source nodes.
    Scope { classes: Vec<Name>, from: Box<Unwrap> },
    Not(Box<Unwrap>),
    /// `excludes <traits> [at <key>] from <value>`: the value without the
    /// alternatives of those traits; with `at`, without the alternatives
    /// whose member at `key` always has one of them.
    Excludes { traits: Vec<Name>, at: Option<Box<Unwrap>>, from: Option<Box<Unwrap>> },
    /// `dynamic`: the test also narrows a dynamic top (`any`) to `value`.
    Includes { value: Box<Unwrap>, from: Option<Box<Unwrap>>, dynamic: bool },
    Has { key: Box<Unwrap>, from: Option<Box<Unwrap>> },
    /// `keys of <value>`: the value's member keys, each a literal (`keyof`).
    Keys { of: Box<Unwrap> },
    /// `argument <n> of <value>`: the nth type argument of the value's
    /// generic carrier (`T` of `Promise<T>`), without relating structure.
    Argument { index: u32, of: Box<Unwrap> },
    Ordinal(u32),
    /// An ordinary global declaration with ordered evaluated arguments.
    Instance { name: Name, class: Name, arguments: Vec<Unwrap> },
    /// `globals in <class>`: the program's globals as one object, each
    /// member what that global declares in the class (`globalThis`).
    Globals { class: Name },
    Select {
        check: Box<Unwrap>,
        pattern: Box<Unwrap>,
        yes: Box<Unwrap>,
        no: Box<Unwrap>,
        distribute: Option<Vec<Name>>,
        dynamic_both: bool,
    },
    /// `modified <value> [optional add|remove] [readonly add|remove]
    /// [flag <name> add|remove]...`: the value with its members'
    /// requiredness and flags (and its products' readonly flag) changed.
    Modified { source: Box<Unwrap>, required: Option<bool>, readonly: Option<bool>, flags: Vec<(Name, bool)> },
    Product {
        shape: Name,
        sites: Vec<Name>,
        value: Option<Box<Unwrap>>,
        optional: Option<Vec<Name>>,
        repeated: Option<Vec<Name>>,
        /// `repeated values <flag>`: the element itself repeats.
        values: Option<Vec<Name>>,
        readonly: Option<Vec<Name>>,
    },
}
