// Proc-macro expansion for `.rs/typescript` (`rs_expansions`), run from the
// workspace root. Never checks the workspace's own code: cargo builds only
// the proc-macro crates.
//
// `expand.mjs libraries` (a `.dx` `command`: `dxlint-input` lines, then the
// payload): builds the proc-macro crates (`cargo check -p` on each), and
// lists their macros through the toolchain's `rust-analyzer-proc-macro-srv`
// (rustc's sysroot, `libexec`). Payload
// `{ libraries: [{ library, macros: [[name, kind]] }] }`. Read: `Cargo.lock`
// and the workspace's own proc-macro crates' sources.
//
// `expand.mjs serve` (a `.dx` `server` without `files`, which
// `ask_server` asks): `expand { file, text, libraries }` expands each
// `#[derive(...)]`, attribute and item-level `name!` in `text` naming one of
// those macros (by its last path segment):
// `{ expansions: [{ file, offset, macro, text }], errors: [{ file, offset, macro, message }] }`,
// `file` relative to the root, `offset` the item's byte offset, `text` Rust.

import { execFileSync, spawn } from "node:child_process";
import { readFileSync, readdirSync, statSync, existsSync } from "node:fs";
import path from "node:path";

const root = process.cwd();
const relative = (file) => {
	const rel = path.relative(root, file);
	return (rel.startsWith("..") || path.isAbsolute(rel) ? file : rel).replaceAll("\\", "/");
};
const input = (file) => process.stdout.write(`dxlint-input ${relative(file)}\n`);
const [mode, ...args] = process.argv.slice(2);

// ---- the toolchain's proc-macro server ---------------------------------------

function server() {
	const sysroot = execFileSync("rustc", ["--print", "sysroot"], { encoding: "utf8" }).trim();
	const program = path.join(sysroot, "libexec", process.platform === "win32" ? "rust-analyzer-proc-macro-srv.exe" : "rust-analyzer-proc-macro-srv");
	if (!existsSync(program)) {
		console.error(`no proc-macro server at ${program} (rustup component add rust-analyzer)`);
		process.exit(1);
	}
	const env = { ...process.env, RUST_ANALYZER_INTERNALS_DO_NOT_USE: "this is unstable" };
	// It links rustc's own libraries.
	for (const name of ["PATH", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH"]) {
		const dir = path.join(sysroot, name === "PATH" ? "bin" : "lib");
		const key = Object.keys(env).find((k) => k.toUpperCase() === name) ?? name;
		env[key] = env[key] ? `${dir}${path.delimiter}${env[key]}` : dir;
	}
	const srv = spawn(program, [], { env, stdio: ["pipe", "pipe", "pipe"] });
	let stderr = "", pending = null, buffered = "";
	srv.stderr.on("data", (chunk) => { stderr = (stderr + chunk).slice(-4000); });
	srv.stdout.on("data", (chunk) => {
		buffered += chunk;
		let newline;
		while ((newline = buffered.indexOf("\n")) >= 0) {
			const line = buffered.slice(0, newline);
			buffered = buffered.slice(newline + 1);
			const answer = pending;
			pending = null;
			answer?.(JSON.parse(line));
		}
	});
	srv.on("exit", (code) => {
		if (pending) { console.error(`proc-macro server exited (${code}): ${stderr}`); process.exit(1); }
	});
	const ask = (request) => new Promise((done) => {
		pending = done;
		srv.stdin.write(JSON.stringify(request) + "\n");
	});
	return { ask, close: () => srv.stdin.end() };
}

// ---- `libraries` -----------------------------------------------------------

function rustFiles(dir, found = []) {
	for (const name of readdirSync(dir)) {
		const full = path.join(dir, name);
		if (statSync(full).isDirectory()) { if (name !== "target") rustFiles(full, found); }
		else if (name.endsWith(".rs")) found.push(full);
	}
	return found;
}

// The proc-macro libraries `cargo build -p` on `specs` gives, built (only
// them) if they need to be. A library takes a build: `check` gives no dll.
function build(specs, label) {
	return new Promise((done, fail) => {
		const found = [];
		const cargo = spawn("cargo", ["build", "--message-format=json", ...specs.flatMap((spec) => ["-p", spec])], { stdio: ["ignore", "pipe", "pipe"] });
		console.error(label);
		let rest = "";
		cargo.stdout.on("data", (chunk) => {
			const lines = (rest + chunk).split("\n");
			rest = lines.pop();
			for (const line of lines) {
				if (!line.startsWith("{")) continue;
				const message = JSON.parse(line);
				if (message.reason !== "compiler-artifact") continue;
				// Each artifact is progress: a long first build stays alive.
				input(path.join(root, "Cargo.lock"));
				if (!message.target.kind.includes("proc-macro")) continue;
				const library = message.filenames.find((f) => /\.(dll|so|dylib)$/.test(f));
				if (library) found.push(library);
			}
		});
		// Cargo's steps (`Compiling serde v1.0.228`) say what it is on, after
		// ours; its end (`Finished`) is no step, and the rest of what it says
		// (a failure's details) waits for the build to end.
		let said = "";
		cargo.stderr.on("data", (chunk) => {
			said += chunk;
			for (const line of String(chunk).split(/\r?\n/)) {
				if (/^\s*(Compiling|Updating|Downloading|Downloaded|Blocking|Locking|Adding|Fetching|Checking)\b/.test(line)) console.error(`${label}: ${line.trim()}`);
			}
		});
		// One crate can take longer to build than dxlint waits without progress.
		const alive = setInterval(() => input(path.join(root, "Cargo.lock")), 20000);
		cargo.on("error", (error) => { clearInterval(alive); fail(error); });
		// A failed build still built what it could, and says why in one line.
		cargo.on("close", (code) => {
			clearInterval(alive);
			if (code !== 0) {
				const why = said.split(/\r?\n/).find((line) => /^\s*error\b|panicked/.test(line)) ?? `cargo exited with ${code}`;
				console.error(`${label}: failed: ${why.trim()}`);
			}
			done([...new Set(found)]);
		});
	});
}

async function libraries() {
	input(path.join(root, "Cargo.lock"));
	const metadata = JSON.parse(execFileSync("cargo", ["metadata", "--format-version", "1"], { encoding: "utf8", maxBuffer: 1 << 28, stdio: ["ignore", "pipe", "inherit"] }));
	const members = new Set(metadata.workspace_members);
	const crates = metadata.packages.filter((p) => p.targets.some((t) => t.kind.includes("proc-macro")));
	for (const crate of crates.filter((p) => members.has(p.id))) {
		input(crate.manifest_path);
		for (const target of crate.targets) for (const file of rustFiles(path.dirname(target.src_path))) input(file);
	}
	// Cargo takes several `-p`s only among the workspace's own packages: a
	// dependency is a build of its own.
	const own = crates.filter((p) => members.has(p.id));
	const others = crates.filter((p) => !members.has(p.id));
	const steps = (own.length > 0 ? 1 : 0) + others.length;
	const built = [];
	// What it is on, for dxlint's status (`i/n` reads as how far along).
	let step = 0;
	const label = (what) => `building proc macros ${++step}/${steps} ${what}`;
	if (own.length > 0) built.push(...await build(own.map((p) => `${p.name}@${p.version}`), label(own.map((p) => p.name).join(", "))));
	for (const crate of others) built.push(...await build([`${crate.name}@${crate.version}`], label(crate.name)));
	const listed = [];
	if (built.length > 0) {
		const srv = server();
		for (const library of built) {
			const answer = (await srv.ask({ ListMacros: { dylib_path: library } })).ListMacros;
			if (!answer.Ok) continue;
			input(library);
			// A rebuild keeps the path: its time tells the expansions apart.
			listed.push({ library, built: statSync(library).mtimeMs, macros: answer.Ok });
		}
		srv.close();
	}
	process.stdout.write(JSON.stringify({ libraries: listed }));
}

// ---- Rust tokens -------------------------------------------------------------

const PUNCT = "~!@#$%^&*-+=|\\:;,.<>/?'";
const SUFFIX = /(?:[iu](?:8|16|32|64|128|size)|f(?:16|32|64|128))$/;
// Leaves `{ kind: "ident" | "punct" | "literal", text, at }` and groups
// `{ kind: "group", delimiter, tokens, at }`; comments dropped.
function lex(text) {
	const top = { kind: "group", delimiter: "", tokens: [], at: 0 };
	const stack = [top];
	let i = 0;
	const push = (token) => stack.at(-1).tokens.push(token);
	while (i < text.length) {
		const rest = text.slice(i, i + 512);
		let m;
		if ((m = /^\s+/.exec(rest))) { i += m[0].length; continue; }
		if (rest.startsWith("//")) { const end = text.indexOf("\n", i); i = end < 0 ? text.length : end; continue; }
		if (rest.startsWith("/*")) {
			let depth = 0, j = i;
			do {
				if (text.startsWith("/*", j)) { depth++; j += 2; }
				else if (text.startsWith("*/", j)) { depth--; j += 2; }
				else j++;
			} while (depth > 0 && j < text.length);
			i = j;
			continue;
		}
		const c = text[i];
		if ("([{".includes(c)) { const group = { kind: "group", delimiter: c, tokens: [], at: i }; push(group); stack.push(group); i++; continue; }
		if (")]}".includes(c)) { if (stack.length > 1) stack.pop(); i++; continue; }
		if ((m = /^(?:b|c)?r(#*)"/.exec(rest))) {
			const close = `"${m[1]}`;
			const end = text.indexOf(close, i + m[0].length);
			const stop = end < 0 ? text.length : end + close.length;
			push({ kind: "literal", text: text.slice(i, stop), at: i });
			i = stop;
			continue;
		}
		if ((m = /^(?:b|c)?"(?:\\[\s\S]|[^"\\])*"/.exec(text.slice(i)))) { push({ kind: "literal", text: m[0], at: i }); i += m[0].length; continue; }
		if ((m = /^b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\n])'/.exec(rest))) { push({ kind: "literal", text: m[0], at: i }); i += m[0].length; continue; }
		if ((m = /^(?:r#)?[\p{L}_][\p{L}\p{N}_]*/u.exec(rest))) { push({ kind: "ident", text: m[0], at: i }); i += m[0].length; continue; }
		if ((m = /^(?:0x[0-9a-fA-F_]+|0o[0-7_]+|0b[01_]+|[0-9][0-9_]*(?:\.[0-9][0-9_]*(?![.\p{L}_]))?(?:[eE][+-]?[0-9_]+)?)(?:[iu](?:8|16|32|64|128|size)|f(?:16|32|64|128))?/u.exec(rest))) {
			push({ kind: "literal", text: m[0], at: i });
			i += m[0].length;
			continue;
		}
		if (PUNCT.includes(c)) { push({ kind: "punct", text: c, joint: c === "'" || PUNCT.includes(text[i + 1] ?? "") && text[i + 1] !== "'", at: i }); i++; continue; }
		i++;
	}
	return top;
}

// A literal as the server's `[text, kind, suffix]` (kind: rustc's LitKind codes).
function literal(text) {
	let m;
	if ((m = /^(b|c)?r(#*)"([\s\S]*)"\2$/.exec(text))) return [m[3], (m[1] === "b" ? 8 : m[1] === "c" ? 10 : 6) | (m[2].length << 8), null];
	if ((m = /^(b|c)?"([\s\S]*)"$/.exec(text))) return [m[2], m[1] === "b" ? 7 : m[1] === "c" ? 9 : 5, null];
	if ((m = /^(b)?'([\s\S]*)'$/.exec(text))) return [m[2], m[1] ? 1 : 2, null];
	const suffix = /^0x/.test(text) ? /[iu](?:8|16|32|64|128|size)$/.exec(text)?.[0] : SUFFIX.exec(text)?.[0];
	const body = suffix ? text.slice(0, -suffix.length) : text;
	return [body, /^0[xob]/.test(body) || !/[.eE]/.test(body) ? 3 : 4, suffix ?? null];
}

// Tokens as the server's flat tree (API 6: close spans, literal kinds, raw idents).
function flat(tokens) {
	const tree = { subtree: [], literal: [], punct: [], ident: [], token_tree: [], text: [] };
	const strings = new Map();
	const intern = (s) => { if (!strings.has(s)) { strings.set(s, tree.text.length); tree.text.push(s); } return strings.get(s); };
	const KIND = { "": 0, "(": 1, "{": 2, "[": 3 };
	const queue = [];
	const enqueue = (group) => { const index = tree.subtree.length / 5; tree.subtree.push(0, 0, KIND[group.delimiter], 0, 0); queue.push([index, group.tokens]); return index; };
	enqueue({ delimiter: "", tokens });
	while (queue.length) {
		const [index, children] = queue.shift();
		const first = tree.token_tree.length;
		tree.subtree[index * 5 + 3] = first;
		tree.subtree[index * 5 + 4] = first + children.length;
		tree.token_tree.push(...children.map(() => 0));
		children.forEach((token, n) => {
			let tagged;
			if (token.kind === "group") tagged = enqueue(token) << 2;
			else if (token.kind === "literal") {
				const [text, kind, suffix] = literal(token.text);
				tagged = (tree.literal.length / 4) << 2 | 1;
				tree.literal.push(0, intern(text), kind, suffix == null ? 0xffffffff : intern(suffix));
			} else if (token.kind === "punct") {
				tagged = (tree.punct.length / 3) << 2 | 2;
				tree.punct.push(0, token.text.codePointAt(0), token.joint ? 1 : 0);
			} else {
				const raw = token.text.startsWith("r#");
				tagged = (tree.ident.length / 3) << 2 | 3;
				tree.ident.push(0, intern(raw ? token.text.slice(2) : token.text), raw ? 1 : 0);
			}
			tree.token_tree[first + n] = tagged;
		});
	}
	return tree;
}

// The server's flat tree as Rust text.
function unflat(tree) {
	const out = [];
	const QUOTE = { 1: ["b'", "'"], 2: ["'", "'"], 5: ['"', '"'], 7: ['b"', '"'], 9: ['c"', '"'] };
	const RAW = { 6: "r", 8: "br", 10: "cr" };
	const write = (index) => {
		const [, , kind, lo, hi] = tree.subtree.slice(index * 5, index * 5 + 5);
		const [open, close] = ["", "()", "{}", "[]"][kind] || ["", ""];
		if (open) out.push(open, " ");
		for (const tagged of tree.token_tree.slice(lo, hi)) {
			const at = tagged >>> 2;
			switch (tagged & 3) {
				case 0: write(at); break;
				case 1: {
					const [, text, code, suffix] = tree.literal.slice(at * 4, at * 4 + 4);
					const body = tree.text[text], kind = code & 0xff, hashes = "#".repeat(code >>> 8);
					const quoted = RAW[kind] ? `${RAW[kind]}${hashes}"${body}"${hashes}` : QUOTE[kind] ? QUOTE[kind][0] + body + QUOTE[kind][1] : body;
					out.push(quoted + (suffix === 0xffffffff ? "" : tree.text[suffix]), " ");
					break;
				}
				case 2: {
					const [, char, joint] = tree.punct.slice(at * 3, at * 3 + 3);
					out.push(String.fromCodePoint(char), joint ? "" : " ");
					break;
				}
				case 3: {
					const [, text, raw] = tree.ident.slice(at * 3, at * 3 + 3);
					out.push((raw ? "r#" : "") + tree.text[text], " ");
					break;
				}
			}
		}
		if (close) out.push(close, " ");
	};
	write(0);
	return out.join("").replace(/([;}]) /g, "$1\n");
}

// ---- macro sites ---------------------------------------------------------------

const lastIdent = (tokens) => tokens.filter((t) => t.kind === "ident").at(-1)?.text;
const isAttribute = (tokens, i) => tokens[i]?.kind === "punct" && tokens[i].text === "#" && tokens[i + 1]?.kind === "group" && tokens[i + 1].delimiter === "[";
const CLOSE = { "(": ")", "[": "]", "{": "}" };
const tokenText = (tokens) => tokens.map((t) => t.kind === "group" ? t.delimiter + tokenText(t.tokens) + CLOSE[t.delimiter] : t.text).join(" ");
// Tokens as Rust text, joint punctuation (`->`, `::`) kept together.
const render = (tokens) => tokens.map((t) => t.kind === "group" ? `${t.delimiter} ${render(t.tokens)} ${CLOSE[t.delimiter]} ` : t.text + (t.joint ? "" : " ")).join("");

// Each item in `tokens`: where it starts and ends, and its attributes.
function items(tokens) {
	const found = [];
	let i = 0;
	while (i < tokens.length) {
		const start = i;
		const attributes = [];
		while (isAttribute(tokens, i)) { attributes.push({ at: i, inside: tokens[i + 1].tokens }); i += 2; }
		while (i < tokens.length) {
			const token = tokens[i++];
			if (token.kind === "punct" && token.text === ";") break;
			if (token.kind === "group" && token.delimiter === "{") { if (tokens[i]?.kind === "punct" && tokens[i].text === ";") i++; break; }
		}
		found.push({ start, end: i, attributes });
	}
	return found;
}

const attributeName = (attribute) => lastIdent(attribute.inside.filter((t) => t.kind !== "group"));
// Macro sites among `tokens` naming one of `macros` (name -> { library, kind }).
function sites(tokens, macros, out) {
	for (const item of items(tokens)) {
		const body = tokens.slice(item.start, item.end);
		const head = tokens.slice(item.start + item.attributes.length * 2, item.end);
		const at = tokens[item.start]?.at ?? 0;
		const without = (dropped) => body.filter((_, n) => !dropped.some((a) => n === a.at - item.start || n === a.at - item.start + 1));
		const derives = item.attributes.filter((a) => attributeName(a) === "derive");
		for (const attribute of derives) {
			const args = attribute.inside.find((t) => t.kind === "group");
			if (!args) continue;
			const names = [[]];
			for (const t of args.tokens) { if (t.kind === "punct" && t.text === ",") names.push([]); else names.at(-1).push(t); }
			for (const derive of names.map(lastIdent).filter(Boolean)) {
				if (macros.get(derive)?.kind === "CustomDerive") out.push({ at, macro: derive, body: without(derives) });
			}
		}
		for (const attribute of item.attributes) {
			const name = attributeName(attribute);
			if (name === "derive" || macros.get(name)?.kind !== "Attr") continue;
			const args = attribute.inside.find((t) => t.kind === "group");
			const rest = without([attribute]);
			out.push({ at, macro: name, body: rest, attributes: args ? args.tokens : [], item: tokenText(rest) });
		}
		// `name!(...)` / `name! { ... }` as an item.
		const bang = head.findIndex((t) => t.kind === "punct" && t.text === "!");
		if (bang > 0 && head[bang - 1].kind === "ident" && head[bang + 1]?.kind === "group" && bang + 3 >= head.length && macros.get(head[bang - 1].text)?.kind === "FuncLike") {
			out.push({ at, macro: head[bang - 1].text, body: head[bang + 1].tokens });
		}
		// Items of inline modules.
		if (head.some((t) => t.kind === "ident" && t.text === "mod") && head.at(-1)?.kind === "group" && head.at(-1).delimiter === "{") sites(head.at(-1).tokens, macros, out);
	}
}

// ---- `expand` --------------------------------------------------------------------

// The package a file belongs to: its folder and name, for the macros' env.
function owner(file) {
	for (let dir = path.dirname(file); ; dir = path.dirname(dir)) {
		const manifest = path.join(dir, "Cargo.toml");
		if (existsSync(manifest)) {
			const name = /^\s*name\s*=\s*"([^"]+)"/m.exec(readFileSync(manifest, "utf8"))?.[1] ?? path.basename(dir);
			return { dir, name };
		}
		if (path.dirname(dir) === dir) return { dir: root, name: path.basename(root) };
	}
}

// name -> { library, kind }, from a `libraries` payload; the first library wins.
function macroTable(listing) {
	const macros = new Map();
	for (const { library, macros: listed } of JSON.parse(listing).libraries) {
		for (const [name, kind] of listed) if (!macros.has(name)) macros.set(name, { library, kind });
	}
	return macros;
}

// `file`'s expansions with `text`: `{ expansions, errors }`; `srv()` gives the
// proc-macro server, started only when a site needs it.
async function expansionsOf(file, text, macros, srv) {
	const full = path.resolve(root, file);
	const found = [];
	sites(lex(text).tokens, macros, found);
	const expansions = [], errors = [];
	if (found.length > 0) {
		const pkg = owner(full);
		for (const site of found) {
			const answer = await srv().ask({ ExpandMacro: {
				lib: macros.get(site.macro).library,
				env: [["CARGO_MANIFEST_DIR", pkg.dir], ["CARGO_PKG_NAME", pkg.name], ["CARGO_CRATE_NAME", pkg.name.replaceAll("-", "_")]],
				current_dir: pkg.dir,
				macro_body: flat(site.body),
				macro_name: site.macro,
				attributes: site.attributes ? flat(site.attributes) : null,
				has_global_spans: { def_site: 0, call_site: 0, mixed_site: 0 },
			} });
			const result = answer.ExpandMacro ?? answer.ExpandMacroExtended;
			const offset = Buffer.byteLength(text.slice(0, site.at));
			if (result?.Ok) {
				let expanded = unflat(result.Ok.tree ?? result.Ok);
				// An attribute macro gives the item back: only what it adds is new.
				if (site.item) {
					const tokens = lex(expanded).tokens;
					const added = items(tokens).map((item) => tokens.slice(item.start, item.end)).filter((item) => tokenText(item) !== site.item);
					expanded = added.map(render).join("\n");
				}
				expansions.push({ file: relative(full), offset, macro: site.macro, text: expanded });
			} else errors.push({ file: relative(full), offset, macro: site.macro, message: String(result?.Err ?? JSON.stringify(answer)).slice(0, 2000) });
		}
	}
	return { expansions, errors };
}

// `serve`: JSON-RPC with LSP's framing on stdio, one request at a time.
// `expand { file, text, libraries }` answers `file`'s expansions with `text`
// (the editor's, saved or not), remembered by text.
async function serve() {
	let running = null;
	const srv = () => running ??= server();
	const tables = new Map(), known = new Map();
	const answer = async (message) => {
		if (message.method !== "expand") throw new Error(`no method ${message.method}`);
		const { file, text, libraries: listing } = message.params;
		const key = `${listing}\u0000${file}\u0000${text}`;
		if (known.has(key)) return known.get(key);
		if (!tables.has(listing)) { tables.clear(); known.clear(); tables.set(listing, macroTable(listing)); }
		const result = await expansionsOf(file, text, tables.get(listing), srv);
		// Only each file's latest text is worth keeping.
		for (const old of known.keys()) if (old.split("\u0000")[1] === file) known.delete(old);
		known.set(key, result);
		return result;
	};
	let buffer = Buffer.alloc(0), busy = Promise.resolve();
	process.stdin.on("data", (chunk) => {
		buffer = Buffer.concat([buffer, chunk]);
		for (;;) {
			const header = buffer.indexOf("\r\n\r\n");
			if (header < 0) return;
			const length = Number(/content-length:\s*(\d+)/i.exec(buffer.toString("latin1", 0, header))?.[1] ?? 0);
			if (buffer.length < header + 4 + length) return;
			const message = JSON.parse(buffer.toString("utf8", header + 4, header + 4 + length));
			buffer = buffer.subarray(header + 4 + length);
			busy = busy.then(async () => {
				const reply = await answer(message).then((result) => ({ result }), (error) => ({ error: { code: -32000, message: String(error?.message ?? error) } }));
				const body = Buffer.from(JSON.stringify({ jsonrpc: "2.0", id: message.id, ...reply }));
				process.stdout.write(`Content-Length: ${body.length}\r\n\r\n`);
				process.stdout.write(body);
			});
		}
	});
	process.stdin.on("end", () => { busy.then(() => { running?.close(); process.exit(0); }); });
}

if (mode === "libraries") await libraries();
else if (mode === "serve") await serve();
else { console.error("usage: expand.mjs libraries | serve"); process.exit(2); }
