//! Expressions used by rules: messages, `when`, `fix`, options.
//! Strings are templates: `"{name}: {snake_case(type)}"`.

use std::rc::Rc;

use super::super::ast::{BinOp, Expr, ExprKind, IsName, Name, PipelineStage, PipelineStep, Quantifier, TemplatePart, UnOp};
use super::super::error::ConfigError;
use super::super::lexer::{decode_escapes, lex, Tk, Token};
use super::super::source::Span;
use super::Parser;

/// Words that may follow a value and end it (`set` ends a rule line's
/// message: `rule x error "..." set never`).
const ENDS_VALUE: &[&str] = &["then", "else", "fix", "rewrite", "as", "if", "is", "not", "could", "always", "by", "from", "in", "when", "class", "set"];

/// One `at span as text` of an `edit` block as a `{start, end, text}`
/// record: `span` is a node (its offsets) or a `{start, end}` record.
fn span_edit(at: Expr, text: Expr) -> Expr {
    let span = at.span.to(text.span);
    let name = |text: &str| Name { text: text.into(), span };
    let var = |path: &[&str]| Expr { kind: ExprKind::Var(path.iter().map(|part| name(part)).collect()), span };
    let bound = |offset: &str, key: &str| {
        let keyed = Expr { kind: ExprKind::Call(name("get"), vec![var(&["_edit_at"]), Expr { kind: ExprKind::Str(key.into()), span }]), span };
        Expr { kind: ExprKind::Nullish(Box::new(var(&["_edit_at", offset])), Box::new(keyed)), span }
    };
    let record = Expr { kind: ExprKind::Record(vec![(name("start"), bound("offset", "start")), (name("end"), bound("end_offset", "end")), (name("text"), text)]), span };
    Expr { kind: ExprKind::Pipeline(vec![
        PipelineStep { label: None, stage: PipelineStage::Value(at), span },
        PipelineStep { label: None, stage: PipelineStage::Then(name("_edit_at"), record), span },
    ]), span }
}

/// One comma slot's value; `spread`: written `...value`.
struct Item {
    spread: bool,
    value: Expr,
}

/// `[a, ...b, c]`: runs of plain items as lists, spread values between
/// them, concatenated (`BinOp::Concat`). `[...x]` alone is `[]` and `x`: a
/// list view of `x`.
fn spread_items(items: Vec<Item>, span: Span) -> Expr {
    let list = |values: Vec<Expr>, span: Span| Expr { kind: ExprKind::List(values), span };
    if !items.iter().any(|item| item.spread) {
        return list(items.into_iter().map(|item| item.value).collect(), span);
    }
    let mut pieces = Vec::new();
    let mut run: Vec<Expr> = Vec::new();
    let flush = |run: &mut Vec<Expr>, pieces: &mut Vec<Expr>| {
        if let (Some(first), Some(last)) = (run.first(), run.last()) {
            let span = first.span.to(last.span);
            pieces.push(list(std::mem::take(run), span));
        }
    };
    for item in items {
        if item.spread {
            flush(&mut run, &mut pieces);
            pieces.push(item.value);
        } else {
            run.push(item.value);
        }
    }
    flush(&mut run, &mut pieces);
    let first = if pieces.len() == 1 { list(Vec::new(), span) } else { pieces.remove(0) };
    pieces.into_iter().fold(first, |a, b| Expr { kind: ExprKind::Binary(BinOp::Concat, Box::new(a), Box::new(b)), span })
}

impl Parser<'_> {
    pub(super) fn expr(&mut self) -> Option<Expr> {
        let t = self.operand_peek()?;
        if t.is_ident("if") {
            // `if a then x else if b then y else z`: read as one chain.
            let mut links = Vec::new();
            while let Some(head) = self.operand_peek().filter(|head| head.is_ident("if")) {
                self.ts.next_raw();
                let cond = self.expr()?;
                self.expect_kw("then")?;
                let then = self.expr()?;
                self.expect_kw("else")?;
                links.push((head.span, cond, then));
            }
            let mut value = self.expr()?;
            for (head, cond, then) in links.into_iter().rev() {
                let span = head.to(value.span);
                value = Expr { kind: ExprKind::If(Box::new(cond), Box::new(then), Box::new(value)), span };
            }
            return Some(value);
        }
        if t.is_ident("when") && self.ts.peek_raw(1).is_some_and(|next| next.kind == Tk::LBrace) {
            self.ts.next_raw();
            self.ts.next_raw();
            return self.when_arms(t.span);
        }
        if t.is_ident("when") && self.ts.peek_raw(1).is_some_and(|next| next.kind != Tk::LBrace) {
            self.ts.next_raw();
            return self.when_subject(t.span);
        }
        let lhs = self.e_or()?;
        let lhs = if self.op_peek() == Some(Tk::Nullish) {
            self.spaced_op();
            let rhs = self.expr()?;
            let span = lhs.span.to(rhs.span);
            Expr { kind: ExprKind::Nullish(Box::new(lhs), Box::new(rhs)), span }
        } else {
            lhs
        };
        if self.pipe_step != Some(self.expr_depth) && self.op_peek() == Some(Tk::PipeGt) {
            return self.inline_pipeline(lhs);
        }
        Some(lhs)
    }

    /// `xs |> filter (x) x > 1 |> kept: count`: a block pipeline written
    /// inline, `xs` its `value` step; each `|>` (also starting a line)
    /// begins the next step, `label:` naming that step's result.
    fn inline_pipeline(&mut self, first: Expr) -> Option<Expr> {
        let start = first.span;
        let mut steps = vec![PipelineStep { label: None, stage: PipelineStage::Value(first), span: start }];
        let outer = self.pipe_step.replace(self.expr_depth);
        let parsed = self.slotted(false, |p| p.inline_steps(&mut steps));
        self.pipe_step = outer;
        parsed?;
        let span = start.to(self.ts.last_span.unwrap_or(start));
        Some(Expr { kind: ExprKind::Pipeline(steps), span })
    }

    fn inline_steps(&mut self, steps: &mut Vec<PipelineStep>) -> Option<()> {
        let mut labels = std::collections::HashSet::new();
        while self.op_peek() == Some(Tk::PipeGt) {
            let pipe = self.spaced_op();
            self.skip(true, false);
            let mut label = self.pipeline_label();
            let name = self.ts.next_raw()?;
            let stage = self.pipeline_stage(&name, &mut label)?;
            if let Some(label) = &label {
                if !labels.insert(label.text.clone()) {
                    self.errors.push(ConfigError::new(label.span, format!("duplicate pipeline label `{}`", label.text)));
                    return None;
                }
            }
            let span = pipe.span.to(self.ts.last_span.unwrap_or(name.span));
            steps.push(PipelineStep { label, stage, span });
        }
        Some(())
    }

    /// `when { a then x; b then y; else then z }` after its `{`: the first
    /// true arm's value; null when none is true and there is no `else`.
    fn when_arms(&mut self, start: Span) -> Option<Expr> {
        self.arms(start, "when { ... }", |p, _| p.expr())
    }

    /// `when x is { ts_a then v; (ts_b, ts_c) then w; else then z }` after
    /// its `when`: the first arm whose kinds `x` is.
    fn when_subject(&mut self, start: Span) -> Option<Expr> {
        let subject = self.e_join()?;
        self.skip(false, true);
        let is = self.ts.next_raw();
        if !is.as_ref().is_some_and(|t| t.is_ident("is")) {
            self.errors.push(ConfigError::new(is.map(|t| t.span).or(Some(subject.span)), "expected `is {` after `when x`")
                .note("usage: when n is { ts_identifier then a; (ts_member, ts_index) then b; else then c }"));
            return None;
        }
        self.skip(false, true);
        let open = self.ts.next_raw();
        if !open.as_ref().is_some_and(|t| t.kind == Tk::LBrace) {
            self.errors.push(ConfigError::new(open.map(|t| t.span).or(Some(subject.span)), "expected `{` after `when x is`"));
            return None;
        }
        self.arms(start, "when x is { ... }", |p, t| {
            let names = p.is_names(t)?;
            let span = t.span.to(p.ts.last_span.unwrap_or(t.span));
            Some(Expr { kind: ExprKind::Is(Box::new(subject.clone()), names), span })
        })
    }

    /// `cond then value` arms up to `}` (one per line or split by `;`, an
    /// optional last `else then value`) as nested `if`s: the first holding
    /// arm's value, else null. `condition` reads an arm's condition from its
    /// first token. Arms end at line ends even inside brackets, as
    /// pipeline steps do.
    fn arms(&mut self, start: Span, form: &str, condition: impl Fn(&mut Self, &Token) -> Option<Expr>) -> Option<Expr> {
        let depth = std::mem::replace(&mut self.expr_depth, 0);
        let step = self.pipe_step.take();
        let in_arms = std::mem::replace(&mut self.in_arms, true);
        let parsed = self.slotted(false, |p| p.arm_list(start, form, condition));
        self.expr_depth = depth;
        self.pipe_step = step;
        self.in_arms = in_arms;
        parsed
    }

    fn arm_list(&mut self, start: Span, form: &str, condition: impl Fn(&mut Self, &Token) -> Option<Expr>) -> Option<Expr> {
        let mut arms = Vec::new();
        let mut otherwise = None;
        loop {
            self.arm_gap();
            let Some(t) = self.ts.peek_raw(0).cloned() else {
                self.errors.push(ConfigError::new(start, format!("unclosed `{form}`")));
                return None;
            };
            if t.kind == Tk::RBrace {
                self.ts.next_raw();
                break;
            }
            if otherwise.is_some() {
                self.errors.push(ConfigError::new(t.span, format!("`else then` is the last arm of a `{form}`")));
                return None;
            }
            if t.is_ident("else") {
                self.ts.next_raw();
                self.expect_kw("then")?;
                otherwise = Some(self.expr()?);
                continue;
            }
            let test = condition(self, &t)?;
            self.expect_kw("then")?;
            arms.push((test, self.expr()?));
        }
        let end = self.ts.last_span.unwrap_or(start);
        let mut value = otherwise.unwrap_or(Expr { kind: ExprKind::Null, span: end });
        for (condition, then) in arms.into_iter().rev() {
            let span = condition.span.to(value.span);
            value = Expr { kind: ExprKind::If(Box::new(condition), Box::new(then), Box::new(value)), span };
        }
        Some(Expr { span: start.to(end), ..value })
    }

    /// Skips what lies between arms: line breaks, and the invisible brackets
    /// of a macro that spliced in arms. A macro argument's own brackets
    /// starting an arm (`n == 1 then ...`, `n` a parameter) stay: the operand
    /// they hold reads them.
    fn arm_gap(&mut self) {
        loop {
            self.skip(true, false);
            match self.ts.peek_raw(0).map(|t| t.kind) {
                Some(Tk::InvClose) => {}
                Some(Tk::InvOpen) if self.operand_group() => break,
                Some(Tk::InvOpen) => {}
                _ => break,
            }
            self.ts.next_raw();
        }
    }

    /// Whether the bracket group opening here closes before any line break
    /// or `then` of its own: one operand, not spliced arms.
    fn operand_group(&mut self) -> bool {
        let mut depth = 0usize;
        let mut i = 0;
        while let Some(t) = self.ts.peek_raw(i) {
            match t.kind {
                Tk::LParen | Tk::LBrace | Tk::LBrack | Tk::InvOpen => depth += 1,
                Tk::RParen | Tk::RBrace | Tk::RBrack | Tk::InvClose => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return true;
                    }
                }
                Tk::Newline if depth == 1 => return false,
                Tk::Ident if depth == 1 && t.is_ident("then") => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn expect_kw(&mut self, kw: &str) -> Option<()> {
        match self.operand_peek() {
            Some(t) if t.is_ident(kw) => {
                self.ts.next_raw();
                Some(())
            }
            other => {
                let span = other.map(|t| t.span).or(self.ts.last_span);
                self.errors.push(ConfigError::new(span, format!("expected `{kw}`")));
                None
            }
        }
    }

    /// Where an operand is expected, line breaks are insignificant.
    fn operand_peek(&mut self) -> Option<Token> {
        self.skip(true, false);
        self.ts.peek_raw(0).cloned()
    }

    /// Binary operators continue across lines inside brackets, or when the
    /// next line starts with one (`&&`, `||`, a comparison, arithmetic): no
    /// item or clause can start that way. `-` may start a `when` arm, so
    /// there it doesn't continue.
    fn op_peek(&mut self) -> Option<Tk> {
        let continues = self.expr_depth > 0 || self.next_line_continues();
        self.skip(continues, false);
        self.ts.peek_raw(0).map(|t| t.kind)
    }

    fn next_line_continues(&mut self) -> bool {
        let mut i = 0;
        let mut crossed = false;
        while let Some(t) = self.ts.peek_raw(i) {
            match t.kind {
                Tk::Newline => crossed = true,
                Tk::InvOpen | Tk::InvClose => {}
                kind => {
                    // In `when` arms a line may start a new arm with `is`
                    // or `not` (about the node itself): keywords don't continue.
                    let keyword = !self.in_arms
                        && (t.is_ident("is") || t.is_ident("could") || t.is_ident("always") || t.is_ident("not"));
                    return crossed
                        && (matches!(kind, Tk::AndAnd | Tk::OrOr | Tk::Nullish | Tk::PipeGt | Tk::EqEq | Tk::Ne | Tk::Lt | Tk::Le | Tk::Gt | Tk::Ge | Tk::Tilde
                            | Tk::Plus | Tk::Star | Tk::Percent)
                            || kind == Tk::Minus && !self.in_arms
                            || keyword)
                }
            }
            i += 1;
        }
        false
    }

    /// Consumes a binary operator, which must stand apart from both
    /// operands: `a - 1`, not `a-1` or `a -1`. A line break after it is space.
    fn spaced_op(&mut self) -> Token {
        let before = self.ts.last_span;
        let op = self.ts.next_raw().expect("peeked");
        let touches_before = before.is_some_and(|b| b.file == op.span.file && b.end == op.span.start);
        let touches_after = self.ts.peek_raw(0).is_some_and(|next| next.kind != Tk::Newline && op.touches(next));
        if touches_before || touches_after {
            self.errors.push(ConfigError::new(op.span, format!("put spaces around `{}`", op.text)));
        }
        op
    }

    fn binary(&mut self, ops: &[(Tk, BinOp)], next: fn(&mut Self) -> Option<Expr>) -> Option<Expr> {
        let mut lhs = next(self)?;
        while let Some(op) = self.op_peek().and_then(|k| ops.iter().find(|(t, _)| *t == k).map(|(_, op)| *op)) {
            self.spaced_op();
            let rhs = next(self)?;
            let span = lhs.span.to(rhs.span);
            lhs = Expr { kind: ExprKind::Binary(op, Box::new(lhs), Box::new(rhs)), span };
        }
        Some(lhs)
    }

    fn e_or(&mut self) -> Option<Expr> {
        self.binary(&[(Tk::OrOr, BinOp::Or)], Self::e_and)
    }

    fn e_and(&mut self) -> Option<Expr> {
        self.binary(&[(Tk::AndAnd, BinOp::And)], Self::e_cmp)
    }

    fn e_cmp(&mut self) -> Option<Expr> {
        // `is a`, `not a` alone: about the node itself.
        if let Some(t) = self.ts.peek_raw(0).filter(|t| t.is_ident("is") || t.is_ident("not")).cloned() {
            let lhs = Expr { kind: ExprKind::Var(vec![Name { text: "node".into(), span: t.span }]), span: t.span };
            return self.is_test(lhs);
        }
        let lhs = self.e_join()?;
        let next = self.op_peek();
        if next == Some(Tk::Ident) && self.ts.peek_raw(0).is_some_and(|t| t.is_ident("is") || t.is_ident("not")) {
            return self.is_test(lhs);
        }
        if next == Some(Tk::Ident) && self.ts.peek_raw(0).is_some_and(|t| t.is_ident("could") || t.is_ident("always")) {
            let keyword = self.ts.next_raw().expect("peeked");
            let quantifier = if keyword.is_ident("could") { Quantifier::Could } else { Quantifier::Always };
            self.skip(true, true);
            let grouped = self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::LParen);
            if grouped { self.ts.next_raw(); }
            let mut names = Vec::new();
            loop {
                self.skip(true, true);
                names.push(self.ident("trait name")?);
                // Only inside parentheses: an invisible close after the last
                // name ends a `{...}` hole or a macro group around the test.
                self.skip(grouped, grouped);
                if !grouped || !self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::Comma) { break; }
                self.ts.next_raw();
            }
            if grouped { self.expect(Tk::RParen, "`)` after trait names")?; }
            let span = lhs.span.to(self.ts.last_span.unwrap_or(keyword.span));
            return Some(Expr { kind: ExprKind::Trait(Box::new(lhs), quantifier, names), span });
        }
        // `item in list`, `part in text`: `contains(list, item)`.
        if !self.no_in && next == Some(Tk::Ident) && self.ts.peek_raw(0).is_some_and(|t| t.is_ident("in")) {
            let keyword = self.ts.next_raw().expect("peeked");
            let rhs = self.e_join()?;
            let span = lhs.span.to(rhs.span);
            return Some(Expr { kind: ExprKind::Call(Name { text: "contains".into(), span: keyword.span }, vec![rhs, lhs]), span });
        }
        let op = match next {
            Some(Tk::EqEq) => BinOp::Eq,
            Some(Tk::Ne) => BinOp::Ne,
            Some(Tk::Lt) => BinOp::Lt,
            Some(Tk::Le) => BinOp::Le,
            Some(Tk::Gt) => BinOp::Gt,
            Some(Tk::Ge) => BinOp::Ge,
            Some(Tk::Tilde) => {
                let tilde = self.spaced_op();
                self.expr_depth += 1;
                let pat = self.pattern_item();
                self.expr_depth -= 1;
                let pat = pat?;
                let span = lhs.span.to(self.ts.last_span.unwrap_or(tilde.span));
                return Some(Expr { kind: ExprKind::Test(Box::new(lhs), Box::new(pat)), span });
            }
            _ => return Some(lhs),
        };
        self.spaced_op();
        let rhs = self.e_join()?;
        let span = lhs.span.to(rhs.span);
        Some(Expr { kind: ExprKind::Binary(op, Box::new(lhs), Box::new(rhs)), span })
    }

    /// One `is` alternative starting at token `t`: `name`, `name.field`,
    /// `layer name` or `.lang`.
    fn is_name(&mut self, t: Token) -> Option<IsName> {
        let glued = |p: &mut Self, prev: &Token| p.ts.peek_raw(0).is_some_and(|n| prev.touches(n));
        if t.kind == Tk::Dot {
            return match self.ts.next_raw() {
                Some(l) if l.kind == Tk::Ident && t.touches(&l) => Some(IsName::Lang(Name { text: l.text.to_string(), span: t.span.to(l.span) })),
                _ => {
                    self.errors.push(ConfigError::new(t.span, "expected a language right after `.`, like `.rust`"));
                    None
                }
            };
        }
        let name = Name { text: t.text.to_string(), span: t.span };
        if name.text == "layer" && self.ts.peek_raw(0).is_some_and(|n| n.kind == Tk::Ident) {
            let l = self.ts.next_raw().expect("peeked");
            return Some(IsName::Layer(Name { text: l.text.to_string(), span: l.span }));
        }
        if glued(self, &t) && self.ts.peek_raw(0).is_some_and(|d| d.kind == Tk::Dot) {
            let dot = self.ts.next_raw().expect("peeked");
            return match self.ts.next_raw() {
                Some(f) if f.kind == Tk::Ident && dot.touches(&f) => Some(IsName::Field(name, Name { text: f.text.to_string(), span: f.span })),
                _ => {
                    self.errors.push(ConfigError::new(dot.span, "expected a field name right after `.`, like `ts_if.test`"));
                    None
                }
            };
        }
        Some(IsName::Kind(name))
    }

    /// `value is name`, `value is (a, b.field, layer l, .lang)`, or the same
    /// with `not`, after `value`. Parentheses with commas make a group in
    /// place.
    fn is_test(&mut self, lhs: Expr) -> Option<Expr> {
        let kw = self.ts.next_raw().expect("peeked");
        let names = self.is_names(&kw)?;
        let span = lhs.span.to(self.ts.last_span.unwrap_or(kw.span));
        let test = Expr { kind: ExprKind::Is(Box::new(lhs), names), span };
        Some(if kw.is_ident("not") { Expr { kind: ExprKind::Unary(UnOp::Not, Box::new(test)), span } } else { test })
    }

    /// The layer or group names after `is` / `not` (`kw`): one, or several
    /// in parentheses.
    pub(super) fn is_names(&mut self, kw: &Token) -> Option<Vec<IsName>> {
        // A macro argument's invisible brackets around the names: closed
        // after them, so what follows the test reads on.
        let mut opened = 0;
        while let Some(kind) = self.ts.peek_raw(0).map(|t| t.kind).filter(|k| matches!(k, Tk::InvOpen | Tk::InvClose)) {
            if kind == Tk::InvOpen { opened += 1 } else { opened = 0 }
            self.ts.next_raw();
        }
        let names = self.is_name_list(kw)?;
        for _ in 0..opened {
            if !self.ts.peek_raw(0).is_some_and(|t| t.kind == Tk::InvClose) { break }
            self.ts.next_raw();
        }
        Some(names)
    }

    fn is_name_list(&mut self, kw: &Token) -> Option<Vec<IsName>> {
        let mut names = Vec::new();
        match self.ts.peek_raw(0).map(|t| t.kind) {
            Some(Tk::LParen) => {
                self.ts.next_raw();
                loop {
                    self.skip(true, true);
                    match self.ts.next_raw() {
                        Some(t) if t.kind == Tk::RParen => break,
                        Some(t) if t.kind == Tk::Comma => {}
                        Some(t) if matches!(t.kind, Tk::Ident | Tk::Dot) => names.push(self.is_name(t)?),
                        other => {
                            let span = other.map(|t| t.span).or(self.ts.last_span);
                            self.errors.push(ConfigError::new(span, format!("expected layer or group names in `{} (a, b)`", kw.text)));
                            return None;
                        }
                    }
                }
            }
            Some(Tk::LBrack) => {
                let span = self.ts.peek_raw(0).map(|t| t.span);
                self.errors.push(ConfigError::new(span, format!("several layers go in parentheses: `{} (a, b)`", kw.text)));
                return None;
            }
            _ => match self.ts.next_raw() {
                Some(t) if matches!(t.kind, Tk::Ident | Tk::Dot) => names.push(self.is_name(t)?),
                other => {
                    let span = other.map(|t| t.span).or(Some(kw.span));
                    self.errors.push(
                        ConfigError::new(span, format!("expected a layer or group name after `{}`", kw.text))
                            .note(format!("several go in parentheses: `layer {} (a, b)`", kw.text)),
                    );
                    return None;
                }
            },
        }
        if names.is_empty() {
            self.errors.push(ConfigError::new(kw.span, format!("`{} ()` names no layers", kw.text)));
            return None;
        }
        Some(names)
    }

    /// Texts side by side are joined: `name "="`. A comma slot holds one
    /// value, so a join there is written in parentheses (`f(("a" b))`): a
    /// forgotten comma (`["a" "b"]`) can never join silently.
    pub(super) fn e_join(&mut self) -> Option<Expr> {
        let (calls, in_macro) = (self.ts.calls.len(), self.ts.in_macro());
        let (mut lhs, mut site) = self.e_join_operand()?;
        let mut joined = false;
        while self.joins_next() {
            let (rhs, rhs_site) = self.e_join_operand()?;
            let span = lhs.span.to(rhs.span);
            lhs = Expr { kind: ExprKind::Binary(BinOp::Join, Box::new(lhs), Box::new(rhs)), span };
            site = site.zip(rhs_site).map(|(a, b)| a.to(b));
            joined = true;
        }
        // Inside a macro's expansion its tokens point into its definition:
        // nothing at the use to edit.
        let site = site.filter(|_| !in_macro);
        if joined && self.ts.calls.len() != calls && site.is_none() {
            self.config.macro_joins.push(lhs.span);
        }
        if joined && self.in_slot {
            let at = |span: Span, offset: u32| Span { start: offset, end: offset, ..span };
            self.errors.push(
                ConfigError::new(site.unwrap_or(lhs.span), "values side by side here need parentheses: `(a b)` (a comma slot holds one value)")
                    .note("a forgotten comma reads the same way; write `a, b` for two values")
                    .fix(site.map_or(Vec::new(), |site| vec![(at(site, site.start), "(".into()), (at(site, site.end), ")".into())])),
            );
        }
        Some(lhs)
    }

    /// One joined value and where it is written: a macro call's own text
    /// (`@newline`), not its definition's, so the join can be edited there.
    fn e_join_operand(&mut self) -> Option<(Expr, Option<Span>)> {
        let calls = self.ts.calls.len();
        let start = self.ts.peek_raw(0).map(|token| token.span);
        let value = self.e_add()?;
        let site = start.and_then(|start| {
            let end = if value.span.file == start.file && value.span.end >= start.end {
                value.span.end
            } else {
                // It ends inside an expansion: at the last call written here.
                self.ts.calls[calls..].iter().rev().map(|(_, call)| *call).find(|call| call.file == start.file && call.start >= start.start)?.end
            };
            Some(Span { end, ..start })
        });
        Some((value, site))
    }

    /// Runs `read` with the comma-slot state `slot`, restoring it after.
    fn slotted<T>(&mut self, slot: bool, read: impl FnOnce(&mut Self) -> T) -> T {
        let outer = std::mem::replace(&mut self.in_slot, slot);
        let value = read(self);
        self.in_slot = outer;
        value
    }

    /// Does another joined value follow? The words that may follow an
    /// expression (`then`, `else`, `fix`), a rule-clause `{` and the end of the line
    /// (outside brackets) end it.
    fn joins_next(&mut self) -> bool {
        self.skip(self.expr_depth > 0, false);
        let Some(kind) = self.ts.peek_raw(0).map(|token| token.kind) else { return false };
        if kind == Tk::LBrace { return self.pipeline_marker_at(1); }
        self.ts.peek_raw(0).is_some_and(|t| match t.kind {
            Tk::Str | Tk::Num | Tk::Regex | Tk::LBrack | Tk::LParen | Tk::InvOpen => true,
            Tk::Ident => !ENDS_VALUE.contains(&&*t.text),
            _ => false,
        })
    }

    /// Whether word `t` (peeked) begins an expression of its own (`match x
    /// {`, `edit n {`) rather than naming a value: an operand follows it,
    /// apart from it. `match != null` and `edit.text` stay names.
    fn starts_keyword_expression(&mut self, t: &Token) -> bool {
        self.ts.peek_raw(1).is_some_and(|next| !t.touches(next) && match next.kind {
            Tk::Str | Tk::Num | Tk::LParen | Tk::LBrack | Tk::InvOpen => true,
            Tk::Ident => !ENDS_VALUE.contains(&&*next.text),
            _ => false,
        })
    }

    /// `match subject { value then a; (v1, v2) then b; else then c }` after
    /// `match`: the first arm one of whose values equals `subject`.
    fn match_arms(&mut self, start: Span) -> Option<Expr> {
        let subject = self.e_join()?;
        self.skip(false, true);
        self.expect(Tk::LBrace, "`{` after `match x`")?;
        self.arms(start, "match x { ... }", |p, t| {
            let values = if t.kind == Tk::LParen {
                p.ts.next_raw();
                p.comma_list(Tk::RParen, "`)`")?
            } else {
                vec![p.slotted(true, Self::e_join)?]
            };
            let equals = |value: Expr| {
                let span = value.span;
                Expr { kind: ExprKind::Binary(BinOp::Eq, Box::new(subject.clone()), Box::new(value)), span }
            };
            let condition = values.into_iter().map(equals).reduce(|a, b| {
                let span = a.span.to(b.span);
                Expr { kind: ExprKind::Binary(BinOp::Or, Box::new(a), Box::new(b)), span }
            });
            if condition.is_none() {
                p.errors.push(ConfigError::new(t.span, "`()` lists no values to match"));
            }
            condition
        })
    }

    /// `edit node { at span as text; each x in list { ... } }` after `edit`:
    /// the node's text with those spans (nodes or `{start, end}`, inside it,
    /// apart) replaced, as `splice` does.
    fn edit_block(&mut self, start: Span) -> Option<Expr> {
        let base = self.e_primary()?;
        self.skip(false, true);
        let open = self.expect(Tk::LBrace, "`{` after `edit node`")?;
        let depth = std::mem::replace(&mut self.expr_depth, 0);
        let step = self.pipe_step.take();
        let in_arms = std::mem::replace(&mut self.in_arms, false);
        let edits = self.slotted(false, |p| p.edit_parts(&open));
        self.expr_depth = depth;
        self.pipe_step = step;
        self.in_arms = in_arms;
        let edits = edits?;
        let span = start.to(self.ts.last_span.unwrap_or(start));
        let name = |text: &str| Name { text: text.into(), span };
        let node = |key: Option<&str>| Expr { kind: ExprKind::Var([Some("_edit_node"), key].into_iter().flatten().map(name).collect()), span };
        let text = Expr { kind: ExprKind::Call(name("str"), vec![node(None)]), span };
        let splice = Expr { kind: ExprKind::Call(name("splice"), vec![text, node(Some("offset")), edits]), span };
        let steps = vec![
            PipelineStep { label: None, stage: PipelineStage::Value(base), span },
            PipelineStep { label: None, stage: PipelineStage::Then(name("_edit_node"), splice), span },
        ];
        Some(Expr { kind: ExprKind::Pipeline(steps), span })
    }

    /// The parts of an `edit` block after `open`, up to its `}`: a list of
    /// `{start, end, text}` records and, for `each`, lists of them.
    fn edit_parts(&mut self, open: &Token) -> Option<Expr> {
        let mut parts = Vec::new();
        loop {
            self.skip(true, true);
            let Some(t) = self.ts.next_raw() else {
                self.errors.push(ConfigError::new(open.span, "unclosed `edit` block"));
                return None;
            };
            if t.kind == Tk::RBrace {
                break;
            }
            if t.is_ident("at") {
                let at = self.e_join()?;
                self.expect_kw("as")?;
                let text = self.expr()?;
                parts.push(span_edit(at, text));
            } else if t.is_ident("each") {
                let item = self.ident("a name for each item")?;
                if !self.word("in") {
                    self.error_here(format!("expected `in`: `each {} in <list> {{ ... }}`", item.text));
                    return None;
                }
                let list = self.e_join()?;
                self.skip(false, true);
                let brace = self.expect(Tk::LBrace, "`{` after `each x in list`")?;
                let inner = self.edit_parts(&brace)?;
                let span = t.span.to(inner.span);
                let lambda = Expr { kind: ExprKind::Lambda(vec![item], Box::new(inner)), span };
                parts.push(Expr { kind: ExprKind::Call(Name { text: "map".into(), span: t.span }, vec![list, lambda]), span });
            } else {
                self.errors.push(ConfigError::new(t.span, "expected `at <span> as <text>` or `each x in list { ... }` in an `edit` block"));
                return None;
            }
        }
        let span = open.span.to(self.ts.last_span.unwrap_or(open.span));
        Some(Expr { kind: ExprKind::List(parts), span })
    }

    fn e_add(&mut self) -> Option<Expr> {
        let sum = self.binary(&[(Tk::Plus, BinOp::Add), (Tk::Minus, BinOp::Sub)], Self::e_mul)?;
        self.only_numbers_add(&sum);
        Some(sum)
    }

    fn only_numbers_add(&mut self, e: &Expr) {
        if let ExprKind::Binary(BinOp::Add, a, b) = &e.kind {
            for side in [a, b] {
                if matches!(side.kind, ExprKind::Str(_) | ExprKind::Template(_) | ExprKind::List(_)) {
                    self.errors.push(
                        ConfigError::new(side.span, "`+` adds numbers").note("put values side by side to join them: `text \"!\"`"),
                    );
                }
            }
            self.only_numbers_add(a);
        }
    }

    /// One value without operators or joins (`100`, `"x"`, `-1`, `(a b)`).
    pub(super) fn operand(&mut self) -> Option<Expr> {
        self.e_unary()
    }

    /// `*`, `%`, and ` / `, which divides as `float_divide` does.
    fn e_mul(&mut self) -> Option<Expr> {
        let mut lhs = self.e_unary()?;
        while let Some(kind) = self.op_peek().filter(|kind| matches!(kind, Tk::Star | Tk::Percent | Tk::Slash)) {
            let op = self.spaced_op();
            let rhs = self.e_unary()?;
            let span = lhs.span.to(rhs.span);
            let (a, b) = (Box::new(lhs), Box::new(rhs));
            lhs = Expr { span, kind: match kind {
                Tk::Star => ExprKind::Binary(BinOp::Mul, a, b),
                Tk::Percent => ExprKind::Binary(BinOp::Rem, a, b),
                _ => ExprKind::Call(Name { text: "float_divide".into(), span: op.span }, vec![*a, *b]),
            } };
        }
        Some(lhs)
    }

    fn e_unary(&mut self) -> Option<Expr> {
        let t = self.operand_peek()?;
        let op = match t.kind {
            Tk::Bang => UnOp::Not,
            Tk::Minus => UnOp::Neg,
            _ => return self.e_primary(),
        };
        self.ts.next_raw();
        let inner = self.e_unary()?;
        let span = t.span.to(inner.span);
        Some(Expr { kind: ExprKind::Unary(op, Box::new(inner)), span })
    }

    /// `?.key`: reads through a value that may be null (null stays null),
    /// as `.key` still does everywhere. Consumes the glued `?`, leaving `.key`.
    fn safe_navigation(&mut self) -> Option<Token> {
        let question = self.ts.peek_raw(0)?.clone();
        let dot = self.ts.peek_raw(1)?.clone();
        let key = self.ts.peek_raw(2)?.clone();
        if question.kind != Tk::Question || dot.kind != Tk::Dot || key.kind != Tk::Ident || !question.touches(&dot) || !dot.touches(&key) {
            return None;
        }
        self.ts.next_raw();
        Some(question)
    }

    /// A primary, then `.key` reads into what it gives (`find(xs, x => ...).name`)
    /// and `.name(args)` calls on it (`first(xs).descendants(ts_call)`), as
    /// they do on a path.
    pub(super) fn e_primary(&mut self) -> Option<Expr> {
        let mut e = self.e_atom()?;
        loop {
            if self.ts.last_span.zip(self.ts.peek_raw(0)).is_some_and(|(last, q)| last.end == q.span.start) {
                self.safe_navigation();
            }
            // `xs[0]`, `r["key"]`: a `[` touching the value indexes it (a
            // spaced one starts the next value).
            let last = self.ts.last_span;
            if let Some(open) = self.ts.peek_raw(0).filter(|open| open.kind == Tk::LBrack && last.is_some_and(|last| last.end == open.span.start && last.file == open.span.file)).cloned() {
                self.ts.next_raw();
                self.expr_depth += 1;
                let key = self.slotted(true, Self::expr);
                self.skip(true, false);
                let closed = self.ts.peek_raw(0).is_some_and(|c| c.kind == Tk::RBrack);
                self.expr_depth -= 1;
                let key = key?;
                if !closed {
                    self.error_here("expected `]`");
                    return None;
                }
                self.ts.next_raw();
                let span = e.span.to(self.ts.last_span.unwrap_or(open.span));
                e = Expr { kind: ExprKind::Index(Box::new(e), Box::new(key)), span };
                continue;
            }
            let dot = self.ts.peek_raw(0).cloned();
            let key = self.ts.peek_raw(1).cloned();
            match (dot, key, self.ts.last_span) {
                (Some(d), Some(k), Some(last)) if d.kind == Tk::Dot && k.kind == Tk::Ident && last.end == d.span.start && d.touches(&k) => {
                    self.ts.next_raw();
                    self.ts.next_raw();
                    let name = Name { text: k.text.to_string(), span: k.span };
                    if let Some(paren) = self.ts.peek_raw(0).filter(|p| p.kind == Tk::LParen && k.touches(p)).cloned() {
                        self.ts.next_raw();
                        let args = self.comma_list(Tk::RParen, "`)`")?;
                        let span = e.span.to(self.ts.last_span.unwrap_or(paren.span));
                        e = Expr { kind: ExprKind::NodeCall(Box::new(e), name, args), span };
                        continue;
                    }
                    let span = e.span.to(k.span);
                    e = Expr { kind: ExprKind::Key(Box::new(e), name), span };
                }
                _ => break,
            }
        }
        Some(e)
    }

    fn e_atom(&mut self) -> Option<Expr> {
        let Some(t) = self.operand_peek() else {
            self.error_here("expected an expression, found end of file");
            return None;
        };
        let simple = |kind| Some(Expr { kind, span: t.span });
        match t.kind {
            Tk::Num => {
                self.ts.next_raw();
                simple(ExprKind::Num(t.text.parse().unwrap_or(0.0)))
            }
            Tk::Str => {
                self.ts.next_raw();
                self.template(&t)
            }
            // `/.../` in an expression is the regex source as text, for the
            // `re_*` functions: no string escaping needed.
            Tk::Regex => {
                self.ts.next_raw();
                simple(ExprKind::Str(t.text.to_string()))
            }
            Tk::LBrack => {
                self.ts.next_raw();
                let items = self.spread_list(Tk::RBrack, "`]`")?;
                let span = t.span.to(self.ts.last_span.unwrap_or(t.span));
                Some(spread_items(items, span))
            }
            Tk::LBrace => {
                self.ts.next_raw();
                self.skip(true, false);
                if self.pipeline_marker_at(0) {
                    self.pipeline(t)
                } else {
                    self.record(t)
                }
            }
            Tk::LParen | Tk::InvOpen => {
                self.ts.next_raw();
                let close = if t.kind == Tk::LParen { Tk::RParen } else { Tk::InvClose };
                self.expr_depth += 1;
                let inner = self.slotted(false, Self::expr);
                self.skip(true, false);
                let closed = self.ts.peek_raw(0).is_some_and(|c| c.kind == close);
                self.expr_depth -= 1;
                let inner = inner?;
                if !closed {
                    self.error_here("expected `)`");
                    return None;
                }
                let close = self.ts.next_raw().map(|c| c.span);
                // A written group spans its parentheses (edits around it keep
                // them whole).
                Some(match close.filter(|close| t.kind == Tk::LParen && close.file == t.span.file) {
                    Some(close) => Expr { span: t.span.to(close), ..inner },
                    None => inner,
                })
            }
            Tk::Ident => match &*t.text {
                "true" | "false" => {
                    self.ts.next_raw();
                    simple(ExprKind::Bool(&*t.text == "true"))
                }
                "null" => {
                    self.ts.next_raw();
                    simple(ExprKind::Null)
                }
                // Its braces close it, so it can stand as an operand: `a && when { ... }`.
                "when" if self.ts.peek_raw(1).is_some_and(|next| next.kind == Tk::LBrace) => {
                    self.ts.next_raw();
                    self.ts.next_raw();
                    self.when_arms(t.span)
                }
                "match" if self.starts_keyword_expression(&t) => {
                    self.ts.next_raw();
                    self.match_arms(t.span)
                }
                "edit" if self.starts_keyword_expression(&t) => {
                    self.ts.next_raw();
                    self.edit_block(t.span)
                }
                _ if self.ts.is_macro(&t.text) => {
                    self.ts.expand(&mut self.errors);
                    self.e_primary()
                }
                _ => self.path_or_call(t),
            },
            _ => {
                self.errors.push(ConfigError::new(t.span, format!("expected an expression, found {}", t.describe())));
                None
            }
        }
    }

    fn pipeline(&mut self, open: Token) -> Option<Expr> {
        // A pipeline has its own line boundaries even inside call brackets.
        let depth = std::mem::replace(&mut self.expr_depth, 0);
        let step = self.pipe_step.take();
        let in_arms = std::mem::replace(&mut self.in_arms, false);
        let parsed = self.slotted(false, |p| p.pipeline_steps(&open));
        self.expr_depth = depth;
        self.pipe_step = step;
        self.in_arms = in_arms;
        parsed.map(|steps| Expr {
            kind: ExprKind::Pipeline(steps),
            span: open.span.to(self.ts.last_span.unwrap_or(open.span)),
        })
    }

    fn pipeline_label(&mut self) -> Option<Name> {
        let name = self.ts.peek_raw(0)?.clone();
        if name.kind != Tk::Ident || !self.ts.peek_raw(1).is_some_and(|next| next.kind == Tk::Colon) {
            return None;
        }
        self.ts.next_raw();
        self.ts.next_raw();
        Some(Name { text: name.text.to_string(), span: name.span })
    }

    fn stage_params(&mut self) -> Option<Vec<Name>> {
        self.expect(Tk::LParen, "lambda parameters `(item)` or `(item, index)`")?;
        let mut params = Vec::new();
        loop {
            self.skip(false, false);
            match self.ts.next_raw() {
                Some(token) if token.kind == Tk::RParen => return Some(params),
                Some(token) if token.kind == Tk::Ident => {
                    params.push(Name { text: token.text.to_string(), span: token.span });
                    match self.ts.peek_raw(0).map(|token| token.kind) {
                        Some(Tk::Comma) => { self.ts.next_raw(); }
                        Some(Tk::RParen) => {}
                        _ => { self.error_here("expected `,` or `)` in stage parameters"); return None; }
                    }
                }
                other => {
                    self.errors.push(ConfigError::new(other.map(|token| token.span), "expected stage parameter names"));
                    return None;
                }
            }
        }
    }

    /// One pipeline step after its stage name `name` (and any label).
    fn pipeline_stage(&mut self, name: &Token, label: &mut Option<Name>) -> Option<PipelineStage> {
        if name.kind != Tk::Ident {
            self.errors.push(ConfigError::new(name.span, "expected `value` or a stage name in a pipeline"));
            return None;
        }
        Some(if name.is_ident("value") {
            if label.is_none() { *label = self.pipeline_label(); }
            PipelineStage::Value(self.expr()?)
        } else if name.is_ident("then") {
            let params = self.stage_params()?;
            if params.len() != 1 {
                self.errors.push(ConfigError::new(name.span, "`then` takes one parameter: `then (value) expression`"));
                return None;
            }
            PipelineStage::Then(params.into_iter().next().expect("one"), self.expr()?)
        } else {
            let function = Name { text: name.text.to_string(), span: name.span };
            let mut args = Vec::new();
            if dx_ir::expr::Each::named(&name.text).is_some() || name.is_ident("walk") {
                if dx_ir::expr::Each::named(&name.text).is_some_and(|(_, kind)| matches!(kind, dx_ir::expr::Each::Fold | dx_ir::expr::Each::Scan | dx_ir::expr::Each::Zip)) {
                    args.push(self.operand()?);
                }
                let paired_only = name.is_ident("zip") && self.step_ends();
                if !paired_only {
                    let params = self.stage_params()?;
                    let body = self.expr()?;
                    let span = name.span.to(body.span);
                    args.push(Expr { kind: ExprKind::Lambda(params, Box::new(body)), span });
                }
            } else {
                // `name(` written as a call: often a value continued from the
                // previous line, which a newline ends.
                let call_shaped = self.ts.peek_raw(0)
                    .is_some_and(|next| next.kind == Tk::LParen && next.span.start == name.span.end);
                while !self.step_ends() {
                    let Some(arg) = self.operand() else {
                        if call_shaped {
                            self.errors.push(ConfigError::new(name.span, format!(
                                "`{}(` at the start of a line begins a new pipeline step; keep a continued value on one line or name it",
                                name.text)));
                        }
                        return None;
                    };
                    args.push(arg);
                }
            }
            PipelineStage::Call(function, args)
        })
    }

    /// A step's arguments end at its line, block, `|>` or enclosing bracket.
    fn step_ends(&mut self) -> bool {
        self.ts.peek_raw(0).is_none_or(|token| matches!(token.kind,
            Tk::Newline | Tk::RBrace | Tk::PipeGt | Tk::RParen | Tk::RBrack | Tk::Comma | Tk::InvClose))
    }

    fn pipeline_steps(&mut self, open: &Token) -> Option<Vec<PipelineStep>> {
        let mut steps = Vec::new();
        let mut labels = std::collections::HashSet::new();
        loop {
            self.skip(true, false);
            let Some(token) = self.ts.peek_raw(0).cloned() else {
                self.errors.push(ConfigError::new(open.span, "unclosed pipeline"));
                return None;
            };
            if token.kind == Tk::RBrace {
                self.ts.next_raw();
                break;
            }
            let mut label = self.pipeline_label();
            let name = self.ts.next_raw()?;
            let stage = self.pipeline_stage(&name, &mut label)?;
            if steps.is_empty() && !matches!(stage, PipelineStage::Value(_)) {
                self.errors.push(ConfigError::new(open.span, "a pipeline starts with `value expression`"));
                return None;
            }
            if let Some(label) = &label {
                if !labels.insert(label.text.clone()) {
                    self.errors.push(ConfigError::new(label.span, format!("duplicate pipeline label `{}`", label.text)));
                    return None;
                }
            }
            let span = token.span.to(self.ts.last_span.unwrap_or(name.span));
            steps.push(PipelineStep { label, stage, span });
            match self.ts.peek_raw(0).map(|token| token.kind) {
                Some(Tk::Newline | Tk::RBrace) => {}
                None => { self.errors.push(ConfigError::new(open.span, "unclosed pipeline")); return None; }
                _ => { self.error_here("pipeline steps are separated by a newline or `;`"); return None; }
            }
        }
        if steps.is_empty() {
            self.errors.push(ConfigError::new(open.span, "a pipeline needs `value expression`"));
            return None;
        }
        Some(steps)
    }

    /// `{ key: value, ...other, ... }` after its `{`. Keys are names or
    /// strings; a spread's entries come in where it stands, later keys
    /// winning (`BinOp::Merge`).
    pub(super) fn record(&mut self, open: Token) -> Option<Expr> {
        self.expr_depth += 1;
        let mut entries: Vec<(Name, Expr)> = Vec::new();
        let mut pieces: Vec<Expr> = Vec::new();
        let result = loop {
            self.skip(true, false);
            if self.spread_mark().is_some() {
                let Some(value) = self.slotted(true, Self::expr) else { break None };
                if !entries.is_empty() {
                    let span = entries[0].0.span.to(entries[entries.len() - 1].1.span);
                    pieces.push(Expr { kind: ExprKind::Record(std::mem::take(&mut entries)), span });
                }
                pieces.push(value);
                self.skip(true, false);
                match self.ts.peek_raw(0).map(|c| c.kind) {
                    Some(Tk::Comma) => { self.ts.next_raw(); }
                    Some(Tk::RBrace) => {}
                    _ => {
                        self.error_here("expected `,` or `}`");
                        break None;
                    }
                }
                continue;
            }
            let key = match self.ts.next_raw() {
                Some(t) if t.kind == Tk::RBrace => break Some(()),
                Some(t) if t.kind == Tk::Ident => Name { text: t.text.to_string(), span: t.span },
                Some(t) if t.kind == Tk::Str => match decode_escapes(&t.text, t.span) {
                    Ok(text) => Name { text, span: t.span },
                    Err(e) => {
                        self.errors.push(e);
                        break None;
                    }
                },
                other => {
                    let span = other.map(|t| t.span).or(self.ts.last_span);
                    self.errors.push(ConfigError::new(span, "expected a key (`name:`) or `}` in a record"));
                    break None;
                }
            };
            if entries.iter().any(|(k, _)| k.text == key.text) {
                self.errors.push(ConfigError::new(key.span, format!("`{}` appears twice in this record", key.text)));
                break None;
            }
            self.skip(true, false);
            if !self.ts.peek_raw(0).is_some_and(|c| c.kind == Tk::Colon) {
                self.error_here(format!("expected `:` after `{}`", key.text));
                break None;
            }
            self.ts.next_raw();
            let Some(value) = self.slotted(true, Self::expr) else { break None };
            entries.push((key, value));
            self.skip(true, false);
            match self.ts.peek_raw(0).map(|c| c.kind) {
                Some(Tk::Comma) => {
                    self.ts.next_raw();
                }
                Some(Tk::RBrace) => {}
                _ => {
                    self.error_here("expected `,` or `}`");
                    break None;
                }
            }
        };
        self.expr_depth -= 1;
        result?;
        let span = open.span.to(self.ts.last_span.unwrap_or(open.span));
        if pieces.is_empty() {
            return Some(Expr { kind: ExprKind::Record(entries), span });
        }
        if !entries.is_empty() {
            let at = entries[0].0.span.to(entries[entries.len() - 1].1.span);
            pieces.push(Expr { kind: ExprKind::Record(entries), span: at });
        }
        let first = if pieces.len() == 1 { Expr { kind: ExprKind::Record(Vec::new()), span } } else { pieces.remove(0) };
        Some(pieces.into_iter().fold(first, |a, b| Expr { kind: ExprKind::Binary(BinOp::Merge, Box::new(a), Box::new(b)), span }))
    }

    /// The parameters of a lambda starting here, and how many tokens lead
    /// up to its body (through the `=>`).
    fn lambda_params(&mut self) -> Option<(Vec<Name>, usize)> {
        let name = |t: &Token| Name { text: t.text.to_string(), span: t.span };
        let first = self.ts.peek_raw(0)?.clone();
        if first.kind == Tk::Ident {
            return self.ts.peek_raw(1).is_some_and(|a| a.kind == Tk::Arrow).then(|| (vec![name(&first)], 2));
        }
        if first.kind != Tk::LParen {
            return None;
        }
        let mut params = Vec::new();
        let mut at = 1;
        loop {
            let t = self.ts.peek_raw(at)?.clone();
            if t.kind != Tk::Ident {
                return None;
            }
            params.push(name(&t));
            match self.ts.peek_raw(at + 1)?.kind {
                Tk::Comma => at += 2,
                Tk::RParen => break,
                _ => return None,
            }
        }
        self.ts.peek_raw(at + 2).is_some_and(|a| a.kind == Tk::Arrow).then_some((params, at + 3))
    }

    fn comma_list(&mut self, close: Tk, what: &str) -> Option<Vec<Expr>> {
        let items = self.comma_items(close, what, false)?;
        Some(items.into_iter().map(|item| item.value).collect())
    }

    /// A list literal's items after its `[`: values and `...x` spreads.
    fn spread_list(&mut self, close: Tk, what: &str) -> Option<Vec<Item>> {
        self.comma_items(close, what, true)
    }

    /// `...` starting an item (three dots touching each other and what
    /// follows): consumed.
    fn spread_mark(&mut self) -> Option<Span> {
        let dots: Vec<Token> = (0..4).map_while(|i| self.ts.peek_raw(i).cloned()).collect();
        let spread = dots.len() == 4 && dots[..3].iter().all(|d| d.kind == Tk::Dot) && dots.windows(2).all(|pair| pair[0].touches(&pair[1]));
        if !spread {
            return None;
        }
        for _ in 0..3 {
            self.ts.next_raw();
        }
        Some(dots[0].span.to(dots[2].span))
    }

    fn comma_items(&mut self, close: Tk, what: &str, spreads: bool) -> Option<Vec<Item>> {
        self.expr_depth += 1;
        let mut items = Vec::new();
        let result = loop {
            self.skip(true, false);
            if self.ts.peek_raw(0).is_some_and(|c| c.kind == close) {
                self.ts.next_raw();
                break Some(items);
            }
            let spread = self.spread_mark();
            if let Some(dots) = spread.filter(|_| !spreads) {
                self.errors.push(ConfigError::new(dots, "`...` spreads only into a list `[...xs]` or a record `{ ...r }`"));
                break None;
            }
            // `x => body` or `(a, b) => body`: a lambda, for functions that
            // take one; its body is an expression of its own.
            if let Some((params, skip)) = self.lambda_params().filter(|_| spread.is_none()) {
                let start = self.ts.peek_raw(0).map(|t| t.span).expect("peeked");
                for _ in 0..skip {
                    self.ts.next_raw();
                }
                match self.slotted(false, Self::expr) {
                    Some(body) => {
                        let span = start.to(body.span);
                        items.push(Item { spread: false, value: Expr { kind: ExprKind::Lambda(params, Box::new(body)), span } });
                    }
                    None => break None,
                }
            } else {
                match self.slotted(true, Self::expr) {
                    Some(value) => items.push(Item { spread: spread.is_some(), value }),
                    None => break None,
                }
            }
            self.skip(true, false);
            match self.ts.peek_raw(0).map(|c| c.kind) {
                Some(Tk::Comma) => {
                    self.ts.next_raw();
                }
                Some(k) if k == close => {}
                _ => {
                    self.error_here(format!("expected `,` or {what}"));
                    break None;
                }
            }
        };
        self.expr_depth -= 1;
        result
    }

    fn path_or_call(&mut self, first: Token) -> Option<Expr> {
        self.ts.next_raw();
        let mut path = vec![Name { text: first.text.to_string(), span: first.span }];
        let mut last = first.clone();
        loop {
            if self.ts.peek_raw(0).is_some_and(|q| last.touches(q)) {
                if let Some(question) = self.safe_navigation() { last = question; }
            }
            let dot = self.ts.peek_raw(0).cloned();
            let field = self.ts.peek_raw(1).cloned();
            match (dot, field) {
                (Some(d), Some(f)) if d.kind == Tk::Dot && f.kind == Tk::Ident && last.touches(&d) && d.touches(&f) => {
                    self.ts.next_raw();
                    self.ts.next_raw();
                    path.push(Name { text: f.text.to_string(), span: f.span });
                    last = f;
                }
                _ => break,
            }
        }
        let span = first.span.to(last.span);
        let paren = self.ts.peek_raw(0).cloned();
        if let Some(p) = paren.filter(|p| p.kind == Tk::LParen && last.touches(p)) {
            self.ts.next_raw();
            let args = self.comma_list(Tk::RParen, "`)`")?;
            let span = span.to(self.ts.last_span.unwrap_or(p.span));
            let name = path.pop().expect("one");
            if path.is_empty() {
                return Some(Expr { kind: ExprKind::Call(name, args), span });
            }
            let receiver = Expr { span: path[0].span.to(path[path.len() - 1].span), kind: ExprKind::Var(path) };
            return Some(Expr { kind: ExprKind::NodeCall(Box::new(receiver), name, args), span });
        }
        Some(Expr { kind: ExprKind::Var(path), span })
    }

    /// Splits a string literal into literal text and `{expr}` holes.
    fn template(&mut self, tok: &Token) -> Option<Expr> {
        let raw: &str = &tok.text;
        if !raw.contains('{') && !raw.contains('}') {
            return match decode_escapes(raw, tok.span) {
                Ok(s) => Some(Expr { kind: ExprKind::Str(s), span: tok.span }),
                Err(e) => {
                    self.errors.push(e);
                    None
                }
            };
        }
        let base = tok.span.start as usize + 1;
        // `"""` strings lose indentation, so their holes have no exact
        // position; errors inside them point at the whole string.
        let exact = (tok.span.end - tok.span.start) as usize == raw.len() + 2;
        let bytes = raw.as_bytes();
        let mut parts = Vec::new();
        let mut lit = String::new();
        let mut i = 0;
        let mut seg_start = 0;
        let flush = |lit: &mut String, parts: &mut Vec<TemplatePart>| {
            if !lit.is_empty() {
                parts.push(TemplatePart::Lit(std::mem::take(lit)));
            }
        };
        while i < bytes.len() {
            match bytes[i] {
                // `\u{...}` is an escape, not a hole.
                b'\\' if bytes.get(i + 1) == Some(&b'u') && bytes.get(i + 2) == Some(&b'{') => {
                    i = raw[i..].find('}').map_or(bytes.len(), |n| i + n + 1);
                }
                b'\\' => i += 2,
                b'{' if bytes.get(i + 1) == Some(&b'{') => {
                    lit.push_str(&self.decode_piece(&raw[seg_start..i], tok.span)?);
                    lit.push('{');
                    i += 2;
                    seg_start = i;
                }
                b'}' if bytes.get(i + 1) == Some(&b'}') => {
                    lit.push_str(&self.decode_piece(&raw[seg_start..i], tok.span)?);
                    lit.push('}');
                    i += 2;
                    seg_start = i;
                }
                b'{' => {
                    lit.push_str(&self.decode_piece(&raw[seg_start..i], tok.span)?);
                    let Some(close) = find_hole_end(bytes, i + 1) else {
                        self.errors.push(
                            ConfigError::new(tok.span, "unclosed `{` in string").note("write `{{` for a literal brace"),
                        );
                        return None;
                    };
                    flush(&mut lit, &mut parts);
                    let hole = &raw[i + 1..close];
                    let (span, hole_base) = if exact {
                        (Span::new(tok.span.file, base + i, base + close + 1), base + i + 1)
                    } else {
                        (tok.span, tok.span.start as usize)
                    };
                    // `{x?}`: absence prints as nothing, `{x ?? ""}`.
                    let optional = hole.trim_end().strip_suffix('?').filter(|rest| !rest.ends_with('?'));
                    let expr = self.hole(optional.unwrap_or(hole), hole_base, span)?;
                    let expr = match optional {
                        Some(_) => Expr { span: expr.span, kind: ExprKind::Nullish(Box::new(expr), Box::new(Expr { kind: ExprKind::Str(String::new()), span })) },
                        None => expr,
                    };
                    parts.push(TemplatePart::Expr(expr, hole.trim().to_string()));
                    i = close + 1;
                    seg_start = i;
                }
                b'}' => {
                    self.errors.push(ConfigError::new(tok.span, "unmatched `}` in string").note("write `}}` for a literal brace"));
                    return None;
                }
                _ => i += 1,
            }
        }
        lit.push_str(&self.decode_piece(&raw[seg_start..], tok.span)?);
        flush(&mut lit, &mut parts);
        Some(Expr { kind: ExprKind::Template(parts), span: tok.span })
    }

    fn decode_piece(&mut self, raw: &str, span: Span) -> Option<String> {
        match decode_escapes(raw, span) {
            Ok(s) => Some(s),
            Err(e) => {
                self.errors.push(e);
                None
            }
        }
    }

    /// Parses `{...}` content by splicing its tokens into the stream as an
    /// invisible group, so holes share macros with the rest of the file.
    fn hole(&mut self, text: &str, base: usize, span: Span) -> Option<Expr> {
        let mut tokens = lex(span.file, text, base, &mut self.errors);
        if tokens.is_empty() {
            self.errors.push(ConfigError::new(span, "empty `{}` in string"));
            return None;
        }
        // The closing marker gets a unique zero-width span so we can tell
        // whether parsing consumed the whole hole.
        let close_span = Span { start: span.end, ..span };
        tokens.insert(0, Token { kind: Tk::InvOpen, text: Rc::from(""), span });
        tokens.push(Token { kind: Tk::InvClose, text: Rc::from(""), span: close_span });
        self.ts.push_tokens(tokens);
        let expr = self.e_primary();
        if expr.is_none() || self.ts.last_span != Some(close_span) {
            // Drain whatever is left of the hole so parsing can continue.
            while self.ts.last_span != Some(close_span) {
                if self.ts.next_raw().is_none() {
                    break;
                }
            }
            if expr.is_some() {
                self.errors.push(ConfigError::new(span, "unexpected tokens in `{...}`"));
            }
            return None;
        }
        expr
    }
}

/// Finds the `}` closing a template hole, skipping nested braces and strings.
fn find_hole_end(bytes: &[u8], mut i: usize) -> Option<usize> {
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'{' => depth += 1,
            b'}' if depth == 0 => return Some(i),
            b'}' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    None
}
