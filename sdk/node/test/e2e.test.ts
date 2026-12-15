import assert from 'node:assert/strict';
import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import pg from 'pg';
import { createClient } from 'redis';

const root = path.resolve(import.meta.dirname, '..');
const repo = path.resolve(root, '../..');
const bin = process.env['REPROIT_BIN'] ?? path.join(repo, 'target/debug/reproit');
const services = path.join(repo, 'scripts/e2e-services.sh');
const sleep = (ms: number): Promise<void> => new Promise((r) => setTimeout(r, ms));
const listen = (s: net.Server): Promise<number> =>
  new Promise((r) => s.listen(0, '127.0.0.1', () => r((s.address() as net.AddressInfo).port)));

async function freePort(): Promise<number> {
  const s = net.createServer();
  const port = await listen(s);
  await new Promise((r) => s.close(r));
  return port;
}

async function waitPort(port: number, app: ChildProcess): Promise<void> {
  for (let i = 0; i < 300 && app.exitCode === null; i++) {
    const up = await new Promise<boolean>((r) => {
      const s = net.connect(port, '127.0.0.1', () => (s.destroy(), r(true)));
      s.on('error', () => r(false));
    });
    if (up) return;
    await sleep(100);
  }
  throw new Error('the app never listened on its port');
}

// The project dir gets its own node_modules: links to ours, plus the built package itself.
function makeProject(dir: string): void {
  const mods = path.join(dir, 'node_modules');
  fs.mkdirSync(path.join(mods, '@reproit'), { recursive: true });
  for (const name of fs.readdirSync(path.join(root, 'node_modules'))) {
    const from = path.join(root, 'node_modules', name);
    if (!name.startsWith('.')) fs.symlinkSync(from, path.join(mods, name));
  }
  fs.symlinkSync(root, path.join(mods, '@reproit/node'));
}

test('golden flow: record, replay offline, fix, keep, check', async (t) => {
  const missing = ['postgres', 'redis-server'].filter((c) => spawnSync('which', [c]).status);
  if (missing.length) return t.skip(`${missing.join(', ')} not installed`);
  assert.ok(fs.existsSync(bin), `reproit binary missing at ${bin}: cargo build -p reproit-cli`);
  const tsc = ['tsc', '-p', 'tsconfig.build.json'];
  const build = spawnSync('npx', tsc, { cwd: root, encoding: 'utf8' });
  assert.equal(build.status, 0, build.stdout + build.stderr);

  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'reproit-node-'));
  const project = path.join(tmp, 'project');
  makeProject(project);
  const buggy = fs.readFileSync(path.join(root, 'examples/app.mjs'), 'utf8');
  const fixed = buggy.replace('row.price_cents.toFixed(0)', '(row.price_cents ?? 0).toFixed(0)');
  assert.notEqual(buggy, fixed);
  const appFile = path.join(project, 'app.mjs');
  fs.writeFileSync(appFile, buggy);
  const mock = http.createServer((_q, r) => r.end('{"rate": 1.5}'));
  let proxy: ChildProcess | undefined;
  const run = (args: string[], env: NodeJS.ProcessEnv = process.env) =>
    spawnSync(bin, args, { cwd: project, env, encoding: 'utf8' });
  try {
    const up = spawnSync(services, ['start', path.join(tmp, 'svc')], { encoding: 'utf8' });
    assert.equal(up.status, 0, up.stderr);
    const url = Object.fromEntries(up.stdout.trim().split('\n').map((l) => l.split(/=(.*)/s)));
    const db = new pg.Client({ connectionString: url['DATABASE_URL'] });
    await db.connect();
    await db.query('CREATE TABLE orders (id int primary key, item text not null, price_cents int)');
    await db.query("INSERT INTO orders VALUES (7, 'lamp', NULL), (8, 'desk', 4900)");
    await db.end();
    const redis = await createClient({ url: url['REDIS_URL'] }).connect();
    await redis.set('discount:7', '10');
    await redis.quit();
    const mockUrl = `http://127.0.0.1:${await listen(mock)}`;

    assert.equal(run(['init', '--', 'node', 'app.mjs']).status, 0);
    const cfg = path.join(project, '.reproit/config.toml');
    const addr = /^(control|http|postgres|redis) = "127\.0\.0\.1:\d+"$/gm;
    const toml = fs.readFileSync(cfg, 'utf8').replace(addr, '$1 = "127.0.0.1:0"');
    assert.equal(toml.match(/= "127\.0\.0\.1:0"/g)?.length, 4);
    fs.writeFileSync(cfg, toml);

    const port = await freePort();
    const env = { ...process.env, ...url, MOCK_URL: mockUrl, PORT: String(port) };
    proxy = spawn(bin, ['proxy', '--', 'node', 'app.mjs'], { cwd: project, stdio: 'inherit', env });
    await waitPort(port, proxy);
    assert.equal((await fetch(`http://127.0.0.1:${port}/orders/7`)).status, 500);
    assert.equal((await fetch(`http://127.0.0.1:${port}/orders/8`)).status, 200);
    proxy.kill('SIGTERM');
    await new Promise((r) => proxy?.once('exit', r));
    spawnSync(services, ['stop', path.join(tmp, 'svc')]);
    mock.close();
    mock.closeAllConnections();

    const bugs = JSON.parse(run(['bugs', '--json']).stdout);
    const list: { id: string }[] = bugs.bugs;
    assert.equal(list.length, 1, JSON.stringify(bugs));
    const id = list[0]!.id;
    const { DATABASE_URL, REDIS_URL, ...offline } = process.env;
    const replay = () => JSON.parse(run([id, '--json'], offline).stdout);
    const failing = replay();
    const seen = [failing.result, failing.upstream_sockets, failing.error?.kind];
    assert.deepEqual(seen, ['still_fails', 0, 'TypeError']);
    assert.match(failing.error.message, /toFixed/);
    fs.writeFileSync(appFile, fixed);
    const after = replay();
    assert.equal(after.result, 'fixed', JSON.stringify(after));
    assert.equal(run(['keep', id]).status, 0);
    const pass = run(['check']);
    assert.equal(pass.status, 0, pass.stdout + pass.stderr);
    assert.match(pass.stdout, /PASS/);
    fs.writeFileSync(appFile, buggy);
    const regress = run(['check']);
    assert.equal(regress.status, 1);
    assert.match(regress.stdout, /REGRESSION/);
  } finally {
    if (proxy?.exitCode === null) proxy.kill('SIGKILL');
    mock.close();
    spawnSync(services, ['stop', path.join(tmp, 'svc')]);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
