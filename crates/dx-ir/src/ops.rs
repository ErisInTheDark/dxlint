//! Operators of rule expressions and lowered conditions.

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BinOp {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// Values side by side: text joined (a list is an error: lists spread).
    Join,
    /// `[...a, ...b]`: both sides' items (a list's items, null none, any
    /// other value itself).
    Concat,
    /// `{ ...a, ...b }`: both records' entries, the right side's winning.
    Merge,
    Add,
    Sub,
    Mul,
    Rem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UnOp {
    Not,
    Neg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Quantifier {
    Could,
    Always,
}
