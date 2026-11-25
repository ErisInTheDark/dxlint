const assert = require("node:assert/strict");
const test = require("node:test");
const { decode, encode, translate, merge } = require("./tokens");

// A slice of dxlint's legend, and the other server's own.
const OURS = ["keyword", "variable-other", "variable-other-constant", "variable-other-property", "entity-name-type-class", "comment-line"];
const THEIRS = { tokenTypes: ["class", "variable", "property", "label"], tokenModifiers: ["declaration", "readonly"] };
const at = (line, character, length, type) => ({ line, character, length, type: OURS.indexOf(type), modifiers: 0 });

test("other servers' standard types become dxlint's scope types, readonly variables constants", () => {
  const theirs = encode([
    { line: 0, character: 0, length: 4, type: 0, modifiers: 1 },
    { line: 0, character: 5, length: 1, type: 1, modifiers: 0 },
    { line: 1, character: 2, length: 3, type: 1, modifiers: 2 | 1 },
    { line: 1, character: 6, length: 3, type: 2, modifiers: 2 },
    { line: 2, character: 0, length: 5, type: 3, modifiers: 0 },
  ]);
  assert.deepEqual(translate(theirs, THEIRS, OURS), [
    at(0, 0, 4, "entity-name-type-class"), at(0, 5, 1, "variable-other"),
    at(1, 2, 3, "variable-other-constant"), at(1, 6, 3, "variable-other-property"),
  ]);
});

test("where both colour the same text the other server's token wins, elsewhere dxlint's stay", () => {
  // `\tstate quality = 1; // q` / `\tstate other = 2;`: dxlint colours the words, the server the names.
  const ours = encode([
    at(0, 1, 5, "keyword"), at(0, 7, 7, "variable-other"), at(0, 19, 4, "comment-line"),
    at(1, 1, 5, "keyword"), at(1, 7, 5, "variable-other"),
  ]);
  const theirs = [at(0, 7, 7, "variable-other-property"), at(1, 7, 5, "variable-other-property")];
  assert.deepEqual(decode(merge(ours, theirs)), [
    at(0, 1, 5, "keyword"), at(0, 7, 7, "variable-other-property"), at(0, 19, 4, "comment-line"),
    at(1, 1, 5, "keyword"), at(1, 7, 5, "variable-other-property"),
  ]);
});
