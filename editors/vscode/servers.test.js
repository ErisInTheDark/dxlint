const assert = require("node:assert/strict");
const test = require("node:test");
const path = require("node:path");
const { changes, settings, configured, uniqueHints, documentsToOpen, firstLocation, relabelFences } = require("./servers");

test("a mapped file's hover code reads in the file's language, prose untouched", () => {
  const hover = "```typescript\nlet a_lo: u64\n```\nsee ```typescript inline\n~~~ts\nx\n~~~";
  assert.equal(relabelFences(hover, "rust"), "```rust\nlet a_lo: u64\n```\nsee ```typescript inline\n~~~rust\nx\n~~~");
});

test("a definition answer's first place, from a location, location links or a list", () => {
  const range = { start: { line: 1, character: 2 }, end: { line: 1, character: 5 } };
  const at = { uri: "file:///a.rs", position: range.start };
  assert.deepEqual(firstLocation({ uri: "file:///a.rs", range }), at);
  assert.deepEqual(firstLocation([{ targetUri: "file:///a.rs", targetRange: range, targetSelectionRange: range }, { uri: "file:///b.rs", range }]), at);
  assert.equal(firstLocation([]), null);
  assert.equal(firstLocation(null), null);
});

const spec = (name, argv = ["ls"]) => ({ cwd: "/p", name, argv, files: ["*"], options: null, settings: [], mergedSettings: false, commands: [] });

test("a config reload keeps unchanged servers, restarts changed ones and stops removed ones", () => {
  const first = changes(new Set(), [spec("a"), spec("b")]);
  const running = new Set(first.start.map(({ key }) => key));
  const next = changes(running, [spec("a"), spec("b", ["ls", "--new"])]);
  assert.deepEqual(next.start.map(({ spec }) => spec.argv), [["ls", "--new"]]);
  assert.equal(next.stop.length, 1);
  assert.notEqual(next.stop[0], first.start[0].key, "a keeps running");
});

test("a server's documents open under its folder, except where a real file is, and a changed one restarts it", () => {
  const documents = [{ path: "tsconfig.json", text: "{}" }, { path: "sub/own.json", text: "x" }];
  const withDocuments = { ...spec("a"), documents };
  const real = path.join("/p", "sub/own.json");
  assert.deepEqual(documentsToOpen(withDocuments, (file) => file === real), [{ file: path.join("/p", "tsconfig.json"), text: "{}", languageId: "jsonc" }]);
  const running = new Set(changes(new Set(), [withDocuments]).start.map(({ key }) => key));
  const edited = { ...withDocuments, documents: [{ path: "tsconfig.json", text: "{ \"x\": 1 }" }] };
  assert.equal(changes(running, [edited]).start.length, 1);
});

test("merged settings: anything set beats any default, earlier sections beat later ones, nested keys merge", () => {
  const read = {
    first: { defaults: { format: { semicolons: "insert", tabs: true } }, explicit: {} },
    second: { defaults: { format: { semicolons: "remove" } }, explicit: { format: { semicolons: "ignore" }, quote: "double" } },
    third: { defaults: {}, explicit: { quote: "single" } },
  };
  const sent = settings(["first", "second", "third"], true, (section) => read[section]);
  const expected = { format: { semicolons: "ignore", tabs: true }, quote: "double" };
  assert.deepEqual(sent, { first: expected, second: expected, third: expected });
  assert.deepEqual(settings(["third"], false, (section) => read[section]), { third: { quote: "single" } });
});

test("inlay hints repeated at one place drop their repeats, other hints stay", () => {
  const hint = (line, character, label) => ({ position: { line, character }, kind: 2, label });
  const parts = (value) => [{ value }, { value: ":" }];
  const hints = [hint(2, 20, parts("text")), hint(2, 20, parts("text")), hint(2, 20, "text:"), hint(2, 20, parts("other")), hint(4, 23, parts("text"))];
  assert.deepEqual(uniqueHints(hints), [hints[0], hints[3], hints[4]]);
  assert.equal(uniqueHints(null), null);
});

test("a pulled setting is read from the sent sections, by section and path", () => {
  const sent = { "js/ts": { format: { semicolons: "ignore" } } };
  assert.deepEqual(configured(sent, "js/ts"), sent["js/ts"]);
  assert.equal(configured(sent, "js/ts.format.semicolons"), "ignore");
  assert.equal(configured(sent, "editor.tabSize"), undefined);
});
