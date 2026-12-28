import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { useFake } from './fake.ts';
import { KOAS, serve } from './koa-apps.ts';

process.env['REPROIT_MODE'] = 'replay';
const fake = await useFake({ mode: 'replay', ticks: { clock: [1_000], rand: [0.25] } });
const shim = await import('../src/index.ts');
after(() => fake.close());

for (const [name, KoaClass] of KOAS) {
  test(`${name}: replay serves the ticks, and fails closed without them`, async () => {
    const app = new KoaClass();
    app.use(shim.koaMiddleware());
    let ran = 0;
    app.use((ctx) => { ran++; ctx.body = [Date.now(), Math.random()]; });
    const served = await serve(app.callback());
    const ask = () => fetch(`${served.base}/x`, { headers: { 'x-reproit-op': 'op-1' } });
    try {
      assert.deepEqual(await (await ask()).json(), [1_000, 0.25]);
      fake.opts.startError = true;
      const refused = await ask();
      assert.equal(refused.status, 500);
      assert.match(await refused.text(), /^reproit: replay has no recorded data/);
      assert.equal(ran, 1);
    } finally {
      fake.opts.startError = false;
      served.close();
    }
  });
}
