use dx_ir::value::Value;
use crate::names::question::{Known, Leaf, ScopeRef, Target};
use crate::semantic::Semantic;
use crate::modules::queries::ClassAnswers;

use super::QueryFunction;

pub(super) static FUNCTIONS: &[QueryFunction] = &[
    QueryFunction { name: "name_classes", arity: 4, call: classes },
    QueryFunction { name: "module_exports", arity: 2, call: exports },
    QueryFunction { name: "program_option", arity: 2, call: program_option },
    QueryFunction { name: "program_directory", arity: 1, call: program_directory },
    QueryFunction { name: "module_importers", arity: 4, call: module_importers },
    QueryFunction { name: "module_export_users", arity: 4, call: module_export_users },
    QueryFunction { name: "module_file", arity: 2, call: module_file },
];

/// A question to the import graph: the file module it asks about and its
/// two glob lists.
struct GraphQuestion {
    module: ScopeRef,
    stop: Box<[Box<str>]>,
    ignore: Box<[Box<str>]>,
}

/// Reads `[source, stop, ignore]`: a `null` source asks about `at`'s own
/// file, a specifier about the module it resolves to from there, like
/// `module_exports`. `Yes(None)` when it names no file module (unresolved,
/// or an ambient `declare module`).
fn graph_question(semantic: &Semantic<'_>, at: Leaf, args: &[Value<'static>]) -> Known<Option<GraphQuestion>> {
    let globs = |value: &Value<'static>| match value {
        Value::List(items) => items.iter().map(|item| match item {
            Value::Str(glob) => Some(Box::<str>::from(&**glob)),
            _ => None,
        }).collect::<Option<Box<[Box<str>]>>>(),
        _ => None,
    };
    let [source, stop, ignore] = args else { return Known::Unknown };
    let (Some(stop), Some(ignore)) = (globs(stop), globs(ignore)) else { return Known::Unknown };
    let module = match source {
        Value::Null => match at.target {
            Target::Node(node) => ScopeRef { file: node.file, scope: 0 },
            Target::Scope(scope) => ScopeRef { file: scope.file, scope: 0 },
            _ => return Known::Unknown,
        },
        Value::Str(source) => match semantic.world.module(at, source, semantic) {
            Known::Yes(Some(scope)) if scope.scope == 0 => scope,
            Known::Yes(_) => return Known::Yes(None),
            Known::Unknown => return Known::Unknown,
        },
        Value::Record(_) => match super::handles::site_of(source) {
            Some((file, _)) => ScopeRef { file, scope: 0 },
            None => return Known::Yes(None),
        },
        _ => return Known::Unknown,
    };
    Known::Yes(Some(GraphQuestion { module, stop, ignore }))
}

fn module_importers(semantic: &Semantic<'_>, at: Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    match graph_question(semantic, at, args) {
        Known::Yes(Some(question)) => semantic.world.module_importers(at, question.module, question.stop, question.ignore, semantic),
        Known::Yes(None) => Known::Yes(Value::Null),
        Known::Unknown => Known::Unknown,
    }
}

fn module_export_users(semantic: &Semantic<'_>, at: Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    match graph_question(semantic, at, args) {
        Known::Yes(Some(question)) => semantic.world.module_export_users(at, question.module, question.stop, question.ignore, semantic),
        Known::Yes(None) => Known::Yes(Value::Null),
        Known::Unknown => Known::Unknown,
    }
}

/// `{file, offset: 0, end: 0}` for the file a module `specifier` resolves to
/// from `at`, or null when unresolved or ambient.
fn module_file(semantic: &Semantic<'_>, at: Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    let [Value::Str(source)] = args else { return Known::Yes(Value::Null) };
    match semantic.world.module(at, source, semantic) {
        Known::Yes(Some(scope)) if scope.scope == 0 => match semantic.world.path(scope.file) {
            Some(path) => Known::Yes(Value::record(vec![
                ("file".into(), Value::from(path.to_string_lossy().replace('\\', "/"))),
                ("offset".into(), Value::Num(0.0)),
                ("end".into(), Value::Num(0.0)),
            ])),
            None => Known::Unknown,
        },
        Known::Yes(_) => Known::Yes(Value::Null),
        Known::Unknown => Known::Unknown,
    }
}

fn program_option(semantic: &Semantic<'_>, at: Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    let [Value::Str(name)] = args else { return Known::Unknown };
    semantic.world.program_option(at, name, semantic)
}

fn program_directory(semantic: &Semantic<'_>, at: Leaf, _: &[Value<'static>]) -> Known<Value<'static>> {
    semantic.world.program_directory(at, semantic)
}

fn classes(semantic: &Semantic<'_>, at: Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    let Target::Node(node) = at.target else { return Known::Unknown };
    let [Value::Str(name), source, filter] = args else { return Known::Unknown };
    let mask = match filter {
        Value::Null => class_mask(semantic),
        Value::List(classes) => {
            let mut mask = 0;
            for class in &**classes {
                let Value::Str(class) = class else { return Known::Unknown };
                let Some(bit) = semantic.tables.vocabulary.declaration_classes.iter().position(|name| name == &**class)
                    else { return Known::Unknown };
                mask |= 1u64 << bit;
            }
            mask
        }
        _ => return Known::Unknown,
    };
    match source {
        Value::Null => class_answers(semantic, semantic.modules().binding_classes(node, name, mask), mask),
        Value::Str(source) => match semantic.world.module(at, source, semantic) {
            Known::Yes(Some(scope)) => class_answers(semantic, semantic.modules().export_classes(scope, name, mask), mask),
            _ => Known::Unknown,
        },
        _ => Known::Unknown,
    }
}

fn exports(semantic: &Semantic<'_>, at: Leaf, args: &[Value<'static>]) -> Known<Value<'static>> {
    let [Value::Str(source)] = args else { return Known::Unknown };
    let Known::Yes(Some(scope)) = semantic.world.module(at, source, semantic) else { return Known::Unknown };
    let Known::Yes(names) = semantic.modules().export_names(scope) else { return Known::Unknown };
    let mut rows = Vec::with_capacity(names.len());
    for name in names {
        let mask = class_mask(semantic);
        let Known::Yes(classes) = class_answers(semantic, semantic.modules().export_classes(scope, &name, mask), mask) else { return Known::Unknown };
        if let Value::Record(answers) = &classes {
            if answers.iter().all(|(_, value)| matches!(value, Value::Bool(false))) { continue }
        }
        rows.push(Value::record(vec![
            ("name".into(), Value::text_copy(&name)),
            ("classes".into(), classes),
        ]));
    }
    Known::Yes(Value::list(rows))
}

fn class_mask(semantic: &Semantic<'_>) -> u64 {
    let count = semantic.tables.vocabulary.declaration_classes.len();
    if count == 64 { u64::MAX } else { (1u64 << count) - 1 }
}

fn class_answers(semantic: &Semantic<'_>, classes: ClassAnswers, mask: u64) -> Known<Value<'static>> {
    let mut answers = Vec::new();
    for (bit, name) in semantic.tables.vocabulary.declaration_classes.iter().enumerate() {
        let class = 1u64 << bit;
        if mask & class == 0 { continue }
        let value = if classes.known & class == 0 { Value::Null } else { Value::Bool(classes.present & class != 0) };
        if semantic.question.budget.exhausted() { return Known::Unknown }
        answers.push((name.clone().into(), value));
    }
    Known::Yes(Value::record(answers))
}
