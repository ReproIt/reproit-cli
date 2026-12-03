// The `reproit` npm command: the fallback to the app with no supervisor when
// the CLI is missing, and the exit code when the child ends by a signal.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const launchModule = fileURLToPath(new URL("../src/launch.ts", import.meta.url));
const MISSING = "the package @reproit/sdk-test is not installed.";
const unix = { skip: process.platform === "win32" };

/** Node arguments that run the launcher with ARGS. With CLI set, the CLI is
 * that program, else it is missing. The addon is found unless ADDON is false. */
function launcher(args: string[], cli?: string, addon = true): string[] {
  const missing = `() => { throw new Error(${JSON.stringify(MISSING)}); }`;
  const find = cli === undefined ? missing : `() => ${JSON.stringify(cli)}`;
  const findAddon = addon ? `() => "reproit.node"` : missing;
  const call = `launch(${JSON.stringify(args)}, ${find}, ${findAddon})`;
  const script = `import { launch } from ${JSON.stringify(launchModule)}; ${call};`;
  return ["--input-type=module", "-e", script];
}

function run(args: string[], cli?: string, input = "", addon = true) {
  return spawnSync(process.execPath, launcher(args, cli, addon), { input, encoding: "utf8", timeout: 20_000 });
}

const node = (code: string) => ["run", "--", process.execPath, "-e", code];
const warning = `reproit: ${MISSING} Until then, nothing is recorded.\n`;

void test("with the CLI missing, run starts the command and passes its exit code", () => {
  const result = run(node("process.exit(7)"));
  assert.equal(result.status, 7);
  assert.equal(result.stderr, warning);
});

void test("with the whole platform package missing, run leaves the one warning to the app", () => {
  // Trial 10: npm install --omit=optional gave two warnings, one from this
  // launcher and one from the SDK in the app.
  const result = run(node("process.exit(3)"), undefined, "", false);
  assert.equal(result.status, 3);
  assert.equal(result.stderr, "");
});

void test("with the CLI missing, run passes stdin and stdout through", () => {
  const result = run(node("process.stdin.pipe(process.stdout)"), undefined, "hello\n");
  assert.equal(result.status, 0);
  assert.equal(result.stdout, "hello\n");
});

void test("with the CLI missing, other commands fail with the message", () => {
  for (const args of [["check"], ["run"], ["run", "node"], []]) {
    const result = run(args);
    assert.equal(result.status, 1, args.join(" "));
    assert.equal(result.stderr, `reproit: ${MISSING}\n`);
  }
});

void test("with the CLI missing, a program that is not found gives 127", () => {
  const result = run(["run", "--", "/nonexistent/reproit-test-program"]);
  assert.equal(result.status, 127);
});

void test("a child ended by a signal gives 128 plus the signal", unix, () => {
  // Trial 8: the launcher raised SIGKILL on itself, which PID 1 ignores, and exited 0.
  assert.equal(run(["-c", "kill -KILL $$"], "/bin/sh").status, 137);
  assert.equal(run(["-c", "kill -SEGV $$"], "/bin/sh").status, 128 + 11);
  assert.equal(run(node("process.kill(process.pid, 'SIGKILL')")).status, 137);
});

void test("with the CLI missing, SIGTERM reaches the command", unix, async () => {
  const app = "process.on('SIGTERM', () => process.exit(10)); console.log('ready'); setInterval(() => {}, 1000);";
  const child = spawn(process.execPath, launcher(node(app)), { stdio: ["ignore", "pipe", "pipe"] });
  const exited = new Promise<number | null>((resolve) => child.on("exit", (code) => resolve(code)));
  await new Promise<void>((resolve) => child.stdout.once("data", () => resolve()));
  child.kill("SIGTERM");
  assert.equal(await exited, 10);
});
