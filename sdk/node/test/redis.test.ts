import assert from 'node:assert/strict';
import { test } from 'node:test';
import { instrumentRedis } from '../src/index.ts';

// Regression: node-redis 5 exports no `RedisClient`, and instrumentRedis threw at startup, so
// the app did not start, even with Repro It off. Now the module is left as is, with a warning.
test('an unknown Redis module is left untagged and the app still starts', async () => {
  const warnings: string[] = [];
  const listen = (w: Error) => warnings.push(w.message);
  process.on('warning', listen);
  const nodeRedis5 = { createClient: () => ({}) };
  assert.equal(instrumentRedis(nodeRedis5), nodeRedis5);
  await new Promise((r) => setImmediate(r));
  process.off('warning', listen);
  assert.equal(warnings.length, 1);
  assert.match(warnings[0]!, /not tagged/);
});
