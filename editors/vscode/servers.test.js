const assert = require("node:assert/strict");
const test = require("node:test");
const { changes, settings, configured, uniqueHints } = require("./servers");

const spec = (name, argv = ["ls"]) => ({ cwd: "/p", name, argv, files: ["*"], options: null, settings: [], mergedSettings: false, commands: [] });

test("a config reload keeps unchanged servers, restarts changed ones and stops removed ones", () => {
  const first = changes(new Set(), [spec("a"), spec("b")]);
  const running = new Set(first.start.map(({ key }) => key));
  const next = changes(running, [spec("a"), spec("b", ["ls", "--new"])]);
  assert.deepEqual(next.start.map(({ spec }) => spec.argv), [["ls", "--new"]]);
  assert.equal(next.stop.length, 1);
  assert.notEqual(next.stop[0], first.start[0].key, "a keeps running");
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
