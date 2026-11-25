const assert = require("node:assert/strict");
const test = require("node:test");
const { DocumentColours } = require("./colours");
const { decode } = require("./tokens");

// dxlint colours `state` (type 1) at 0:1; the other server colours the name (type 2) at 0:7.
const OURS = [0, 1, 5, 1, 0];
const THEIRS = [{ line: 0, character: 7, length: 7, type: 2, modifiers: 0 }];

function deferred() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

function colours({ theirs }) {
  const asked = { ours: [], theirs: [], refreshes: 0 };
  const document = new DocumentColours({
    ours: (version) => { asked.ours.push(version); return Promise.resolve(OURS); },
    theirs: (version) => { asked.theirs.push(version); return theirs(version); },
    refresh: () => { asked.refreshes++; },
  });
  return { document, asked };
}

const settle = () => new Promise((resolve) => setImmediate(resolve));

test("a late answer from the other server never holds dxlint's colours back, and lands with one refresh", async () => {
  const late = deferred();
  const { document, asked } = colours({ theirs: () => late.promise });
  assert.deepEqual(await document.tokens(1), OURS);
  late.resolve(THEIRS);
  await settle();
  assert.equal(asked.refreshes, 1);
  assert.deepEqual(decode(await document.tokens(1)), [{ line: 0, character: 1, length: 5, type: 1, modifiers: 0 }, THEIRS[0]]);
  // Asking again for the same version asks neither side again, and refreshes no more.
  await document.tokens(1);
  await settle();
  assert.deepEqual([asked.ours, asked.theirs, asked.refreshes], [[1], [1], 1]);
});

test("a new version asks both sides again", async () => {
  const { document, asked } = colours({ theirs: async () => THEIRS });
  await document.tokens(1);
  await document.tokens(2);
  assert.deepEqual([asked.ours, asked.theirs], [[1, 2], [1, 2]]);
});

test("an answer for an older version is neither shown nor refreshed for", async () => {
  const old = deferred();
  const { document, asked } = colours({ theirs: (version) => version === 1 ? old.promise : new Promise(() => {}) });
  await document.tokens(1);
  await document.tokens(2);
  old.resolve(THEIRS);
  await settle();
  assert.equal(asked.refreshes, 0);
  assert.deepEqual(await document.tokens(2), OURS);
});

test("a failing or empty answer from the other server refreshes nothing", async () => {
  for (const theirs of [() => Promise.reject(new Error("no server")), async () => undefined]) {
    const later = deferred();
    const { document, asked } = colours({ theirs: () => later.promise.then(theirs) });
    assert.deepEqual(await document.tokens(1), OURS);
    later.resolve();
    await settle();
    assert.equal(asked.refreshes, 0);
    assert.deepEqual(await document.tokens(1), OURS);
  }
});
