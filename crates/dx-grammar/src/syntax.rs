//! Executes declared grammars without language-specific parser code.

mod compile;
mod captures;
mod frontend;
mod phases;
mod run;
mod shapes;
mod values;
mod registry;

pub use frontend::DeclaredFrontend;
pub use phases::{set_phase_profiling, take_phase_totals, PhaseTotal};
pub use values::ValueSource;
pub use registry::Parsers;

use std::sync::Arc;

use dx_pattern::syntax::{Definition, Node as NodeSchema, Token};
use super::Node;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Context {
    pub goal: u16,
    pub flags: u64,
}

/// Local node kinds and their fields, mapped to the engine's grammar ids.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Registration {
    pub matchers: Vec<u32>,
    pub labels: Vec<Vec<u16>>,
    pub text_matcher: u32,
}

#[derive(Clone, Debug)]
pub struct TokenSpan {
    pub token: u16,
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug)]
pub struct TriviaSpan {
    pub start: u32,
    pub end: u32,
    pub line_break: bool,
}

pub struct Parsed {
    pub nodes: Vec<Node>,
    pub root: u32,
    pub tokens: Vec<TokenSpan>,
    pub trivia: Vec<TriviaSpan>,
    /// Regions a recovering parse could not read, in text order: each one
    /// is an error node of its `recover` list. Empty for a text that parses.
    pub broken: Vec<Broken>,
}

/// A region `recover` skipped, and where and what the parser expected in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Broken {
    pub start: u32,
    pub end: u32,
    pub offset: u32,
    pub expected: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub offset: u32,
    pub expected: Vec<String>,
    pub committed: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct CompiledParser {
    definition: Definition,
    program: compile::Program,
    #[serde(skip)]
    caches: run::Pool,
}

/// Definitions compiled lately in this process: configurations built one
/// after another (fixtures, tests, a language server's rebuilds, nested
/// configs) mostly declare the same parsers.
static COMPILED: dx_core::recent::Recent<Definition, Arc<CompiledParser>> = dx_core::recent::Recent::new(4);

impl CompiledParser {
    pub fn compile(definition: &Definition) -> Result<Self, String> {
        let definition = shapes::resolve(definition)?;
        let program = compile::Program::new(&definition)?;
        Ok(Self { definition, program, caches: run::Pool::default() })
    }

    /// `definition` compiled, shared with whoever compiled it lately.
    pub fn shared(definition: &Definition) -> Result<Arc<Self>, String> {
        if let Some(parser) = COMPILED.get(definition) { return Ok(parser) }
        let parser = Arc::new(Self::compile(definition)?);
        Ok(COMPILED.insert(definition.clone(), parser))
    }

    pub fn nodes(&self) -> &[NodeSchema] {
        &self.definition.nodes
    }

    pub fn tokens(&self) -> &[Token] {
        &self.definition.tokens
    }

    pub fn flags(&self) -> &[String] {
        &self.definition.flags
    }

    pub fn parse_root(&self, text: &str, context: Context, registration: &Registration) -> Result<Parsed, ParseError> {
        self.parse_with(text, context, registration, false)
    }

    /// [`Self::parse_root`], reading a text that does not parse through its
    /// `recover` lists: what they skip becomes error nodes in
    /// [`Parsed::broken`]. A failure no list recovers from fails as before.
    pub fn parse_recovering(&self, text: &str, context: Context, registration: &Registration) -> Result<Parsed, ParseError> {
        self.parse_with(text, context, registration, true)
    }

    fn parse_with(&self, text: &str, context: Context, registration: &Registration, recover: bool) -> Result<Parsed, ParseError> {
        let parsed = phases::phase("parse", || run::Run::new(self, text).parse(context, registration, recover));
        phases::flush();
        parsed
    }
}

#[cfg(test)]
mod config_tests;
#[cfg(test)]
mod tests;
