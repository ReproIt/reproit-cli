// The SDK hooks a database driver when the app loads it, not at start. An
// app with every driver installed loads none of them until it loads one. A
// driver that the app loads in a request, with `import` or `require`, is
// hooked before the app gets it: the request records its query, and the
// unchanged app replays as `still_fails`. So is a driver in a static import
// next to the SDK's, which resolves before the SDK runs. Postgres is
// REPROIT_TEST_POSTGRES_URL or a Docker container (servers.ts). Needs
// `npm run build:native`.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

import { localSink, readCapture } from "./keys.ts";
import { appPort } from "./port.ts";
import { killApp, projectWithApp } from "./project.ts";
import { serversMissing, startServer, type TestServer } from "./servers.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target");
const cli = join(target, "debug", process.platform === "win32" ? "reproit.exe" : "reproit");
const SKIP = serversMissing("postgres");
const WAIT_MS = 30_000;
const CLI_MS = 300_000;
let server: TestServer | undefined;

before(async () => {
  if (!SKIP) server = await startServer("postgres");
}, { timeout: 900_000 });

after(() => server?.close());

interface Capture {
  id: string;
  target: { name: string; effects: { call: { sql?: string } }[] };
}

async function answerCapture(dir: string): Promise<Capture> {
  const folder = join(dir, ".reproit", "captures");
  const deadline = Date.now() + WAIT_MS;
  for (;;) {
    for (const file of existsSync(folder) ? readdirSync(folder).filter((f) => f.endsWith(".json")) : []) {
      const capture = JSON.parse(await readCapture(join(folder, file))) as Capture;
      if (capture.target.name === "GET /answer") return capture;
    }
    assert.ok(Date.now() < deadline, "no capture of GET /answer");
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

const CASES = [
  { via: "import", fixture: "late-driver.ts", name: "a driver loaded with import in a request" },
  { via: "require", fixture: "late-driver.ts", name: "a driver loaded with require in a request" },
  { via: "static", fixture: "static-driver.ts", name: "a driver in a static import next to the SDK's" },
];

for (const { via, fixture, name } of CASES) {
  void test(`${name} is hooked when it loads, and its query replays`, { skip: SKIP, timeout: 900_000 }, async () => {
    assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
    // Linked: the SDK's own packages hold every driver.
    const dir = projectWithApp([], "linked");
    const app = join(dir, "test", "fixtures", fixture).replaceAll("\\", "/");
    writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app}"\n${localSink}`);
    const listen = appPort(dir);
    const env = { ...process.env, ...listen.env, DATABASE_URL: server!.url, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
    const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
    let capture: Capture;
    try {
      const base = `http://127.0.0.1:${await listen.port(child)}`;
      const late = fixture === "late-driver.ts";
      if (late) assert.deepEqual(await (await fetch(`${base}/loaded`)).json(), []);
      assert.equal((await fetch(`${base}/answer?via=${via}`)).status, 500);
      if (late) assert.deepEqual(await (await fetch(`${base}/loaded`)).json(), ["pg"]);
      capture = await answerCapture(dir);
    } finally {
      await killApp(child, "SIGKILL");
    }
    const sql = capture.target.effects.map((effect) => effect.call.sql);
    assert.ok(sql.some((text) => text?.includes("AS answer")), JSON.stringify(capture.target.effects));
    const replayed = spawnSync(cli, [capture.id, "--no-sandbox", "--json"], { cwd: dir, encoding: "utf8", timeout: CLI_MS });
    const report = JSON.parse(replayed.stdout || "{}") as { verdict?: string; detail?: string };
    assert.equal(report.verdict, "still_fails", replayed.stdout + replayed.stderr);
  });
}
