// Proc-macro expansions of a Cargo workspace, for `.rs/typescript`'s
// `rs_expansions` (a `.dx` `command`, run from the workspace root; speaks
// dxlint's command protocol: `dxlint-input` lines, then the payload).
//
// `cargo check` builds the proc-macro libraries; the toolchain's
// `rust-analyzer-proc-macro-srv` (rustc's sysroot, `libexec`) lists their
// macros and expands each `#[derive(...)]`, attribute and item-level `name!`
// of the workspace that names one (by its last path segment). Payload:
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

// ---- the workspace and its proc-macro libraries ----------------------------

input(path.join(root, "Cargo.lock"));
const metadata = JSON.parse(execFileSync("cargo", ["metadata", "--format-version", "1", "--no-deps"], { encoding: "utf8", maxBuffer: 1 << 28 }));
const packages = metadata.packages.map((p) => ({ name: p.name, dir: path.dirname(p.manifest_path), roots: p.targets.map((t) => path.dirname(t.src_path)) }));

const libraries = await new Promise((done, fail) => {
	const found = [];
	const cargo = spawn("cargo", ["check", "--workspace", "--all-targets", "--message-format=json"], { stdio: ["ignore", "pipe", "pipe"] });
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
	cargo.stderr.on("data", () => {});
	// One crate can take longer to build than dxlint waits without progress.
	const alive = setInterval(() => input(path.join(root, "Cargo.lock")), 20000);
	cargo.on("error", (error) => { clearInterval(alive); fail(error); });
	// A failed check still built what it could.
	cargo.on("close", () => { clearInterval(alive); done([...new Set(found)]); });
});

// ---- the toolchain's proc-macro server ---------------------------------------

const sysroot = execFileSync("rustc", ["--print", "sysroot"], { encoding: "utf8" }).trim();
const server = path.join(sysroot, "libexec", process.platform === "win32" ? "rust-analyzer-proc-macro-srv.exe" : "rust-analyzer-proc-macro-srv");
if (!existsSync(server)) {
	console.error(`no proc-macro server at ${server} (rustup component add rust-analyzer)`);
	process.exit(1);
}
const env = { ...process.env, RUST_ANALYZER_INTERNALS_DO_NOT_USE: "this is unstable" };
// It links rustc's own libraries.
for (const name of ["PATH", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH"]) {
	const dir = path.join(sysroot, name === "PATH" ? "bin" : "lib");
	const key = Object.keys(env).find((k) => k.toUpperCase() === name) ?? name;
	env[key] = env[key] ? `${dir}${path.delimiter}${env[key]}` : dir;
}
const srv = spawn(server, [], { env, stdio: ["pipe", "pipe", "pipe"] });
let stderr = "";
srv.stderr.on("data", (chunk) => { stderr = (stderr + chunk).slice(-4000); });
let pending = null, buffered = "";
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

const version = (await ask({ ApiVersionCheck: {} })).ApiVersionCheck;
if (version < 6) {
	console.error(`proc-macro server API ${version}; this needs 6`);
	process.exit(1);
}
// name -> { library, kind } ("CustomDerive", "Attr", "FuncLike"); the first library wins.
const macros = new Map();
for (const library of libraries) {
	const listed = (await ask({ ListMacros: { dylib_path: library } })).ListMacros;
	if (!listed.Ok) continue;
	input(library);
	for (const [name, kind] of listed.Ok) if (!macros.has(name)) macros.set(name, { library, kind });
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
function sites(tokens, out) {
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
		if (head.some((t) => t.kind === "ident" && t.text === "mod") && head.at(-1)?.kind === "group" && head.at(-1).delimiter === "{") sites(head.at(-1).tokens, out);
	}
}

function rustFiles(dir, found = []) {
	for (const name of readdirSync(dir)) {
		const full = path.join(dir, name);
		if (statSync(full).isDirectory()) { if (name !== "target") rustFiles(full, found); }
		else if (name.endsWith(".rs")) found.push(full);
	}
	return found;
}

// ---- expand ---------------------------------------------------------------------

const expansions = [], errors = [];
const seen = new Set();
for (const pkg of packages) {
	for (const dir of [...new Set(pkg.roots)]) {
		for (const file of rustFiles(dir)) {
			if (seen.has(file)) continue;
			seen.add(file);
			const text = readFileSync(file, "utf8");
			input(file);
			if (macros.size === 0) continue;
			const found = [];
			sites(lex(text).tokens, found);
			for (const site of found) {
				const { library } = macros.get(site.macro);
				const answer = await ask({ ExpandMacro: {
					lib: library,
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
					expansions.push({ file: relative(file), offset, macro: site.macro, text: expanded });
				} else errors.push({ file: relative(file), offset, macro: site.macro, message: String(result?.Err ?? JSON.stringify(answer)).slice(0, 2000) });
			}
		}
	}
}
srv.stdin.end();
process.stdout.write(JSON.stringify({ expansions, errors }));
