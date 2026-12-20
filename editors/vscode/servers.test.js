const assert = require("node:assert/strict");
const test = require("node:test");
const { changes, settings, configured, preferNavigation } = require("./servers");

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

test("a pulled setting is read from the sent sections, by section and path", () => {
  const sent = { "js/ts": { format: { semicolons: "ignore" } } };
  assert.deepEqual(configured(sent, "js/ts"), sent["js/ts"]);
  assert.equal(configured(sent, "js/ts.format.semicolons"), "ignore");
  assert.equal(configured(sent, "editor.tabSize"), undefined);
});

test("preferNavigation returns dxlint results without invoking hosted server, and falls back on null/error", async () => {
  let fallbackCalled = 0;
  const hit = await preferNavigation(async () => ["dx-loc"], async () => { fallbackCalled++; return ["ts-loc"]; });
  assert.deepEqual(hit, ["dx-loc"]);
  assert.equal(fallbackCalled, 0);

  const missed = await preferNavigation(async () => undefined, async () => { fallbackCalled++; return ["ts-loc"]; });
  assert.deepEqual(missed, ["ts-loc"]);
  assert.equal(fallbackCalled, 1);

  const errored = await preferNavigation(async () => { throw new Error("cancelled"); }, async () => { fallbackCalled++; return ["ts-loc"]; });
  assert.deepEqual(errored, ["ts-loc"]);
  assert.equal(fallbackCalled, 2);
});
