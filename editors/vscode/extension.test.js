const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const test = require("node:test");

const root = path.resolve("workspace");
const packageBinary = path.join(root, "package", "bin", "dxlint-win32-x64.exe");
const installed = path.join(root, "node_modules", "@inthedark", "dxlint");
const installedBinary = path.join(installed, "bin", "dxlint-win32-x64.exe");

// Activates the extension against a fake file system: `files` maps binary
// paths to mtimes, `dirs` lists existing directories.
// Timers run only when a test says so (`timers.run()`).
function fakeTimers() {
  const pending = new Map();
  let next = 0;
  return {
    setTimeout: (run) => { pending.set(++next, run); return next; },
    clearTimeout: (id) => pending.delete(id),
    get count() { return pending.size; },
    run() {
      const due = [...pending.values()];
      pending.clear();
      due.forEach((run) => run());
    },
  };
}

// Lets started restarts finish.
const settled = () => new Promise((resolve) => setImmediate(resolve));

async function activate({ files = {}, dirs = [], configured } = {}) {
  const errors = [], servers = [], polls = [], watchers = [];
  const timers = fakeTimers();
  const noop = () => ({ dispose() {} });
  const createFileSystemWatcher = (pattern) => {
    const listeners = [];
    const watcher = {
      pattern, disposed: false, listeners,
      onDidCreate: (listener) => listeners.push(listener), onDidChange: (listener) => listeners.push(listener), onDidDelete: (listener) => listeners.push(listener),
      dispose() { watcher.disposed = true; },
    };
    watchers.push(watcher);
    return watcher;
  };
  const vscode = {
    workspace: {
      isTrusted: true, workspaceFolders: [{ uri: { scheme: "file", fsPath: root } }],
      getConfiguration: () => ({ get: (name, fallback) => name === "path" ? configured : fallback }),
      onDidChangeWorkspaceFolders: noop, onDidChangeConfiguration: noop,
      onDidGrantWorkspaceTrust: noop, createFileSystemWatcher, onDidCloseTextDocument: noop,
    },
    RelativePattern: class { constructor(base, pattern) { this.base = base.fsPath; this.pattern = pattern; } },
    Uri: { file: (fsPath) => ({ scheme: "file", fsPath }) },
    window: {
      visibleTextEditors: [], createOutputChannel: () => ({}),
      onDidChangeActiveTextEditor: noop, onDidChangeVisibleTextEditors: noop,
      tabGroups: { onDidChangeTabs: noop }, showErrorMessage: text => { errors.push(text); return Promise.resolve(); },
    },
    commands: { registerCommand: noop },
    languages: { registerDocumentSemanticTokensProvider: noop },
    EventEmitter: class { event() {} fire() {} dispose() {} },
  };
  // Each dxlint server declares one hosted server, run by its own exe.
  const hostedClients = [];
  class LanguageClient {
    constructor(id, _name, server) {
      this.server = server;
      if (id === "dxlint") servers.push(server);
      else hostedClients.push(this);
    }
    async start() {}
    isRunning() { return false; }
    needsStop() { return true; }
    async stop() { this.stopped = true; }
    onNotification() {}
    async sendRequest(method) {
      return method === "dxlint/servers" ? [{ name: "ts", cwd: root, argv: [this.server.command, "host", "ts"], files: [], settings: [], commands: [] }] : undefined;
    }
  }
  const copies = new Set();
  const io = {
    statSync(file) {
      if (!(file in files)) throw new Error("missing");
      return { isFile: () => true, mtimeMs: files[file], size: 1 };
    },
    realpathSync: file => file,
    existsSync: file => file in files || copies.has(file) || dirs.includes(file),
    mkdirSync() {}, readdirSync: () => [], unwatchFile() {}, rmSync() {},
    watchFile: (file, _options, listener) => polls.push({ file, listener }),
    copyFileSync: (_from, to) => copies.add(to),
    renameSync: (from, to) => { copies.delete(from); copies.add(to); },
  };
  const context = { module: { exports: {} }, process: { platform: "win32", arch: "x64", env: { DXLINT_LIBRARY: "inherited-library" } },
    setTimeout: timers.setTimeout, clearTimeout: timers.clearTimeout, require: name => ({
      fs: io, path, vscode, "vscode-languageclient/node": { LanguageClient },
      "./tokens": require("./tokens"), "./colours": require("./colours"), "./servers": require("./servers"),
    })[name] };
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, "extension.js"), "utf8"), context);
  await context.module.exports.activate({ storageUri: { fsPath: path.resolve("extension-storage") }, subscriptions: [] });
  // A library file changed, as the newest library watcher reports it.
  const libraryEdit = () => watchers.filter((w) => w.pattern?.pattern === "{std,rules}/**" && !w.disposed).at(-1)?.listeners[0]();
  // The polled binary at `file` now has mtime `mtimeMs`.
  const binaryEdit = (file, mtimeMs) => {
    const before = files[file];
    files[file] = mtimeMs;
    polls.filter((poll) => poll.file === file).forEach((poll) => poll.listener({ mtimeMs, size: 1 }, { mtimeMs: before, size: 1 }));
  };
  await settled();
  return { servers, hostedClients, errors, timers, watchers, libraryEdit, binaryEdit };
}

const library = dir => [path.join(dir, "std"), path.join(dir, "rules")];

test("a project runs its dev dependency from a copy, with the package's library", async () => {
  const { servers, errors } = await activate({ files: { [installedBinary]: 1 }, dirs: library(installed) });
  assert.deepEqual(errors, []);
  assert.notEqual(servers[0].command, installedBinary);
  assert.equal(servers[0].options.env.DXLINT_LIBRARY, installed);
});

test("a package installed in a folder above the workspace (a monorepo root) is found", async () => {
  const above = path.join(path.dirname(root), "node_modules", "@inthedark", "dxlint");
  const { servers, errors } = await activate({ files: { [path.join(above, "bin", "dxlint-win32-x64.exe")]: 1 }, dirs: library(above) });
  assert.deepEqual(errors, []);
  assert.equal(servers[0].options.env.DXLINT_LIBRARY, above);
});

test("dxlint's own checkout runs its package with the checkout's library", async () => {
  const { servers, errors } = await activate({ files: { [packageBinary]: 1 }, dirs: library(root) });
  assert.deepEqual(errors, []);
  assert.equal(servers[0].options.env.DXLINT_LIBRARY, root);
});

test("without the package nothing starts, and the error says how to install it", async () => {
  const { servers, errors } = await activate();
  assert.equal(servers.length, 0);
  assert.match(errors[0], /npm install --save-dev @inthedark\/dxlint/);
});

test("a package binary with no library above it does not start", async () => {
  const { servers, errors } = await activate({ files: { [installedBinary]: 1 } });
  assert.equal(servers.length, 0);
  assert.equal(errors.length, 1);
});

test("a configured path wins and keeps the inherited library", async () => {
  const { servers } = await activate({ files: { [installedBinary]: 1 }, dirs: library(installed), configured: "C:/tools/dxlint.exe" });
  assert.equal(servers[0].command, "C:/tools/dxlint.exe");
  assert.equal(servers[0].options.env.DXLINT_LIBRARY, "inherited-library");
});

test("a library edit restarts the server once the edits settle", async () => {
  const project = await activate({ files: { [installedBinary]: 1 }, dirs: library(installed) });
  project.libraryEdit();
  project.libraryEdit();
  assert.equal(project.servers.length, 1, "nothing restarts before the edits settle");
  project.timers.run();
  await settled();
  assert.equal(project.servers.length, 2);
  project.timers.run();
  await settled();
  assert.equal(project.servers.length, 2, "the new server's start is no change");
  assert.equal(project.hostedClients.length, 1, "a hosted server whose entry is unchanged keeps running");
  assert.equal(project.hostedClients[0].stopped, undefined);
});

test("a new binary restarts the hosted servers it runs", async () => {
  const project = await activate({ files: { [installedBinary]: 1 }, dirs: library(installed) });
  project.binaryEdit(installedBinary, 2);
  project.timers.run();
  await settled();
  assert.equal(project.hostedClients.length, 2);
  assert.equal(project.hostedClients[0].stopped, true);
});

test("a publish's binary and library writes restart once", async () => {
  const project = await activate({ files: { [installedBinary]: 1 }, dirs: library(installed) });
  project.libraryEdit();
  project.binaryEdit(installedBinary, 2);
  project.libraryEdit();
  assert.equal(project.timers.count, 1);
  project.timers.run();
  await settled();
  assert.equal(project.servers.length, 2);
});

test("a binary moved aside and copied back unchanged restarts nothing", async () => {
  const project = await activate({ files: { [installedBinary]: 1 }, dirs: library(installed) });
  project.binaryEdit(installedBinary, 5);
  project.binaryEdit(installedBinary, 1);
  project.timers.run();
  await settled();
  assert.equal(project.servers.length, 1);
});

test("a configured path watches no library", async () => {
  const project = await activate({ files: { [installedBinary]: 1 }, dirs: library(installed), configured: "C:/tools/dxlint.exe" });
  assert.equal(project.libraryEdit(), undefined);
  assert.equal(project.timers.count, 0);
});

test("a configured bare name runs from PATH through a shell", async () => {
  const { servers } = await activate({ configured: "dxlint" });
  assert.equal(servers[0].command, "dxlint");
  assert.equal(servers[0].options.shell, true);
});
