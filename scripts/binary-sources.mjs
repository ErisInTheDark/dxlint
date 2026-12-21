// What the package binaries are compiled from, and the stamp tying
// package/bin to it. Sources are a git tree, never the worktree: other agents'
// uncommitted edits must not leak into a release or block publishing.
// build-binaries.mjs builds an exported tree and stamps package/source.sha256
// after building every platform; publish-package.mjs refuses a stamp that
// doesn't match HEAD's sources.
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

export const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
export const stampPath = path.join(root, "package", "source.sha256");
export const windowsProfile = path.join(root, "scripts", "dxlint-win32-x64.profdata");
const inputs = ["src", "crates", "build.rs", "Cargo.toml", "Cargo.lock", ".cargo/config.toml", path.relative(root, windowsProfile).replaceAll("\\", "/")];

function git(args, input) {
  const result = spawnSync("git", args, { cwd: root, input, maxBuffer: 2 ** 31 });
  if (result.status !== 0) throw new Error(`git ${args.join(" ")}: ${result.stderr.toString().trim()}`);
  return result.stdout;
}

// `tree`'s files under `paths` (all when none): [{ file, id }], sorted.
function entries(tree, paths = []) {
  return git(["ls-tree", "-r", "-z", tree, "--", ...paths]).toString("utf8").split("\0").filter(Boolean)
    .map(line => /^\d+ (\w+) (\w+)\t(.*)$/s.exec(line))
    .filter(match => match[1] === "blob")
    .map(match => ({ id: match[2], file: match[3] }))
    .sort((a, b) => (a.file < b.file ? -1 : a.file > b.file ? 1 : 0));
}

// Each listed blob's bytes, in order.
function blobs(list) {
  if (list.length === 0) return [];
  const out = git(["cat-file", "--batch"], list.map(entry => entry.id).join("\n") + "\n");
  const bytes = [];
  let at = 0;
  for (const _ of list) {
    const header = out.indexOf(10, at);
    const size = Number(out.subarray(at, header).toString().split(" ")[2]);
    bytes.push(out.subarray(header + 1, header + 1 + size));
    at = header + 1 + size + 1;
  }
  return bytes;
}

// The tree `treeish` names.
export function treeOf(treeish) {
  return git(["rev-parse", `${treeish}^{tree}`]).toString().trim();
}

// Line endings are normalised: a Windows build and a Linux checkout agree.
export function sourceHash(treeish = "HEAD") {
  const list = entries(treeOf(treeish), inputs);
  const hash = crypto.createHash("sha256");
  blobs(list).forEach((bytes, i) => {
    hash.update(`${list[i].file}\0`);
    hash.update(bytes.toString("utf8").replaceAll("\r\n", "\n"));
    hash.update("\0");
  });
  return hash.digest("hex");
}

// Writes `treeish`'s files (the built binaries aside) into `dir`, rewriting
// only changed ones so cargo stays incremental, and removing ones an earlier
// export wrote that left the tree.
export function exportTree(treeish, dir) {
  const list = entries(treeOf(treeish)).filter(entry => !entry.file.startsWith("package/bin/dxlint-"));
  const record = path.join(dir, ".exported.json");
  const before = fs.existsSync(record) ? JSON.parse(fs.readFileSync(record, "utf8")) : [];
  const now = new Set(list.map(entry => entry.file));
  for (const file of before) if (!now.has(file)) fs.rmSync(path.join(dir, file), { force: true });
  blobs(list).forEach((bytes, i) => {
    const file = path.join(dir, list[i].file);
    if (fs.existsSync(file) && fs.readFileSync(file).equals(bytes)) return;
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, bytes);
  });
  fs.writeFileSync(record, JSON.stringify([...now]));
}

// `hash`: of the tree that was built.
export function writeStamp(hash) {
  fs.writeFileSync(stampPath, `${hash}\n`);
}

export function removeStamp() {
  fs.rmSync(stampPath, { force: true });
}

export function checkStamp() {
  const stamped = fs.existsSync(stampPath) ? fs.readFileSync(stampPath, "utf8").trim() : null;
  if (stamped !== sourceHash("HEAD")) {
    throw new Error("package/bin was built from other sources than HEAD's src/, crates/ and Cargo files; commit the sources, then run npm run build:binaries");
  }
}

// Linked checkouts may be running a binary, which Windows won't let anything
// overwrite or delete but does let move: it moves aside until nothing runs it.
const replaced = path.join(root, "target", "replaced-binaries");
let moved = 0;

// Moves `file` out of the way, if it is there.
export function moveAside(file) {
  fs.mkdirSync(replaced, { recursive: true });
  for (const old of fs.readdirSync(replaced)) {
    try {
      fs.rmSync(path.join(replaced, old), { force: true });
    } catch {
      // Still running.
    }
  }
  if (fs.existsSync(file)) fs.renameSync(file, path.join(replaced, `${path.basename(file)}-${process.pid}-${moved++}`));
}

// Copies `from` over `to`, even while `to` runs.
export function replaceFile(from, to) {
  moveAside(to);
  fs.copyFileSync(from, to);
}
