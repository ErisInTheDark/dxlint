//! Structured grammar declarations beside byte-pattern declarations.

mod expressions;
mod precedence;
mod resolve;

use super::Parser;
use crate::ast::{Name, Parent, ParserDecl};
use crate::error::ConfigError;
use crate::lexer::{decode_escapes, Tk, Token};
use dx_pattern::syntax::{Definition, Expr, Field, Goal, Node, Operator, Prefix, Production};
use dx_pattern::{regex, Pat};

/// What an `extend parser` item does to a production it names.
enum Edit {
    /// `production x |= ...`: an alternative tried before its own.
    Alternative(Expr),
    /// `override production x = ...`.
    Override(Expr),
    /// `production x |= { rows }`: operators joining its precedence table.
    Rows(Vec<Prefix>, Vec<Operator>),
}

/// A production's body inside the node it emits, when it emits one.
fn own_body(production: &mut Production) -> &mut Expr {
    if !matches!(&production.body, Expr::Emit { kind, .. } if *kind == production.name) {
        return &mut production.body;
    }
    match &mut production.body {
        Expr::Emit { inner, .. } => inner,
        body => body,
    }
}

impl Parser<'_> {
    pub(super) fn syntax_parser(&mut self) {
        self.bump();
        let Some(name) = self.ident("a parser name") else { return; };
        if !self.word("in") {
            self.error_here("expected `in` and a language after the parser name");
            return;
        }
        let Some(language) = self.ident("a language name") else { return; };
        if self.expect(Tk::LBrace, "`{` after the parser language").is_none() { return; }
        let mut declaration = ParserDecl {
            name: name.clone(), language,
            definition: Definition {
                name: name.text.clone(), trivia: Vec::new(), line_break: Pat::Empty,
                tokens: Vec::new(), goals: Vec::new(), flags: Vec::new(), nodes: Vec::new(),
                productions: Vec::new(), root: String::new(), pairs: Vec::new(),
            },
            option_flags: Vec::new(), name_escapes: Vec::new(), file_flags: Vec::new(),
        };
        let before = self.errors.len();
        self.syntax_items(&mut declaration, false);
        let definition = &declaration.definition;
        if definition.root.is_empty() {
            self.errors.push(ConfigError::new(name.span, "a parser needs a root production"));
        }
        if matches!(definition.line_break, Pat::Empty) {
            self.errors.push(ConfigError::new(name.span, "a parser needs a line_break pattern"));
        }
        if self.errors.len() == before {
            if let Err(message) = resolve::resolve(&mut declaration.definition) {
                self.errors.push(ConfigError::new(name.span, message));
            } else {
                self.config.parsers.push(declaration.into());
            }
        }
    }

    /// `extend parser name { ... }`: more items for a parser declared above,
    /// where `override production x = ...` replaces a production and
    /// `production x |= ...` adds an alternative tried before its own.
    pub(super) fn syntax_extension(&mut self) {
        self.bump();
        if !self.word("parser") {
            self.error_here("expected `parser` after `extend`: `extend parser name { ... }`");
            return;
        }
        let Some(name) = self.ident("a parser name") else { return; };
        if self.expect(Tk::LBrace, "`{` after the parser name").is_none() { return; }
        let Some(index) = self.config.parsers.iter().position(|parser| parser.name.text == name.text) else {
            self.errors.push(ConfigError::new(name.span, format!("no parser `{}` above to extend", name.text)));
            self.recover();
            return;
        };
        let mut declaration = (*self.config.parsers[index]).clone();
        let known = declaration.definition.nodes.len();
        let before = self.errors.len();
        let gated = self.syntax_items(&mut declaration, true);
        if self.errors.len() != before { return; }
        if let Err(message) = resolve::resolve(&mut declaration.definition) {
            self.errors.push(ConfigError::new(name.span, message));
            return;
        }
        // New node kinds join the front end's `<name>_node`/`<name>_code` groups.
        let definition = &declaration.definition;
        for node in &definition.nodes[known..] {
            if definition.tokens.iter().any(|token| token.visible_kind.as_deref() == Some(node.name.as_str())) { continue }
            for suffix in ["node", "code"].into_iter().filter(|suffix| *suffix == "node" || !node.literal_text) {
                let group_name = format!("{}_{suffix}", name.text);
                if let Some(group) = self.config.groups.iter_mut().find(|group| group.name.text == group_name) {
                    group.parents.push(Parent::Matcher(Name { text: node.name.clone(), span: name.span }));
                }
            }
        }
        self.config.parsers[index] = declaration.into();
        self.front_globs = gated;
    }

    /// Reads a parser's items. For an extension whose `files` gate every one
    /// of them, returns those globs: tokens, trivia, flags and goals hold in
    /// every file, so an extension with any of them gates nothing.
    fn syntax_items(&mut self, declaration: &mut ParserDecl, extending: bool) -> Option<Vec<String>> {
        let name = declaration.name.clone();
        let definition = &mut declaration.definition;
        let option_flags = &mut declaration.option_flags;
        let name_escapes = &mut declaration.name_escapes;
        // An extension's `|=` and `override` edits, applied once its `files` are known.
        let mut edits: Vec<(Name, Edit)> = Vec::new();
        let mut files = Vec::new();
        let mut gates_all = true;
        loop {
            let Some(token) = self.peek() else {
                self.errors.push(ConfigError::new(name.span, "unclosed parser declaration"));
                break;
            };
            if token.kind == Tk::RBrace {
                self.bump();
                break;
            }
            gates_all &= matches!(&*token.text, "override" | "files" | "node" | "production") || self.ts.is_macro(&token.text);
            let item_errors = self.errors.len();
            match (token.kind, &*token.text) {
                (Tk::Ident, "override") if extending => {
                    self.bump();
                    if !self.word("production") {
                        self.error_here("expected `production` after `override` in a parser");
                    } else if let Some(production) = self.ident("a production name") {
                        let body = self.expect(Tk::Eq, "`=` before a production body").and_then(|_| self.syntax_expression(0));
                        match (definition.productions.iter().any(|own| own.name == production.text), body) {
                            (true, Some(body)) => edits.push((production, Edit::Override(body))),
                            (false, _) => self.errors.push(ConfigError::new(production.span, format!("no production `{}` to override", production.text))),
                            (_, None) => {}
                        }
                    }
                }
                (Tk::Ident, "files") if extending => {
                    self.bump();
                    files.extend(self.globs("a path glob"));
                }
                (Tk::Ident, "token") => {
                    self.bump();
                    if let Some(token_name) = self.ident("a token name") {
                        if extending && self.syntax_peek(1).is_some_and(|token| token.kind == Tk::Pipe) {
                            self.ts.next_raw();
                            let pattern = self.expect(Tk::Eq, "`=` after `|`: `token x |= ...`").and_then(|_| self.syntax_pattern());
                            match (pattern, definition.tokens.iter_mut().find(|own| own.name == token_name.text)) {
                                // Read before the token's own: `|>` before `|`.
                                (Some(pattern), Some(own)) => {
                                    let old = std::mem::replace(&mut own.pattern, Pat::Alt(Vec::new()));
                                    own.pattern = Pat::Alt(vec![pattern, old]);
                                }
                                (Some(_), None) => self.errors.push(ConfigError::new(token_name.span, format!("no token `{}` to add to", token_name.text))),
                                (None, _) => {}
                            }
                        } else if let Some(pattern) = self.syntax_pattern() {
                            let lines = self.syntax_peek(0).is_some_and(|token| token.is_ident("lines"));
                            if lines { self.ts.next_raw(); }
                            let visible_kind = if self.syntax_peek(0).is_some_and(|token| token.is_ident("as")) {
                                self.ts.next_raw();
                                self.ident("a public token kind").map(|name| name.text)
                            } else { None };
                            definition.tokens.push(dx_pattern::syntax::Token { name: token_name.text, pattern, visible_kind, lines });
                        }
                    }
                }
                (Tk::Ident, "trivia") => {
                    self.bump();
                    if let Some(pattern) = self.syntax_pattern() { definition.trivia.push(pattern); }
                }
                (Tk::Ident, "line_break") => {
                    self.bump();
                    if let Some(pattern) = self.syntax_pattern() { definition.line_break = pattern; }
                }
                (Tk::Ident, "name_escape") => {
                    self.bump();
                    match self.bump() {
                        Some(regex) if regex.kind == Tk::Regex => match dx_ir::re::compile(&regex.text) {
                            Ok(compiled) if compiled.group_info().group_len(regex_automata::PatternID::ZERO) > 1 => name_escapes.push(regex.text.to_string()),
                            Ok(_) => self.errors.push(ConfigError::new(regex.span, "a name escape needs a group capturing the hex code point")),
                            Err(message) => self.errors.push(ConfigError::new(regex.span, message)),
                        },
                        Some(other) => self.errors.push(ConfigError::new(other.span, "expected a regex: `name_escape /\\\\u([0-9a-fA-F]{4})/`")),
                        None => {}
                    }
                }
                (Tk::Ident, "pair") => {
                    self.bump();
                    if let Some(open) = self.syntax_terminal(1) {
                        if let Some(close) = self.syntax_terminal(1) { definition.pairs.push((open, close)); }
                    }
                }
                (Tk::Ident, "flag") => {
                    self.bump();
                    if let Some(flag) = self.ident("a flag name") {
                        if self.syntax_peek(0).is_some_and(|token| token.is_ident("option")) {
                            self.ts.next_raw();
                            option_flags.push(flag.text.clone());
                        }
                        definition.flags.push(flag.text);
                    }
                }
                (Tk::Ident, "goal") => {
                    if let Some(goal) = self.syntax_goal() { definition.goals.push(goal); }
                }
                (Tk::Ident, "node") => {
                    if let Some(node) = self.syntax_node() { definition.nodes.push(node); }
                }
                (Tk::Ident, "production" | "root") => {
                    self.bump();
                    if let Some(production) = self.ident("a production name") {
                        if Self::syntax_constructor_name(&production.text) {
                            self.errors.push(ConfigError::new(production.span, "grammar constructor names are reserved"));
                        }
                        let own = definition.productions.iter().position(|own| own.name == production.text);
                        if extending && self.syntax_peek(1).is_some_and(|token| token.kind == Tk::Pipe) {
                            self.ts.next_raw();
                            let own = own.map(|own| &definition.productions[own]);
                            if let Some(edit) = self.syntax_addition(&production, own) { edits.push((production, edit)); }
                        } else {
                            let body = if self.word("precedence") {
                                self.syntax_precedence()
                            } else {
                                self.expect(Tk::Eq, "`=` before a production body")
                                    .and_then(|_| self.syntax_expression(0))
                            };
                            match (body, own) {
                                (Some(_), Some(_)) if extending => self.errors.push(ConfigError::new(production.span,
                                    format!("production `{}` exists: `override production` replaces it, `|=` adds an alternative", production.text))),
                                (Some(body), _) => {
                                    if token.is_ident("root") {
                                        if !definition.root.is_empty() {
                                            self.errors.push(ConfigError::new(production.span, "a parser has one root"));
                                        }
                                        definition.root = production.text.clone();
                                    }
                                    definition.productions.push(Production { name: production.text, body });
                                }
                                (None, _) => {}
                            }
                        }
                    }
                }
                (Tk::Ident, _) if self.ts.expand(&mut self.errors) => continue,
                _ => {
                    self.errors.push(ConfigError::new(token.span, "parser items are token, trivia, line_break, name_escape, pair, flag, goal, node, production and root"));
                    self.bump();
                }
            }
            if self.errors.len() > item_errors { self.recover(); }
            else { self.end_of_item(); }
        }
        // `files`: the edits hold only in matching files, through a flag
        // the front end sets by path; names with `:` are no user flag.
        let globs: Vec<String> = files.into_iter().map(|(glob, _)| glob).collect();
        let gated = (extending && gates_all && !globs.is_empty()).then(|| globs.clone());
        let flag = (!globs.is_empty()).then(|| {
            let flag = format!("files:{}", declaration.file_flags.len());
            definition.flags.push(flag.clone());
            declaration.file_flags.push((flag.clone(), globs));
            flag
        });
        let scoped = |yes: Expr, no: Expr| match &flag {
            Some(flag) => Expr::Flag { name: flag.clone(), yes: Box::new(yes), no: Box::new(no) },
            None => yes,
        };
        // Outside the `files`, an added piece fails.
        let added = |piece: Expr| scoped(piece, Expr::Choice(Vec::new()));
        for (production, edit) in edits {
            let Some(own) = definition.productions.iter_mut().find(|own| own.name == production.text) else { continue };
            // A node's production holds its own emit: edits go inside it.
            let target = own_body(own);
            match edit {
                // Additions come first, as rows and tokens do: where the own
                // syntax also matches, the extension is what was meant.
                Edit::Alternative(body) => {
                    let old = std::mem::replace(target, Expr::Seq(Vec::new()));
                    *target = Expr::Choice(vec![added(body), old]);
                }
                Edit::Override(body) => {
                    let body = match body {
                        Expr::Emit { kind, inner } if kind == production.text => *inner,
                        body => body,
                    };
                    let old = std::mem::replace(target, Expr::Seq(Vec::new()));
                    *target = scoped(body, old);
                }
                Edit::Rows(prefix, rows) => {
                    let Expr::Pratt(table) = target else { continue };
                    let own_prefix = std::mem::take(&mut table.prefix);
                    table.prefix = prefix.into_iter().map(|row| Prefix { operator: added(row.operator), ..row }).chain(own_prefix).collect();
                    let own_rows = std::mem::take(&mut table.rows);
                    table.rows = rows.into_iter().map(|row| Operator { operator: added(row.operator), ..row }).chain(own_rows).collect();
                }
            }
        }
        gated
    }

    /// After `production x |`: `= ...` adds an alternative to `own`,
    /// `= { rows }` operators to its precedence table.
    fn syntax_addition(&mut self, production: &Name, own: Option<&Production>) -> Option<Edit> {
        self.expect(Tk::Eq, "`=` after `|`: `production x |= ...`")?;
        let Some(own) = own else {
            self.errors.push(ConfigError::new(production.span, format!("no production `{}` to add to", production.text)));
            return None;
        };
        if !self.peek().is_some_and(|token| token.kind == Tk::LBrace) {
            return self.syntax_expression(0).map(Edit::Alternative);
        }
        let table = match &own.body {
            Expr::Emit { kind, inner } if *kind == own.name => &**inner,
            body => body,
        };
        if !matches!(table, Expr::Pratt(_)) {
            self.errors.push(ConfigError::new(production.span, format!(
                "production `{}` has no precedence table: `|= {{ rows }}` adds operators to a `production x precedence ...`, `|= ...` an alternative",
                production.text)));
            return None;
        }
        let (prefix, rows) = self.syntax_rows()?;
        Some(Edit::Rows(prefix, rows))
    }

    fn syntax_peek(&mut self, depth: usize) -> Option<Token> {
        self.skip(depth > 0, false);
        self.ts.peek_raw(0).cloned()
    }

    fn syntax_pattern(&mut self) -> Option<Pat> {
        let token = self.bump()?;
        let pattern = match token.kind {
            Tk::Regex => regex::parse(&token.text),
            Tk::Str => match decode_escapes(&token.text, token.span) {
                Ok(text) => Ok(Pat::Lit { bytes: text.into_bytes(), fold: false }),
                Err(error) => {
                    self.errors.push(error);
                    return None;
                }
            },
            _ => Err("expected a regex or literal token pattern".into()),
        };
        match pattern {
            Ok(pattern) if !pattern.nullable() => Some(pattern),
            Ok(_) => {
                self.errors.push(ConfigError::new(token.span, "token patterns must consume text"));
                None
            }
            Err(message) => {
                self.errors.push(ConfigError::new(token.span, message));
                None
            }
        }
    }

    fn syntax_goal(&mut self) -> Option<Goal> {
        self.bump();
        let name = self.ident("a goal name")?;
        let trivia = !self.word("raw");
        self.expect(Tk::LBrace, "`{` before goal tokens")?;
        let mut tokens = Vec::new();
        while let Some(token) = self.peek() {
            if token.kind == Tk::RBrace { self.bump(); break; }
            if token.kind == Tk::Comma { self.bump(); continue; }
            tokens.push(self.ident("a goal token")?.text);
        }
        Some(Goal { name: name.text, tokens, trivia })
    }

    fn syntax_node(&mut self) -> Option<Node> {
        self.bump();
        let name = self.ident("a public node kind")?;
        let literal_text = self.word("literal");
        self.expect(Tk::LBrace, "`{` before node fields")?;
        let mut fields = Vec::new();
        while let Some(token) = self.peek() {
            if token.kind == Tk::RBrace { self.bump(); break; }
            if token.kind == Tk::Comma { self.bump(); continue; }
            let field_token = self.expect(Tk::Ident, "a field name")?;
            if !self.field_name(&field_token) { return None; }
            let mut optional = false;
            if self.syntax_peek(1).is_some_and(|token| token.kind == Tk::Question) {
                self.ts.next_raw();
                optional = true;
            }
            self.expect(Tk::Colon, "`:` before a field shape")?;
            let mut kinds = Vec::new();
            let mut text = false;
            loop {
                let kind = self.ident("a node kind, production or `text`")?;
                if kind.text == "text" { text = true; }
                else { kinds.push(kind.text); }
                if self.syntax_peek(1).is_some_and(|token| token.kind == Tk::Pipe || token.is_ident("or")) {
                    self.ts.next_raw();
                } else { break; }
            }
            let mut repeated = false;
            if let Some(suffix) = self.syntax_peek(1) {
                match suffix.kind {
                    Tk::Question => { optional = true; self.ts.next_raw(); }
                    Tk::Star => { optional = true; repeated = true; self.ts.next_raw(); }
                    Tk::Plus => { repeated = true; self.ts.next_raw(); }
                    _ => {}
                }
            }
            fields.push(Field { name: field_token.text.to_string(), kinds, text, optional, repeated });
        }
        Some(Node { name: name.text, fields, literal_text })
    }
}
