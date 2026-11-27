// Language servers a project's `.dx` declares (`server` items, as
// `dxlint/servers` lists them), run by the extension. Owning their clients
// lets dxlint colour files without racing or waiting for them: for files
// dxlint colours, a hosted server answers the editor's semantic token asks
// with nothing at once, and dxlint asks it for its tokens itself.

const nodePath = require("node:path");
const fs = require("node:fs");

// Everything about a declared server that a running client depends on.
function identity(spec) {
  return JSON.stringify([spec.cwd, spec.name, spec.argv, spec.files, spec.options, spec.settings, spec.mergedSettings, spec.commands, spec.documents]);
}

// The unsaved documents a server is opened with (`document` lines): each at
// its path under the server's folder, skipped where a real file is (the
// project's own config wins). `exists(path)`: whether a file is there.
function documentsToOpen(spec, exists) {
  const languages = { ".json": "jsonc", ".ts": "typescript", ".mts": "typescript", ".cts": "typescript", ".js": "javascript" };
  return (spec.documents ?? [])
    .map(({ path, text }) => ({ file: nodePath.join(spec.cwd, path), text, languageId: languages[nodePath.extname(path)] ?? "plaintext" }))
    .filter(({ file }) => !exists(file));
}

// Which running servers (`running`: identities) stop, and which wanted
// ones start; unchanged ones keep running.
function changes(running, wanted) {
  const byIdentity = new Map(wanted.map((spec) => [identity(spec), spec]));
  return {
    stop: [...running].filter((key) => !byIdentity.has(key)),
    start: [...byIdentity].filter(([key]) => !running.has(key)).map(([key, spec]) => ({ key, spec })),
  };
}

const isObject = (value) => value !== null && typeof value === "object" && !Array.isArray(value);

// `over` laid on `under`, objects merged key by key.
function laid(under, over) {
  if (!isObject(under) || !isObject(over)) {
    return over === undefined ? under : over;
  }
  const out = { ...under };
  for (const [key, value] of Object.entries(over)) {
    out[key] = laid(under[key], value);
  }
  return out;
}

// The editor settings a server is sent, by section: `read(section)` gives
// `{ defaults, explicit }`. Merged: one value under every section's name,
// where anything set explicitly beats any default, and earlier sections
// beat later ones.
function settings(sections, merged, read) {
  const values = sections.map(read);
  if (!merged) {
    return Object.fromEntries(sections.map((section, i) => [section, laid(values[i].defaults, values[i].explicit)]));
  }
  const layer = (kind) => values.reduceRight((under, value) => laid(under, value[kind]), {});
  const all = laid(layer("defaults"), layer("explicit"));
  return Object.fromEntries(sections.map((section) => [section, all]));
}

// The value a `workspace/configuration` item names (`section` or
// `section.path.in.it`), or undefined when it isn't one of `sent`'s.
function configured(sent, item) {
  for (const [section, value] of Object.entries(sent)) {
    if (item === section) {
      return value;
    }
    if (item?.startsWith(`${section}.`)) {
      return item.slice(section.length + 1).split(".").reduce((at, key) => (isObject(at) ? at[key] : undefined), value);
    }
  }
  return undefined;
}

// `hints` without repeats of one label at one place. TypeScript 7 answers a
// mapped file once per stretch of it that maps back, so a call a transform
// split into several stretches gets its parameter hints once per stretch.
function uniqueHints(hints) {
  if (!Array.isArray(hints)) {
    return hints;
  }
  const seen = new Set();
  return hints.filter((hint) => {
    const label = typeof hint.label === "string" ? hint.label : hint.label.map((part) => part.value).join("");
    const key = `${hint.position.line}:${hint.position.character}:${hint.kind}:${label}`;
    return !seen.has(key) && seen.add(key);
  });
}

// `markdown` with its fenced code blocks in `language`: a server answering
// for a file it reads through a mapping speaks its own language, but the
// code it shows reads as the file's.
function relabelFences(markdown, language) {
  return markdown.replace(/^(\s*(?:```|~~~))[\w+-]+[ \t]*$/gm, `$1${language}`);
}

// Where a definition answer (a location, location links, or a list of
// either) first points, as `{ uri, position }` in protocol terms; null for none.
function firstLocation(definition) {
  const first = Array.isArray(definition) ? definition[0] : definition;
  if (!first) {
    return null;
  }
  return first.targetUri
    ? { uri: first.targetUri, position: (first.targetSelectionRange ?? first.targetRange).start }
    : { uri: first.uri, position: first.range.start };
}

// The hosted clients. `isColoured(document)`: whether dxlint colours it.
// `describe(uri, position)`: what dxlint's `hover`s show for the declaration
// there (markdown), or null.
class HostedServers {
  constructor({ vscode, LanguageClient, isColoured, output, describe }) {
    this.vscode = vscode;
    this.LanguageClient = LanguageClient;
    this.isColoured = isColoured;
    this.output = output;
    this.describe = describe;
    // Identity -> { spec, client, disposables }.
    this.running = new Map();
    // Updates run one after another, each seeing what the last one left.
    this.updates = Promise.resolve();
  }

  update(wanted) {
    const run = this.updates.then(async () => {
      const { stop, start } = changes(new Set(this.running.keys()), wanted);
      await Promise.all(stop.map((key) => this.stop(key)));
      await Promise.all(start.map(({ key, spec }) => this.start(key, spec)));
    });
    this.updates = run.catch(() => {});
    return run;
  }

  async restart() {
    const specs = [...this.running.values()].map((hosted) => hosted.spec);
    await this.update([]);
    await this.update(specs);
  }

  async stop(key) {
    const hosted = this.running.get(key);
    this.running.delete(key);
    hosted?.disposables.forEach((d) => d.dispose());
    await hosted?.client.stop().catch(() => {});
  }

  async start(key, spec) {
    const { vscode } = this;
    const [command, ...args] = spec.argv;
    let sent = {};
    const coloured = (document) => this.isColoured(document);
    const client = new this.LanguageClient(`dxlint.${spec.name}`, `dxlint: ${spec.name}`, { command, args, options: { cwd: spec.cwd, windowsHide: true } }, {
      documentSelector: spec.files.map((pattern) => ({ scheme: "file", pattern: new vscode.RelativePattern(spec.cwd, pattern) })),
      initializationOptions: spec.options ?? undefined,
      outputChannel: this.output(spec.name),
      middleware: {
        provideDocumentSemanticTokens: (document, token, next) => (coloured(document) ? null : next(document, token)),
        provideDocumentSemanticTokensEdits: (document, previous, token, next) => (coloured(document) ? null : next(document, previous, token)),
        provideDocumentRangeSemanticTokens: (document, range, token, next) => (coloured(document) ? null : next(document, range, token)),
        provideInlayHints: async (document, range, token, next) => uniqueHints(await next(document, range, token)),
        // The server finds the declaration; a `.dx` `hover` for it, when there
        // is one, says what it is instead of the server.
        provideHover: async (document, position, token, next) => {
          const theirs = await next(document, position, token);
          const params = client.code2ProtocolConverter.asTextDocumentPositionParams(document, position);
          const definition = await client.sendRequest("textDocument/definition", params, token).catch(() => null);
          const at = firstLocation(definition);
          const ours = at && this.describe ? await this.describe(at.uri, at.position).catch(() => null) : null;
          if (ours) {
            return new vscode.Hover(new vscode.MarkdownString(ours), theirs?.range);
          }
          if (!theirs) {
            return theirs;
          }
          const contents = theirs.contents.map((part) => (part instanceof vscode.MarkdownString
            ? new vscode.MarkdownString(relabelFences(part.value, document.languageId))
            : part));
          return new vscode.Hover(contents, theirs.range);
        },
        workspace: {
          configuration: async (params, token, next) => {
            const answers = await next(params, token);
            return Array.isArray(answers) ? params.items.map((item, i) => configured(sent, item.section) ?? answers[i]) : answers;
          },
        },
      },
    });
    const hosted = { spec, client, disposables: [] };
    this.running.set(key, hosted);
    const send = () => {
      sent = settings(spec.settings, spec.mergedSettings, (section) => this.read(section));
      if (spec.settings.length) {
        client.sendNotification("workspace/didChangeConfiguration", { settings: sent }).catch(() => {});
      }
    };
    try {
      await client.start();
    } catch (error) {
      this.running.delete(key);
      vscode.window.showErrorMessage(`dxlint: couldn't start server \`${spec.name}\` (${error.message || error})`);
      return;
    }
    send();
    for (const { file, text, languageId } of documentsToOpen(spec, fs.existsSync)) {
      const textDocument = { uri: client.code2ProtocolConverter.asUri(vscode.Uri.file(file)), languageId, version: 1, text };
      client.sendNotification("textDocument/didOpen", { textDocument }).catch(() => {});
    }
    hosted.disposables.push(
      vscode.workspace.onDidChangeConfiguration((e) => spec.settings.some((section) => e.affectsConfiguration(section)) && send()),
      autoInsert(vscode, client, (document) => this.serves(client, document)),
    );
  }

  // A section's settings as plain objects: defaults, and what is set.
  read(section) {
    const config = this.vscode.workspace.getConfiguration(section);
    const defaults = {}, explicit = {};
    for (const key of Object.keys(JSON.parse(JSON.stringify(config)))) {
      const seen = config.inspect(key);
      if (seen?.defaultValue !== undefined) defaults[key] = seen.defaultValue;
      const set = seen?.workspaceFolderValue ?? seen?.workspaceValue ?? seen?.globalValue;
      if (set !== undefined) explicit[key] = set;
    }
    return { defaults, explicit };
  }

  // Whether `client` has `document` open (its own `files`, or files it
  // registered for itself, such as content-mapped ones).
  serves(client, document) {
    return !!client.getFeature?.("textDocument/didOpen")?.getProvider(document);
  }

  clientFor(document) {
    return [...this.running.values()].map((hosted) => hosted.client).find((client) => client.isRunning() && this.serves(client, document));
  }

  // The hosted server's semantic tokens for `document` as `{ data, legend }`,
  // or undefined when no hosted server colours it.
  async tokens(document) {
    const client = this.clientFor(document);
    const legend = client?.initializeResult?.capabilities?.semanticTokensProvider?.legend;
    if (!legend) {
      return undefined;
    }
    const found = await client.sendRequest("textDocument/semanticTokens/full", { textDocument: { uri: client.code2ProtocolConverter.asUri(document.uri) } });
    return found?.data ? { data: found.data, legend } : { data: [], legend };
  }

  // The `.dx`-declared commands of servers that serve `document`.
  commandsFor(document) {
    return [...this.running.values()]
      .filter((hosted) => document && this.serves(hosted.client, document))
      .flatMap((hosted) => hosted.spec.commands.map((command) => ({ command, client: hosted.client })));
  }

  async dispose() {
    await this.update([]);
  }
}

// Visual Studio's auto insert (closing tags as you type `>`), for servers
// whose capabilities name trigger characters.
function autoInsert(vscode, client, serves) {
  const triggers = new Set(client.initializeResult?.capabilities?._vs_onAutoInsertProvider?._vs_triggerCharacters ?? []);
  if (!triggers.size) {
    return { dispose() {} };
  }
  let cancel;
  return vscode.workspace.onDidChangeTextDocument(async ({ document, contentChanges, reason }) => {
    const editor = vscode.window.activeTextEditor;
    const change = contentChanges[contentChanges.length - 1];
    if (!change || reason !== undefined || editor?.document !== document || change.rangeLength > 0 || !serves(document)) {
      return;
    }
    const typed = change.text.charAt(change.text.length - 1);
    if (!triggers.has(typed)) {
      return;
    }
    const lines = change.text.split(/\r\n|\n/g);
    const at = lines.length === 1
      ? change.range.start.translate(0, change.text.length)
      : new vscode.Position(change.range.start.line + lines.length - 1, lines[lines.length - 1].length);
    cancel?.cancel();
    cancel = new vscode.CancellationTokenSource();
    const token = cancel.token, version = document.version;
    let found;
    try {
      found = await client.sendRequest("textDocument/_vs_onAutoInsert", {
        _vs_textDocument: client.code2ProtocolConverter.asTextDocumentIdentifier(document),
        _vs_position: client.code2ProtocolConverter.asPosition(at),
        _vs_ch: typed,
      }, token);
    } catch {
      return;
    }
    if (!found || token.isCancellationRequested || document.version !== version) {
      return;
    }
    const edit = client.protocol2CodeConverter.asTextEdit(found._vs_textEdit);
    const cursors = editor.selections.map((selection) => selection.active);
    const where = cursors.some((cursor) => cursor.isEqual(at)) ? cursors : edit.range;
    const ignore = () => {};
    // 2: LSP's snippet text format.
    if (found._vs_textEditFormat === 2) {
      Promise.resolve(editor.insertSnippet(new vscode.SnippetString(edit.newText), where)).then(ignore, ignore);
    } else {
      Promise.resolve(editor.edit((builder) => (Array.isArray(where) ? where.forEach((p) => builder.insert(p, edit.newText)) : builder.replace(where, edit.newText)))).then(ignore, ignore);
    }
  });
}

// Runs a `.dx`-declared server command in `editor`.
async function runCommand(vscode, { command, client }, editor) {
  if (command.sourceAction) {
    return vscode.commands.executeCommand("editor.action.sourceAction", { kind: command.sourceAction, apply: "first" });
  }
  const { document } = editor;
  const position = editor.selection.active;
  const found = await client.sendRequest(command.locations, client.code2ProtocolConverter.asTextDocumentPositionParams(document, position));
  const p2c = client.protocol2CodeConverter;
  const locations = (Array.isArray(found) ? found : found ? [found] : [])
    .map((l) => p2c.asLocation(l.targetUri ? { uri: l.targetUri, range: l.targetSelectionRange } : l));
  return vscode.commands.executeCommand("editor.action.goToLocations", document.uri, position, locations, "goto", `${command.title}: nothing found`);
}

// `dxlint.showLocations(uri, position, locations)`: a server's code lens
// showing LSP locations (servers take its name in their options).
function showLocations(vscode, uri, position, locations) {
  const at = new vscode.Position(position.line, position.character);
  const asRange = (r) => new vscode.Range(r.start.line, r.start.character, r.end.line, r.end.character);
  const found = (locations ?? []).map((l) => new vscode.Location(vscode.Uri.parse(l.uri), asRange(l.range)));
  return vscode.commands.executeCommand("editor.action.showReferences", vscode.Uri.parse(uri), at, found);
}

module.exports = { changes, settings, configured, uniqueHints, documentsToOpen, firstLocation, relabelFences, HostedServers, runCommand, showLocations };
