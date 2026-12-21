// What the language server's hosted servers (a project's `.dx` `server`
// items, which `dxlint lsp` runs itself) need from VS Code: settings with
// defaults and set values apart, Visual Studio's auto insert, the
// `.dx`-declared commands, and code lenses showing locations.

// `dxlint/settings`: each section's settings as plain objects, defaults and
// what is set (a server's merged sections need them apart).
function readSettings(vscode, sections) {
  return sections.map((section) => {
    const config = vscode.workspace.getConfiguration(section);
    const defaults = {}, explicit = {};
    for (const key of Object.keys(JSON.parse(JSON.stringify(config)))) {
      const seen = config.inspect(key);
      if (seen?.defaultValue !== undefined) defaults[key] = seen.defaultValue;
      const set = seen?.workspaceFolderValue ?? seen?.workspaceValue ?? seen?.globalValue;
      if (set !== undefined) explicit[key] = set;
    }
    return { defaults, explicit };
  });
}

// Visual Studio's auto insert (closing tags as you type `>`): `triggers()`
// gives the characters hosted servers name, `running()` the dxlint client,
// which passes the ask to the server serving the file (null elsewhere).
function autoInsert(vscode, running, triggers) {
  let cancel;
  return vscode.workspace.onDidChangeTextDocument(async ({ document, contentChanges, reason }) => {
    const editor = vscode.window.activeTextEditor;
    const change = contentChanges[contentChanges.length - 1];
    if (!change || reason !== undefined || editor?.document !== document || change.rangeLength > 0 || document.uri.scheme !== "file") {
      return;
    }
    const typed = change.text.charAt(change.text.length - 1);
    const client = running();
    if (!triggers().includes(typed) || !client?.isRunning()) {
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

// Runs a `.dx`-declared server command (`dxlint/commands`) in `editor`.
async function runCommand(vscode, command, client, editor) {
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

module.exports = { readSettings, autoInsert, runCommand, showLocations };
