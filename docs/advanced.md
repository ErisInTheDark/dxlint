# The advanced `.dx` guide

A `.dx` file defines layers (what text is made of) and rules (what it should look like).
Start with a rule over a built-in tree, then read on only as far as you need.
See [everyday use](basic.md) for running dxlint and the [TypeScript library](ts.md) for `import .ts`.

## Contents

- [Rules](#rules)
- [Option types](#option-types)
- [Turning rules on and configuring them](#turning-rules-on-and-configuring-them)
- [Suppressing diagnostics](#suppressing-diagnostics)
- [Expressions](#expressions) and [pipelines](#pipelines)
- [Attributes](#attributes)
- [Functions](#functions)
- [Debugging rules](#debugging-rules)
- [Changing imported definitions](#changing-imported-definitions-override-drop)
- [Imports and macros](#imports-and-macros)
- [Writing readable `.dx`](#writing-readable-dx)
- [Defining a language](#defining-a-language): [items](#items), [contexts](#context-blocks), [layers](#layers), [patterns](#patterns), [parsers](#parsers)
- [Performance and caching](#performance-and-caching)
- [Transforms: syntax of your own](#transforms-syntax-of-your-own)
- [Highlighting](#highlighting)
- [Editor and tooling](#editor-and-tooling), including [packed sources](#packed-sources)

## Rules

Start with the built-in TypeScript tree; no grammar needed. If your project provides a `safe_eval` function, this rule replaces calls to `eval` with calls to it:

```dx
import .ts

in ts_call rule use-safe-eval {
  when callee == "eval"
  warn "Use safe_eval instead of {callee}."
  fix as "safe_eval" slice(text, len(callee))
}
```

`in ts_call` selects call nodes, `when` limits which ones are checked, and `fix as` gives the replacement text. Message holes such as `{callee}` read values on that node. The reference below explains severities, targets and fixes in full.

```dx
in todo_note rule todo-comment info "{text} left in a comment"
in rs_function.name rule fn-snake-case warn "function names are snake_case" fix as snake_case(text)

in line rule line-length {
  option max int(1..) = 100 "what max means"
  error "line is {len(text)} long"
  files "src/**"
  ignore "src/generated/**" "vendor/**"
  when len(text) > max
  fix as slice(text, 0, max - 3) "..."
}
```

A rule is `rule name [severity [message]] [fix as expr] [{ clauses }]` in a
context (`in ...` or a block). That defines it; in your own config it is on
right away, at its severity. Without a context, `rule name ...` turns an
existing rule on or configures it instead (see
[Turning rules on](#turning-rules-on-and-configuring-them)).

**Targets.** A rule checks every node of its context's layers: a matcher (and
its specialisations), a field (`in m.field rule`), a group (every member),
`.lang` (whole files of a language) or `.*` (whole files of every language).
With several targets (`in a, b.field rule`), bare fields used in the body must
exist on all of them. Dotted paths through a known field (`name.offset`,
`name.end_offset`) instead read that field on the current node; a missing
field yields `null`.

`in K.link rule` also targets nodes reached from nodes of matcher `K`
through a node-valued attribute (one node, a list, or null) or a registered
native link:

```dx
in ts_program.binding_declarations rule declarations info "{text}"
in ts_identifier.declaration rule bindings info "{text}"
```

The body runs on the reached node, not `K`: `text`, attributes, facts,
rule locals, report ranges and fixes belong to that node. Nodes are checked
in document order, once per rule even when several owners or links reach
them. A null or unresolved target selects nothing; an attribute that fails,
or yields anything but a node, a list of nodes or null, reports an engine
error. Targets do not depend on
rule options. A real grammar field takes precedence over an attribute or link
of the same name; unlike a known field's target, they infer no child fields
for the body (use explicit node paths). `binding_declarations` (`.ts/names`)
includes merged declarations, named expressions and identifier enum members,
not referencing identifiers.

**Severity and message.** The severity keyword (`off`, `hint`, `info`, `warn`,
`error`) comes first and the message follows it, on the rule's line or as a
body line (`warn "..."`). The message can use everything an expression can
(`"{text} left in a comment"`), or be a macro. Without one the rule is a
`warn` and its message is its name. `dxlint rules` shows messages with option
values filled in and other holes left as written.

**Names.** A rule name may be `family:variant` (`es-semi:never`,
`shared-eol-last:never`): several rules that make up one. `rule
es-semi` turns on and configures `es-semi` and every `es-semi:*` variant, `rule
es-semi:* off` reaches every variant, and suppressing `es-semi` suppresses the
whole family. A second definition with a name already in use is an error;
use [`override`](#changing-imported-definitions-override-drop) to replace one.

**Fix.** `fix as expr` says what the node *should* be. If its text differs from
the node's text, the rule reports the node and offers the fix. If they are
equal, nothing happens. Fixes can be anything: reorder, rename, delete
(`""`), add text. A rule without a fix reports every node that passes its
`when` conditions.

`fix at span as expr` rewrites explicit UTF-8 bytes: a number inserts at that offset, a `{start, end}` record replaces that half-open range, and a node replaces its span. Offsets must be finite integers within the file, on UTF-8 character boundaries, with `start <= end`; invalid spans report a rule error without a fix. `fix at span if condition as expr` attaches a fix only when the condition holds. Unchanged text still suppresses the diagnostic; the diagnostic's location remains controlled by `report`, not the fix span.

```dx
fix at {start:comma.offset, end:comma.end_offset} as ""
fix at end_offset as ";"
```

In a rule body, `fix [if condition] { ... }` rewrites several regions as one atomic fix: each line is `[space_before|space_after|at span|file] as expr`. The fix is left out when every region already reads as wanted; regions may not overlap.

```dx
fix {
  at left.node as right
  at operator.node as "<"
  at right.node as left
}
```

**Moving the file.** `fix file as <path>` says where the file should be, relative to the config like `file`; in a `{ ... }` block it moves the file together with the block's edits. `--fix` writes the fixed text at the new path, removes the old one, and goes on fixing it there, so rules for the new name apply in the same run. A move onto an existing file, or onto a path another file moves to, is not made (an error; that file stays as it was). Editors rename the file after the quick fix's edits; formatting never moves a file.

```dx
in ts_program rule wts-file {
  when ends_with(file, ".ts") && uses_wts_sugar
  warn "this file uses .wts sugar: rename it to .wts"
  fix file as re_replace(file, "\\.ts$", ".wts")
}
```

**Suggestions.** `suggest "title" ...` takes the same forms as `fix` (`suggest "title" [if condition] [target] as expr`, or a `{ ... }` block), any number of times per rule. A suggestion is a fix offered as a choice: `--fix`, fix-all and formatting never apply it, and it never hides the diagnostic. Editors list each one as a quick fix under its title; `dxlint suggest` lists and applies them. `placeholder(name)` in the text marks a name the user should choose: editors start renaming it once the suggestion is applied, and `dxlint suggest --apply N --name x` fills every placeholder with `x`.

```dx
in ts_if.test rule complex-condition warn "Name this condition" {
  when too_complex
  suggest "Put the condition into a variable" if parent.parent is (ts_block, ts_program) {
    at parent.offset as "const " placeholder("condition") " = " text ";" @newline parent.indent
    as placeholder("condition")
  }
}
```

`--format jsonl` retains `fixable` and adds `fix.edits` on fixable diagnostics. Each edit is `{start, end, text}`, using zero-based, half-open UTF-8 byte offsets into the reported file text (not character or UTF-16 offsets). All edits of one diagnostic form one atomic fix; replacements apply to the same original text, not sequentially shifted offsets. Unfixable diagnostics omit `fix`. Diagnostics with suggestions add `suggestions: [{title, edits, placeholders}]`; `placeholders` (also on `fix`, when present) are `{start, end}` byte ranges in the text with only that fix applied. A fix or suggestion that moves the file adds `moved`, the new absolute path.

`--fix-preview --format jsonl` emits one `{file, kind: "fix-preview", text}` record (plus `moved` when the pass moves the file) after each wanted file's original diagnostics, including clean files. The text applies one engine fix pass without relinting, source writes or cache reads/writes. Works with `--sources`; incompatible with `--fix`.

**Body clauses.**

| clause | meaning |
|---|---|
| `off\|hint\|info\|warn\|error [message]` | severity (default `warn`) and message |
| `when expr` | only nodes where `expr` is truthy; several `when`s must all hold, in order |
| `let name = expr` | a value computed once per node and usable by later clauses, the message and the fix |
| `fix as expr` | what the node should be |
| `fix at span [if condition] as expr` | replace explicit UTF-8 bytes; a numeric span inserts text |
| `fix [if condition] { [target] as expr ... }` | several regions rewritten together |
| `fix file as path` | move the file (also a line of a `{ ... }` block) |
| `suggest "title" ...` | a fix offered as a choice, never applied by `--fix` (same forms as `fix`; any number) |
| `option name <type> = <default> "description"` | a configurable value of that type, see [Option types](#option-types) |
| `files "glob" ...` | only these files |
| `ignore "glob" ...` | not these files |
| `requires /regex/` | only files whose text matches (several lines: all of them). Checked before the file is parsed, so a cheap pattern for the syntax a rule is about skips every file without it. Rust `regex` syntax (escape `[` inside a class: `[(\[{]`); `dxlint --stats map` counts the files gates skipped |
| `defer to name, glob-*` | stand aside for other rules: after the file is linted (and comment suppressions apply), this rule's problem goes wherever its region (where it is reported, and what its fix and suggestions rewrite) overlaps a kept problem of a named rule. A named problem that itself stood aside hides nothing, so chains resolve in order. A name that matches no rule is an error; only rules defer |
| `report node\|change\|end` | where diagnostics point: the whole node (default), only the part the fix changes, or the node's end |
| `report at expr` | a byte offset selects a zero-width point; a `{start, end}` record or node selects its span. Without a report clause, diagnostics cover the matched node. Report positions do not change fix regions |
| `@each name in list` | one diagnostic per item of a list from the rule's options (`@each entry in paths`): `when`, the message, `fix` and `report at` see the item as `name` (`let`s stay per node). The list is known when the config loads; rules never loop over code |
| `each name in list { clauses }` | one diagnostic per item: `let`s and `when`s inside the braces run per item and see `name`; those outside run once per node and may not read it. A `let` inside means its expression wherever it is read |
| `@macro name ...` | a macro visible only inside this rule body (or `each` block) |

A macro at the start of a body line is pasted as clauses.

**Rule `let`s** name an intermediate value, so a long condition reads as
steps. Each is computed at most once per node, only when something reads it,
and can read the `let`s above it:

```dx
in ts_statement rule es-padding-line-between-statements {
  when index > 0 && parent is (ts_block, ts_program)
  let wanted = is_conditional || previous.wants_blank_after == true
  when wanted && !{ value (gap_before.nonempty ?? ""); re_test /\n[ \t]*\r?\n/ }
  warn "Expected blank line before this statement."
}
```

A rule's `let` can also be read on another node the rule targets:
`previous.rank`, `parent.depth`. That carries state along siblings or down
the tree without loops, and the state sees the rule's options. A node with a
field of the same name reads the field instead (`x.parameter` stays the
field whatever the rule's lets are called). A `let` may read itself on other
nodes only:

```dx
in ts_class_member rule member-order warn "out of order" {
  option order string[] = ["field", "method"]
  let rank = index_of(order, kind)
  let highest = if previous.highest == null then rank else max(previous.highest, rank)
  when previous.highest != null && rank < previous.highest
}
```

**Links** lead to other nodes: `declaration` (of a referencing identifier)
and `references` (of a declaring one). A field, enclosing layer, link or
`node` is always a node: `is` and `not` test its layer, `.x` reads anything on
it wherever it is passed (`declaration.line`, `references.line`, a `fn`
parameter's `.references`), and joined or templated it reads as its source.
Two nodes are equal only when they are the same node; compare their source with
templates: `"{left}" == "{right}"`. A node compared with text (`name == "foo"`)
compares its source.

Fixes are minimal: the common start and end of the node and its fix are left
alone, so a rule on a whole statement that only adds `;` edits one character.
With `report change` the diagnostic points at that edit too.

Fixes that overlap are applied over several passes (re-linting in between),
so nested rules compose. A pass never makes a file that parses stop parsing:
fixes that would are left out and their problems stay reported.

## Option types

Every option declares its type, in TypeScript-like syntax, and a default:
`option name <type> = <default> "description"`. Named types (`schema`) are
shared between rules. Option names are camelCase, like upstream ESLint's,
since configs `set` them; layers, fields, functions and schemas are snake_case.

`enum(never, always)` declares string values written as bare names, including hyphenated rule-name characters. Defaults and `set` values need no quotes: `option mode enum(never, always) = never`. A rule may mark at most one option as default: `default option mode enum(never, always) = never "mode"`. Built-in rules mark the option ESLint takes as a bare value (`["warn", "never"]`), so `rule es-semi set "never"` works. Its enum cannot contain severity words (`off`, `hint`, `info`, `warn`, `error`).

```dx
schema statement_kind "*" | "block-like" | "return" "a statement kind"
schema statement_pair {
  blankLine: "any" | "never" | "always"  "what goes between them"
  prev: statement_kind | statement_kind[]
  next: statement_kind | statement_kind[]
  note?: string                          # optional: null when absent
  max: int(0..) = 2                      # optional, with a default
}

in ts_program rule es-padding-line-between-statements {
  option config statement_pair[] = [] "blank-line requirements"
  option style "1tbs" | "stroustrup" | "allman" = "1tbs"
  option ignore regex | null = null
  ...
}
```

| type | takes |
|---|---|
| `string`, `number`, `int`, `boolean`, `any`, `null` | values of that kind (`int`: whole numbers) |
| `regex` | a string that is a valid regex in the `re_test` dialect |
| `"x"`, `3`, `true` | exactly that value |
| `enum(a, b-c)` | one of the bare names, stored as a string |
| `a \| b` | either; a union may continue on a line starting with `\|` |
| `T[]`, `T[1..]`, `T[..3]` | a list of `T`, with an optional length range |
| `int(0..)`, `number(0..1)`, `string(1..)` | a number in a range, or a string of a length |
| `{ key: T; ... }` | a record. `key: T` is required, `key?: T` is optional (null when absent), `key: T = value` is optional with that default. Keys are separated by lines, `,` or `;`, and a `"description"` can follow each |
| `{ [key: string]: T }` | a record with any keys, each taking `T` (it may also list named keys) |
| `(T)` | grouping: `("a" \| "b")[]` |
| `name` | a `schema` |

Checking a value fills in record defaults, so a rule can read every key
(`c.word`) without a fallback expression. Defaults are literal values, and an
option's default must fit its own type. `override schema name ...` replaces
a named type.

`schema name T check f "doc"` also runs the config's `fn f` on every value
when the config loads, refusing those it answers false for. `.ts` declares
`schema js_regex string check js_regex_valid`: use `option pattern js_regex =
"^(?!internal_).+$"` with `js_re_test(text, pattern, "u")`, or `"iu"` to
ignore case.

## Turning rules on and configuring them

Importing a language brings every rule written for it, **off**. You turn on
exactly the ones you want; a built-in ruleset (`import rules:recommended`)
is a shortcut that turns on a whole category, and anything it turned on can
be turned off again.

```dx
import .ts

define {
  in ts_array rule demo:arrays {
    default option mode enum(never, always-multiline) = never
  }
}

rule es-no-cond-assign                  # on, at its default severity
rule es-eqeqeq error                    # on, as an error
rule demo:arrays error set always-multiline
rule es-semi:always info "no ;"         # a severity and a new message
rule style-* off                     # `*` globs over rule names
rule es-brace-style:* {                 # options are set in a block
  set style "stroustrup"
}
rule es-padding-line-between-statements {
  set config [
    { blankLine: "always", prev: "*", next: "return" },
  ]
  when !re_test(file, /\.spec\.ts$/)  # clauses add to the rule
}
files "scripts/**" "!scripts/keep/**" {  # settings for some files
  rule es-padding-line-between-statements off
  rule es-semi set "never"
}
```

Promise misuse checks are independent variants; the family enables all nine:

```dx
rule es-no-misused-promises
rule es-no-misused-promises:spreads off
rule es-no-misused-promises:predicates off
rule es-no-misused-promises:conditionals { set flagUnions "strict" }
```

`flagUnions` defaults to `"none"` (only provably all-thenable values). `"strict"` also flags known mixed unions whose awaited and ordinary arms are mutually assignable; `"all"` flags any known thenable arm.

- `rule name` without `in` configures an existing rule: it turns it on at
  its default severity (unless it is on already), `rule name <severity>`
  sets the severity, a message after the severity replaces the rule's own,
  and `rule name off` turns it off.
- `rule name extends base [severity [message]] [{ ... }]` adds a rule of your
  own name that starts as a copy of `base`'s definition, variants included
  (`name:variant`), so one rule can run several times with different options.
  It takes no options set on `base`, and `base` stays as it was. The rest of
  the line configures the copy like any `rule` line, as do later lines, and
  reports and `dxlint-ignore` use the new name. Define it outside `files`
  blocks; configure it inside them as usual.
- In the block, `set option value` sets an option; `when` and `let` add to
  the rule; `fix as` and `report` replace its own. (`files` and `ignore`
  belong to definitions: a rule's own scope.)
- `files <globs> { ... }` holds `rule` lines, `severity` and ruleset imports
  for the files its globs match (`!glob` excludes; the last matching glob
  decides). Its lines take their place in the order like any other, for
  those files only. Severity changes are per-file data; a rule given other
  option values compiles once per distinct set of values (past 8, one copy
  reads its options at runtime). A nested `.dx` whose first item imports its
  parent, and that holds only what a block can, folds into the parent as
  `files "<its folder>/**" { ... }`.
- Inline `set value` sets the rule's default option; severity and `set` may appear in either order. A family name sets each variant's default option. Without a declared default option, inline `set` is an error; block `set name value` still works for any option.
- These lines may come before or after the definition; they apply in order,
  imported ones where their `import` sits, so a later `set` wins. A bare
  `rule name` resets no option and keeps the severity of a rule already on;
  after `rule name off` it turns on at the default severity again. A file
  imported twice is read once: the second `import` adds nothing.
  A name nothing defines is an error with a suggestion, and says which
  language import defines it (`rule rs-indent` → "comes with `import .rs`").
  Rulesets skip rules of languages you did not import.
- `severity <level>` (`hint`, `info`, `warn` or `error`) sets every rule on
  at that point to `level`; rules that are off stay off, and lines below
  can change any rule again. `import rules:recommended` then `severity warn`
  makes its errors warnings.
- **Option values** must fit the option's [type](#option-types). A mismatch
  says where: ``option `config` of `es-padding-line-between-statements`:
  `[1].blankLine` must be "any" | "never" | "always", got "sometimes"``.

- `dxlint rules` lists every defined rule, the off ones with the severity
  they turn on at.

Default options are also the intended shape for per-context families such as comma-dangle variants.

## Suppressing diagnostics

Write these inside any comment:

| directive | effect |
|---|---|
| `dxlint-ignore` alone on a line | next line, every rule |
| `dxlint-ignore` after code | this line |
| `dxlint-ignore rule-a rule-b` | only these rules (`*` globs allowed, a family name covers its variants) |
| `dxlint-ignore-start [rules]` ... `dxlint-ignore-end` | every line in between |
| `dxlint-ignore-file [rules]` | the whole file |

The rule list ends at `--` or at a name ending in `:`; the rest of the comment is the reason (`dxlint-ignore rule-a: why`, `dxlint-ignore rule-a -- why`). A name (not a glob) that matches no rule of the config, on or off, and no family, gets a `dxlint` warning at the directive. A directive inside a code span (`` `dxlint-ignore x` ``, `` `// dxlint-ignore x` ``) is an example, not a directive.

## Expressions

**Fallbacks.** `a ?? b` evaluates `a` once and evaluates `b` only when `a` is `null`. Unlike truthiness, it preserves `false`, `0`, `""`, `[]` and `{}`. Use `a.nonempty ?? b` when empty text, lists or records should also fall back. `.nonempty` and `.nodes` are reserved suffixes; read record keys with those names using `get(record, "nonempty")` or `get(record, "nodes")`. Grammar fields cannot use these names.

**Calls.** Arguments may be any expression, including nested calls, conditionals, templates and pipelines. Lambdas keep their own parameter scope.

| syntax | meaning |
|---|---|
| `"text {expr} more"` | template string; `{{` and `}}` for literal braces; `{expr?}` is `{expr ?? ""}` (absence prints as nothing) |
| `'text'` | single-quoted string: the one to write inside a `{...}` hole, where `"` would end the template |
| `"""` ... `"""` | multi-line string, see below |
| `42`, `1.5`, `7e-8`, `true`, `false`, `null` | literals |
| `[a, b]`, `[...xs, b]` | list; `...xs` spreads a list's items in (null spreads nothing, any other value is one item) |
| `{ key: value, ... }`, `{ ...r, key: value }` | record (keys are names or strings); `...r` spreads a record's entries in, later keys winning |
| `xs[0]`, `r["key"]` | a list's item (0-based) or a record's value, null when missing; the `[` touches what it indexes (`xs [0]` is two values) |
| `name` | a field of the node, an option, a `let`, or a variable |
| `option.key`, `x.key`, `f(...).key` | a record's value for `key` (`null` when missing) |
| `x?.key` | the same, written where `x` may be null (null stays null); plain `.` still reads through null for now, `?.` marks the intended reads ahead of null checking |
| `map(xs, x => ...)` | a lambda, for `map`, `filter`, `find`, `find_last`, `all` and `any` |
| `fold(xs, init, (state, x) => ...)`, `reduce(xs, (state, x) => ...)` | accumulation with an explicit seed, or the first item as seed |
| `scan(xs, init, (state, x) => ...)` | `fold`'s every state after the seed, one per item (running counts, positions) |
| `matcher` / `matcher.x` | the closest enclosing node of `matcher`, or anything read on it (`ts_function.name`, `ts_class.offset`, `ts_function.my_attr`) |
| `parent.x` | anything read on the layer the node sits in (`parent.offset`, `parent.depth`) |
| `field.node`, `field.offset`, `field.attr`, `field.fact`, `field.link` | a builtin, attribute, fact or link read on the node in one of this node's fields (a list for several) |
| `callee.object.x`, `parent.left.x`, `previous.body.x` | longer paths walk: each field label steps into its node(s), the last part is read there |
| `first(references).line` | `.x` on a node value (from a link, `node`, or a lambda parameter) reads on that node; longer paths walk (`n.callee.object.offset`) |
| `node`, `right.node`, `parent.node` | the node itself (`right` alone is the same node) |
| `"{x}"` | a node's source as text, for comparing two nodes' source; always text (a null `x` prints nothing), so fall back inside: `"{x ?? 'none'}"` |
| `right.nodes`, `n.callee.nodes` | the field's node values, always a list, including for zero or one match |
| `overlapping(layer)`, `overlapping(layer, from, to)` | the nodes of a layer or group anywhere in the file whose span overlaps the node's (or bytes `from..to`), in source order: on a `ts_line`, `overlapping(ts_comment)` |
| `descendants(layer)` | the nodes of a layer or group (specialisations too) inside the current node, in source order: `descendants(ts_export)`. Always the node being evaluated, never a piped or `value` result |
| `n.descendants(layer)` | the same under node `n`, any expression giving a node: `item.body.descendants(ts_return)`, `first(xs).descendants(ts_call)`; empty when `n` is not a node |
| `walk(roots, n => next)` | the nodes reachable from `roots` by `next` (nodes or lists of them), each once, roots first: `walk(references.nodes, n => n.writer.right.node)` |
| `f(a, b)` | function call |
| `a b` | join: texts side by side join as text (`text "="`); lists spread instead (`[...a, ...b]`), and joining one is an error |
| `!a` `-a` `a * b` `a % b` `a + b` `a - b` | arithmetic (`text * n` repeats text) |
| `== != < <= > >=` | comparisons (numbers compare numerically, even as text; only null equals null, so a missing value is not `""`; two nodes are equal only when they are the same node) |
| `a && b`, `a \|\| b` | logic, short-circuiting |
| `a ?? b` | lazy fallback for `null` only |
| `value ~ pattern-item` | does the whole value match? (`text ~ /[a-z_]+/`, `text ~ snake`) |
| `is a`, `x is a`, `x is (a, b)`, `x not (a, b)` | is the node (`x` alone: this node; or a field, `parent`, `previous`, a link, a node value) of one of these kinds: itself, a specialisation, or a group member (`not`: none of them) |
| `x could t`, `x always (t, u)` | type traits: could some / does every value `x` unwraps to fit every listed trait ([traits](ts.md)); `x` must be a node of this file, else null; unknown answers are false in rules (inside a name or trait condition they stay unknown) |
| `is a.field` | does the node sit in that field of a node of kind `a` (`is ts_if.alternate`) |
| `is layer name`, `is .lang` | is the node in that named layer; is the file in that language |
| `/regex/` elsewhere | the regex source as text, for the `re_*` functions |
| `a / b` | division (as `float_divide`), with spaces around `/`: a `/` touching what follows starts a regex |
| `x in list`, `part in text` | membership or substring test (`contains(list, x)`) |
| `if c then a else b` | conditional; `else` takes everything after it, so parenthesise it as an operand: `a && (if c then x else y)` |
| `when { c then a; d then b; else then e }` | the first true arm's value (arms on their own lines or split by `;`); null when none holds and there is no `else`. Its braces close it, so it is an operand anywhere: `ok && when { ... }` |
| `when x is { ts_a then a; (ts_b, ts_c) then b; else then e }` | kind dispatch: the first arm whose layers or groups `x` is (as `x is ...`) |
| `match x { "a" then a; ("b", "c") then b; else then e }` | value dispatch: the first arm with a value equal to `x`; arms one per line, as in `when { }` |
| `edit n { at span as text; each x in list { at span as text } }` | `n`'s text with those spans replaced (spans are nodes or `{start, end}` records, inside `n`, not overlapping; `each` repeats its parts per item) |

**Spacing.** Binary operators stand apart from both operands: `a - 1`,
`x == 2`, `text ~ /re/`; `a -1` is an error. Unary `-` and `!` stay tight
(`-1`, `!x`). A `-` between name characters belongs to the name
(`no-dbg`, `rule-id`), so `offset-1` is one (unknown) name.

**Joins** bind tighter than comparisons and looser than arithmetic:
`len(x) + 1 "px"` is `"4px"`, and `a == "x" "y"` compares with `"xy"`. A join
runs to the end of the line (inside brackets, across lines) or to `then`,
`else`, `fix` or a `{`. Numbers join as their text, `null` as nothing. `+`
only adds numbers. A comma slot (a call argument, list item, record value,
index) holds one value, so a join there is written in parentheses:
`f(("a" b))`, `["a", ("b" c)]`; at the top of an expression, in `( )`, a
lambda body or a pipeline step it needs none. So a forgotten comma
(`["a" "b"]`) is an error, never a silent join. `dxlint --fix` (or `dxlint
--fix check`, which only touches `.dx`) rewrites the older forms: joins in
comma slots, lists joined side by side, `member "k"`.

**Long expressions.** A line that starts with `&&`, `||`, `??`, a comparison,
`+`, `-`, `*`, `%` or `is` continues the expression above it (in `when { }`
arms, `-` and `is` start the next arm), as does a line after a trailing
operator or inside brackets:

```dx
let wants_blank_after = is_conditional
  || is (ts_break, ts_continue, ts_throw)
  || spans_lines && declares != null
```

**`is`** tests what a node is; kinds are never compared as text. `is
ts_loop` (no subject: this node) holds for every member of the `ts_loop`
group, and `parent is braces` for any specialisation of `braces`. Several
go in parentheses, a group in place: `parent is (ts_block, ts_program)`;
`is ts_if.test` means "in the `test` field of a `ts_if`"; `is layer lines`
tests the layer and `is .rust` the file's language. `not` is the inverse:
`next_token not (ts_closer, ts_comma)`. A value that is not a node is never
any kind. Unknown names are config errors. `kind_name(n)` gives a node's
kind as text, for messages.

**Tokens** come from the front end that parsed the file (comments left
out; strings, templates and regexes are one token each), for any node,
text and pattern nodes included. `token(n, "first" | "last" | "before" |
"after")` is `{text, start, end, node}` (`node`: the node spanning exactly
that token, if any) or null; `token_list(n)` the texts of the tokens
inside `n`; `token_pair(n, [["(", ")"], ["[", "]"]])` the token matching
`n`'s opening (or closing) bracket token, skipping unmatched closers.
Gaps, comments and line breaks between tokens are plain source text:
languages define their policy in `.dx`.

**Multi-line strings** start with `"""` at the end of a line and end with
`"""` on a line of its own. That closing line's indentation is removed from
every line, and the line break before it is not part of the string. A line
ending in `\` continues on the next without a line break. Escapes and
`{holes}` work as in `"..."`, and `"` needs no escaping:

```dx
rule es-header:* error {
  set license """
    /*!
     * Copyright 2025 Someone. Modification and/or \
    distribution is prohibited.
     */
    """
}
```

**Values** are `null`, booleans, numbers, text, lists and records. A field
that did not match is `null`, and a field that matched several times is a
list. `null`, `false`, `0`, `""`, `[]` and `{}` are falsy.

**Lambdas** walk lists, usually lists of records from an option: `map(xs, x
=> value)`, `filter(xs, x => test)`, `find(xs, x => test)` (first match or
`null`), `find_last`, `all(xs, x => test)` and `any(xs, x => test)`.
`fold(xs, init, (state, x) => next)` carries a value through the list, for
decisions that depend on earlier ones. `keys`, `values`, `get(record, key)`
and `len` read records. A lambda sees everything the expression around it
sees, plus its parameters:

```dx
let wanted = find_last(config, c => matches(c.prev, previous) && matches(c.next, node)).blankLine
```

**Variables.**

| name | value |
|---|---|
| `text` | the node's text |
| `node` | the node itself, as a node value |
| `indent` | leading whitespace of the node's first line |
| `line`, `column` | 1-based position of the node |
| `file` | path relative to the config |
| `before`, `after` | the rest of the node's first line before it, and of its last line after it |
| `previous_line`, `next_line` | the whole lines around the node (`null` at the file's edges); `previous_line` as its indentation fix leaves it |
| `text_before`, `text_after`, `source` | everything before the node, after it, and the whole file |
| `parent`, `parent_text` | the node this one sits in (in its layer; the file for top nodes), and its text |
| `parent_before` | the parent's text up to the node ("what came earlier in this statement") |
| `parent_indent`, `parent_line` | leading whitespace and whole text of the line the parent starts on |
| `previous_sibling`, `previous_gap` | the previous node of the same layer in the same parent, and the text between |
| `gap_before` | the text between the previous child of the parent (of any layer) and the node: blank lines, comments, separators; `null` for the first child |
| `index` | the node's position among the parent's children in the same field, from 0 (the second `ts_call.argument` is `1`) |
| `indented` | one of the rule's `indent` lines applies to the node's line |
| `indent_level` | levels that line gives it past its anchor (`by`, default 1; 0 on a closing line or when not indented) |
| `indent_anchor`, `indent_anchor_line` | leading whitespace and text of the line it is measured from (`indent in X`: X's line; `indent X`: X's owner's line) |
| `indent_closes` | this line starts with the end of an `indent in X` inside, so it sits at the anchor |
| `indent_hangs` | that inside starts on its opener line (`f(a,⏎ b)`) |

**Neighbours.** `children`, `previous` and `next` reach other nodes:

| name | value |
|---|---|
| `children.x` | `x` of every direct child, in order, whatever its field (`null`s kept, so `last(children.x)` is the last child's) |
| `previous.x`, `next.x` | `x` of the previous or next node in the same field of the same parent (`null` at the edges) |
| `children`, `previous`, `next` alone | their text |

`x` can be a field, an attribute, a fact or a builtin (`previous.offset`); test
the neighbour itself with `is` (`previous is ts_comma`).

**Functions.** `dxlint functions` lists them all. Highlights: `len`, `lower`,
`upper`, `snake_case`, `camel_case`, `pascal_case`, `kebab_case`,
`screaming_case`, `title_case`, `trim`, `trim_start`, `trim_end`, `replace`,
`repeat`, `pad_start`, `pad_end`, `starts_with`, `ends_with`, `contains`,
`split`, `lines`, `join`, `sort`, `unique`, `reverse`, `first`, `last`,
`compact`, `sum`, `any`,
`count`, `slice`, `str`, `num`, `nonempty`, `min`, `max`, `abs`, `round`,
`compare_text`, `json_string`, `integer_radix`, and for building language
value rules: `parse_number`, `big_integer`, `compare_integers`,
`number_digits`, `int32`, `uint32`, `bits`, `float_divide`, `pow`,
`utf16_at`, `code_of`, `text_units`, `text_from_units`, `re_matches`.

`re_test` also takes flat lookaround groups (`(?=`, `(?!`, `(?<=`, `(?<!`; a
leading `(?i)` holds inside them), which the other `re_*` functions do not.
Such a match is bounded: past 10 million steps it is a rule error, never a
silent non-match.

`.ts` declares JavaScript's own value rules in `.ts/javascript`, all `fn`s:

| function | value |
|---|---|
| `js_number(value)` | JavaScript Number conversion of primitives or `literal_value` records; NaN for nonnumeric strings, null for unsupported values (including symbols) |
| `js_to_string(value)` | JavaScript `String(value)` of a primitive or `literal_value` record: numbers as JavaScript prints them (`1e+21`, `0.000001`, `-0` → `0`), bigints without `n`; null for other values |
| `js_number_binary(operator, left, right)` | a JavaScript numeric binary operator (`+ - * / % ** & \| ^ << >> >>>`) on two numbers with JavaScript's results (NaN, Infinity, ToInt32 for bitwise); null for other operators or non-number operands |
| `js_number_unary(operator, value)` | a JavaScript numeric unary operator (`- + ~`) on a number; null otherwise |
| `js_number_to_precision(value, digits)` | JavaScript `value.toPrecision(digits)` for whole `digits` 1..100 (`(2.5, 1)` → `3`, `(1e-7, 2)` → `1.0e-7`); null otherwise |
| `js_char_at(text, index)` | JavaScript `text[index]`: the UTF-16 unit at `index` as text (lone surrogate → U+FFFD); null when out of range or not a whole number |
| `js_compare(a, b)` | -1, 0 or 1 as JavaScript's `<` orders two literal values: strings by UTF-16 unit, bigints exactly, otherwise as numbers; null when unordered |
| `js_string(text)` | decodes a quoted JavaScript string literal, including escapes and line continuations; null for invalid syntax. Lone surrogates become U+FFFD (distinct lone surrogates can therefore coincide) |
| `js_string_parts(text)` | a quoted string or substitution-free template as `{text, spans, units}`, with each scalar's and UTF-16 unit's byte span in the literal |
| `js_bigint(text)` | a JavaScript bigint literal as exact decimal text, including radix prefixes and separators; null for invalid syntax |
| `js_re_test(text, pattern, flags)` | an ECMAScript regex match, as the engine's `re_test` after `js_regex_source` translates it; null when it has no translation |
| `regex_flags_error(flags, allowed)` | what `RegExp`'s constructor says about `flags`, as eslint's no-invalid-regexp words it; null when fine |

`js_re_test` takes flags `i`, `m`, `s` and `u`, lookarounds that do not nest,
and named groups. JavaScript's `\d`, `\w`, `\s` and `.` keep their ASCII and
line-terminator meanings, and multiline anchors recognise LF, CR, U+2028 and
U+2029. Backreferences, control escapes, surrogate escapes, Unicode
case-insensitive word boundaries, and (without `u`) case-insensitive text
whose JavaScript case rules part from Unicode folding (Kelvin sign, long s,
astral letters) have no translation. Patterns are limited to 64 KiB.

```dx
group restricted_syntax ts_with
rule es-no-restricted-syntax
in ts_call rule no-eval-call {
  when callee.text == "eval"
  warn "Avoid eval."
}
```

`restricted_syntax` is an empty, open group: add syntax to prohibit it. Contextual exclusions and custom messages belong in ordinary rules, not selector options.

`es-no-extra-parens` checks expressions in the open `no_extra_parens_inner` group (default: `ts_node`). The `no_extra_parens_checked` attribute on `structure_parens` defaults to true; override it to select reported parentheses by their inner expression or owner. `no_extra_parens_spread_allowed` starts empty and exempts its members only as spread operands:

```dx
drop group no_extra_parens_inner ts_node
group no_extra_parens_inner ts_function, ts_arrow, structure_assertion
group no_extra_parens_spread_allowed ts_conditional
```

`slice` counts characters; offsets (`offset`, `end_offset`, native spans)
count bytes, so cut source text at them with `byte_slice(text, from, to?)`.

`byte_char(text, offset, before?)` reads one character at a UTF-8 byte boundary, or the preceding character when `before` is true. Returns `""` at file edges. Offsets must be finite non-negative integers within text, on character boundaries; invalid offsets are errors.

`position(offset)` gives `{line, column}` of an offset, like the `line` and
`column` builtins (`position(end_offset).line`), and `{js_line, js_column}`
as JavaScript tools count them: U+2028 and U+2029 break lines, columns
count UTF-16 units; `js_line_start` is the byte offset that line starts at.

Regex functions take the full syntax of Rust's `regex` crate (no lookaround
or backreferences there): `re_test(text, re)`, `re_find(text, re)` (first
match or `null`), `re_count(text, re)`, `re_replace(text, re, with)` (`$1`
for groups) and `re_escape(text)` to build patterns from text. A pattern
may be any text, so one can be built from values:
`re_test(source, "\\b" re_escape(name) "\\(")` asks whether `name` is called.

If an expression has several independent failures, evaluation reports one real cause; which cause is reported is unspecified.

### Pipelines

Start with `value`, then apply each stage to the preceding value:

```dx
let names = {
  value declarations.nodes
  filter (item, i) i % 2 == 0
  map (item) item.name
  unique
  join ", "
}
```

A stage names any function, with the preceding value as its first argument: `trim`, `slice 0 8`, `replace "old" "new"`. Remaining arguments are whitespace-separated operands; parenthesise arithmetic or other compound expressions. Newlines or `;` separate steps: `{ value before; trim; nonempty } ?? indent`.

`then (value) expression` transforms the **whole** preceding value, rather than each item. `label: stage` saves a step's result for later steps. Label the seed with `value label: expression`. Labels are unique within a pipeline, shadow surrounding names only after their step, and never escape the block. So `value name: x` names a value for later steps, while a bare `value x` restarts the chain from `x` (keeping labels), and the chain's last value is the pipeline's result:

```dx
let selected = {
  value original: declarations.nodes
  filter (item) item.used
  used: count
  value original
  then (items) { items: items, used: used }
}
```

Pipelines are expressions: use them in functions, attributes, rule lets, `when`, conditional arms, lambda bodies, messages and template holes. `{ value: expression }` is still a record; the `value` marker without a following `:` identifies a pipeline.

`|>` writes the same pipeline inline: `sites |> any (site) site is ts_await` is `{ value sites; any (site) site is ts_await }`. Each `|>` (also at the start of a line) begins the next step and ends the previous one, so a step's lambda body never swallows a later `|>`; `label:` after `|>` names that step's result (`xs |> kept: filter (x) x > 1 |> count`). Inside brackets a new inline pipeline may start.

| stage | result |
|---|---|
| `map (item, i) expr`, `flat_map (item, i) expr` | transformed items; `flat_map` flattens one level |
| `filter (item, i) test` | matching items, in input order |
| `find (item, i) test`, `find_last (item, i) test` | first or last matching item, or `null` |
| `any (item, i) test`, `all (item, i) test` | whether any or all items match; stop once decided |
| `take_while (item, i) test`, `skip_while (item, i) test` | matching prefix, or items after that prefix |
| `min_by (item, i) key`, `max_by (item, i) key` | item with the smallest or largest key; first wins ties; `null` when empty |
| `sort_by (item, i) key` | stable ascending order |
| `unique_by (item, i) key` | first item for each distinct key |
| `group_by (item, i) key` | first-seen groups as `[{ key, items }]` |
| `partition (item, i) test` | `{ yes, no }` lists, each in input order |
| `reduce (acc, item) expr` | first item seeds the accumulator; `null` when empty |
| `fold initial (acc, item) expr` | explicit initial accumulator; evaluates the input before the initial value |
| `scan initial (acc, item) expr` | `fold`, giving every accumulator after `initial` as a list |
| `zip other`, `zip other (a, b) expr` | pairs or paired transformation, stopping at the shorter input |
| `take n`, `drop n` | first `n` items, or items after them |
| `flat`, `concat other` | flatten one list level, or append another list |
| `reverse`, `unique` | reversed items, or first occurrences |
| `chunk n`, `windows n` | consecutive chunks (last may be shorter), or overlapping full windows; `n` must be positive |
| `count`, `sum`, `join separator` | item count, numeric total, or joined text |
| `nonempty` | `null` for `""`, `[]` or `{}`; otherwise unchanged |

Item stages may omit the second parameter. `i` is the original input index, including in `find_last`; no intermediate tuple or enumeration step is needed. Lambdas see surrounding values and pipeline labels.

## Attributes

`in A let name = expr` computes a value for every node of `A`, on demand and
once per node. Attributes read their own node like a rule does, and other
nodes' attributes through fields and neighbours, so they can fold a tree
bottom-up:

```dx
import .ts
in ts_logical let operators = 1 + sum(children.operators)
in ts_parenthesized forward operators from expression
in ts_call let operators = sum(argument.operators)
in ts_if.test rule too-complex warn "{operators} operators" { when operators > 2 }
```

- `name` is the node's attribute; `field.name` is the attribute of that
  field's node (a list when the field repeats). Layers without a definition
  give `null`.
- `parent.field` and `parent.name` read the parent layer's field or
  attribute (`in ts_call.argument rule ... { when parent.callee == "f" }`).
- `children.name`, `previous.name` and `next.name` read neighbours (see
  [Expressions](#expressions)).
- Native facts read the same way: `callee.resolved` is the fact of the
  `callee` field's node, `parent.type_flags` the parent's.
- `[...field.name]` is always a list, whether the field matched none, one or
  several nodes.
- An attribute that depends on itself fails like any expression error.
- Attributes also lift builtins onto fields: `in ts_identifier let used = uses`
  makes `local.used` readable from an import specifier.

**Forwarding.** `in ts_parenthesized forward operators, call_depth from
expression` makes wrapper nodes transparent: when a `ts_parenthesized` node
has no `operators` of its own, it gives its `expression`'s. Only the listed
attributes pass through, so other rulesets' attributes on the same layer are
unaffected. A field that repeats gives the list of its nodes' values.

A value one rule needs is better as a rule [`let`](#rules) than as an
attribute: it stays next to its rule.

## Functions

Functions (`fn`) compute a value from their arguments, for logic several rules
share. A body sees its parameters and nothing of the node: pass in what it
needs. A node passed in (`name`, `ts_function`) is still a node, so reads on it
work as they do inline: `binding.references`, `owner.line`. `text` is only the
source.
Functions may call each other and themselves.

```dx
fn indent_width(line) = {
  value line
  trim_start
  then (trimmed) len(line) - len(trimmed)
}
fn rank(order, group) = index_of(order, group)
in ts_class_body rule late-member warn "out of order" {
  when rank(["field", "method"], kind) < rank(["field", "method"], previous.kind)
}
```

### Commands

The root config (the `.dx` linting starts from; never a library file or a
nested config) may declare programs for rules to run:

```dx
command snapshot "node scripts/snapshot.mjs"
```

A plain import may not. The root opts a file in with `import with commands`,
and that file may then declare commands and [servers](#editor-servers) and
pass the right on the same way; anywhere else, `import with commands` is an
error. Programs run from the root's directory whichever file declares them:

```dx
import with commands lint/programs
```

`command_output(node, "snapshot", ["arg"])` runs `node scripts/snapshot.mjs arg`
in the root's directory (no shell: words split on spaces, double quotes keep
one together) and gives `{ state, output, message }`. `state` is `ready`
(`output` holds the payload), `failed` (`message` says why: exit code and the
end of stderr, output not UTF-8, or 60 s without progress), `pending` or
`disabled`. Caches never keep a failed run: the next lint runs it again.

The program first prints a `dxlint-input <path>` line per file it read
(relative to the root); everything after is the payload. dxlint keeps each
run with those files' contents and runs it again only when one changes;
lints record them as reads, so caches and the language server follow them.
A `dxlint-env <name>` line among them names an environment variable the
output depends on (a per-user or per-agent setting): the run is kept with its
value too and runs again when it differs.
A dxlint the program runs (`dxlint map`, a lint) reports itself without any
of these lines: every file it read joins the run's inputs, and a later dxlint
of another build runs the command again.
`command name batch "..."` runs once, without arguments, for every argument
list: after its `dxlint-input` lines it prints a section per list, starting
with a `dxlint-payload <args joined by spaces>` line, or `dxlint-error <args>`
followed by why that one failed. Each `command_output` call gets its section.
Every `dxlint-input`, `dxlint-payload` or `dxlint-error` line is progress and
restarts the 60 s clock, so a long batch that prints its inputs early and each
section as it finishes gets 60 s per section.
A program that knows none of this names the files it reads in the
declaration instead: `command meta "cargo metadata --format-version 1" reads
"Cargo.lock"` makes all of its output the payload, runs again when
`Cargo.lock` changes, and counts any line it prints, on stderr too, as
progress.
A whole-project lint starts every kept run whose files changed, and that a
cached result asked for, as it begins, so the run overlaps the lint instead of
starting when the first file asks; a lint of named paths never does. `--stats`
lists each run and how long it took (`command runs`), apart from the time lints
spent waiting on them.
The language server runs commands in the background: until a run finishes the
answer is `pending`, and the files that asked are linted again once it does.
Editors show each `command`, `server` and `import with commands` line as
information, and VS Code runs none in untrusted workspaces (`disabled`). `shared-frozen-file` seals use commands to
freeze what a program produces.

## Debugging rules

- **`dxlint describe <name>`** explains any name in the config: a rule (final
  severity or that it is off, options with their values, targets, where it
  is defined and configured), a layer (pattern, parents, fields, rules and attributes on it), a
  group (its final members), an attribute, macro, builtin, fact, function or
  keyword, with every place it is used. Misspelt names get a suggestion.
- **`dbg(value, "label")`** returns `value` unchanged and prints
  `file:line:col layer label = value` to stderr for every node it is
  evaluated on. Wrap any part of a `when`, `let` or message to see what it
  computes.
- **`dxlint eval <target> <expr> files...`** prints what an expression gives on
  every node of a target, with the project's config: attributes, facts,
  macros and options resolve as in a rule.

  ```text
  $ dxlint eval ts_call.callee 'resolved' src/a.ts
  src/a.ts:3:1 setTimeout => global
  src/a.ts:4:5 this.load => null
  ```
- **`dxlint tree file --at LINE:COL`** explains one position: the layers
  covering it, then what every child matcher of the innermost one does there
  (rules out the character, is ruled out by its prefilter, does not match,
  matches to where, or runs past its layer), marking the one in the tree.
  When a span went to the wrong layer (or to none), this names the matcher
  that took it.

`-c config` works before or after any subcommand.

## Changing imported definitions: `override`, `drop`

An imported ruleset is a starting point. Its importer can replace or remove
anything in it, in order: each of these sees everything above it (imports
included), and everything below sees the result.

```dx
import ../rules/ts-problems

override in ts_call rule es-no-eval error "eval is banned here" { when callee == "eval" }
override @macro newline "\n"
override fn dx_search_yields(asked) = [{ form: "name" }]
drop rule es-no-console                     # the name is free again
drop rule es-semi:*                         # rule names take globs
drop in ts_call let operators            # one layer's definition
drop let operators                       # every layer's
drop group ts_statement ts_with          # some members, or `drop group g` for all
drop in braces match rs_string           # detach from one parent
drop match js_jsdoc_line
drop macro is_identifier
drop ignore "static/**"
```

- **`override`** goes in front of a definition (`rule`, `match`, `let`,
  `@macro` or `group`) and replaces the existing one, which must exist.
  A plain second definition is an error that points at the first and
  suggests `override`. An overridden rule keeps its place, and `rule` lines
  above the override are dropped with the old rule. `override match x
  pattern` replaces the whole definition, parents included, so write
  `override in A match x ...` to keep it in `A`. Overriding a built-in rule
  (`override in my_layer rule es-no-console ...`) replaces it with your own.
- **`drop`** removes a definition. Whatever still uses it (rules, `let`s,
  patterns, `like` bases, group members, children, expressions, `rule` lines
  below) is an error **at the `drop`**, with a link to each use, so the fix
  sits in your file: drop or override those too.

## Imports and macros

`import` pastes something's items in place, once:

| import | loads |
|---|---|
| `import .ts`, `.rs`, `.py`, `.c`, `.toml`, `.md`, `.css`, `.json`, `.dx` | a built-in language: its layers, and every rule written for it, off |
| `import rules:recommended` | a built-in ruleset: `rule` lines turning on a category of rules |
| `import some/path` | another `.dx` file, relative to this one (`.dx` is added when there is no extension; quotes are optional) |
| `import with commands some/path` | the same, and the file may declare `command`s and `server`s, see [Commands](#commands) |

Every language also brings the shared building blocks: `parentheses`,
`brackets`, `braces` (nesting), `whitespace`, `space`, `identifier`, `number`,
the `newline` macro (the file's own line break), and the language-neutral
text rules `shared-no-trailing-spaces`, `shared-eol-last`, `shared-max-len`, `shared-no-tabs`,
`shared-no-multiple-empty-lines` and `shared-linebreak-style` (`std/core/lines.dx`). A language
tunes them through adapter `let`s (`override in core_line let core_line_comments = ...`): which
spans are comments, strings, template text or regexes on a line.

| language | contents |
|---|---|
| `.rs` | the `rust` parser (`std/rust/grammar.dx`): every node an `rs_*` layer (`dxlint tree file.rs`); comments are pattern layers |
| `.py`, `.c`, `.toml`, `.dx` | brackets, strings, escapes, comments (`py_code` etc. name all code layers) |
| `.css` | pattern-owned textual delimiters, strings/escapes and block comments; not full CSS validation |
| `.json` | pattern-owned JSON/JSONC objects/arrays, strings/escapes and comments; not full JSON validation |
| `.core/lines` | shared line structure/hygiene with syntax-owner comment/raw adapters |
| `.core/lists` | shared value-only list spacing/wrapping policy over syntax-owner records |
| `.core/editor` | helpers for protocols in front of editor servers (`editor_*`) |
| `.rs` | also the `rs-*` layout rules |
| `.md` | code fences, inline code, HTML comments |

A language's rules live in topic files it imports itself (`.rs/format`, for example): internal building blocks, not separate bundles. See the [TypeScript module reference](ts.md#modules) for `.ts` and its topic files.

Rulesets are `rule` lines in `rules/<name>.dx`; no rule is in two of them, and lines naming rules of languages not imported are skipped.

| ruleset | turns on |
|---|---|
| `rules:bugs` | code that is wrong: it throws, never runs, or cannot do what it says; as errors |
| `rules:suspicious` | likely mistakes, or code that does nothing |
| `rules:type-safety` | code that switches type checking off or lets `any` leak |
| `rules:style` | one consistent, modern way to write things |
| `rules:formatting` | layout and spacing, as eslint's and @stylistic's defaults lay code out, and the `rs-*` rules |
| `rules:es-no-semi` | semicolon-free JavaScript/TypeScript on top of `rules:formatting`: guard `;` at the start of lines beginning with `(`, `[` or a template |
| `rules:recommended` | `import rules:bugs`, `rules:suspicious` and `rules:type-safety` |
| `rules:dx-off` | nothing: turns the `dx-*` rules off (below) |

A `.dx` file is a config file: `import ../.dx` builds on the config
of the directory above.

Every project config starts as if it began with `import .dx` and
`rule dx-*`: the project's own `.dx` files are linted for the shapes
"[Writing readable `.dx`](#writing-readable-dx)" describes. Its own lines
come after, so `rule dx-when-arms off` turns one off and `import rules:dx-off`
all of them.

### Definitions without activation

`define { ... }` defines without turning on: rules inside stay off until a
`rule name` line turns them on. The built-in languages are written this
way. Layers and attributes defined inside `define` take part in parsing
only while something needs them (a turned-on rule, or your own items), so
importing a language never changes what your own matchers match.

### Macros

Macros paste tokens: they generate dxlint code, not text. Everything that
happens while the config loads starts with `@`: defining a macro, calling
one, `@each`.

```dx
@macro py_code_layers .python, parentheses, brackets, braces  # one line

@macro forbid(name, pattern, why) {                         # lines, with arguments
  in py_code match name pattern {
    rule name error why
  }
}
@forbid(no_breakpoint, /\bbreakpoint\(\)/, "remove breakpoint() before committing")
```

Arguments are glued to the name (`@forbid(`); `@macro nl (...)`, with a
space, is a one-line macro whose body starts with `(`. An expansion behaves
like a parenthesised group wherever it lands, so `@macro digits /\d/+` then
`@digits?` means `(/\d/+)?`. Macros cannot recurse, and redefining one needs
`override @macro`. Plain `macro` definitions are errors; bare names never expand.

## Writing readable `.dx`

std follows these, and a project's `.dx` reads best when it does too.

| name | style | examples |
| --- | --- | --- |
| `fn`, `let`, `@macro`, `group`, layers, `node`s, `production`s | `snake_case` | `wrap_line_breaks`, `ts_class_property` |
| rules, highlights, transforms | `kebab-case`, a `:sub` part for variants | `es-wrap-multiline-expression`, `shared-eol-last:never` |
| options | `camelCase`, as ESLint names them, so options carry over | `minLineBreaks`, `allowExpressions` |

- **Whole words.** Prefix a name with its language or topic (`ts_`, `quilt_`, `wrap_`) so a reader knows where it belongs; no one- or two-letter abbreviations (`q_voff`, `mp_`): spell out what it is (`quilt_view_offset`, `match_pattern`).
- **One topic per file.** Split a big config into imported files by feature (`import lint/autosort.dx`), each starting with a comment that says what it checks or maps to and how, in a sentence or two.
- **Name the steps.** A `let name = value` per intermediate value reads better than nested calls, and `dxlint eval` and `describe` can show it.
- **Blocks over nested calls.** A pipeline (`{ value xs; filter (x) ...; count }`) reads top to bottom where `count(filter(xs, ...))` reads inside out; `edit node { at ... as ... }` says which spans change where a hand-written splicing `fn` hides it; lists join by spread (`[...a, ...b, ...c]`). Look in `dxlint functions` before writing a helper: `lines`, `count` of null, `in` already exist.
- **Break long expressions at operators.** A line may end in an operator or start with one (`&&`, `||`, `??`, a comparison, `+`, `-`, `*`, `%`), and a `fix at <span>` may put its `as` on the next line. `when { }` reads better than an `if` chain of three or more branches, and `match x { }` than arms comparing `x` with values.
- **Generated code.** Text a fix or transform writes is easiest to read as a `"""` string when it spans lines; keep `{{`/`}}` escapes for one-liners.

The `dx-*` rules point these out in every project ([imports](#imports-and-macros)), and each one fixes, so `dxlint --fix` rewrites a project's `.dx`. A fix leaves alone a shape it can't rewrite safely (a comment inside a condition, a lambda with several parameters...), which stays reported:

| rule | finds | fix |
| --- | --- | --- |
| `dx-let-equals` | `let name value` without `=` | adds `= ` |
| `dx-pipeline-calls` | `join(map(`, `any(map(`, `count(filter(`, `map(filter(`, `first(filter(` | a pipeline; `find(xs, f)`, `any(xs, f)` |
| `dx-concat-join` | `concat(concat(` | `[...a, ...b, ...c]` |
| `dx-when-arms` | three or more conditions in one `if ... else if` chain | `when { }` arms, one per line |
| `dx-files-clause` | a rule's `when` testing `ends_with(file, ".x")` | `files "*.x"` |
| `dx-lines` | `split(re_replace(x, "\r\n", "\n"), "\n")` | `lines(x)` |
| `dx-count-null` | `count([...x])` | `count(x)` |

## Defining a language

A project's config is a file named `.dx`; dxlint uses the nearest one above the files it lints. Pattern-defined layers use fast regex-style matching to build a tree, and rules run on the nodes they check. A built-in language lets you start with an existing tree:

```dx
import .rs                       # Rust's syntax tree, and its built-in rules (all off)

rule rs-indent                   # turn a built-in rule on

# ...or write your own, on the tree (`dxlint tree file.rs` shows it):
in rs_fn.name rule fn-snake-case warn "function names are snake_case" fix as snake_case(text)
```

### Items

| item | meaning |
|---|---|
| `lang rust "*.rs" "*.rs.in"` | a language: the root layer `.rust` for files matching the globs |
| `match name pattern` | a matcher (layer) that is only used where something references it |
| `in A, B match name pattern` | a matcher searched inside layers `A` and `B` |
| `in A match name` | attach an existing matcher to more parents |
| `match name like base pattern` | a specialisation of `base`, see [Layers](#layers) |
| `in A layer L match name pattern` | `name` goes in the named layer `L`: a tree of its own over the same text, searched across `A`'s text without consuming it, see [Layers](#layers) |
| `group name A, B` | add layers to a named group, usable wherever a layer list is |
| `indent [in] A, B.field [by n]` | rule clause: the indentation structure that rule measures, see [Layers](#layers) |
| `in A rule name ...` | define a rule checking `A`'s nodes (and turn it on), see [Rules](#rules) |
| `rule name [severity ["message"]] [set value] [{ ... }]` | turn an existing rule on, off, or configure it, see [Turning rules on](#turning-rules-on-and-configuring-them) |
| `severity <level>` | every rule on at this point gets `level`, see [Turning rules on](#turning-rules-on-and-configuring-them) |
| `define { items }` | items inside define; their rules stay off until turned on |
| `in A let name = expr` | an attribute computed for `A`'s nodes, see [Attributes](#attributes) |
| `in A forward x, y from field` | `A`'s nodes pass attributes `x` and `y` up from a field, see [Attributes](#attributes) |
| `parser name in lang { ... }`, `native name` | a grammar for syntax patterns cannot own, and making it its language's front end, see [Parsers](#parsers) |
| `extend parser name { ... }` | change an imported parser, see [Extending a parser](#extending-a-parser) |
| `in A transform name ... { rewrite ... }` | what files map to for other tools, see [Transforms](#transforms-syntax-of-your-own) |
| `in A highlight name <token type>` | how editors colour `A`'s nodes, see [Highlighting](#highlighting) |
| `in A hover name as <markdown>` | what editors show for `A`'s nodes, see [Hovers](#hovers) |
| `in A lens name before\|after as <parts>`, `in A inlay name start\|end as <parts>`, `in A index name by <keys> [as <label>]` | code lenses, inlay hints and what `indexed` finds across files, see [Lenses, inlay hints and indexes](#lenses-inlay-hints-and-indexes) |
| `in A definition name as <places>`, `in A references name as <places>` | editor Go to Definition and Find All References. A definition answers `{ file, offset, end }` places, or `{ places, alias?, exported_as?, member?, spells? }`: the same thing's name in this file, its name in importing files, whether the node declares a member, the name a quoted key spells. References answer places, or a search `{ targets, names, files?, local?, member? }`: every node in `files` (default: every file holding a name) spelling one of `names` whose definition is a target. A search is all or nothing: a spelling node with no definition, or one declaring another member while `member` searches, makes it unknown. `null` or unknown: a hosted server serving the file answers |
| `server name { ... }` | a language server the language server runs, see [Editor servers](#editor-servers) |
| `protocol name { method m (params) = expr }` | an adapter `dxlint map --protocol` serves, see [Adapters](#adapters-speaking-a-tools-own-protocol) |
| `override <definition>`, `drop ...` | replace or remove what an import defined, see [Changing imported definitions](#changing-imported-definitions-override-drop) |
| `ignore "glob" "!glob"` | never lint matching files (`!` takes some back; the last matching glob decides) |
| `files "glob" "!glob" { lines }` | `rule` lines, `severity` and ruleset imports for matching files only, see [Turning rules on](#turning-rules-on-and-configuring-them) |
| `skip narrowing, selection` | trade type precision for speed: reads keep their declared value (`narrowing`), conditional types are unknown (`selection`) |
| `import .ts`, `import rules:recommended`, `import some/path` | a built-in language, a built-in ruleset, or another `.dx` file, see [Imports](#imports-and-macros); `import with commands some/path` lets that file declare commands and servers |
| `@macro name tokens`, `@macro name(args) { lines }` | define a macro; call it with `@name` |

`#` starts a comment, and `#` lines right above a definition are its
documentation (shown on hover). Items end at the end of the line, or at a
`}` that closes their block.

Layer lists are separated by `,` (`in a, b`); a list may continue on the next
line after a `,`. Glob lists are strings side by side (`"*.rs" "*.rs.in"`).
Globs without a `/` match any single path component (`*.rs`, `target`), and
globs with a `/` match the path relative to the config file (`src/**/*.rs`,
`tests/fixtures/**`).

Names are whole words (`ts_expression_statement`, `previous_line`), except
for language prefixes (`ts_`, `rs_`, `js_`, `py_`) and the ESTree field names
the TypeScript grammar keeps (`init`, `quasi`, `consequent`).

### Context blocks

`in A`, `in A layer L`, `match x ...` and `lang l ...` set a **context**: the layers
the rest of the line is about. A `{` at the end of such a line opens a block,
and every line inside it is in that context:

| head | lines inside mean |
|---|---|
| `in A, B {` | `in A, B <line>` |
| `in A layer L {` | `in A layer L <line>`: matchers go in layer `L` |
| `match x ... {` | `in x <line>` |
| `lang l ... {` | `in .l <line>` |
| `rule r ... {` | rule clauses, see [Rules](#rules) |

In a context, `match` defines or attaches children and `rule` checks the
context's layers themselves. Blocks nest, so a layer, its children and its
rules can live together:

```dx
lang rust "*.rs" {
  match braces /\{/ until /\}/ {
    match braces                                 # braces nest
    match rs_string /"/ until /"/ {
      match rs_escape /\\./
      rule rs-string-tabs warn "tab in a string" { when contains(text, "\t") }
    }
  }
}
```

An explicit `in ...` line inside a block replaces the block's context.

### Layers

Every file is parsed into a tree:

```
.rust                      the language root: the whole file
├── rs_line_comment        children found in the root
├── braces
│   ├── rs_string          children found inside braces
│   │   └── rs_escape
│   └── braces
└── rs_function
    └── name: identifier   fields: labelled parts of a match
```

**Parents.** `in A, B match x` makes `x` a child of `A` and `B`. A parent is
a matcher name, a group, `.lang` (a language root) or `.*` (every language
root).

**Searching.** A layer looks for its children across its text. Anything that
no child matches is skipped, so you never have to describe a whole language,
only the parts you care about. A language root does this over the whole file.

**`until` (skip).** Inside a pattern, `until` lazily skips text until the rest
of the pattern can match, and while skipping, the layer's children eat whole
chunks:

```dx
match parentheses /\(/ until /\)/
in parentheses match parentheses             # nested parentheses are eaten whole
in .rust, parentheses match rs_string /"/ until /"/
in rs_string match rs_escape /\\./           # so `\"` never ends a string
```

`f(")", g(x))` is one `parentheses` node: the `")"` is eaten by `rs_string`,
and `(x)` by the nested `parentheses`, so the outer `\)` only matches the real
closing bracket. This is how brackets, quotes and escapes work without
special support. They are just layers.

A matcher without `until` searches for its children across its own text
after it matches, skipping its fields, the same way a language root does.

**Ties.** When several children match at the same position, the longest match
wins, and among equal lengths a specialisation beats its base, then the one
attached first wins.

**Specialisation (`like`).** `match js_object like braces ...` is a kind of
`braces`: it keeps every child and named-layer child of `braces`, wins ties against it,
and counts as `braces` for rules (`in braces rule` sees it; `is obj` tells
the specialisation), for `is` tests and for ancestor lookups (`braces`
in an expression finds the closest one). Use it to tell kinds of one shape
apart without re-describing them:

```dx
match js_object like braces /(?<=[=(,]\s*)\{/ until /\}/
in js_code match js_object {
  rule object-spacing warn "..." fix as ...      # plain braces are untouched
}
```

**Groups.** `group js_code .js, parentheses, braces` names a set of layers.
Groups are **open**: every further `group js_code ...` line adds to it, from
anywhere (another file, an importer), and they are resolved after everything
is loaded. So anything aimed at a group, even written earlier, reaches layers
added later. That makes groups the extension point of a library:

```dx
# .ts (built in)
group js_code .js, parentheses, brackets, braces
in js_code match js_string /"/ until /"/        # strings inside every code layer
# your config, after importing it
group js_code js_type_arguments                 # ...and now inside these too
```

A macro listing the same layers would be pasted where it is used, so a later
addition would not reach earlier uses.

`group name` declares an empty extension point. Language adapters can add members later. A rule declared in `define { ... }` over an empty group stays dormant, even with `rule *`; a user-defined rule with no targets is an error.

**Language gating.** A matcher attached to a `.lang` only runs inside files
of the languages it is attached to (or attached through `.*`). That lets
shared layers like `parentheses` carry Python strings in Python files and
C strings in C files.

**Named layers.** A file's nodes form trees over its text: the default
layer, where every plain `match` goes (and a native front end's nodes), and
any named layers. Inside one layer nodes tile the text; different layers
overlap freely. `in A layer L match x ...` puts `x` in layer `L`: it is
searched across `A`'s text without taking it from `A`'s children, and sits
in `L`'s tree, whose root is the file. Use named layers for what cuts across
syntax, like lines:

```dx
in .* layer text match trailing_whitespace /[ \t]+$/
in .rust layer lines match line /^.*$/
```

`parent`, `previous`, `children` and `descendants` stay within a node's own
layer; other layers are read by position: `containing(kind)` is the
innermost node of that kind (any layer) holding the node, and
`overlapping(kind)` the nodes sharing its span. All three also take
`kind.field`, selecting what fills that field (text too):
`containing(ts_template.quasi)` is inside template text, not merely inside a
template.

**Indentation.** A rule that measures indentation declares its structure
with `indent` lines; other rules never see it.

- `indent in X [by n]`: X's inside (the text its `until` skips; for a node
  without one, its text after its first line) sits `n` levels (default 1)
  past the line X starts on. The line where the inside ends (`}`) sits at
  that line.
- `indent X [by n]`: X itself, when it starts its own line below the line its
  owner starts on, sits `n` levels past that line (`indent ts_switch.case by
  1`: cases one level past `switch`).
- `from <offset>` on either form measures from the line of that byte offset (or node), read on X: `indent in ts_function.body from parent.offset`. A text measures from that text itself (`from ""`: column 0); null keeps the default.
- `class name`: levels opened on one line collapse to one within a class (all unnamed lines share one); lines in different classes add up. An anchor in the middle of a line sits where the indent lines opened earlier on that line put it: `indent in ts_variable_declaration class declarators` indents a `var foo = {` object two levels past `var`.
- `indent reset <expr>`: one predicate per rule. A matching node starting at a line's first token keeps that line's physical indentation with zero levels, before enclosing candidates are considered. Otherwise, the predicate reads the winning indentation candidate's node after ordinary priority and anchor applicability. Virtual anchors also keep their own line's physical indentation when reset. An unmarked winning inner candidate still applies normally; reset never searches beyond it for a marked ancestor. The predicate may use attributes and options, but not rule locals or implicit target fields; indentation queries are disabled while it runs.

An overridable attribute makes reset a config extension point:

```dx
in ts_node let indent_reset = false
in ts_line rule indentation {
  indent reset indent_reset
  indent in ts_block
  # The rule can now read indent_anchor and indent_level as usual.
}
override in ts_node let indent_reset = is ts_block
```

Errors in reset, `from` or `by` expressions fail the rule instead of silently using a default anchor or level.

`dedent X` and `dedent in X` count the levels back from the anchor instead
(`indent_level` goes negative). `X` is a layer, a group or `layer.field`;
`n` is read on X and may use the rule's options (`by SwitchCase`; 0 keeps
the line at its anchor). For a line, the innermost node, walking out from
its first character, that an `indent` line applies to decides; on one node
an applying `in` form beats the node form, then a `layer.field` line beats a
plain one, then the later line. Measuring from lines means `foo(Bar {` adds
one level, not two. Rules read the result through `indented`,
`indent_level`, `indent_anchor`, `indent_closes`, `indent_hangs` and
`indent_anchor_line` (see [Expressions](#expressions)) and decide the unit
and any language-specific continuation lines:

```dx
in rs_code layer lines match line /^[ \t]*\S/   # each code line, first char included

in line rule es-indent {
  indent in parentheses, brackets, braces
  let level = indent_anchor repeat("    ", indent_level)
  when slice(text, 0, -1) != level
  warn "Expected {len(level)} spaces of indentation."
  fix as level slice(text, -1)
}
```

`fix if cond as expr` (or `fix space_before if cond as ...`) attaches the fix
only when `cond` holds; otherwise the diagnostic is reported without one.

Lines above the node are read as their fixes leave them: when a rule's fix
only changes a line's leading whitespace, `indent_anchor`,
`indent_anchor_line`, `previous_line`, `parent_indent` and `parent_line` see
that line re-indented. So a mis-indented `if x {` is one report, not one per
line inside it, and its block's lines are checked against where it will be.

**Fields.** Labelled pieces of a match become fields:

```dx
in .rust match call name:identifier arguments:parentheses   # call.name, call.arguments
in .rust match call2 identifier :parentheses                # `:parentheses` is short for `parentheses:parentheses`
```

A label on a matcher reference makes that child node the field. A label on
regex text makes a plain text node. A label that matches several times
(inside a repetition) is a list.

**Restrictions.** A matcher never produces an empty node: a pattern that
*may* match empty (`/[ \t]*/`) simply skips those spots, and one that can
*only* match empty is an error. A matcher may only reach itself again after
consuming text (no left recursion). Both are reported when the config loads.

### Patterns

A pattern is a sequence of items after the matcher's name, running to the end
of the line or to a `{` block. Newlines are allowed inside `( ... )`.

| item | meaning |
|---|---|
| `/regex/` | a regex (the subset below) |
| `"text"` | literal text |
| `name` | another matcher, as a child node |
| `label:item` | label an item as a field |
| `:name` | `name:name` |
| `until` | skip, see [Layers](#layers) |
| `( a b or c )` | grouping and alternation (`or` means "one of", unlike the `,` of layer lists) |
| `item?` `item*` `item+` | repetition, glued to the item; add `?` for lazy (`item*?`) |

#### The regex subset

Only constructs that run in linear time are supported, so every matcher runs
in time proportional to the text no matter how it is written.

| syntax | meaning |
|---|---|
| `abc`, `\.`, `\/` | literals (escape `/` inside a regex) |
| `.` | any character except `\n` |
| `[a-z_]`, `[^"\\]`, `[\x00-\x1f]` | classes, with ranges (either end may be escaped), negation and escapes |
| `\d \D \w \W \s \S` | digit, word, space classes (unicode-aware, also inside `[...]`) |
| `^` `$` | start and end of a line (`$` also sits before `\r\n`) |
| `\A` `\z` | start and end of the text |
| `\b` `\B` | word boundary and non-boundary |
| `a\|b`, `(...)`, `(?:...)` | alternation and groups |
| `(?<name>...)` | a labelled field, like `name:` |
| `(?=...)` `(?!...)` `(?<=...)` `(?<!...)` | lookahead and lookbehind |
| `* + ? {n} {n,} {n,m}` | repetition, add `?` for lazy |
| `(?i)` at the start | ASCII case-insensitive |
| `\n \t \r \xHH \u{HHHH}` | escapes |

Lookarounds may hold any regex of this subset (lookbehinds can be unbounded,
`(?<=\bclass\b[^{;]*)\{`), but cannot nest or hold fields. Leading
lookbehinds and lookaheads also speed matching up: they tell dxlint which
positions can start a match. Backreferences are not supported.

### Parsers

Some syntax is beyond patterns: context-sensitive keywords, operator precedence, a `<` that is a type argument or a comparison. A `parser` declares a grammar for it, in `.dx` like everything else; TypeScript itself is one (`std/ts/grammar.dx`).

```dx
parser toy in js {
  trivia /\s+/                      # skipped between tokens
  line_break /[\r\n]/
  token word /[a-z]+/
  token plus "+"
  goal code { word plus }           # tokens one lexical context may read
  node toy_program { item: toy_sum* }
  node toy_sum { left: toy_sum | text, operator: text, right: text }
  production sum precedence word {
    left 1 operator:"+" => toy_sum(left, operator, right)
  }
  root toy_program = item:sum* end
}
native toy
```

- **`node`** declares a node kind and its fields; with `native`, each is a layer (`in toy_sum rule ...`) and its fields read as usual (`left`, `right.text`)
- **`production name = ...`** is one named piece of the grammar, used by name from others; a production named after a node builds that node. `root` is the one a file starts from. Bodies are sequences, `|` alternatives, `?` `*` `+`, `name:x` fields, `emit(kind, ...)`, `try(...)`, `peek(...)`, `not(...)`, `same_line`, `goal(g, ...)` and `precedence` tables
- **`token name pattern`** reads one token; `as kind` after it makes its tokens token layers of a declared `node kind {}` (`token comma "," as ts_comma`); `lines` after the pattern marks content laid out by its own lines (JSX text), so a line starting inside it is no line inside a token. `name_escape /re/` decodes escapes in names (`a` is `a`): a match stands for the character its first matching group names in hex
- **`flag name`** is a context bit (`set(f, ...)`, `clear(f, ...)`, `if(f, yes, no)`, `if(f, yes)` failing while off); `flag jsx option` starts as the file's boolean language option `jsx`, so `files` blocks can turn syntax on for some files
- **`native toy`** makes the parser its language's front end: it reads every file of `js`, its node kinds become layers, and the groups `toy_node` (every node kind) and `toy_code` (those holding code) list them

**Recovering from syntax errors.** A list whose items may be broken says where it picks itself back up:

```dx
  pair "(" ")"                       # brackets a skipped stretch stays balanced over
  pair "{" "}"
  node toy_error {}
  root toy_program = item:recover(sum, toy_error) end
  production block = "{" cut body:recover(statement, before("}"), toy_error) "}"
```

`recover(item, [until,] kind)` reads `item*`. On a file that does not parse, an item that fails, or a stop where `until` (`before(...)` and/or `eof`, written as in `terminator`; default `eof`) does not hold, is skipped up to `until` or to the next line that could start an item (outside every `pair`, or no deeper than where the broken item began), and the skipped tokens become one `kind` node (`member:kind` binds it to a field). Files that parse never take this path. Each skipped stretch is one problem, "could not parse this: expected ...". Rules lint the rest of the file, transforms map it, and highlights colour it; fixes of rules that read the tree are offered as suggestions there, never applied by `--fix`.

Pattern children inside a parser's node fill the gaps between its other children. Named-layer matchers search its whole text; pattern matchers attached to a language root search the whole file and sit under its program node. See [TypeScript syntax layers](ts.md#syntax-layers) for `native ts` and examples.

#### Extending a parser

Your config can change a parser it imports, without forking it:

```dx
import .ts

extend parser ts {
  files "*.wts"
  production class_modifier |= /state|derived/ same_line peek(accessor_next)
  production class_initializer |= "=>"
}
```

Every production of the parser can be extended:

- `production name |= ...` adds an alternative, tried before the production's own: where both would match, the extension wins (`do { ... }` in a type, though a type name could read `do`); where it fails, the own syntax reads as before
- `production name |= { rows }` adds `prefix`, `left`, `right` and `suffix` rows to a `precedence` production, written as in its declaration; they too are tried before the table's own rows, so `|>` is read before `|`
- `override production name = ...` replaces a production
- `token name |= pattern` reads a pattern as that token, before its own: new punctuation such as `|>`. Lexing isn't per file, so this holds in every file of the language even inside a `files` block (only the productions that use it are limited)
- `files "glob" ...` limits the block's `|=` and `override` to matching files (config-relative globs, as `language` blocks take); without it they hold in every file of the language
- anything else a `parser` holds (`token`, `node`, `production`, `flag`, ...) adds to it; a new name that already exists is an error that points at `|=` and `override`

New expression syntax, for example: arrows with no parameters whose body starts at a member (`items.filter(=> .isLit)`), `||` opening an operand, and a pipe operator. New node kinds become layers like the parser's own, so rules and transforms target them:

```dx
extend parser ts {
  files "*.wts"
  node ts_implicit_member { optional?: text, property: property_name }
  node ts_leading_logical { operator: text, right: expression }
  node ts_pipe { left: expression, operator: text, right: expression }
  production ts_arrow |= operator:"=>" body:assignment
  production primary_expression |= ts_implicit_member | ts_leading_logical
  production ts_implicit_member = (optional:"?." | ".") property:property_name
  production ts_leading_logical = operator:/\|\||&&|\?\?/ right:unary_expression
  token punctuator |= "|>"
  production binary_expression |= {
    left 1 operator:"|>" => ts_pipe(left, operator, right)
  }
}
```

To see what an extension does: `dxlint map file` prints what a file maps to, with each problem at its line and column; `dxlint tree file --at LINE:COL` explains how one position parsed; `dxlint check` prints a config's errors with their causes, as `dxlint map` replies do.

Read std's grammar (`std/ts/grammar.dx`) for the productions to extend. A few small ones exist only to make common edits one line: `class_modifier` (words a class member may start with), `class_initializer` (tokens standing for a member's `=`), `function_modifier` (words before `function`) and `variable_modifier` (words before `const`, `let` or `var`). Write a modifier as `text("word")` or a regex so it lands in the node's `modifier` field:

```dx
extend parser ts {
  files "*.wts"
  production function_modifier |= text("pure") same_line peek(/(?:function|async)\b/)
}
```

## Performance and caching

`dxlint --stats` prints throughput, and `dxlint --profile` lists the matchers
that cost the most interpreter steps and the rules that cost the most time.
Matchers that compile to a DFA never show up there; slow ones are usually
nullable, use fields, or have no leading literal or lookaround to tell dxlint
where they can start. Counters are summed over files and threads. With
`--format jsonl` the profile follows the diagnostics as records with a `kind`
(`rule-profile`, `file-profile`, `attribute-profile`, ...); diagnostics have
no `kind`.

CLI linting skips compilation of off-rule bodies, unreachable functions and library attributes, and does not build tooling symbols. Layers only off rules need are not parsed.

**`.dxcache`.** dxlint keeps each file's results beside the config, in
`.dxcache` (the newest dxlint build owns it: an editor's server still
running an older build never saves over it), and reuses them while the file's text is unchanged and so is everything its lint
read from other files: the text of every file its type questions read,
through any number of imports (any edit to such a file, even inside a
function body, lints its readers again), module resolution (a new `a.ts`
beside `a/index.ts`), tsconfigs and `package.json`s. Looking up a global name
or an ambient module reads every program file, but depends only on whether
each file could declare it: an edit to a file that neither names the global
nor declares an ambient module (`namespace N {}` does not) keeps those
results. Results with problems are kept too, so a warm run only lints what
changed. Editing a rule's lines (an `override` of it, or its lines in a
`files` block, included), or a `fn` or `let` only rules use, reruns just the
rules it touches; so do `in x { let ... }` blocks and `forward` lines (for
the rules reading what they define), a `files` block's globs (for its rules)
and adding an `import` whose file holds only those. An `ignore` or `lang`
line lints again only the files it matched or matches, and a one-line `match`
only the files of the languages its matcher shows up in (directly, or inside
another matcher's pattern), with what reads them. An `extend parser` block with
`files` that holds only `node`s and productions touches only the files it
matches: after an edit to it, one whose parse comes out the same (and what
reads it) keeps its results. Any other config change
(comments and blank lines aside) or a new dxlint binary starts afresh, and the run notes why: `dxlint
changed`, or the first shared item that changed, as `file:line` and its first
words (`DXLINT_RELINT_WHY=1` lists them all). `command` outputs stay while the
command's line and its reported inputs are the same, across new dxlint builds too.

A lint run also keeps how every directory it consulted listed (each
entry's name and kind, and the length and modified time of files it read
there, as ESLint's `--cache-strategy metadata` and build tools judge them)
and what it printed. The next identical run (same dxlint, config, arguments
and `DXLINT_*` variables) prints that again without building the config
while nothing listed changed; otherwise a saved read whose entry, listing or
walk is as listed holds without being looked at, so only what changed is
checked. Runs with `--fix` or a config with `command`s keep nothing; runs
with `--stats`, `--progress` or a note on stderr keep only the listings.
Run-shared answers (module resolution, exports, globals, scopes, each
program's input list and ambient modules) are kept too, each while what it
read holds, so the files a change relints don't work them out afresh. So is
the compiled config of a lint without config errors: the next run whose
`.dx` files (the library's included) and nested configs read the same
loads it instead of compiling them again. `DXLINT_QUICK_WHY=1` says what
changed and why a run was or wasn't kept.

`--no-cache` lints everything without reading or writing the cache, and
`--profile` implies it. `--stats` shows how many files came from the cache.
A run over the whole project forgets files that no longer exist. The editor
uses the same cache for its workspace scan, and re-lints the files an edit
affects as you type, open or not. Add `.dxcache*` to `.gitignore`.

## Transforms: syntax of your own

A **transform** says what a file *maps to*: the text your compiler, bundler or
any other tool reads instead of what you wrote. Together with an
[extended parser](#extending-a-parser) it gives a language syntax of your own,
which rules lint directly in the original file:

```dx
lang js "*.js" "*.mjs" "*.cjs" "*.jsx" "*.ts" "*.tsx" "*.mts" "*.cts" "*.wts"
extend parser ts {
  files "*.wts"
  production class_modifier |= /state/ same_line peek(accessor_next)
}

in ts_class_property let state_word = { value modifier.nodes; find (m) m == "state" }
in ts_class_property transform state-field {
  when state_word != null
  rewrite {
    at { start: state_word.offset, end: key.offset } as "private $_"
    at { start: end_offset, end: end_offset } as " get {key} () {{ return this.$_{mirror(key)}; }}"
  }
}
in ts_class transform state-named error "a class with `state` members needs a name" {
  when name == null && any(member.nodes, m => m.state_word != null)
}
```

`class Item { state quality = 1; }` in `item.wts` maps to
`class Item { private $_quality = 1; get quality () { return this.$_quality; } }`.

### Clauses

A transform is written like a rule (`in <layers> transform name ...`), with
these clauses:

| clause | meaning |
|---|---|
| `when expr` | the transform applies where every `when` holds |
| `rewrite as expr`, `rewrite { at <span> as expr ... }` | what that text maps to: the node, or each `at { start, end }` byte span; several spans rewrite together |
| `error "message"` (on the head line) | a problem in the mapped file where it applies, reported by the tool as a syntax error; a transform with no `rewrite` only reports |
| `each`, `let`, `files`, `requires` | as in rules. A file that no transform's `requires` matches maps to itself **without being parsed**: give each transform a pattern for its syntax (`requires /\bpure\b/`) and files without that syntax cost one text scan |

Rules repair code with `fix`; transforms map it with `rewrite`, and each word
in the other's place is a config error, as is `suggest` in a transform.

| | `rule ... fix` | `transform ... rewrite` |
| --- | --- | --- |
| Runs | linting, `--fix` | only when a file is mapped; linting never runs it |
| Overlapping edits | skipped, retried next pass | an error, one pass only |
| Reports | diagnostics | mapping errors |

### What maps back

Every piece of the output is one of these, and tools map positions (errors,
navigation, debugging) by them:

| piece | written | maps |
|---|---|---|
| kept | text no `rewrite` touches | exactly, to where it was |
| copy | `{node}` in a `rewrite` template, or `copy(node)` | to that node: errors in it point there, and tools take you to it for the node |
| mirror | `mirror(node)` | errors point at the node; tools don't take you here, so a second copy doesn't compete with the first |
| renamed | `renamed(node, "$_{node}")` | the whole text stands for the node under another name, so errors about `$_x` can name `x` |
| made up | everything else (`"private $_"`, `{str(node)}`, joined or replaced text) | nowhere; TypeScript reports an error in it on the source line before it (the first line, for text the output starts with), with its own message |

A rule's fix or suggestion in a mapped file applies only where every edit,
cut down to the text it really changes, lands on kept text or inside a copied
node: made-up text is made again from the edited file, but text at a copy's
edges belongs to the syntax around the node, which the copy doesn't carry.
Its problem is still reported, without the fix.

`copy`, `mirror` and `renamed` work in any expression, so a transform can
build its output in `fn`s and still keep where each piece came from:
`fn getter(k) = " get " copy(k) "() {{ return this.$_{k}; }}"`.
`unmarked(text)` is text as it prints, made up: give a `renamed` piece text
built from copies with `renamed(node, unmarked(built))`.

Keep what users wrote in place and rewrite around it, and copy nodes rather
than rebuilding their text: errors then land where they were written. Write
no line breaks and every line stays where it was, too. Output must depend on
the file and config alone, since tools keep it by the file's text; check
across files with ordinary rules. Keep reports for what stops the transform:
a compiler treats them as syntax errors, which can hide its other errors.

### Seeing and serving what files map to

`dxlint map item.wts` prints what a file maps to (several files get a
`==> path <==` header each), problems to stderr with exit code 1; `--config`
maps every file with one config instead of each file's nearest `.dx`. A file
with syntax errors maps everything its grammar
[recovers](#parsers) around, and the unreadable stretches as written, each with
a problem. A config with errors maps nothing: they print to stderr and the exit code is 2;
served requests (below) get an error reply instead.

`dxlint map` with no files serves requests over stdin and stdout, one
long-lived process for a whole build: configs load once and files map in
milliseconds. Any tool that reads files can use it: send each file's text,
use the mapped text instead, and map positions back with the pieces. Messages
are JSON-RPC 2.0, each framed by a `Content-Length: <bytes>` header and a
blank line, as in the language server protocol:

| method | params | result |
|---|---|---|
| `initialize` | `{}` | `{ protocolVersion: 1, positionEncoding: "utf-8" }` |
| `map` | `{ path, text, sourceMap? }` | `{ text, pieces: [{ output, source, kind }], problems: [{ message, offset, end_offset }], sourceMap? }` |

Positions are byte offsets; `output` and `source` are `{ offset, end_offset }`
spans of the mapped and the original text, `kind` is `kept`, `copy`, `mirror`
or `renamed`. `sourceMap: true` adds a version 3 source map (columns in
UTF-16, every piece a mapping).

### Adapters: speaking a tool's own protocol

A tool that starts its own mapper process and expects its own protocol gets
an adapter: a `protocol` declared in `.dx`, served by
`dxlint map --protocol <module or file>`. Each method answers one request
method from its `params`:

```dx
protocol typescript {
  method initialize (params) = { protocolVersion: 1, positionEncoding: "utf-8" }
  method transform (params) = my_translation(map_file(params.fileName, params.content))
}
```

Methods are expressions with three functions only they can call:
`map_file(path, text)` (the mapping as `map` returns it), `config_identity(path)`
(text that changes whenever the config `path` falls under does; it reads the
config afresh) and `config_files(path)`. Write the translation as ordinary
`fn`s. A method's name may be a string, for protocols whose method names
are not words (`method "textDocument/hover" (params) = ...`).

A protocol can also stand in front of an [editor server](#editor-servers)
(its `protocol` line): its methods answer the editor's requests of that
name, and every other message passes between the editor and the server as
it is. There, methods call `forward(params)` (the same request, answered by
the server), `ask(method, params)` (another request to the server) and
`hover_at(uri, position)` (what the config's [hovers](#hovers) say there,
or null), `read_text(uri)` (the file as the editor has it). A
`method "dxlint/progress" (step)` words the status bar while the language
server works out the server's documents: `step` is `{ step, name, index, total,
part, parts, elapsed, said }` (`step`: `command`, `listing`, `asking` or
`document`; a document is `index` of its set's `total`, `part` of `parts`
in; a command has run `elapsed` seconds and last printed `said`), and the
method answers `{ message, percentage }`. Without one the host words it.

Every language brings helpers for such methods (`.core/editor`):
`editor_sources(answer)` moves definition places inside the server's
documents to the files they came from, `editor_relabel_hover(hover,
language, rewrites)` shows a hover's code in another language,
`editor_unique_hints(hints)` drops repeated inlay hints,
`editor_progress(step)` words the status bar as the host does, and
`editor_prefer_imports(answer, pairs)` drops auto-import completions a
better module also offers: each pair `{ prefer, over }` holds patterns over
the module specifier the import would write, and an auto-import from a
module `over` matches goes when one from a module `prefer` matches has the
same label. For example, files under `src/data` importing the data module's
`Quality` rather than the core one it extends:

```dx
protocol project_editor {
  method "textDocument/completion" (params) = if re_test(params.textDocument.uri, /\/src\/data\//)
    then editor_prefer_imports(forward(params), [{ prefer: /^@game\/data\//, over: /^@game\/core\// }])
    else forward(params)
}
```

### Integrations

**TypeScript 7** reads `.wts` (or any extension) through std's adapter,
`.ts/content-mapper`: in `tsconfig.json`

```json
"contentMappers": [{ "package": "@inthedark/dxlint", "extensions": [".wts"] }]
```

then `tsc --runExternalCode` (spell `.wts` in imports, with
`allowImportingTsExtensions`). It maps copies to verbatim segments, mirrors
to segments no language feature uses, and renamed text to aliases.

**Rust** maps to TypeScript too, so TypeScript 7 gives `.rs` files hover
and go to definition, with no TypeScript config in the project: install
`typescript` (7) and `@inthedark/dxlint` as dev dependencies, and in the
root `.dx`

```dx
import .rs/typescript

command cargo_metadata "cargo metadata --format-version 1" reads "Cargo.lock"
command rust_sysroot "rustc --print sysroot" reads "rust-toolchain.toml"
command rust_proc_macro_build "cargo build --message-format=json-render-diagnostics" reads "Cargo.lock"

server rust_macro_srv {
  run as rs_macro_server(command_text("rust_sysroot", []))
  framing lines
}

server rust {
  run "node node_modules/typescript/bin/tsc --lsp --stdio"
  files "**/*.rs"
  options "{ \"runExternalCode\": true }"
  document "tsconfig.json" as rs_tsconfig(command_text("cargo_metadata", []), command_text("rust_sysroot", []))
  documents as rs_bundles(command_text("cargo_metadata", []), command_text("rust_sysroot", []))
  documents as rs_expansions(command_text("cargo_metadata", []), "rust_proc_macro_build", "rust_macro_srv")
  protocol rust_editor
}
```

Hovering a declaration of the project, or a use of one, shows it in Rust
with its `///` docs ([Hovers](#hovers)), and TypeScript's own hovers show
their code as Rust: std's `rust_editor` protocol does both, and drops the
inlay hints TypeScript repeats. The [server](#editor-servers) gets
std's project config as an unsaved
`tsconfig.json`: every `.rs` file outside `target`, and std's prelude as
every global there is (`noLib`: Rust's std types with their methods, so
completion offers no JavaScript). A crate other crates name (`dts::x`)
resolves when its folder has its name. Each dependency is one unsaved
declarations file (`.dxlint/rust/<crate>.d.ts`) made from its sources
where Cargo keeps them (`cargo metadata`, which downloads what is missing on
its first run, then again whenever `Cargo.lock` changes), signatures only;
going to a definition there lands on the Rust source. So are Rust's own
`core`, `alloc` and `std`, from the toolchain's sources (the `rust-src`
component). Their `Option`, `Result`, `String`, `Vec`... are the prelude's,
so an `impl` of another crate's trait for one (anyhow's `Context` for
`Result`) adds its methods everywhere; `extern crate a as b;` makes `b::x`
reach `a`. What they declare inside macros is missing. A call of a
`macro_rules!` macro, the project's or a dependency's (`anyhow!`, by its
bare name, a `use`, a glob or its path), goes to its definition and hovers
it, its arguments typed as expressions; its result has the type of what
its arms expand to, where an arm reads as Rust code (`$x`s read as `any`;
an arm calling its own macro, and everything else, reads as `any`).
Proc macros are expanded for real, as you type, all in std's `.rs/macros`
(plain `fn`s a config may override, so a toolchain changing the format is
followed without a dxlint release): it builds only the proc-macro crates
this machine's build reaches (the workspace's own in one
`cargo build --workspace --lib`, so they get the features a workspace build
gives them, each dependency's with `cargo build -p`; again when `Cargo.lock`
or one of the workspace's own proc-macro crates changes; binaries are never
built), and asks the toolchain's
`rust-analyzer-proc-macro-srv` (rustc's sysroot, `libexec`: `rustup
component add rust-analyzer` if it is missing), started by `rs_macro_server`,
to expand every `#[derive(...)]`, attribute and item-level `name!(...)`
naming one (by its last segment), in each file as the editor has it. What they add (impls,
methods, items) lands in the modules they sit in, and going to its
definition lands on the macro's site. A proc macro called inside an
expression still answers `any`.
Errors come from TypeScript's checker, live as you type, but only where the
lowering makes one exact: `rust_editor` keeps those as rustc words them
(a `let` without `mut` assigned again: E0384; a `match` whose arms leave a
variant or value unmatched: E0004, checked where each arm's pattern tests
the whole subject; a local read after some path moved it: E0382, for `let`
locals moved whole by a call, `let`, field, assignment, `for`, `return` or
tuple in the statement itself, references and `Copy` types never moving;
a `&mut self` method or `&mut` borrow of a local (or a part of it, `v.items`)
while a `let` still holds a
shared borrow of it (`let r = &v;`, `&v.f`, `&v[i]`, or what a method on it
handed back holding a reference, `let r = v.first();`), up to that block's last
statement naming `r`: E0502; and, as warnings, unused variables: a `let`, parameter or pattern binding
never read, `_`-prefixed names excepted) and drops every other
TypeScript error, which is about the lowering rather than the Rust. Declaration
files (the prelude, bundles, expansions) are never checked (`skipLibCheck`).

**esbuild** gets the same output with a source map:

```js
import { dxlintTransform } from "@inthedark/dxlint/esbuild";
await esbuild.build({ plugins: [dxlintTransform()] });
```

`dxlintTransform({ readFile })` takes each file's content from `readFile(path)`
(a string or bytes, or a promise of one) instead of the disk: a build over
another checkout's view or unsaved buffers. A build whose own `onLoad` does
more with each file maps it with `dxlintMapper()` instead:
`await mapper.transform(path, content)` gives `{ contents }` (TypeScript with
an inline source map) or `{ errors }` as esbuild messages, and
`mapper.close()` ends it. Every mapper in a process (and every
`dxlintTransform` build) shares one `dxlint map`, ended when the last one
closes; it holds only the configs' transforms, and an edited `.dx` applies
from the next file it maps.

`dxlint map` (and hosted servers' documents) keep mappings in the config's
`.dxcache` beside lint's results, and answer a file from there, without
building the config, while nothing that could shape its mapping changed:
its text; the items its language parses with (its `lang` line, `parser`,
layers, ungated `extend parser`s and other everyone's items, but not other
languages' parsers, `protocol`s, `server`s, `command`s or rules); the
transforms that met a node of it (their items, and which `fn`s and `let`s
they reach by name); the bodies of the `fn`s and `let`s its run evaluated,
or folded into constants; and dxlint's engine (a new dxlint build keeps
them unless it changed code a mapping runs through). So editing a protocol,
another language's transforms, or a helper the file's run never called keeps
its mapping. Env `DXLINT_MAP_CHECK=1` maps every file answered from there
afresh too, and reports any that differ. `dxlint --no-cache map` maps everything afresh. `dxlint --stats map` prints where its time went (Workbench view,
config reads, builds, mapping, cache hits) when it exits, and `dxlint --profile map`
maps everything afresh and lists, per config, its transforms, `let`s and `fn`s by time.

`fixtures/engine/transform-state` is a worked example.

## Highlighting

A **highlight** says how editors colour syntax a `.dx` declares, next to
where it declares it. It is written like a rule, with a token type in place
of a severity:

```dx
in ts_class_property.modifier highlight state-keyword keyword { when text == "state" }
in quilt_entry.name highlight quilt-names property
```

A token type is one of the editor's standard ones (`namespace`, `type`,
`class`, `enum`, `interface`, `struct`, `typeParameter`, `parameter`,
`variable`, `property`, `enumMember`, `event`, `function`, `method`, `macro`,
`keyword`, `modifier`, `comment`, `string`, `number`, `regexp`, `operator`,
`decorator`), or a TextMate scope, which themes colour exactly as they colour
grammars:

```dx
in ts_open_brace, ts_close_brace highlight braces punctuation.definition.block
in ts_function.name highlight function-names entity.name.function
```

The scopes are the common ones: `keyword.control` (`.flow`, `.import`,
`.conditional`, `.loop`, `.trycatch`, `.export`), `keyword.operator`
(`.expression`, `.new`, `.assignment`, `.arithmetic`, `.logical`,
`.comparison`, `.type`, `.type.annotation`, `.spread`, `.optional`,
`.ternary`), `keyword.other`, `storage.type` (`.function`, `.function.arrow`,
`.class`, `.interface`, `.type`, `.enum`, `.namespace`), `storage.modifier`
(`.async`), `constant.language`, `constant.numeric`,
`constant.character.escape`, `constant.other`, `variable.language`,
`variable.parameter`, `variable.other` (`.constant`, `.property`, `.object`),
`entity.name.function`, `entity.name.type` (`.class`), `entity.name.namespace`,
`entity.name.tag`, `entity.other.attribute-name`,
`entity.other.inherited-class`, `support.type.primitive`, `string.quoted`,
`string.template`, `string.regexp`, `comment.line`, `comment.block`
(`.documentation`), `punctuation.definition.block`,
`punctuation.definition.typeparameters`, `punctuation.separator`,
`punctuation.terminator`, `punctuation.accessor`, `punctuation.decorator`,
`meta.brace.round` and `meta.brace.square` (the editor extension declares each).

Where two highlights cover the same text, the inner one wins; of two covering
exactly the same text, the one defined later, so a project can recolour what
an imported highlight colours. `when`, `let`,
`each` and `files` work as in rules; `rule name off` turns one off. Linting
never runs highlights: the language server answers them when the editor asks.

In VS Code, dxlint's semantic tokens are the ones shown for a file some
highlight colours (it registers again whenever another provider for the file
came first), so its highlights should cover the whole syntax; other files
keep their language's colours. The language's own server still contributes
where it serves token ranges (TypeScript 7 does, for files it maps): its
tokens join dxlint's, translated to the same scopes, and win where both
colour the same text, since they come from resolved names. A late answer
from it is merged on the next fetch, but VS Code itself asks both servers
together, so a file's colours appear once the slower of the two answers;
a server the config declares (see [Editor servers](#editor-servers))
answers VS Code with nothing at once instead, and dxlint asks it for its
tokens itself, so dxlint's colours never wait. `.dx` files are
coloured the same way, by the language server's own lexer and name
resolution, so the extension ships no grammar for them. The extension
turns semantic highlighting on, as some themes leave it off. std's
`.ts/highlights` colour JS/TS as VS Code's TypeScript grammar does; turn them
on for extensions no grammar colours, such as ones TypeScript 7 maps:

```dx
files "*.wts" {
  rule ts-highlight-*
}
```

While TypeScript 7's own extension serves such an extension, leave it out of
`files.associations`: associated with `typescript` too, VS Code syncs each
document to TypeScript 7 twice, and TypeScript applies every edit twice. With
TypeScript hosted by a `server` block instead (see
[Editor servers](#editor-servers)), whose `files` name patterns rather than
languages, associate it (`"*.wts": "typescript"`) for TypeScript's file icon,
grammar and editing behaviour.

### Hovers

`in A hover name as <markdown>` says what editors show for `A`'s nodes,
like a rule whose message is the hover (it never reports; `when`, `let` and
`report at` work as in rules, and `rule name off` turns it off):

```dx
in rs_fn hover fn-signatures as "```rust\n{slice(text, 0, body.offset - offset)}\n```" {
  report at { start: name.offset, end: name.end_offset }
}
```

Editors see them through a [protocol](#adapters-speaking-a-tools-own-protocol)
in front of a hosted server: `hover_at(uri, position)` gives the innermost
`hover` there (the narrowest `report at` span holding that spot). std's
`rust_editor` asks the server where the thing under the cursor is declared
and shows the `hover` there, else the server's own answer; std's Rust
declarations come with `import .rs/typescript`.

### Lenses, inlay hints and indexes

`in A lens name before|after as <parts>` shows a line of clickable parts
beside `A`'s nodes' line (a code lens), and `in A inlay name start|end as
<parts>` shows them at that end of the node, inside the line. Both run only
when an editor asks, like hovers, and dxlint's own language server answers.
A part is a text, or `{ text, at?, peek? }`: `at` a place a click goes to,
`peek` a list of places a click lists, each `{ file, offset, end }`.

`in A index name by <keys> [as <label>]` files `A`'s nodes under each key
(a text or a list of them) with their label. Index rules run with a file's
lint and their filings are kept in `.dxcache` beside its problems (never
shown as problems, never suppressed), so give them a `requires` when few
files hold what they file. `indexed(name, key)` gives what every file of the
project filed there, as `[{ file, offset, end, label }]`, in lenses, inlays
and hovers, and in rules (never in `index` rules themselves: there it fails,
and an `index` rule that fails reports a `dxlint` error instead of its
filing). When a rule
reads it, `dxlint` (and `dxlint fixtures`, per scenario) first indexes the
whole project: a file whose saved lint still holds, everything it read
included, files what it filed then; the rest run only their `index` rules. So
the index is what a run without a cache builds, no answer depends on which
file lints first, and a file whose rules read an answer lints again when that
answer changes, as the editor's server does too:

```dx
# An entry no file uses.
in use_line index uses by trim(slice(text, 4))
in entry_line rule dead-entry warn "nothing uses this" {
  when count(indexed("uses", trim(slice(text, 6)))) == 0
}
```

Lenses list other files' filings the same way:

```dx
# `@tags ore metal` files its line under `ore` and `metal`; a `@related ore`
# line gets a lens naming every line tagged `ore`, in any file.
in .t match tags_line /@tags[^\n]*/
in .t match related_line /@related[^\n]*/
in tags_line index tagged by split(trim(slice(text, 5)), " ") as trim(slice(text, 5))
in related_line lens related after as {
  value key: trim(slice(text, 8))
  value editor_lens_names("Also tagged {key}:", indexed("tagged", key))
}
```

`editor_lens_names(label, entries)` (std) makes `label` then one part per
entry, or past 7 the first 5 and a part listing the rest. Which line a lens
sits on is the `dxlint_editor` protocol's `lens/line` method (std/dx/editor.dx,
told the editor's name): VS Code draws a lens above its line, so `after` goes
on the next one there.

`search prefix "title" from index, ...` lets people and agents search what
those indexes filed: the editor's **dxlint: Search** and `dxlint search`.
Words need no syntax: each one counts as whatever it fuzzily matches (its
letters in order, case aside, so `wtrskn` finds `Waterskin`): a search's
prefix, the key, or any field's value (a list field when any item does). A
word before `>`, `>=`, `<`, `<=` or `=` and a number names the field compared,
however it is spaced (`wt>7`, `wt > 7`). `prefix:` and `field:value` say
which outright, and `-word` or `!word` (`!kind:doodad`, `-wt>7`) leaves out
what the word would match. Every word must match; the best matches come
first. A word naming a field nothing indexes gets a note listing the fields.

```dx
in ts_call index registration by registered_name(node) as {
  type: registered_type(node),
  group: registered_groups(node),
  durability: registered_number(node, "durability"),
} {
  requires /\.define\(|register\./
}
search registration "content registrations" from registration
```

`reg it cntnr dur > 100 wtr` then finds `Waterskin` (a registration whose
type is `item`, in a container group, durability over 100), as does the
precise `registration:wtr type:item group:cntnr durability>100`. No query
lists the searches. Every lint keeps what `index` rules filed in
`.dxcache`, with each file's length and modified time, across dxlint
upgrades: `dxlint search` and the editor (as soon as it starts, workspace
scanning on or off) answer from there, running just the `index` rules of
files whose length or time changed ("rebuilding search index" in the
status bar). A filing that reads other files, or that a dxlint upgrade
would change, catches up when its file is linted again. Editing a `search` line re-lints nothing. A trailing
`default` (`search registration "..." from registration default`, one per
config) is the prefix the editor's search opens with, so everyone on the
project gets it from the same key (VS Code: `ctrl+'`).

How a query reads and how each match shows is std `.dx`, the
`dxlint_search` protocol in std/dx/search.dx: `search/plan` turns the text
into terms (each a list of alternatives the engine scores against every
entry), `search/row` gives a match's `label`, `description`, `detail` and
`icon` (a VS Code codicon). A config may `override fn` any of them.
`fuzzy(pattern, text)` is the score both use (null when the letters aren't
there).

Where one name is filed twice, a stand-in (a bare declaration) can step
aside for the fuller entry (its description elsewhere):

```dx
override fn dx_search_yields(asked) = [{ form: "name" }]
```

An entry whose fields hold every field of one of these records is left out
when another entry of the same index and key isn't one; a stand-in alone
still shows.

Fields text can't show (worked out when the program runs, say) come from a
[command](#commands): `with <expression>` on a search is worked out outside
lint, like a server's `document ... as`, so it may call `command_text`, and
gives join records `{ key, index, where, fields }` (`index` and `where`
optional):

```dx
command registration_fields "node scripts/registration-fields.mjs"
search registration "content registrations" from registration with registration_joins(json_parse(command_text("registration_fields", [])))
```

An entry filed under `key` (in `index`, its fields holding every `where`
field) gets `fields` added; its own fields win. `dxlint search` works the
expression out beside bringing the index up to date, the editor beside each
index pass and again when a file the command read changes. Its run is kept
in `.dxcache` like any command's, so it runs again only when those files
change. A failing command or expression shows as a note with the results.

## Editor and tooling

`dxlint lsp` (used by the VS Code extension) understands `.dx` files as
well as the files they lint:

- **hover** on any name: rules with their final severity and option values,
  layers with their fields, rules and attributes, groups with their members,
  attributes, macros, builtins, facts, functions and keywords
- **go to definition** (std modules open as read-only copies), **find all
  references** across imports and macro bodies, **completion** by context
  (layers after `in`, fields after `layer.`, every defined rule after `rule `,
  severities and `set` after a rule name, enum words after `set `, the rule's options after block `set `, languages and rulesets after
  `import `) and an **outline**
- config errors in place, with links to related spots ("first defined
  here", "still used here")
- every diagnostic's rule code links to where the rule is defined
- with `dxlint.inspectHover`, hovering in a linted file shows the layers at
  the cursor and their facts

Normal CLI linting compiles enabled rules and reachable helpers only. Errors in off-rule bodies and unreachable function bodies are deferred until activation. Parse errors and configured option errors still report. `dxlint check`, tooling commands and the language server keep full compilation and validation.

### Editor servers

The root config, or a file it imports `with commands`, may declare language
servers for the language server to run (trusted workspaces only, like
`command`s), in place of the extensions that would run them:

```dx
server typescript {
  run "node_modules/@typescript/typescript-win32-x64/lib/tsc.exe --lsp --stdio"
  files "**/*.{ts,tsx,mts,cts,js,jsx,mjs,cjs}"
  options "{ \"runExternalCode\": true, \"codeLensShowLocationsCommandName\": \"dxlint.showLocations\" }"
  settings "js/ts", "typescript", "javascript" merged
  command "Sort Imports" source_action "source.sortImports"
  command "Remove Unused Imports" source_action "source.removeUnusedImports"
  command "Go to Source Definition" locations "custom/textDocument/sourceDefinition"
}
```

- `run`: the program and its arguments (split like `command`'s); one written
  as a path runs from the root config's folder
- `files`: the files the editor attaches to it; files the server registers
  for itself (TypeScript 7's content-mapped extensions) attach too. A server
  without `files` is no editor's: it is a helper a server's documents or
  protocol ask with `ask_server(name, method, params)` (JSON-RPC, LSP's
  framing), started the first time it is asked and stopped with its server. A helper
  may `run as <expression>`: `{ program, args, env }` worked out before the
  documents (so it may use `command_text`), and speak `framing lines`: one
  JSON value per line, `ask_server` sending `{ "method": params }` and
  answering the line that comes back
- `options`: its initialization options, as JSON
- `settings`: editor settings sections it is sent (pushed on change, and
  answered when it asks); `merged` sends all of them merged under each name,
  anything set beating any default and earlier sections beating later ones
- `command "Title"`: listed by **dxlint: Run a server command** for files
  it serves: `source_action "kind"` applies its first code action of that
  kind, `locations "method"` asks that request at the cursor and goes to the
  locations it answers
- `document "path" from "file"`: opened for it, unsaved, at `path` under
  the root config's folder (a real file there wins), holding `file`: a
  library file or a path from the declaring `.dx`. A project config the
  server looks for, say, without one in the repository. `document "path" as
  <expression>` holds what the expression gives instead, where
  `command_text(name, args, reads?)` is a [command](#commands)'s output
  (null when it fails, the server's output saying why; `reads`: more files
  a command declaring `reads` runs again for): it is worked
  out after the server starts (the editor shows progress meanwhile), and
  again whenever a file those commands read changes
- `documents as <expression>`: as many more as the expression lists, each
  `{ path, parts }`, a part being text, `{ file: "path" }`: that file as its
  `transform`s map it (kept in `.dxcache`, so a later start maps only what
  changed), or `{ text, as, from: { file, offset } }`: `text` mapped as if it
  were the file `as`, every position in it coming from `from`. A document is
  opened as soon as its line is worked out, so a slow one holds back no other.
  `list_files(dir, extension)` lists a folder's files there, `read_text(path)`
  reads one as the editor has it (unsaved edits included; null when
  missing): an edit to a file a line read works that line out again once
  typing pauses (300 ms), the other lines staying as they were. A
  [protocol](#adapters-speaking-a-tools-own-protocol) method's
  `document_source(uri, position)` gives where a position in one came from
  (`{ uri, position }` in that file), so answers pointing into it can point
  at the source instead
- `protocol name`: a `protocol` whose methods answer the editor's requests
  of their names in its place ([Adapters](#adapters-speaking-a-tools-own-protocol));
  the rest reach the server untouched
- `dxlint.showLocations` shows the locations a code lens passes it, for
  servers that take a command name for that
- servers announcing Visual Studio's auto insert (`_vs_onAutoInsert`, such as
  closing tags) get it as you type

`dxlint lsp` starts each when its config loads and stands between it and
the editor on its own connection (opening its documents, answering its
protocol's methods, with the linter it lints with), so how a hosted server
behaves changes with dxlint and the `.dx`, never with an editor extension,
and any editor gets them. A server keeps running while its declaration
stays the same (other config edits reach its protocol at once), starts
again when it changes, and one that stops on its own stays stopped until
then. Their features are declared when the editor connects, before any
server starts; on a file no server serves they answer nothing at once.
Requests on a server's files are answered:

- go to definition, find references, formatting, document symbols and
  completion: by dxlint, then by the server when dxlint has nothing (its
  `definition`/`references` rules answer only what they can be sure of)
- code actions, code lenses, inlay hints and hovers: by both, joined; a
  resolve goes back to whoever made the item. A server is asked only for
  what it declared (its code action kinds, trigger characters), so saving
  with `source.fixAll.dx` never waits on it
- everything else (rename, signature help, folding, pull diagnostics, its
  own `custom/...` requests...): by the server; a `protocol` method of the
  request's name answers it instead in any case

Its pushed diagnostics show with dxlint's, its log lines in dxlint's output
named after it, and its settings come from the editor with defaults and set
values apart where the editor says (VS Code's extension does), else as the
editor's `workspace/configuration` gives them. On Windows, a `node` a hosted server starts
(TypeScript 7 runs content mappers, dxlint's included, as `node <script>`
inside their package folder) runs from the root config's folder instead,
so nothing it leaves running keeps an install from replacing that package.
Turn off the
extensions that would start the same server (for TypeScript 7: *TypeScript 7*
and the built-in *TypeScript and JavaScript Language Features*, for the
workspace), or both run. **dxlint: Restart hosted servers** restarts them,
and they restart with the language server. VS Code features still behind
proposed APIs (multi-file highlights, hover verbosity) are not available to
them.

### Packed sources

`dxlint --sources <file|->` reads a JSONL stream of `{"path":"main.ts","text":"..."}` records; `-` reads stdin. Paths resolve relative to the current directory. Sources are registered before config discovery, so the stream may include `.dx` and its imports. Buffered files and implied directories participate in TypeScript module and global resolution; dependencies not supplied still read from disk.

Only supplied files matching the config are linted: no disk discovery. Use `--sources - --format jsonl --no-cache --jobs 1` to lint an in-memory project without writing source files or a cache. Positional paths and `--fix` cannot be combined with `--sources`. Malformed records and duplicate normalised paths report their input line and exit with a configuration/input error. Buffers last only for that invocation.

Tooling commands also accept packed configs and files: for example, `dxlint rules --sources - --config project/.dx`. `tree` and `eval` still take their target file arguments. `lsp` rejects `--sources` because it owns stdin as a protocol stream.
