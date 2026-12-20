// Thin client: all linting happens in `dxlint lsp`.
const fs = require("fs");
const path = require("path");
const vscode = require("vscode");
const { LanguageClient } = require("vscode-languageclient/node");
const tokens = require("./tokens");
const { DocumentColours } = require("./colours");
const servers = require("./servers");

const EXE = process.platform === "win32" ? ".exe" : "";
const PLATFORM_BINARY = `dxlint-${process.platform}-${process.arch}${EXE}`;
const PACKAGE = path.join("node_modules", "@inthedark", "dxlint");
// Binaries are polled rather than watched: `files.watcherExclude` often
// excludes `node_modules`, and polling works before a file exists.
const BUILD_POLL_MS = 1000;
// An install or publish writes the binary and many library files: restart
// once they all settle. Longer than a poll, so one install is one restart.
const PACKAGE_SETTLE_MS = 1500;

let client;
// The running client once a start settles (undefined if it failed); a
// restart replaces it at once, so asks made meanwhile wait for the new one.
let ready = Promise.resolve(undefined);
// Where binaries are copied to before running (per workspace).
let copiesDir;
// Identity of the package binary the server runs.
let runningBuild;
// The server reads its library once, so any change to it needs a new server.
let libraryWatcher;
let libraryChanged = false;
let rebuildTimer;
// Binary paths currently polled by `watchBuilds`.
let watchedBuilds = [];

function workspaceRoots() {
  return (vscode.workspace.workspaceFolders || [])
    .filter((folder) => folder.uri.scheme === "file")
    .map((folder) => folder.uri.fsPath);
}

// Where node finds the `@inthedark/dxlint` package from a folder: its
// node_modules, or one above it (workspace roots); pnpm links it there too.
// Checked by hand each time: node's own resolver caches, so an upgrade would
// keep the old path until VS Code restarts.
function packageDirs(root) {
  const dirs = [];
  for (let dir = root; ; dir = path.dirname(dir)) {
    dirs.push(path.join(dir, PACKAGE));
    if (path.dirname(dir) === dir) {
      return dirs;
    }
  }
}

// The dxlint package's binary for this platform: the project's dependency,
// else (in dxlint's own checkout) the package being built.
function candidates() {
  return workspaceRoots().flatMap((root) => [
    ...packageDirs(root).map((dir) => path.join(dir, "bin", PLATFORM_BINARY)),
    path.join(root, "package", "bin", PLATFORM_BINARY),
  ]);
}

function unwatchBuilds() {
  for (const file of watchedBuilds) {
    fs.unwatchFile(file);
  }
  watchedBuilds = [];
}

function watchBuilds() {
  unwatchBuilds();
  watchedBuilds = candidates();
  for (const file of watchedBuilds) {
    fs.watchFile(file, { interval: BUILD_POLL_MS }, (curr, prev) => {
      if (curr.mtimeMs !== prev.mtimeMs || curr.size !== prev.size) {
        onPackageChanged();
      }
    });
  }
}

function statBinary(file) {
  try {
    const stat = fs.statSync(file);
    return stat.isFile() ? { path: file, mtimeMs: stat.mtimeMs, size: stat.size, key: `${file}|${stat.mtimeMs}|${stat.size}` } : undefined;
  } catch {
    return undefined;
  }
}

// The first package binary that exists. Trusted workspaces only: this
// executes a binary from the workspace.
function workspaceBinary() {
  return vscode.workspace.isTrusted ? candidates().map(statBinary).find(Boolean) : undefined;
}

// The library (std/, rules/) a binary runs with: the nearest directory above
// it holding both, as the binary itself would find from where it lies.
function libraryOf(binary) {
  let dir = path.dirname(fs.realpathSync(binary));
  for (;;) {
    if (["std", "rules"].every((name) => fs.existsSync(path.join(dir, name)))) {
      return dir;
    }
    const parent = path.dirname(dir);
    if (parent === dir) {
      throw new Error(`no std/ and rules/ above ${binary}`);
    }
    dir = parent;
  }
}

// Runs a copy, so npm or a rebuild can always replace the original (a running
// exe is locked on Windows). Copies are named by build identity, and older
// ones are removed while no server runs from them.
function copyOfBuild(build) {
  if (!copiesDir) {
    return build.path;
  }
  const name = `dxlint-${Math.trunc(build.mtimeMs)}-${build.size}${EXE}`;
  const copy = path.join(copiesDir, name);
  fs.mkdirSync(copiesDir, { recursive: true });
  for (const old of fs.readdirSync(copiesDir)) {
    if (old !== name) {
      try {
        fs.rmSync(path.join(copiesDir, old), { force: true });
      } catch {
        // Still running (another window's server); the next start retries.
      }
    }
  }
  if (!fs.existsSync(copy)) {
    const partial = `${copy}.partial`;
    fs.copyFileSync(build.path, partial);
    fs.renameSync(partial, copy);
  }
  return copy;
}

// `dxlint.path` if set (relative paths resolve against the first workspace
// folder; a bare name is looked up on PATH), else the package's binary.
function resolveServer(configured) {
  if (configured) {
    const [root] = workspaceRoots();
    if (!/[\\/]/.test(configured)) {
      // On Windows a PATH command is often an npm `.cmd` shim, which only a shell runs.
      return { command: configured, shell: process.platform === "win32" };
    }
    return { command: path.isAbsolute(configured) || !root ? configured : path.resolve(root, configured) };
  }
  const build = workspaceBinary();
  if (!build) {
    throw new Error("this project has no @inthedark/dxlint");
  }
  return { library: libraryOf(build.path), command: copyOfBuild(build), build };
}

// The package changed (installed, updated, rebuilt, published): restart once
// it settles, if its library changed or it now holds a different binary.
function onPackageChanged() {
  clearTimeout(rebuildTimer);
  rebuildTimer = setTimeout(() => {
    if (vscode.workspace.getConfiguration("dxlint").get("path")) {
      return;
    }
    const build = workspaceBinary();
    if (build && (libraryChanged || build.key !== runningBuild)) {
      restartServer({ hosted: false });
    }
  }, PACKAGE_SETTLE_MS);
}

function unwatchLibrary() {
  libraryWatcher?.dispose();
  libraryWatcher = undefined;
  libraryChanged = false;
}

// The library lies outside the workspace (a package, or a linked checkout),
// where the server's own file events never reach.
function watchLibrary(library) {
  unwatchLibrary();
  if (!library) {
    return;
  }
  libraryWatcher = vscode.workspace.createFileSystemWatcher(new vscode.RelativePattern(vscode.Uri.file(library), "{std,rules}/**"));
  const changed = () => {
    libraryChanged = true;
    onPackageChanged();
  };
  libraryWatcher.onDidCreate(changed);
  libraryWatcher.onDidChange(changed);
  libraryWatcher.onDidDelete(changed);
}

function createClient({ command, library, shell }) {
  const config = vscode.workspace.getConfiguration("dxlint");
  // No `transport`: TransportKind.stdio appends `--stdio`, which `dxlint lsp`
  // rejects. Plain executables talk over stdio anyway.
  const serverOptions = { command, args: ["lsp"], options: {
    env: { ...process.env, ...(library ? { DXLINT_LIBRARY: library } : {}) },
    ...(shell ? { shell: true } : {}),
  } };
  const clientOptions = {
    // The server decides which files it owns (via `lang` in .dx), so
    // every file document is offered to it.
    documentSelector: [{ scheme: "file" }],
    initializationOptions: {
      scanWorkspace: config.get("scanWorkspace", true),
      inspectHover: config.get("inspectHover", false),
      // `command` items in .dx run programs: only in trusted workspaces.
      runCommands: vscode.workspace.isTrusted,
    },
    synchronize: {
      // Disk changes refresh background results and reload the config.
      fileEvents: vscode.workspace.createFileSystemWatcher("**/*"),
    },
    middleware: {
      // For files owned by a hosted server (e.g. TypeScript), HostedServers'
      // middleware calls dxlint first and falls back to the hosted server:
      // suppress dxlint's direct provider there to avoid duplicate calls.
      provideDefinition: (document, position, token, next) =>
        hosted.servesDocument(document) ? null : next(document, position, token),
      provideReferences: (document, position, context, token, next) =>
        hosted.servesDocument(document) ? null : next(document, position, context, token),
    },
  };
  return new LanguageClient("dxlint", "dxlint", serverOptions, clientOptions);
}

// Files the user is looking at (active first) and files open in tabs, so the
// server lints them before the rest of the workspace.
function focusParams() {
  const isFile = (uri) => uri.scheme === "file";
  const asUri = (uri) => client.code2ProtocolConverter.asUri(uri);
  const active = vscode.window.activeTextEditor;
  const editors = [active, ...vscode.window.visibleTextEditors.filter((e) => e !== active)].filter(Boolean);
  const tabs = vscode.window.tabGroups.all
    .flatMap((group) => group.tabs)
    .map((tab) => tab.input)
    .flatMap((input) =>
      input instanceof vscode.TabInputText
        ? [input.uri]
        : input instanceof vscode.TabInputTextDiff
          ? [input.modified]
          : [],
    );
  return {
    visible: editors.map((e) => e.document.uri).filter(isFile).map(asUri),
    tabs: tabs.filter(isFile).map(asUri),
  };
}

function sendFocus() {
  if (client && client.isRunning()) {
    // A client stopping mid-send has nothing left to prioritize.
    client.sendNotification("dxlint/focus", focusParams()).catch(() => {});
  }
}

// A start is under way: asks wait for it. Returns what settles it.
function starting() {
  let settle;
  ready = new Promise((resolve) => { settle = resolve; });
  return settle;
}

async function start(settle = starting()) {
  const configured = vscode.workspace.getConfiguration("dxlint").get("path");
  let command = configured || "dxlint";
  runningBuild = undefined;
  unwatchLibrary();
  try {
    const server = resolveServer(configured);
    command = server.command;
    // Watched before the server reads it: a change meanwhile restarts it too.
    watchLibrary(server.library);
    client = createClient(server);
    await client.start();
    runningBuild = server.build && server.build.key;
    settle(client);
    // A config reload may change how files are coloured and which servers run.
    client.onNotification("dxlint/configChanged", () => {
      recolour();
      hostServers(client);
    });
    // A newer dxlint owns the cache: restart if that starts another binary
    // (the server shows the error otherwise).
    client.onNotification("dxlint/outdated", onPackageChanged);
    // A new server may name other token types.
    legend = client.initializeResult?.capabilities?.experimental?.highlights?.tokenTypes ?? [];
    recolour();
    sendFocus();
    hostServers(client);
  } catch (error) {
    settle(undefined);
    uncolour();
    // Not awaited: activation shouldn't block on the user dismissing this.
    const openSettings = "Open Settings";
    vscode.window
      .showErrorMessage(
        `dxlint: couldn't start \`${command}\` (${error.message || error}). ` +
          "Install it in the project (npm install --save-dev @inthedark/dxlint) or set dxlint.path.",
        openSettings,
      )
      .then((choice) => {
        if (choice === openSettings) {
          vscode.commands.executeCommand("workbench.action.openSettings", "dxlint.path");
        }
      });
  }
}

// The token types the running server's highlights name.
let legend = [];

// What the `.dx` `highlight`s colour in a document (`.dx` files: their own
// words), as token data over `legend`, from the server once it runs.
async function serverTokens(uri) {
  const running = await ready;
  if (!running) {
    return [];
  }
  return (await running.sendRequest("dxlint/semanticTokens", { textDocument: { uri: running.code2ProtocolConverter.asUri(uri) } })).data;
}

// Other servers' tokens for the whole document, in `legend`: a hosted
// server's own answer, else other extensions' range providers.
async function otherTokens(document, entry) {
  const own = await hosted.tokens(document);
  if (own) {
    return tokens.translate(own.data, own.legend, legend);
  }
  const range = new vscode.Range(0, 0, document.lineCount, 0);
  const [found, theirs] = await Promise.all([
    vscode.commands.executeCommand("vscode.provideDocumentRangeSemanticTokens", document.uri, range),
    entry.theirLegend ?? vscode.commands.executeCommand("vscode.provideDocumentRangeSemanticTokensLegend", document.uri, range),
  ]);
  entry.theirLegend = theirs;
  return found && theirs ? tokens.translate(found.data, theirs, legend) : [];
}

// Files a `.dx` highlights, and `.dx` files, are coloured by dxlint (the
// server knows the dx language; the extension ships no grammar, so new
// syntax needs no extension release), with other servers' tokens passed
// through. By file: its colours, and its provider while it is highlighted.
const coloured = new Map();

// Asks dxlint for Go to Definition / Find All References first on files owned
// by a hosted server; returns undefined when disabled, unavailable, or unknown
// so HostedServers seamlessly falls back to the hosted server (e.g. TS).
async function dxlintDefinition(document, position, token) {
  if (!vscode.workspace.getConfiguration("dxlint").get("navigation", true) || !client?.isRunning()) {
    return undefined;
  }
  const params = client.code2ProtocolConverter.asTextDocumentPositionParams(document, position);
  const found = await client.sendRequest("dxlint/definition", params, token);
  if (!Array.isArray(found) || !found.length) {
    return undefined;
  }
  return found.map((loc) => client.protocol2CodeConverter.asLocation(loc));
}

async function dxlintReferences(document, position, context, token) {
  if (!vscode.workspace.getConfiguration("dxlint").get("navigation", true) || !client?.isRunning()) {
    return undefined;
  }
  const params = {
    ...client.code2ProtocolConverter.asTextDocumentPositionParams(document, position),
    context: { includeDeclaration: Boolean(context?.includeDeclaration) },
  };
  const found = await client.sendRequest("dxlint/references", params, token);
  if (!Array.isArray(found)) {
    return undefined;
  }
  return found.map((loc) => client.protocol2CodeConverter.asLocation(loc));
}

// Language servers the project's `.dx` declares, run here (see servers.js).
const outputs = new Map();
const hosted = new servers.HostedServers({
  vscode,
  LanguageClient,
  isColoured: (document) => coloured.get(document.uri.toString())?.legendKey !== undefined,
  output: (name) => outputs.get(name) ?? outputs.set(name, vscode.window.createOutputChannel(`dxlint: ${name}`)).get(name),
  navigation: { definition: dxlintDefinition, references: dxlintReferences },
});

async function hostServers(running) {
  try {
    await hosted.update(await running.sendRequest("dxlint/servers"));
  } catch {
    // An older server has no `dxlint/servers`; the hosted ones keep running.
  }
}

// `.dx`-declared commands of the servers serving the active file, picked by title.
async function serverCommand() {
  const editor = vscode.window.activeTextEditor;
  const found = hosted.commandsFor(editor?.document);
  if (!found.length) {
    vscode.window.showInformationMessage("dxlint: no server declares a command for this file");
    return;
  }
  const picked = await vscode.window.showQuickPick(found.map((item) => ({ label: item.command.title, item })));
  if (picked) {
    await servers.runCommand(vscode, picked.item, editor);
  }
}

// `dxlint: Search`: what `.dx` `index` rules filed, through the searches the
// configs declare (`prefix:` first). The server matches and ranks; `text` (a
// keybinding's `args`) fills the box at first, else the config's `default`
// search's prefix: `.dx` says what the shared key opens on.
async function search(text) {
  if (!client?.isRunning()) {
    vscode.window.showInformationMessage("dxlint: the language server isn't running");
    return;
  }
  const pick = vscode.window.createQuickPick();
  pick.placeholder = "words, as loose as you like: reg it bran, it wt > 7";
  let asked = 0;
  const ask = async () => {
    const mine = ++asked;
    pick.busy = true;
    const answer = await client.sendRequest("dxlint/search", { query: pick.value, limit: 200 }).catch(() => undefined);
    if (mine !== asked) {
      return;
    }
    pick.busy = false;
    const items = answer?.items ?? [];
    const errors = (answer?.errors ?? []).map((error) => ({ label: `$(error) ${error}`, alwaysShow: true }))
      .concat((answer?.notes ?? []).map((note) => ({ label: `$(info) ${note}`, alwaysShow: true })));
    // Rows look as the config's `search/row` says; nothing asked yet: the
    // searches to start from.
    pick.items = errors.concat(items.length || pick.value.trim()
      ? items.map((item) => ({
        label: `${item.row?.icon ? `$(${item.row.icon}) ` : ""}${item.row?.label ?? ""}`,
        description: item.row?.description,
        detail: item.row?.detail,
        alwaysShow: true,
        item,
      }))
      : (answer?.prefixes ?? []).map(({ prefix, title }) => ({ label: `${prefix}:`, description: title, alwaysShow: true, prefix })));
  };
  pick.onDidChangeValue(ask);
  pick.onDidAccept(async () => {
    const [chosen] = pick.selectedItems;
    if (chosen?.prefix) {
      pick.value = `${chosen.prefix}:`;
      ask();
      return;
    }
    if (!chosen?.item) {
      return;
    }
    pick.hide();
    const { start, end } = chosen.item.range;
    const document = await vscode.workspace.openTextDocument(vscode.Uri.parse(chosen.item.uri));
    await vscode.window.showTextDocument(document, { selection: new vscode.Range(start.line, start.character, end.line, end.character) });
  });
  pick.onDidHide(() => pick.dispose());
  // A quick pick selects text it opens with (it has no `valueSelection`):
  // filled in once open, it gets the cursor after it instead.
  pick.show();
  if (typeof text !== "string") {
    const answer = await client.sendRequest("dxlint/search", { query: "", limit: 0 }).catch(() => undefined);
    const fallback = answer?.prefixes?.find((prefix) => prefix.default);
    text = fallback ? `${fallback.prefix}:` : "";
  }
  // Typing that began meanwhile wins.
  if (!pick.value) pick.value = text;
  ask();
}

// VS Code uses the answer of the newest among equally matching providers
// (another server's registration for the file's pattern matches as well), so
// dxlint registers again whenever another provider came first.
function registerColours(key, entry) {
  entry.registration?.dispose();
  entry.registration = vscode.languages.registerDocumentSemanticTokensProvider(
    { scheme: "file", pattern: vscode.Uri.parse(key).fsPath },
    {
      onDidChangeSemanticTokens: entry.changed.event,
      async provideDocumentSemanticTokens(asked) {
        stayFirst(key, asked.uri);
        try {
          return new vscode.SemanticTokens(new Uint32Array(await coloured.get(key).colours.tokens(asked.version)));
        } catch {
          // The editor keeps the colours it shows.
          throw new vscode.CancellationError();
        }
      },
    },
    new vscode.SemanticTokensLegend(legend, []),
  );
}

async function stayFirst(key, uri) {
  let first;
  try {
    first = await vscode.commands.executeCommand("vscode.provideDocumentSemanticTokensLegend", uri);
  } catch {
    return;
  }
  const entry = coloured.get(key);
  if (first && entry?.registration && first.tokenTypes.join() !== entry.legendKey) {
    registerColours(key, entry);
    entry.changed.fire();
  }
}

// Asks whether a visible file is highlighted (`again`: once more, as what
// colours it changed), and keeps its provider to match. A provider stays
// registered meanwhile, so the editor keeps the file's colours.
function colour(document, again = false) {
  const key = document.uri.toString();
  const old = coloured.get(key);
  if (document.uri.scheme !== "file" || !legend.length || (old && !again)) {
    return;
  }
  const entry = { ...(old ?? { changed: new vscode.EventEmitter() }), document, theirLegend: undefined };
  entry.colours = new DocumentColours({
    ours: () => serverTokens(document.uri),
    theirs: () => otherTokens(document, entry),
    refresh: () => entry.changed.fire(),
  });
  coloured.set(key, entry);
  entry.colours.ours(document.version).then((data) => {
    if (coloured.get(key) !== entry) {
      return;
    }
    const legendKey = data.length ? legend.join() : undefined;
    if (entry.legendKey !== legendKey) {
      entry.legendKey = legendKey;
      if (legendKey) {
        registerColours(key, entry);
      } else {
        entry.registration?.dispose();
        entry.registration = undefined;
      }
    }
    // Also asks again after an ask already running (of the providers before this one).
    entry.changed.fire();
  }).catch(() => coloured.get(key) === entry && forget(key));
}

function forget(key) {
  const entry = coloured.get(key);
  entry?.registration?.dispose();
  entry?.changed.dispose();
  coloured.delete(key);
}

function uncolour() {
  [...coloured.keys()].forEach(forget);
}

// What files are highlighted, and how, may have changed (a config reload, a new server).
function recolour() {
  [...coloured.values()].forEach((entry) => colour(entry.document, true));
  vscode.window.visibleTextEditors.forEach((editor) => colour(editor.document));
}

// A dxlint fix or suggestion left a name to choose (`placeholder(...)` in
// the rule): start renaming it, so the language's own rename updates every
// use.
async function renamePlaceholder(uri, position) {
  const editor = await vscode.window.showTextDocument(vscode.Uri.parse(uri));
  const at = new vscode.Position(position.line, position.character);
  editor.selection = new vscode.Selection(at, at);
  await vscode.commands.executeCommand("editor.action.rename");
}

// Asked for (command, settings, trust): hosted servers restart too, as they
// may run dxlint themselves (TypeScript 7 maps `.wts` through `dxlint map`).
function restart() {
  return restartServer({ hosted: true });
}

// Without `hosted`, start keeps the hosted servers whose entry is unchanged
// (a library edit), and restarts the rest (a new binary names a new exe):
// a TypeScript restart costs half a minute.
async function restartServer({ hosted: stopHosted }) {
  const settle = starting();
  if (client && client.needsStop()) {
    await client.stop();
  }
  if (stopHosted) {
    await hosted.update([]);
  }
  await start(settle);
}

async function activate(context) {
  copiesDir = context.storageUri && path.join(context.storageUri.fsPath, "bin");
  watchBuilds();
  context.subscriptions.push(
    { dispose: unwatchBuilds },
    { dispose: unwatchLibrary },
    vscode.workspace.onDidChangeWorkspaceFolders(watchBuilds),
    vscode.commands.registerCommand("dxlint.restart", restart),
    vscode.commands.registerCommand("dxlint.renamePlaceholder", renamePlaceholder),
    vscode.commands.registerCommand("dxlint.serverCommand", serverCommand),
    vscode.commands.registerCommand("dxlint.search", search),
    vscode.commands.registerCommand("dxlint.restartServers", () => hosted.restart()),
    vscode.commands.registerCommand("dxlint.showLocations", (uri, position, locations) => servers.showLocations(vscode, uri, position, locations)),
    vscode.workspace.onDidChangeConfiguration(async (e) => {
      if (e.affectsConfiguration("dxlint")) {
        await restart();
      }
    }),
    // The package binary is only used once the workspace is trusted.
    vscode.workspace.onDidGrantWorkspaceTrust(restart),
    vscode.window.onDidChangeActiveTextEditor(sendFocus),
    vscode.window.onDidChangeVisibleTextEditors((editors) => {
      sendFocus();
      editors.forEach((editor) => colour(editor.document));
    }),
    vscode.workspace.onDidCloseTextDocument((document) => forget(document.uri.toString())),
    vscode.window.tabGroups.onDidChangeTabs(sendFocus),
    { dispose: uncolour },
  );
  await start();
}

function deactivate() {
  clearTimeout(rebuildTimer);
  unwatchBuilds();
  return Promise.all([hosted.dispose(), client && client.needsStop() ? client.stop() : undefined]);
}

module.exports = { activate, deactivate };
