import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import type { AddressInfo } from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { pathToFileURL } from 'node:url';
import { bin, buildPackage, makeProject, root } from './project.ts';

// The row has no price, so the Worker throws on `toFixed`. Replay answers D1 from the recording.
const d1 = {
  prepare: () => ({ bind() { return this; }, first: async () => ({ price_cents: null }) }),
  batch: async () => [], exec: async () => ({}),
};

test('edge golden flow: record in process, replay offline, fix, keep, check', async (t) => {
  if (!fs.existsSync(bin)) return t.skip(`no reproit binary at ${bin}`);
  buildPackage();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'reproit-edge-'));
  const project = path.join(tmp, 'project');
  makeProject(project);
  const buggy = fs.readFileSync(path.join(root, 'test/fixtures/worker.mjs'), 'utf8');
  const fixed = buggy.replace('row.price_cents.toFixed(0)', '(row.price_cents ?? 0).toFixed(0)');
  assert.notEqual(buggy, fixed);
  const file = path.join(project, 'worker.mjs');
  fs.writeFileSync(file, buggy);
  const run = (args: string[], env: NodeJS.ProcessEnv = process.env) =>
    spawnSync(bin, args, { cwd: project, env, encoding: 'utf8' });
  const blobs = new Map<string, Buffer>();
  const cloud = http.createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on('data', (c: Buffer) => chunks.push(c)).on('end', () => {
      const here = `http://127.0.0.1:${(cloud.address() as AddressInfo).port}`;
      if (req.url === '/v1/captures/upload-url') {
        return void res.end(JSON.stringify({ url: `${here}/blob/${(JSON.parse(Buffer.concat(chunks).toString()) as { id: string }).id}` }));
      }
      if (req.method === 'PUT') blobs.set(req.url!.split('/')[2]!, Buffer.concat(chunks));
      res.end('{}');
    });
  });
  const rates = http.createServer((_q, r) => r.end('{"rate": 1.5}'));
  const listen = (s: http.Server): Promise<number> => new Promise((r) => s.listen(0, '127.0.0.1', () => r((s.address() as AddressInfo).port)));
  try {
    assert.equal(run(['init', '--', 'node', 'node_modules/@reproit/node/dist/edge-run.js', 'worker.mjs', '--d1', 'DB']).status, 0);
    const key = fs.readFileSync(path.join(project, '.reproit/local.key'), 'utf8').trim();
    const ratesUrl = `http://127.0.0.1:${await listen(rates)}`;
    const env = { REPROIT_KEY: key, REPROIT_API_KEY: 'reproit_live_test', REPROIT_CLOUD_URL: `http://127.0.0.1:${await listen(cloud)}`, DB: d1, RATES_URL: ratesUrl };
    const pending: Promise<unknown>[] = [];
    const worker = (await import(pathToFileURL(file).href) as { default: { fetch(r: Request, e: unknown, c: unknown): Promise<Response> } }).default;
    const res = await worker.fetch(new Request('http://w.local/orders', { method: 'POST', body: '{"id":7}', headers: { authorization: 'Bearer sk_live_edgeE2eSecret01' } }), env, { waitUntil: (p: Promise<unknown>) => pending.push(p) }).catch((e: unknown) => e);
    assert.ok(res instanceof TypeError, 'the Worker threw');
    await Promise.all(pending);
    assert.equal(blobs.size, 1);
    const [id, blob] = [...blobs][0]!;
    fs.mkdirSync(path.join(project, '.reproit/captures'), { recursive: true });
    fs.writeFileSync(path.join(project, `.reproit/captures/${id}.cap`), blob);
    rates.close();
    rates.closeAllConnections();

    const replayEnv = { ...process.env, RATES_URL: ratesUrl };
    const replay = () => JSON.parse(run([id, '--json'], replayEnv).stdout);
    const failing = replay();
    assert.deepEqual([failing.result, failing.upstream_sockets, failing.error?.kind], ['still_fails', 0, 'TypeError']);
    assert.match(failing.error.message, /toFixed/);
    fs.writeFileSync(file, fixed);
    const after = replay();
    assert.equal(after.result, 'fixed', JSON.stringify(after));
    assert.equal(run(['keep', id], replayEnv).status, 0);
    const pass = run(['check'], replayEnv);
    assert.equal(pass.status, 0, pass.stdout + pass.stderr);
    assert.match(pass.stdout, /PASS/);
    fs.writeFileSync(file, buggy);
    assert.equal(run(['check'], replayEnv).status, 1);
  } finally {
    cloud.close();
    rates.close();
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
