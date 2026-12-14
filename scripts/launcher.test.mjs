// The npm launcher's launch decision (package/bin/dxlint).
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import path from "node:path";
import { test } from "node:test";

const { launchPlan } = createRequire(import.meta.url)("../package/bin/dxlint");

const root = path.parse(process.cwd()).root;
const project = path.join(root, "work", "game");
const installed = path.join(project, "node_modules", "@inthedark", "dxlint");
const linked = path.join(root, "src", "dxlint", "published");
const binary = path.join(linked, "bin", "dxlint-win32-x64.exe");
const copies = path.join(root, "local", "dxlint", "bin");
const home = path.join(root, "home");
const stat = { mtimeMs: 1700.9, size: 42 };
const windows = { platform: "win32", packageDir: linked, binary, stat, copies, env: {}, home };

test("on Windows a mapper started inside its linked package runs a copy from the project", () => {
  const plan = launchPlan({ ...windows, cwd: installed, realCwd: linked });
  assert.equal(plan.command, path.join(copies, "dxlint-1700-42.exe"));
  assert.equal(plan.cwd, project);
  assert.equal(plan.env.DXLINT_LIBRARY, linked);
});

test("a package folder reached by no node_modules path leaves for the home folder", () => {
  assert.equal(launchPlan({ ...windows, cwd: linked, realCwd: linked }).cwd, home);
});

test("a run started outside the package keeps its folder and the user's library", () => {
  const plan = launchPlan({ ...windows, cwd: project, realCwd: project, env: { DXLINT_LIBRARY: home } });
  assert.equal(plan.cwd, project);
  assert.equal(plan.env.DXLINT_LIBRARY, home);
  assert.notEqual(plan.command, binary);
});

test("other platforms run the package binary where they are", () => {
  const plan = launchPlan({ ...windows, platform: "linux", cwd: installed, realCwd: linked });
  assert.deepEqual(plan, { command: binary, copy: null, cwd: installed, env: {} });
});
