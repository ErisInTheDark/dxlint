//! Declared parsers (`parser ... in ...`, `extend parser`): their config
//! declarations reach the compiled parser. Moved out of `dx-config` because
//! compiling them needs the grammar crate.

use dx_config::source::Disk;
use crate::syntax::{CompiledParser, Context, Registration};

/// A ruler, not a check: with `DXLINT_TREE_LIST` naming a file of paths,
/// prints each one's TypeScript parse (nodes, tokens, trivia) as a hash, so
/// two builds' trees can be compared file by file
/// (scratch/tasks/map-speed/treehash.ps1).
#[test]
#[ignore]
fn tree_hashes_from_env() {
    let Some(list) = std::env::var_os("DXLINT_TREE_LIST") else { return };
    let loaded = dx_config::load_text("ruler", "import .ts\n", &Disk);
    let declaration = loaded.config.parsers.iter().find(|parser| parser.name.text == "ts").expect("std's ts parser");
    let parser = CompiledParser::compile(&declaration.definition).expect("compiles");
    // Kinds by name, so a node kind added to the grammar shifts no hashes.
    let registration = Registration {
        matchers: parser.nodes().iter().map(|node| dx_core::reads::hash_bytes(node.name.as_bytes()) as u32).collect(),
        labels: parser.nodes().iter().map(|node| (0..node.fields.len() as u16).collect()).collect(),
        text_matcher: crate::TEXT,
    };
    let paths = dx_core::reads::read_unrecorded(std::path::Path::new(&list)).0.expect("list");
    for path in paths.lines().filter(|line| !line.is_empty()) {
        let text = dx_core::reads::read_unrecorded(std::path::Path::new(path)).0.expect("readable");
        match parser.parse_root(&text, Context::default(), &registration) {
            Ok(parsed) => {
                let shape = format!("{} {:?} {:?} {:?}", parsed.root, parsed.nodes, parsed.tokens, parsed.trivia);
                println!("{path} {:016x}", dx_core::reads::hash_bytes(shape.as_bytes()));
            }
            Err(_) => println!("{path} error"),
        }
    }
}

#[test]
fn production_references_can_be_followed_by_grouped_sequences() {
    let loaded = dx_config::load_text("grammar", r#"
        parser toy in js {
            token word /[a-z]+/
            trivia /\s+/
            line_break /[\r\n]/
            goal code { word }
            node root { value: text+ }
            production part = word
            root entry = emit(root, value:part (value:part) end)
        }
    "#, &Disk);
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    let parser = CompiledParser::compile(&loaded.config.parsers[0].definition).unwrap();
    let parsed = parser.parse_root("a b", Context::default(), &Registration {
        matchers: vec![10], labels: vec![vec![7]], text_matcher: crate::TEXT,
    }).unwrap();
    let root = &parsed.nodes[parsed.root as usize];
    let values: Vec<_> = root.children.iter().map(|edge| {
        let child = &parsed.nodes[edge.node as usize];
        &"a b"[child.start as usize..child.end as usize]
    }).collect();
    assert_eq!(values, vec!["a", "b"]);
}

/// `extend parser`: `|=` adds an alternative tried before a production's
/// own, `override production` replaces one; a node's production keeps
/// building its node.
#[test]
fn extensions_change_what_a_declared_parser_reads() {
    let base = r#"
        parser toy in js {
            token word /[a-z]+/
            token plus /\+/
            token star /\*/
            trivia /\s+/
            line_break /[\r\n]/
            goal code { word plus star }
            node root { value: item* }
            node item { name: text }
            production item = name:"a"
            production joiner = "+"
            root entry = emit(root, value:item (joiner value:item)* end)
        }
    "#;
    // `in_files`: whether the file matches the extension's `files` globs.
    let parse_in = |extension: &str, text: &str, in_files: bool| {
        let loaded = dx_config::load_text("grammar", &format!("{base}{extension}"), &Disk);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        let declaration = &loaded.config.parsers[0];
        let parser = CompiledParser::compile(&declaration.definition).unwrap();
        let mut context = Context::default();
        for (flag, _) in declaration.file_flags.iter().filter(|_| in_files) {
            context.flags |= 1 << parser.flags().iter().position(|known| known == flag).unwrap();
        }
        parser.parse_root(text, context, &Registration {
            matchers: vec![10, 11], labels: vec![vec![1], vec![2]], text_matcher: crate::TEXT,
        }).map(|parsed| parsed.nodes[parsed.root as usize].children.len())
    };
    let parse = |extension: &str, text: &str| parse_in(extension, text, false);
    assert!(parse("", "a + b").is_err());
    assert_eq!(parse("extend parser toy {\n production item |= name:\"b\"\n}", "a + b"), Ok(2));
    // Where both would match, the addition wins; where it fails partway, the own reads.
    let overlapping = "extend parser toy {\n production item |= name:\"a\" \"a\"\n}";
    assert_eq!(parse(overlapping, "a a"), Ok(1));
    assert_eq!(parse(overlapping, "a + a"), Ok(2));
    assert!(parse("extend parser toy {\n override production joiner = \"*\"\n}", "a + a").is_err());
    assert_eq!(parse("extend parser toy {\n override production joiner = \"*\"\n}", "a * a"), Ok(2));
    // `files`: the edits hold only where the globs match.
    let scoped = "extend parser toy {\n files \"*.x\"\n production item |= name:\"b\"\n override production joiner = \"*\"\n}";
    assert_eq!(parse_in(scoped, "a * b", true), Ok(2));
    assert!(parse_in(scoped, "a * b", false).is_err());
    assert_eq!(parse_in(scoped, "a + a", false), Ok(2));
    assert!(parse_in(scoped, "a + a", true).is_err());
    for wrong in ["extend parser none {\n}", "extend parser toy {\n production item = \"b\"\n}",
        "extend parser toy {\n production missing |= \"b\"\n}", "extend parser toy {\n override production missing = \"b\"\n}"] {
        assert!(!dx_config::load_text("grammar", &format!("{base}{wrong}"), &Disk).errors.is_empty(), "{wrong}");
    }
    // A misspelt name is one error at the extension, never a broken parser.
    let misspelt = dx_config::load_text("grammar", &format!("{base}extend parser toy {{\n production item |= nmae\n}}"), &Disk);
    assert_eq!(misspelt.errors.len(), 1, "{:?}", misspelt.errors);
    assert!(CompiledParser::compile(&misspelt.config.parsers[0].definition).is_ok());
}

/// `recover` lists: a text that does not parse reads on past each region
/// its list's item cannot read, as one error node; a text that parses
/// never notices them.
#[test]
fn recover_lists_skip_what_they_cannot_read_and_carry_on() {
    let loaded = dx_config::load_text("grammar", r#"
        parser toy in js {
            token word /[a-z]+/
            token punctuation /[(){};]/
            trivia /\s+/
            line_break /[\r\n]/
            goal code { word punctuation }
            pair "(" ")"
            pair "{" "}"
            node toy_root { body: statement | toy_error* }
            node toy_call { name: text, argument?: text* }
            node toy_block { body: statement | toy_error* }
            node toy_error {}
            production statement = toy_block | toy_call
            production toy_call = name:word "(" cut argument:word* ")" ";"
            production toy_block = "{" cut body:recover(statement, before("}"), toy_error) "}"
            root toy_root = body:recover(statement, toy_error) end
        }
    "#, &Disk);
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    let parser = CompiledParser::compile(&loaded.config.parsers[0].definition).unwrap();
    let registration = Registration {
        matchers: (0..parser.nodes().len() as u32).collect(),
        labels: parser.nodes().iter().map(|node| (0..node.fields.len() as u16).collect()).collect(),
        text_matcher: crate::TEXT,
    };
    // Each node's kind and text, outermost first at each start.
    let shape = |text: &str, parsed: &crate::syntax::Parsed| {
        let mut nodes: Vec<_> = parsed.nodes.iter().filter(|node| node.matcher != crate::TEXT).collect();
        nodes.sort_by_key(|node| (node.start, std::cmp::Reverse(node.end)));
        nodes.iter().map(|node| format!("{} {}", parser.nodes()[node.matcher as usize].name, &text[node.start as usize..node.end as usize])).collect::<Vec<_>>()
    };
    let recovered = |text: &str| {
        assert!(parser.parse_root(text, Context::default(), &registration).is_err(), "{text}");
        let parsed = parser.parse_recovering(text, Context::default(), &registration).unwrap();
        let errors: Vec<_> = shape(text, &parsed).into_iter().filter(|node| node.starts_with("toy_error")).collect();
        (errors, shape(text, &parsed), parsed.broken)
    };

    let valid = "f(a);\n{ g(); }\n";
    let strict = parser.parse_root(valid, Context::default(), &registration).unwrap();
    let lenient = parser.parse_recovering(valid, Context::default(), &registration).unwrap();
    assert_eq!((shape(valid, &strict), lenient.broken.len()), (shape(valid, &lenient), 0));

    // A half-typed call: the next line no deeper gives up on its `(`.
    let (errors, nodes, broken) = recovered("f(a;\ng();\n");
    assert_eq!(errors, ["toy_error f(a;"]);
    assert!(nodes.contains(&"toy_call g();".to_owned()), "{nodes:?}");
    assert_eq!((broken[0].start, broken[0].end, broken[0].offset), (0, 4, 3));
    assert!(broken[0].expected.contains(&")".to_owned()), "{:?}", broken[0].expected);

    // Inside a block: the block's own `}` ends the region and the block.
    let (errors, nodes, _) = recovered("{ f(; }\ng();\n");
    assert_eq!(errors, ["toy_error f(;"]);
    assert!(nodes.contains(&"toy_block { f(; }".to_owned()) && nodes.contains(&"toy_call g();".to_owned()), "{nodes:?}");

    // What no item can start with, and a deeper line inside open brackets.
    let (errors, _, broken) = recovered(") ;\nf(a,\n  b);\ng();\n");
    assert_eq!(errors, ["toy_error ) ;", "toy_error f(a,\n  b);"]);
    assert_eq!(broken.len(), 2);

    // A block never closed is one region up to the end of the text.
    let (errors, _, _) = recovered("g();\n{ f();\n");
    assert_eq!(errors, ["toy_error { f();"]);
}

#[test]
fn constructor_names_cannot_be_declared_as_productions() {
    let loaded = dx_config::load_text("grammar", r#"
        parser toy in js {
            token word /[a-z]+/
            line_break /[\r\n]/
            goal code { word }
            node root {}
            production emit = word
            root entry = emit(root, word end)
        }
    "#, &Disk);
    assert!(!loaded.errors.is_empty());
}

#[test]
fn whitespace_does_not_turn_a_production_reference_into_a_constructor() {
    let loaded = dx_config::load_text("grammar", r#"
        parser toy in js {
            token word /[a-z]+/
            line_break /[\r\n]/
            goal code { word }
            node root {}
            root entry = emit (root, word end)
        }
    "#, &Disk);
    assert!(!loaded.errors.is_empty() ||
        CompiledParser::compile(&loaded.config.parsers[0].definition).is_err());
}

#[test]
fn private_headers_can_move_through_inline_nodes_in_declared_grammars() {
    let loaded = dx_config::load_text("grammar", r#"
        parser toy in js {
            token word /[a-z]+/
            token plus /\+/
            line_break /[\r\n]/
            goal code { word plus }
            node root { value: pair }
            node pair { header?: pair, value?: text }
            root entry = emit(root, scope(saved, emit(pair, word),
                "+" value:emit(pair, header:reuse(saved) value:word)) end)
        }
    "#, &Disk);
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    let parser = CompiledParser::compile(&loaded.config.parsers[0].definition).unwrap();
    let parsed = parser.parse_root("a+b", Context::default(), &Registration {
        matchers: vec![10, 11], labels: vec![vec![1], vec![2, 3]], text_matcher: crate::TEXT,
    }).unwrap();
    let root = &parsed.nodes[parsed.root as usize];
    let pair = &parsed.nodes[root.children[0].node as usize];
    let header = &parsed.nodes[pair.children[0].node as usize];
    assert_eq!((pair.start, pair.end), (0, 3));
    assert_eq!((header.start, header.end), (0, 1));
    assert_eq!(parsed.tokens.len(), 3);
}

#[test]
fn declared_literals_consume_punctuation_without_publishing_field_values() {
    let loaded = dx_config::load_text("grammar", r#"
        parser toy in js {
            token word /[a-z]+/
            token plus /\+/
            trivia /\s+/
            line_break /[\r\n]/
            goal code { word plus }
            node root { value: text* }
            root entry = emit(root, value:word "+" value:word end)
        }
    "#, &Disk);
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    let parser = CompiledParser::compile(&loaded.config.parsers[0].definition).unwrap();
    let parsed = parser.parse_root("a + b", Context::default(), &Registration {
        matchers: vec![10], labels: vec![vec![7]], text_matcher: crate::TEXT,
    }).unwrap();
    let root = &parsed.nodes[parsed.root as usize];
    assert_eq!(root.children.len(), 2);
    assert_eq!(parsed.tokens.len(), 3);
    let values: Vec<_> = root.children.iter().map(|edge| {
        let child = &parsed.nodes[edge.node as usize];
        &"a + b"[child.start as usize..child.end as usize]
    }).collect();
    assert_eq!(values, vec!["a", "b"]);
}

#[test]
fn declared_precedence_uses_the_same_structured_parser_as_programmatic_grammars() {
    let loaded = dx_config::load_text("grammar", r#"
        parser toy in js {
            token word /[a-z]+/
            token plus /\+/
            token multiply /\*/
            trivia /\s+/
            line_break /[\r\n]/
            goal code { word plus multiply }
            node root { value: expression }
            node binary { left: expression, operator: text, right: expression }
            node identifier {}
            production expression precedence emit(identifier, word) {
                left 1 operator:"+" => binary(left, operator, right)
                left 2 operator:"*" => binary(left, operator, right)
            }
            root entry = emit(root, value:expression end)
        }
    "#, &Disk);
    assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
    let parser = CompiledParser::compile(&loaded.config.parsers[0].definition).unwrap();
    let text = "a+b*c";
    let parsed = parser.parse_root(text, Context::default(), &Registration {
        matchers: vec![10, 11, 12], labels: vec![vec![1], vec![2, 3, 4], vec![]], text_matcher: crate::TEXT,
    }).unwrap();
    let expression = &parsed.nodes[parsed.nodes[parsed.root as usize].children[0].node as usize];
    let right = &parsed.nodes[expression.children.iter().find(|edge| edge.label == 4).unwrap().node as usize];
    assert_eq!(&text[right.start as usize..right.end as usize], "b*c");
}

/// `production x |= { rows }` adds operators to a precedence production's
/// table, binding as its own rows do, held only where `files` matches.
#[test]
fn extensions_add_rows_to_a_precedence_table() {
    let base = r#"
        parser toy in js {
            token word /[a-z]+/
            token plus /\+/
            token multiply /\*/
            trivia /\s+/
            line_break /[\r\n]/
            goal code { word plus multiply }
            node root { value: expression }
            node binary { left: expression, operator: text, right: expression }
            node identifier {}
            production expression precedence emit(identifier, word) {
                left 1 operator:"+" => binary(left, operator, right)
            }
            production plain = word
            root entry = emit(root, value:expression end)
        }
    "#;
    // The text of the root expression's right operand, or None when it doesn't parse.
    let right_of = |extension: &str, text: &str, in_files: bool| {
        let loaded = dx_config::load_text("grammar", &format!("{base}{extension}"), &Disk);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        let declaration = &loaded.config.parsers[0];
        let parser = CompiledParser::compile(&declaration.definition).unwrap();
        let mut context = Context::default();
        for (flag, _) in declaration.file_flags.iter().filter(|_| in_files) {
            context.flags |= 1 << parser.flags().iter().position(|known| known == flag).unwrap();
        }
        let parsed = parser.parse_root(text, context, &Registration {
            matchers: vec![10, 11, 12], labels: vec![vec![1], vec![2, 3, 4], vec![]], text_matcher: crate::TEXT,
        }).ok()?;
        let expression = &parsed.nodes[parsed.nodes[parsed.root as usize].children[0].node as usize];
        let right = &parsed.nodes[expression.children.iter().find(|edge| edge.label == 4)?.node as usize];
        Some(text[right.start as usize..right.end as usize].to_owned())
    };
    let rows = "extend parser toy {\n production expression |= {\n  left 2 operator:\"*\" => binary(left, operator, right)\n }\n}";
    assert_eq!(right_of("", "a+b*c", false), None);
    assert_eq!(right_of(rows, "a+b*c", false).as_deref(), Some("b*c"));
    let scoped = "extend parser toy {\n files \"*.x\"\n production expression |= {\n  left 2 operator:\"*\" => binary(left, operator, right)\n }\n}";
    assert_eq!(right_of(scoped, "a+b*c", true).as_deref(), Some("b*c"));
    assert_eq!(right_of(scoped, "a+b*c", false), None);
    assert_eq!(right_of(scoped, "a+b", false).as_deref(), Some("b"));
    // An added operator starting like an own one is tried first.
    let longer = "extend parser toy {\n production expression |= {\n  left 2 operator:text(\"+\" \"+\") => binary(left, operator, right)\n }\n}";
    assert_eq!(right_of(longer, "a++b", false).as_deref(), Some("b"));
    assert_eq!(right_of(longer, "a+b", false).as_deref(), Some("b"));
    // New punctuation: `token x |=` lexes it as one token, read before the own.
    let punctuation = "extend parser toy {\n token plus |= \"+>\"\n production expression |= {\n  left 2 operator:\"+>\" => binary(left, operator, right)\n }\n}";
    assert_eq!(right_of(punctuation, "a+>b", false).as_deref(), Some("b"));
    assert_eq!(right_of(punctuation, "a+b", false).as_deref(), Some("b"));
    assert!(!dx_config::load_text("grammar", &format!("{base}extend parser toy {{\n token missing |= \"+>\"\n}}"), &Disk).errors.is_empty());
    let wrong = "extend parser toy {\n production plain |= {\n  left 2 operator:\"*\" => binary(left, operator, right)\n }\n}";
    assert!(!dx_config::load_text("grammar", &format!("{base}{wrong}"), &Disk).errors.is_empty());
}
