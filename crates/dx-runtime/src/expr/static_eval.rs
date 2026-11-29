//! Value-only evaluation at compile time; unknown inputs stay runtime expressions.

use super::{eval_args, eval_binary, Builtin, CExpr, Value, MAX_CALL_DEPTH};
use crate::grammar::UserFn;
use std::cell::Cell;

const NEEDS_NODE: &str = "needs a node to evaluate";
const OUT_OF_STEPS: &str = "stopped: too many steps without finishing (an endless loop, or work that grows too fast with its input)";
const MAX_FN_VISITS: usize = 4096;
/// Steps a whole computation gains, once out, per byte the host's answers
/// brought it since: work growing with its input finishes, a loop taking
/// nothing in still stops.
const STEPS_PER_BYTE: u64 = 100;

pub(super) struct StaticEval<'a> {
    options: &'a [Value<'static>],
    functions: &'a [UserFn],
    remaining: Cell<usize>,
    /// Whether a function may call itself (up to `MAX_CALL_DEPTH` deep):
    /// a whole computation may, a constant folded at compile time never.
    recursive: bool,
    /// The functions it entered, by id.
    entered: std::cell::RefCell<Vec<u32>>,
    /// For a whole computation: the steps spent in each function's own body,
    /// by id, which running out of steps names.
    spent: Vec<Cell<u64>>,
    /// Why it stopped, once out of steps: every later step fails the same.
    stopped: std::cell::OnceCell<String>,
    /// For a whole computation: the host's bytes taken in when its budget
    /// last grew (`protocol::taken_in`).
    taken_in: Cell<u64>,
}

impl<'a> StaticEval<'a> {
    pub(super) fn new(options: &'a [Value<'static>], functions: &'a [UserFn]) -> Self {
        Self { options, functions, remaining: Cell::new(MAX_FN_VISITS), recursive: false, entered: Default::default(), spent: Vec::new(), stopped: Default::default(), taken_in: Cell::new(0) }
    }

    /// Takes one step; out of them, a whole computation first grows its
    /// budget by what it took in since it last did.
    fn step(&self) -> Result<(), String> {
        if let Some(stopped) = self.stopped.get() { return Err(stopped.clone()) }
        if self.remaining.get() == 0 && self.recursive {
            let taken_in = super::protocol::taken_in();
            let grown = (taken_in - self.taken_in.replace(taken_in)).saturating_mul(STEPS_PER_BYTE);
            self.remaining.set(usize::try_from(grown).unwrap_or(usize::MAX));
        }
        match self.remaining.get() {
            0 => Err(self.out_of_steps()),
            remaining => { self.remaining.set(remaining - 1); Ok(()) }
        }
    }

    /// Out of steps, with the functions that spent most of them.
    fn out_of_steps(&self) -> String {
        self.stopped.get_or_init(|| self.heaviest()).clone()
    }

    fn heaviest(&self) -> String {
        let mut heaviest: Vec<(u64, &str)> = self.spent.iter().zip(self.functions).map(|(steps, function)| (steps.get(), function.name.as_str())).filter(|(steps, _)| *steps > 0).collect();
        heaviest.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        let total: u64 = heaviest.iter().map(|(steps, _)| steps).sum::<u64>().max(1);
        let named: Vec<String> = heaviest.iter().take(3).map(|(steps, name)| format!("`{name}` {}%", steps * 100 / total)).collect();
        if named.is_empty() { OUT_OF_STEPS.to_owned() } else { format!("{OUT_OF_STEPS}; most in {}", named.join(", ")) }
    }

    /// The functions its evaluations entered: what a folded value depends on.
    pub(super) fn entered(self) -> Vec<u32> {
        self.entered.into_inner()
    }

    /// For a whole computation without a node (a `protocol` method, a
    /// server's document), not a constant folded at compile time: `steps`
    /// expression visits.
    pub(super) fn with_budget(functions: &'a [UserFn], steps: usize) -> Self {
        Self {
            options: &[], functions, remaining: Cell::new(steps), recursive: true, entered: Default::default(),
            spent: functions.iter().map(|_| Cell::new(0)).collect(), stopped: Default::default(), taken_in: Cell::new(super::protocol::taken_in()),
        }
    }

    pub(super) fn eval(&self, e: &CExpr) -> Result<Value<'static>, String> {
        Frame { owner: self, params: &[], calls: &[] }.eval(e)
    }
}

struct Frame<'a, 'b> {
    owner: &'b StaticEval<'a>,
    params: &'b [Option<Value<'static>>],
    calls: &'b [u32],
}

impl Frame<'_, '_> {
    fn eval(&self, e: &CExpr) -> Result<Value<'static>, String> {
        // Depth alone cannot bound acyclic functions that repeatedly call
        // shared bodies. All nested frames spend the same attempt's budget.
        if let Some(&function) = self.calls.last() {
            self.owner.step()?;
            if let Some(spent) = self.owner.spent.get(function as usize) { spent.set(spent.get() + 1) }
        }
        let eval = |e: &CExpr| self.eval(e);
        Ok(match e {
            CExpr::Const(v) => v.clone(),
            CExpr::Opt(i) => self.owner.options[*i].clone(),
            CExpr::Param(i) => self.params.get(*i as usize).and_then(Clone::clone)
                .ok_or_else(|| NEEDS_NODE.to_owned())?,
            CExpr::Hole(inner, _) => eval(inner)?,
            CExpr::Template(parts) => {
                let mut text = String::new();
                for part in parts { text.push_str(&eval(part)?.text()); }
                Value::from(text)
            }
            CExpr::List(items) => Value::List(items.iter().map(eval).collect::<Result<_, _>>()?),
            CExpr::Record(entries) => Value::Record(entries.iter()
                .map(|(key, value)| Ok((key.clone(), eval(value)?))).collect::<Result<_, String>>()?),
            CExpr::Key(base, key) => eval(base)?.key(key),
            CExpr::Member(base, key, _) => eval(base)?.key(key),
            CExpr::Path(base, keys, _) => keys.iter().fold(eval(base)?, |value, key| value.key(key)),
            CExpr::Call(function, args) => eval_args(args, eval, |args| (function.call)(args))?,
            CExpr::Not(inner) => Value::Bool(!eval(inner)?.truthy()),
            CExpr::Neg(inner) => Value::Num(-eval(inner)?.num()?),
            CExpr::If(condition, yes, no) => {
                eval(if eval(condition)?.truthy() { yes } else { no })?
            }
            CExpr::Binary(op, left, right) => eval_binary(*op, left, right, eval)?,
            CExpr::Nullish(left, right) => match eval(left)? {
                Value::Null => eval(right)?,
                value => value,
            },
            CExpr::NonEmpty(inner) => eval(inner)?.nonempty(),
            CExpr::Bind(value, _, body) => {
                let mut params = self.params.to_vec();
                params.push(Some(eval(value)?));
                Frame { params: &params, ..*self }.eval(body)?
            }
            CExpr::Each(stage) => {
                let input = eval(&stage.input)?;
                let args = stage.args.iter().map(eval).collect::<Result<Vec<_>, _>>()?;
                super::pipeline::run(stage.kind, &input, &args, stage.arity, |bindings| {
                    let mut params = self.params.to_vec();
                    params.extend(bindings.iter().cloned().map(Some));
                    Frame { params: &params, ..*self }.eval(&stage.body)
                })?
            }
            CExpr::UserCall(id, args) => {
                // Do not unfold recursion or invent a compile-time failure for it.
                let name = || self.owner.functions.get(*id as usize).map_or("a function", |f| f.name.as_str()).to_owned();
                if self.calls.len() >= MAX_CALL_DEPTH as usize {
                    return Err(format!("stopped: `{}` nests calls more than {MAX_CALL_DEPTH} deep", name()));
                }
                if !self.owner.recursive && self.calls.contains(id) {
                    return Err(format!("{NEEDS_NODE}: `{}` calls itself", name()));
                }
                let Some(body) = self.owner.functions.get(*id as usize).and_then(|f| f.body.get()) else {
                    return Err(NEEDS_NODE.into());
                };
                self.owner.entered.borrow_mut().push(*id);
                let params = args.iter().map(|arg| match arg {
                    // These unknown values are safe to discard if the body never reads
                    // them. Other arguments must evaluate: calls are eager even when
                    // a parameter is unused (errors, debug output and recorded reads).
                    CExpr::Builtin(Builtin::Node) => Ok(None),
                    CExpr::Param(i) => self.params.get(*i as usize).cloned()
                        .ok_or_else(|| NEEDS_NODE.to_owned()),
                    _ => eval(arg).map(Some),
                }).collect::<Result<Vec<_>, String>>()?;
                let mut calls = self.calls.to_vec();
                calls.push(*id);
                Frame { params: &params, calls: &calls, owner: self.owner }.eval(body)?
            }
            _ => return Err(NEEDS_NODE.into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::StaticEval;
    use crate::config::ast::{Expr, ExprKind};
    use crate::config::source::{FileId, Span};
    use crate::expr::pipeline::Stage;
    use crate::expr::protocol::{install, Host};
    use crate::expr::{functions, CExpr, Each, Value};
    use crate::grammar::UserFn;

    struct Reads;
    impl Host for Reads {
        fn map_file(&mut self, _: &str, _: &str) -> Result<Value<'static>, String> { Err("no".into()) }
        fn config_identity(&mut self, _: &str) -> Result<Value<'static>, String> { Err("no".into()) }
        fn config_files(&mut self, _: &str) -> Result<Value<'static>, String> { Err("no".into()) }
        fn read_text(&mut self, _: &str) -> Result<Value<'static>, String> { Ok(Value::from("text")) }
    }

    /// `fn each(items) = map(items, _ => body)` on 1000 items, given 100 steps.
    fn each(body: CExpr) -> Result<Value<'static>, String> {
        let source = std::sync::Arc::new(Expr { kind: ExprKind::Null, span: Span::new(FileId(0), 0, 0) });
        let function = UserFn { name: "each".into(), arity: 1, body: Default::default(), source };
        function.body.set(CExpr::Each(Box::new(Stage { kind: Each::Map, depth: 0, arity: 1, input: CExpr::Param(0), args: vec![], body }))).expect("fresh body");
        let items = Value::list((0..1000).map(|n| Value::Num(f64::from(n))).collect());
        StaticEval::with_budget(&[function], 100).eval(&CExpr::UserCall(0, vec![CExpr::Const(items)]))
    }

    #[test]
    fn a_computation_out_of_steps_goes_on_only_with_what_it_took_in() {
        let _host = install(Box::new(Reads));
        let read = functions::lookup("read_text").expect("read_text");
        assert!(each(CExpr::Call(read, vec![CExpr::Const(Value::from("f"))])).is_ok());
        let idle = each(CExpr::Const(Value::from("f"))).expect_err("no input");
        assert!(idle.contains("too many steps"), "{idle}");
    }
}
