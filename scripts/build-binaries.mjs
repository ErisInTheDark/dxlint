// Builds the release binaries the npm package ships into package/bin.
//   node scripts/build-binaries.mjs [--tree <commit>] [win32-x64|linux-x64|darwin-arm64 ...]   (default: HEAD, all)
//   node scripts/build-binaries.mjs --local   (npm run build:local)
// --local builds this host's binary only, with the incremental `local`
// profile (Cargo.toml): minutes after the first build, so checkouts linking
// package/ get engine changes between releases. It never stamps.
// linux-x64 is a static musl build linked with rust-lld (.cargo/config.toml),
// so it builds on Windows too: `rustup target add x86_64-unknown-linux-musl`.
// The macOS build links with the toolchain's rust-lld (scripts/darwin-link.cmd,
// so Windows hosts only) against zig's libSystem stub (no Apple SDK):
// `pip install ziglang`, `rustup target add aarch64-apple-darwin`. Zig's own
// linker built binaries that crash at start. Apple Silicon only: Intel Macs
// get no binary.
// The Windows build uses the profile scripts/build-profile.mjs leaves: it runs
// ~15% faster, and a stale profile only gains less.
// One cargo run builds every target side by side, one job per target.
// Release builds compile a git tree, never the worktree: `--tree <commit>`
// (default HEAD) is exported into target/binsrc and built there, so edits
// nobody committed (another agent's, mid-build ones) never ship. Building
// every platform stamps package/source.sha256 with that tree's source hash; a
// partial build removes the stamp, so publishing waits for a full one.
// --local builds the worktree: it is for trying uncommitted changes.
import fs from "node:fs";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { exportTree, root, removeStamp, replaceFile, sourceHash, treeOf, windowsProfile, writeStamp } from "./binary-sources.mjs";
const platforms = {
  // The host build: it also refreshes target/release/dxlint.exe, for editors pointed there.
  "win32-x64": { target: "x86_64-pc-windows-msvc", built: "dxlint.exe", shipped: "dxlint-win32-x64.exe", env: windowsEnv, refresh: "dxlint.exe" },
  "linux-x64": { target: "x86_64-unknown-linux-musl", built: "dxlint", shipped: "dxlint-linux-x64" },
  "darwin-arm64": { target: "aarch64-apple-darwin", built: "dxlint", shipped: "dxlint-darwin-arm64", env: darwinEnv },
};

function windowsEnv(sources) {
  if (process.platform !== "win32") throw new Error("win32-x64 builds on Windows only");
  const profile = path.join(sources, path.relative(root, windowsProfile));
  if (!fs.existsSync(profile)) return {};
  return { CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS: `-Cprofile-use=${profile.replaceAll("\\", "/")} -Cllvm-args=-pgo-warn-missing-function=false` };
}

// rust-lld as ld64.lld, finding libSystem in the ziglang Python package.
function darwinEnv() {
  if (process.platform !== "win32") throw new Error("darwin-arm64 builds on Windows only (scripts/darwin-link.cmd)");
  const found = spawnSync("python", ["-c", "import ziglang, os; print(os.path.dirname(ziglang.__file__))"], { encoding: "utf8" });
  if (found.status !== 0) throw new Error("macOS builds need zig's libSystem stub: pip install ziglang");
  const stubs = path.join(found.stdout.trim(), "lib", "libc", "darwin").replaceAll("\\", "/");
  const sysroot = spawnSync("rustc", ["--print", "sysroot"], { encoding: "utf8" }).stdout.trim();
  const host = /^host: (.+)$/m.exec(spawnSync("rustc", ["-vV"], { encoding: "utf8" }).stdout)[1];
  return {
    SDKROOT: stubs,
    DXLINT_RUST_LLD: path.join(sysroot, "lib", "rustlib", host, "bin", "rust-lld.exe"),
    CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER: path.join(root, "scripts", "darwin-link.cmd"),
    CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS: `-C linker-flavor=ld64.lld -C link-arg=-L${stubs}`,
  };
}


const args = process.argv.slice(2);
const local = args.includes("--local");
const treeAt = args.indexOf("--tree");
const treeish = treeAt >= 0 ? args[treeAt + 1] : "HEAD";
if (!treeish || treeish.startsWith("--")) throw new Error("--tree needs a commit or tree");
const platformArgs = args.filter((arg, i) => arg !== "--local" && i !== treeAt && i !== treeAt + 1);
const host = `${process.platform}-${process.arch}`;
if (local && !platforms[host]) throw new Error(`no local build for ${host}; known: ${Object.keys(platforms).join(", ")}`);
if (local && treeAt >= 0) throw new Error("--local builds the worktree; --tree is for release builds");
const wanted = local ? [host] : platformArgs;
for (const name of wanted) if (!platforms[name]) throw new Error(`unknown platform ${name}; known: ${Object.keys(platforms).join(", ")}`);
const building = (wanted.length ? [...new Set(wanted)] : Object.keys(platforms)).map(name => ({ name, ...platforms[name] }));
// The linker's temporary files stay in the workspace, like check.mjs's.
const tmp = path.join(root, "target", "tmp");
fs.mkdirSync(tmp, { recursive: true });
const sources = local ? root : path.join(root, "target", "binsrc");
let hash = null;
if (!local) {
  const tree = treeOf(treeish);
  console.log(`building tree ${tree} (${treeish})`);
  exportTree(tree, sources);
  hash = sourceHash(tree);
}
// Outputs land in the workspace's target/ either way.
const env = Object.assign({ ...process.env, TMP: tmp, TEMP: tmp, CARGO_TARGET_DIR: path.join(root, "target") }, ...building.map(platform => platform.env?.(sources) ?? {}));
const profile = local ? "local" : "release";
removeStamp();
const result = spawnSync("cargo", ["build", "--profile", profile, "--locked", "--bin", "dxlint", "-j", String(building.length), ...building.flatMap(platform => ["--target", platform.target])],
  { cwd: sources, stdio: "inherit", env });
if (result.status !== 0) process.exit(result.status ?? 1);
for (const { name, target, built, shipped, refresh } of building) {
  const binary = path.join(root, "target", target, profile, built);
  const destination = path.join(root, "package", "bin", shipped);
  replaceFile(binary, destination);
  fs.chmodSync(destination, 0o755);
  console.log(`${name}: package/bin/${shipped}`);
  if (refresh) {
    try {
      fs.mkdirSync(path.join(root, "target", "release"), { recursive: true });
      fs.copyFileSync(binary, path.join(root, "target", "release", refresh));
    } catch (error) {
      console.warn(`target/release/${refresh} not refreshed (${error.code}): close what runs it and copy ${path.relative(root, binary)}`);
    }
  }
}
if (building.length === Object.keys(platforms).length) {
  writeStamp(hash);
  console.log("stamped package/source.sha256");
}
