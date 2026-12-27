import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { setTimeout as sleep } from 'node:timers/promises';
import { useFake } from './fake.ts';

process.env['REPROIT_MODE'] = 'replay';
const fake = await useFake({ mode: 'replay' });
const { leave, startApps } = await import('./abort-apps.ts');
const { ports, close } = await startApps();
after(() => { close(); fake.close(); });

// The engine takes the first `end` of an op as its verdict. A request that never got its answer has
// none, and `reproit <id>` then reports the timeout.
test('a replayed request that never got its answer sends no end', async () => {
  for (const [name, port] of Object.entries(ports)) {
    for (const path of ['/hang', '/part']) {
      const op = `${name}-${path.slice(1)}`;
      await leave(port, path, () => fake.frame('start', fake.of('start').length + 1).then(() => sleep(50)), op);
    }
    await fetch(`http://127.0.0.1:${port}/stream`, { headers: { 'x-reproit-op': `${name}-ok` } }).then((r) => r.text());
  }
  await sleep(100);
  const ends = fake.of('end').map((e) => [e.op, e.outcome.status, e.outcome.response.body]);
  assert.deepEqual(ends, Object.keys(ports).map((name) => [`${name}-ok`, 200, { text: 'ab' }]));
});

test('a replayed failure that cuts its answer is still a failure', async () => {
  for (const app of ['express', 'web'] as const) {
    const n = fake.of('end').length;
    await leave(ports[app], '/cut', () => new Promise(() => {}), `cut-${app}`);
    const { outcome } = await fake.frame('end', n + 1);
    assert.deepEqual([outcome.status, outcome.error?.kind], [500, 'TypeError'], app);
  }
});
