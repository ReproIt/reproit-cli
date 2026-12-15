import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import http from 'node:http';
import net from 'node:net';
import type { AddressInfo } from 'node:net';
import { test } from 'node:test';
import { useFake } from './fake.ts';

// The shim installs once per process, so each failure mode runs this file in its own child.
const mode = process.env['FAILOPEN'];

if (!mode) {
  for (const m of ['absent', 'garbage', 'refused']) {
    test(`fail open: ${m}`, () => {
      const env: NodeJS.ProcessEnv = { ...process.env, FAILOPEN: m };
      delete env['NODE_TEST_CONTEXT'];
      const args = ['--test', import.meta.filename];
      const r = spawnSync(process.execPath, args, { env, encoding: 'utf8' });
      assert.equal(r.status, 0, r.stdout + r.stderr);
      assert.match(r.stdout, /pass 1/);
    });
  }
} else {
  const [garbage, startError] = [mode === 'garbage', mode === 'refused'];
  const opts = { mode: 'record', garbage, startError } as const;
  const fake = mode === 'absent' ? undefined : await useFake(opts);
  if (!fake) {
    const s = net.createServer(); // a port that nothing listens on
    await new Promise<void>((r) => s.listen(0, '127.0.0.1', r));
    process.env['REPROIT_CONTROL'] = `127.0.0.1:${(s.address() as AddressInfo).port}`;
    s.close();
  }
  const shim = await import('../src/index.ts');
  test('the app behaves as without Repro It', async () => {
    const handler = shim.expressMiddleware();
    const server = http.createServer((req, res) => handler(req, res, () => {
      const op = req.headers['x-reproit-op'] ?? null;
      res.end(JSON.stringify({ sql: shim.tagSql('SELECT 1'), op }));
    }));
    await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
    const res = await fetch(`http://127.0.0.1:${(server.address() as AddressInfo).port}/x`);
    assert.equal(res.status, 200);
    assert.deepEqual(await res.json(), { sql: 'SELECT 1', op: null });
    server.close();
    fake?.close();
  });
}
