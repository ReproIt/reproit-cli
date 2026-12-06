// The `reproit` npm command: the message when the CLI is missing, the exit
// code when the child ends by a signal, and signals passed on.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { test } from "node:test";

// A URL, not a path: Node.js does not import a bare Windows path such as `C:\...`.
const launchModule = new URL("../src/launch.ts", import.meta.url).href;
const MISSING = "the package @reproit/sdk-test is not installed.";
const unix = { skip: process.platform === "win32" && "Unix only: Windows has no POSIX signals to end or reach a child" };

/** Node arguments that run the launcher with ARGS. With CLI set, the CLI is
 * that program, else it is missing. */
function launcher(args: string[], cli?: string): string[] {
  const missing = `() => { throw new Error(${JSON.stringify(MISSING)}); }`;
  const find = cli === undefined ? missing : `() => ${JSON.stringify(cli)}`;
  const script = `import { launch } from ${JSON.stringify(launchModule)}; launch(${JSON.stringify(args)}, ${find});`;
  return ["--input-type=module", "-e", script];
}

function run(args: string[], cli?: string, input = "") {
  return spawnSync(process.execPath, launcher(args, cli), { input, encoding: "utf8", timeout: 20_000 });
}

void test("with the CLI missing, every command fails with the message", () => {
  for (const args of [["check"], ["run", "--", "node"], []]) {
    const result = run(args);
    assert.equal(result.status, 1, args.join(" "));
    assert.equal(result.stderr, `reproit: error: ${MISSING}\n`);
  }
});

void test("the exit code of the CLI is passed on", () => {
  assert.equal(run(["-e", "process.exit(7)"], process.execPath).status, 7);
});

void test("the CLI gets stdin and stdout", () => {
  const result = run(["-e", "process.stdin.pipe(process.stdout)"], process.execPath, "hello\n");
  assert.equal(result.status, 0);
  assert.equal(result.stdout, "hello\n");
});

void test("a child ended by a signal gives 128 plus the signal", unix, () => {
  // Trial 8: the launcher raised SIGKILL on itself, which PID 1 ignores, and exited 0.
  assert.equal(run(["-c", "kill -KILL $$"], "/bin/sh").status, 137);
  assert.equal(run(["-c", "kill -SEGV $$"], "/bin/sh").status, 128 + 11);
});

void test("SIGTERM reaches the CLI", unix, async () => {
  const app = "process.on('SIGTERM', () => process.exit(10)); console.log('ready'); setInterval(() => {}, 1000);";
  const child = spawn(process.execPath, launcher(["-e", app], process.execPath), { stdio: ["ignore", "pipe", "pipe"] });
  const exited = new Promise<number | null>((resolve) => child.on("exit", (code) => resolve(code)));
  await new Promise<void>((resolve) => child.stdout.once("data", () => resolve()));
  child.kill("SIGTERM");
  assert.equal(await exited, 10);
});
