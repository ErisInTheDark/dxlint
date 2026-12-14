// Checks a change with one compile on one core: runs the editor extension's
// tests, builds every workspace crate's test binary, runs their tests, then
// rule fixtures and self-lint from the dxlint crate's binary.
// Usage: npm run check [-- [--no-tests] [--no-fixtures] [fixture paths...]]
// Fixture paths default to all of fixtures/.
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const args = process.argv.slice(2);
const flags = new Set(args.filter(arg => arg.startsWith("--")));
const fixtures = args.filter(arg => !arg.startsWith("--"));
const tmp = path.join(root, "target", "tmp");
fs.mkdirSync(tmp, { recursive: true });
const env = { ...process.env, TMP: tmp, TEMP: tmp };

let failed = false;
const step = (name, command, commandArgs, extraEnv = {}, stderr = "inherit") => {
  const started = Date.now();
  const result = spawnSync(command, commandArgs, { cwd: root, env: { ...env, ...extraEnv }, stdio: ["ignore", "pipe", stderr], encoding: "utf8", maxBuffer: 1 << 30 });
  const seconds = (Date.now() - started) / 1000;
  return { ...result, seconds, done: ok => {
    failed ||= !ok;
    console.log(`${ok ? "ok  " : "FAIL"} ${name} (${seconds.toFixed(1)} s)`);
  } };
};
// Full fixtures ran at ~45 ms per scenario on one core (2026-11).
const SCENARIO_BUDGET_MS = 90;

// The VS Code extension's and npm launcher's own tests (node only, a second or so).
if (!flags.has("--no-tests")) {
  const extension = step("node tests", process.execPath, ["--test", "editors/vscode/*.test.js", "scripts/launcher.test.mjs"], {}, "pipe");
  extension.done(extension.status === 0);
  if (extension.status !== 0) console.log(extension.stdout.split("\n").filter(line => /^not ok|Error|expected|actual/.test(line.trim())).slice(0, 20).join("\n"));
}

const build = step("build", "cargo",["test", "--workspace", "--lib", "-j", "1", "--no-run", "--message-format=json-render-diagnostics"]);
// Each crate's test binary, by crate name.
const binaries = new Map(build.stdout.split("\n").filter(line => line.startsWith("{")).map(line => JSON.parse(line))
  .filter(message => message.reason === "compiler-artifact" && message.target?.kind?.includes("lib") && message.profile?.test && message.executable)
  .map(message => [message.target.name, message.executable]));
const executable = binaries.get("dxlint");
build.done(build.status === 0 && executable !== undefined);
if (!executable) process.exit(1);

if (!flags.has("--no-tests")) {
  for (const [crate, binary] of binaries) {
    const tests = step(`tests ${crate}`, binary, ["--test-threads=1", "-q"]);
    const summary = tests.stdout.split("\n").filter(line => line.startsWith("test result") || line.includes("FAILED") || line.includes("panicked"));
    summary.forEach(line => console.log(`     ${line}`));
    tests.done(tests.status === 0);
  }
}

const cli = (name, cliArgs, stderr) =>
  step(name, executable, ["--ignored", "--exact", "cli::tests::cli_from_env", "-q", "--test-threads=1"], { DXLINT_CLI_ARGS: cliArgs }, stderr);

if (!flags.has("--no-fixtures")) {
  // Failing scenarios' details go to a file: the summary counts them.
  const details = path.join(tmp, "check-fixtures.txt");
  const file = fs.openSync(details, "w");
  const run = cli("fixtures", ["fixtures", ...fixtures, "--jobs", "1"].join(" "), file);
  fs.closeSync(file);
  const summary = run.stdout.split("\n").find(line => /scenarios, \d+ failed/.test(line));
  console.log(`     ${summary?.trim() ?? "no summary"}; failures in ${path.relative(root, details)}`);
  // Every scenario passes, or the check fails: a known red one is still red.
  run.done(/scenarios, 0 failed/.test(summary ?? ""));
  // Per scenario, so a slower engine shows on any subset; a busy machine
  // can trip it too, so it warns instead of failing.
  const scenarios = Number(/(\d+) scenarios/.exec(summary ?? "")?.[1] ?? 0);
  const perScenario = scenarios > 0 ? run.seconds * 1000 / scenarios : 0;
  if (scenarios >= 50 && perScenario > SCENARIO_BUDGET_MS) {
    console.log(`SLOW fixtures: ${perScenario.toFixed(0)} ms per scenario, budget ${SCENARIO_BUDGET_MS} ms: find what got heavier (DXLINT_SAMPLE on the test binary, scratch/tools/dbg.ps1)`);
  }
}

// Ungated known gaps (known-gaps/README.md): reported, never failing; one
// that passes again belongs back in fixtures/.
if (!flags.has("--no-fixtures") && fixtures.length === 0 && fs.existsSync(path.join(root, "known-gaps"))) {
  const details = path.join(tmp, "check-gaps.txt");
  const file = fs.openSync(details, "w");
  const gaps = cli("known gaps", ["fixtures", "known-gaps", "--jobs", "1"].join(" "), file);
  fs.closeSync(file);
  const summary = gaps.stdout.split("\n").find(line => /scenarios, \d+ failed/.test(line));
  const [, total, red] = /(\d+) scenarios, (\d+) failed/.exec(summary ?? "") ?? [];
  const passing = total === undefined ? 0 : Number(total) - Number(red);
  console.log(`     ${summary?.trim() ?? "no summary"} (not gating)${passing > 0 ? `; ${passing} pass now: move them back into fixtures/` : ""}; details in ${path.relative(root, details)}`);
  gaps.done(true);
}

const lint = cli("self-lint", "--jobs 1 --no-workbench-view");
lint.stdout.split("\n").filter(line => line.trim() && !line.startsWith("running") && !line.startsWith("test result")).slice(-3).forEach(line => console.log(`     ${line.trim()}`));
// The project stays clean: a warning fails it too (dxlint exits 0 on warnings).
lint.done(lint.status === 0 && /\bfiles? clean\b/.test(lint.stdout));
process.exit(failed ? 1 : 0);
