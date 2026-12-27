import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { test } from 'node:test';
import { pathToFileURL } from 'node:url';
import { fakeCloud, listen } from './fake.ts';
import { bin, buildPackage, newProject, root } from './project.ts';

// The row has no price, so the Worker throws on `toFixed`. Replay answers D1 from the recording.
const d1 = {
  prepare: () => ({ bind() { return this; }, first: async () => ({ price_cents: null }) }),
  batch: async () => [], exec: async () => ({}),
};

test('edge golden flow: record in process, replay offline, fix, keep, check', async (t) => {
  if (!fs.existsSync(bin)) return t.skip(`no reproit binary at ${bin}`);
  buildPackage();
  const buggy = fs.readFileSync(path.join(root, 'test/fixtures/worker.mjs'), 'utf8');
  const fixed = buggy.replace('row.price_cents.toFixed(0)', '(row.price_cents ?? 0).toFixed(0)');
  assert.notEqual(buggy, fixed);
  const { tmp, project, run } = newProject('reproit-edge-', 'worker.mjs', buggy);
  const file = path.join(project, 'worker.mjs');
  const cloud = await fakeCloud('reproit_live_test');
  const blobs = cloud.blobs;
  const rates = http.createServer((_q, r) => r.end('{"rate": 1.5}'));
  try {
    assert.equal(run(['init', '--', 'node', 'node_modules/@reproit/node/dist/edge-run.js', 'worker.mjs', '--d1', 'DB']).status, 0);
    const key = fs.readFileSync(path.join(project, '.reproit/local.key'), 'utf8').trim();
    const ratesUrl = `http://127.0.0.1:${await listen(rates)}`;
    const env = { REPROIT_KEY: key, REPROIT_API_KEY: 'reproit_live_test', REPROIT_CLOUD_URL: cloud.url, DB: d1, RATES_URL: ratesUrl };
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
    // A fix with another query has no recorded row. It must not pass, also when it hides the error.
    fs.writeFileSync(file, fixed.replace('price_cents FROM', 'price_cents, currency FROM')
      .replace('.first()', '.first().catch(() => ({ price_cents: 0 }))'));
    const miss = replay();
    assert.equal(miss.result, 'diverged', JSON.stringify(miss));
    assert.match(JSON.stringify(miss.diverged.actual), /price_cents, currency FROM/);
    assert.equal(run(['keep', id], replayEnv).status, 3);
    const answer = `${miss.diverged.actual.key}={"status": 200, "body": {"price_cents": 5}}`;
    const answered = JSON.parse(run([id, '--json', '--answer', answer], replayEnv).stdout);
    assert.deepEqual([answered.result, answered.unmatched_answers], ['fixed', undefined], JSON.stringify(answered));
    fs.writeFileSync(file, fixed);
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
