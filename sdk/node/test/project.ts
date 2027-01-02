import assert from 'node:assert/strict';
import { spawn, spawnSync, type ChildProcess, type SpawnSyncReturns } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { xchacha20poly1305 } from '@noble/ciphers/chacha.js';

export const root = path.resolve(import.meta.dirname, '..');
export const repo = path.resolve(root, '../..');
export const bin = process.env['REPROIT_BIN'] ?? path.join(repo, 'target/debug/reproit');
const services = path.join(repo, 'scripts/e2e-services.sh');

// The project dir gets its own node_modules: links to ours, plus the built package itself.
export function makeProject(dir: string): void {
  const mods = path.join(dir, 'node_modules');
  fs.mkdirSync(path.join(mods, '@reproit'), { recursive: true });
  for (const name of fs.readdirSync(path.join(root, 'node_modules'))) {
    const from = path.join(root, 'node_modules', name);
    if (!name.startsWith('.')) fs.symlinkSync(from, path.join(mods, name));
  }
  fs.symlinkSync(root, path.join(mods, '@reproit/node'));
}

/** Builds `dist`. Test files run in parallel and each one builds, so `tsc` must not write there: an
 *  app of another file could import a half-written module. Only changed files are replaced, by an
 *  atomic rename. */
export function buildPackage(): void {
  const out = fs.mkdtempSync(path.join(os.tmpdir(), 'reproit-dist-'));
  try {
    const build = spawnSync('npx', ['tsc', '-p', 'tsconfig.build.json', '--outDir', out], { cwd: root, encoding: 'utf8' });
    assert.equal(build.status, 0, build.stdout + build.stderr);
    for (const entry of fs.readdirSync(out, { recursive: true, withFileTypes: true })) {
      if (!entry.isFile()) continue;
      const from = path.join(entry.parentPath, entry.name);
      const to = path.join(root, 'dist', path.relative(out, from));
      const bytes = fs.readFileSync(from);
      if (fs.existsSync(to) && fs.readFileSync(to).equals(bytes)) continue;
      fs.mkdirSync(path.dirname(to), { recursive: true });
      fs.writeFileSync(`${to}.${process.pid}`, bytes);
      fs.renameSync(`${to}.${process.pid}`, to);
    }
  } finally {
    fs.rmSync(out, { recursive: true, force: true });
  }
}

export type Run = (args: string[], env?: NodeJS.ProcessEnv) => SpawnSyncReturns<string>;

/** A temp dir with a project that holds `file` with `source`, and `run`, which runs the CLI there. */
export function newProject(prefix: string, file: string, source: string) {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  const project = path.join(tmp, 'project');
  makeProject(project);
  fs.writeFileSync(path.join(project, file), source);
  const run: Run = (args, env = process.env) => spawnSync(bin, args, { cwd: project, env, encoding: 'utf8' });
  return { tmp, project, run };
}

// Runs `reproit init` and lets each proxy pick a free port. Without `dedup`, failures on routes
// that differ only by ID (/o/1, /o/2) are all captured instead of folded into one.
export function initProject(run: Run, project: string, dedup = true): void {
  assert.equal(run(['init', '--', 'node', 'app.mjs']).status, 0);
  const cfg = path.join(project, '.reproit/config.toml');
  const addr = /^(control|http|postgres|redis) = "127\.0\.0\.1:\d+"$/gm;
  const toml = fs.readFileSync(cfg, 'utf8').replace(addr, '$1 = "127.0.0.1:0"');
  assert.equal(toml.match(/= "127\.0\.0\.1:0"/g)?.length, 4);
  fs.writeFileSync(cfg, dedup ? toml : `${toml}\n[record]\ncooldown_secs = 0\n`);
}

type Urls = Record<string, string> & { DATABASE_URL: string; REDIS_URL: string };
/** Starts Postgres and Redis under `dir` and returns their URLs by env var name. */
export function startServices(dir: string): Urls {
  const up = spawnSync(services, ['start', dir], { encoding: 'utf8' });
  assert.equal(up.status, 0, up.stderr);
  return Object.fromEntries(up.stdout.trim().split('\n').map((l) => l.split(/=(.*)/s)));
}
export const stopServices = (dir: string): void => void spawnSync(services, ['stop', dir]);

// Test files run in parallel processes. A port that the OS hands out for `listen(0)` and that
// is then closed can go to a sibling file before its user binds it (a Docker publish or a proxy
// child takes seconds to start). So ports that are bound later come from a range below the OS
// ephemeral ranges (Linux 32768+, macOS and Windows 49152+), which `listen(0)` never uses, and
// each test file owns its own slice of that range. The CLI picks app ports from 20000 up, so the
// slices stay below it.
const PORT_BASE = 10_000;
const SLICE = 500;
let nextOffset = 0;

function sliceStart(): number {
  const main = process.argv[1] ?? '';
  const files = fs.readdirSync(import.meta.dirname).filter((f) => f.endsWith('.test.ts')).sort();
  const index = files.indexOf(path.basename(main));
  assert.ok(index >= 0, `${main} is not a test file of ${import.meta.dirname}`);
  return PORT_BASE + index * SLICE;
}

const canBind = (port: number): Promise<boolean> => new Promise((resolve) => {
  const s = net.createServer();
  s.once('error', () => resolve(false));
  s.listen(port, '127.0.0.1', () => s.close(() => resolve(true)));
});

/** A port for something that binds later, from this test file's own range. */
export async function freePort(): Promise<number> {
  const start = sliceStart();
  for (let tries = 0; tries < SLICE; tries++) {
    const port = start + (nextOffset++ % SLICE);
    if (await canBind(port)) return port;
  }
  throw new Error(`no free port in ${start}..${start + SLICE}`);
}

async function waitPort(port: number, app: ChildProcess): Promise<void> {
  for (let i = 0; i < 300 && app.exitCode === null; i++) {
    const up = await new Promise<boolean>((r) => {
      const s = net.connect(port, '127.0.0.1', () => (s.destroy(), r(true)));
      s.on('error', () => r(false));
    });
    if (up) return;
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error('the app never listened on its port');
}

/** Runs `reproit proxy -- node app.mjs` on a free PORT, calls `drive`, stops the proxy, and
 *  returns its stderr. */
export async function runProxy(project: string, env: NodeJS.ProcessEnv,
  drive: (port: number) => Promise<void>, fixedPort?: number): Promise<string> {
  const port = fixedPort ?? await freePort();
  const proxy = spawn(bin, ['proxy', '--', 'node', 'app.mjs'],
    { cwd: project, env: { ...env, PORT: String(port) }, stdio: ['ignore', 'inherit', 'pipe'] });
  let log = '';
  proxy.stderr.on('data', (d) => (log += d));
  try {
    await waitPort(port, proxy);
    await drive(port);
    proxy.kill('SIGTERM');
    await new Promise((r) => proxy.once('exit', r));
    return log;
  } catch (e) {
    process.stderr.write(log);
    throw e;
  } finally {
    if (proxy.exitCode === null) proxy.kill('SIGKILL');
  }
}

/** The `record` part of the last stats line a proxy printed. */
export function recordStats(log: string) {
  const stats = log.split('\n').findLast((l) => l.startsWith('{') && l.includes('"record"'));
  return JSON.parse(stats ?? assert.fail(log)).record as { dropped_ambiguous: number; captures: number;
    ambiguous_by_protocol: object };
}

export const bugs = (run: Run): { id: string; target: string }[] => JSON.parse(run(['bugs', '--json']).stdout).bugs;

type Step = { sql: string; execute: boolean; params: { text?: string }[] };
type Capture = { effects: { call: { postgres?: { steps: Step[] } } }[] };

// A sealed capture is `RPIT1`, a 24-byte nonce, then XChaCha20-Poly1305 data. The dev key is hex.
export function openCapture(project: string, id: string): Capture {
  const dir = path.join(project, '.reproit');
  const key = Buffer.from(fs.readFileSync(path.join(dir, 'local.key'), 'utf8').trim(), 'hex');
  const sealed = fs.readFileSync(path.join(dir, 'captures', `${id}.cap`));
  const plain = xchacha20poly1305(key, sealed.subarray(5, 29)).decrypt(sealed.subarray(29));
  return JSON.parse(Buffer.from(plain).toString('utf8'));
}
