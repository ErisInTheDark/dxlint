# dxlint

Rust linter; rules in `.dx` (docs/advanced.md). Binary `dxlint`.

## Commands

- check a change: `npm run check [-- fixture paths...]` (VS Code extension tests first, then one compile: builds every crate's test binary, runs their tests, then fixtures and self-lint from dxlint's; never build twice to validate)
- test: `cargo test --workspace --lib` (plain `cargo test` compiles the top crate a second time for a bin with no tests; stable Rust owners only: VM, parser, patterns/DFA, cache/reads, type APIs, CLI/LSP; rule behaviour lives in fixtures)
- rule fixtures: `dxlint fixtures [paths...] [--bless]` (default `fixtures/`)
- package binaries: `npm run build:binaries [-- --tree <commit>]` (Windows, Linux, macOS; setup in its header); builds a git tree (default HEAD; a sealed layer's commit before it lands) exported into `target/binsrc`, never the worktree, so uncommitted edits never ship; any change to `src/`, `crates/` or Cargo files ships with it in the same batch (publishing refuses binaries whose `package/source.sha256` stamp doesn't match HEAD's sources)
- linked checkouts link `published/` (gitignored), never `package/` or the working tree: once a change is proven (check + the project's own lint), `npm run publish:link` copies the package as npm ships it (binaries, std, rules) there. An engine change for them first needs `npm run build:local` (this host's binary, incremental `local` profile, minutes; removes the stamp so a full `build:binaries` still follows before publishing)
- Windows binary's PGO profile: `npm run build:profile <project>...` (needs `rustup component add llvm-tools-preview`; lints real projects on an instrumented build), commit `scripts/dxlint-win32-x64.profdata`, then `build:binaries`; refresh when big engine changes landed, a stale one only gains less
- self-lint: `cargo run --release --` (uses `.dx`); must stay clean
- perf check: `dxlint --stats --no-cache <big file>`; compare before/after engine changes
- declared-parser profile: env `DXLINT_SYNTAX_PHASES=1` with `--stats` prints parse phase times and work counts (scratch/tools/zbench.ps1)
- CPU profile (Windows, no admin): env `DXLINT_SAMPLE=<report>` on a build with debug line tables; `DXLINT_SAMPLE_CALLERS=a;>b` adds callers of `a`, callees of `b`; `DXLINT_SAMPLE_AFTER=<s>` skips startup (a server's scan). Budget steps are not time: profile before trusting them
- work census: `cargo build --release --features work`, then `--no-cache --jobs 1`: a work count that repeats exactly on a busy machine, each fact's own work with exact repeats, rules and `let`s by own work and own time, which sees native loops (budget steps by source line, facts by own steps; `DXLINT_WORK_SITES=1` adds each expression, slow; `DXLINT_WORK_FACT_SITES=<steps>` adds where facts that heavy spent theirs; `DXLINT_TRACE_UNKNOWN=1` prints every memoised fact and value that ends unknown, innermost first, to find where a typed answer was lost; `DXLINT_TRACE_MATCH=<text>` prints a shape hash of every value settled at a site whose text holds `<text>` (known ones too: diff two runs to find where they part), and how the run-shared store met each matching value or fact (`SHARE`: taken, kept, or why another linted file can't reuse it); `DXLINT_TRACE_CYCLE=<text>` prints, for each read of a memo entry or value still in progress whose label holds `<text>`, the entries and values in progress (the path a cycle took; none printed = no cycle); `DXLINT_TRACE_RELATE=<steps>` prints every type relation (acceptance or call inference) costing at least `<steps>` budget steps, innermost first, with both values (what a selection that spent its whole allowance paid for); with `DXLINT_LEVERS=census` roots ending unknown; scratch/tools/work-run.ps1; scratch/tools/quick.ps1 = same on 139 fixed files in seconds, for first answers). The work count sees native loops only through what they call: confirm wins in CPU (scratch/tools/cpu-ab.ps1)
- memory: env `DXLINT_HEAP_STATS=1` prints live heap by owner and where allocator pages sit (CLI end, LSP shutdown; LSP adds kept reads by dep kind); add `DXLINT_HEAP_SITES=1` (Windows, debug line tables) to list large blocks by call stack (`DXLINT_HEAP_SITE_FRAMES=<n>` frames each, default 5), `DXLINT_HEAP_FILES=1` to print each linted file's peak and final heap (stderr)
- relint reasons: env `DXLINT_RELINT_WHY=1` prints, for each cached file a run relints, the first read that broke (`.dxcache`, `src/engine/cache.rs`); a run using no cached result notes why (dxlint changed, or the first shared config item changed; `--stats` too), and the env lists every changed item
- time an edit without making it: env `DXLINT_OVERLAY=<file>=<text file>` (pairs split like `PATH`) makes every CLI command (lint, rules, tree, map, search) read `<file>` as holding `<text file>`'s text (an overlaid root `.dx` tries config changes); with `DXLINT_CACHE_DIR` on a copied cache and `--stats` (cache open, index pass) it measures warm runs on a live project
- cache perf suite: `scratch/tools/bust.ps1 [-Exe x] [-Kinds a,b]` (wayward-z: CPU of the warm run after each kind of edit, where it went, warm output vs `--no-cache`); `bust-sample.ps1` samples one kind, `bust-ab.ps1` A/Bs builds; env `DXLINT_QUICK_WHY=1` says which listed directories changed, which saved reads were checked again and why a run wasn't kept
- cache elsewhere: env `DXLINT_CACHE_DIR=<dir>` keeps each config's `.dxcache` in `<dir>/<hash of its folder>/` (sandboxed runs on projects they may not write: `dxlint lsp` on transition with `CARGO_TARGET_DIR` under `target/`)
- hosted servers (`src/lsp/hosted`: `server` items `dxlint lsp` runs and fronts): env `DXLINT_HOST_DOCUMENTS=<dir>` also writes every document it opens for them (tsconfig, declaration bundles) under `<dir>`, to typecheck or read them; `DXLINT_HOST_TIMES=1` prints where each protocol method's time went
- kept mappings (`src/engine/map_keys.rs`: text, the file language's parse items, met transforms' items + reached helper names, bodies of helpers the run evaluated or folded, `build.rs` engine stamp): env `DXLINT_MAP_CHECK=1` maps afresh every file a kept mapping answers (`dxlint map`, hosted servers' documents) and reports any that differ
- index filings (`indexed()`): env `DXLINT_INDEX_CHECK=1` makes a cached run's index pass also file afresh every file its saved lint answers, and print each whose filings differ (a typed answer depending on which rules asked first; such a file relints its readers once after every cold run)
- `.dxcache` size: env `DXLINT_CACHE_STATS=1` prints each saved table's count and size when a run reads the cache (a replayed run reads none: touch a file first)
- kept builds (`src/engine/kept_build.rs`: a lint run's compiled config in `.dxcache`, serde over every compiled type): env `DXLINT_BUILD_CHECK=1` sends every runtime build through a save and load; run `npm run check` with it after changing a compiled type
- cross-file deps (`crates/dx-core/src/parts.rs`): env `DXLINT_RELINT_CHECK=1` makes the language server lint afresh every file an edit's dep check kept, and print any that differ (slow; replays: scratch/lsp-load/hub.mjs)

## Layout

- workspace, bottom-up: lower layers are crates under `crates/`, re-exported in `src/lib.rs` under their old module names (`crate::pattern::...` still works); a crate never depends upward; tests needing the engine live in the top crate (`src/grammar_tests`, `src/runtime_tests`)
- `crates/dx-pattern` (`pattern`): `Pat`, regex subset parser, compiler, DFA bridge, prefilters
- `crates/dx-core`: hashing, path globs, allocator, levers, sampler, work counts, profile counters, file parts, `reads` (also `engine::reads`), `recent` (every in-process build cache: DFAs, declared parsers, library parses, compiled configs)
- `crates/dx-tree`: `Tree`, node types and path steps, `footprint` (recorded reads), `line_index`
- `crates/dx-ir`: compiled expression and VM value types (`CExpr`, `VExpr`, `Value`, `V`, record cells, builtin/function metadata); no evaluation
- `crates/dx-config` (`config`): lexer, token stream (imports + macros splice tokens), parser
- `crates/dx-grammar` (`grammar`): layers per language, `parse.rs` builds trees; the engine hands it builtin names and constant folding (`BuildEnv`)
- `crates/dx-names` (`names`): name tables, `Names::build`, per-file resolution, and the data those tables and recipes carry
- `crates/dx-semantic` (`semantic`): the semantic evaluator (values/calls/effects/narrowing/modules) and the query functions the VM dispatches to (`semantic::queries`); a sibling of `dx-runtime`, which reaches it only by query id
- `crates/dx-runtime` (`expr`, `vm`, `language_options`): rule expressions (`expr/`; functions registry in `expr/functions.rs`), the lowered VM (`vm/`) and file-scoped language settings; reaches the lint world through `expr::TypeWorld` and the semantic layer only through `dx_ir::expr::{QueryId, QuerySpec}`
- `src/engine`: linter (`Compiled` config shared by equal configs + per-project state), fixes, suppressions, `.dxcache` (`cache.rs`), symbol index; end-to-end tests in `engine/tests.rs`
- `crates/dx-grammar/src/frontend.rs`: the `Frontend` trait, the engine's only view of a front end (kinds/fields, parse, per-file tokens and names)
- `crates/dx-grammar/src/syntax`: declared parsers (`parser x in lang`, `extend parser`): compile to a program, run by `run/descend.rs` (valid input) and `run/execute.rs` (diagnosing, deep nesting); `frontend.rs` makes one a language's front end (`native x`). `std/ts/grammar.dx` is TypeScript; parse bench `scratch/tools/zbench.ps1`
- `src/engine/transform.rs`, `src/cli/map.rs`: `transform`s applied strictly once, served by `dxlint map` (TS content mapper protocol, `package/esbuild.mjs`); output depends only on the file's text and config (TS keys its cache that way); worked example `fixtures/engine/transform-state`
- `std/`: built-in languages (`import .ts`); matchers, plus rule definitions in `define { }` (off until `rule name`), topic files under `std/<lang>/`
- `rules/`: built-in rulesets (`import rules:x`): only `rule name` lines
- `docs/`: user docs: basic.md, advanced.md (language), ts.md, rules/ (one page per rule; `npm run docs:rules` rebuilds rules/README.md)
- `package/`: the npm package `@inthedark/dxlint` (launcher + committed binaries, `npm run build:binaries`); `.github/workflows/` publish it and the VS Code extension (`editors/vscode`, `npm run package:vsix`)
- nothing is compiled in: `crates/dx-config/src/std_lib.rs` reads both from `DXLINT_LIBRARY=<dir>`, else the nearest ancestor of the executable holding `std/` and `rules/` (no rebuild for .dx edits; pinned binaries need `DXLINT_LIBRARY`)

## Invariants

- Rule behaviour tests: scenario folders under `fixtures/` (fixtures/AGENTS.md). `known-gaps/` holds user-ungated ones (reported, never failing; known-gaps/README.md)

- `.dx` defines languages and rules; Rust is the language-neutral engine that runs them. Syntax, names, types, calls, modules, effects and narrowing are declared in `std/<lang>/` (docs/ts.md); rule options, what is wrong, positions, messages and fixes live in rule `.dx` (shared logic as `fn`)
- No language in Rust: the engine knows no language and no rule. Nothing in Rust is named after a language or rule, parses a language, takes rule options or builds messages; syntax is a declared parser or pattern layers. Missing expressiveness: extend the engine/DSL generically
- One owner per syntax. Regular or textual structure (lines, comments, escapes, whitespace runs, words) is a pattern layer
- Engine/tree queries (`descendants`, `walk`, `paired_token`...) are language-neutral; they belong to the engine, not a front end

- DFA path and interpreter must agree on semantics (looks: `regex-syntax` definitions; see `grammar/text.rs`)
- matchers never match empty; no left recursion
- memoised runs are pure per (matcher, position); `Dead` states rely on it
- new built-in expression functions (generic, value-only): one entry in `FUNCTIONS`
- new std module or ruleset: add its file (and the docs table entry)
- std rules and their layers live in `define { }`; library layers parse only while needed (`engine/prune.rs`), so a needed layer's parents and pattern references must stay reachable
- with every rule on (`rule *`), std must build without errors (`engine/tests.rs` checks)
- default `.dx` rules (`dx-*` in `std/dx/`, on in every config) each have a fix, so `dxlint --fix` cleans any project; a fix may skip shapes it can't rewrite safely (still reported), never a whole rule. std and rules pass every one (self-lint)
- Rust reads the filesystem only through `crates/dx-core/src/reads.rs` (self-lint enforces); shared project answers keep their `Reads` (`Cached`); directory searches go through a registered `Discovery`. Else `.dxcache` replays stale results
- lint output depends only on file text, config tokens and recorded reads
- `src/engine` never reaches `src/cli` / `src/lsp` (self-lint): kept mappings outlive builds changing only those
- units (other files' views) have no nodes inside `opaque` bodies (`engine/units.rs`): a language's `opaque` item promises no rule or fact needs them from another file

## Scratch

- Orchestrator (parent agent): after compaction read `scratch/lily-process.md`, then thread recall, before any other action

- `scratch/` (gitignored) is agent workspace; `scratch/INDEX.md` lists every entry: owner, purpose, delete-when. Add the row when creating; unlisted entries are deletable
- Battle-test codebases (`wayward`, `fluff`, `transition` and derived `-z`/`-mut` copies) and the conformance corpus (`scratch/corpus/`) are permanent
- Keep and disposable never share a directory: permanent data gets its own top-level entry; never ask anyone to delete only part of a folder
- Never copy binaries or libraries: pin `target/bin/<id>.exe` + `target/build/<id>/library` by hash
- Campaigns keep summaries and changed cases, not full raw jsonl or profiles; one dir per task
- Never create shapes that are slow to delete: no per-case file trees or deep copies; pack many small items into one file
- Agents own cleanup: when a task lands, its owner deletes that task's scratch entries and INDEX rows. Never delete permanent entries or another agent's live task
