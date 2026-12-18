import assert from 'node:assert/strict';
import { spawn, spawnSync, type ChildProcess, type SpawnSyncReturns } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { listen } from './fake.ts';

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

export function buildPackage(): void {
  const build = spawnSync('npx', ['tsc', '-p', 'tsconfig.build.json'], { cwd: root, encoding: 'utf8' });
  assert.equal(build.status, 0, build.stdout + build.stderr);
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

export async function freePort(): Promise<number> {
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
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error('the app never listened on its port');
}

/** Runs `reproit proxy -- node app.mjs` on a free PORT, calls `drive`, stops the proxy, and
 *  returns its stderr. */
export async function runProxy(project: string, env: NodeJS.ProcessEnv,
  drive: (port: number) => Promise<void>): Promise<string> {
  const port = await freePort();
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
