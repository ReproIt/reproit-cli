import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, before, test } from 'node:test';
import { FakeControl } from './fake.ts';
import { buildPackage, makeProject } from './project.ts';

// An app that rewrites the URL before our middleware, as `koa-mount` does for a sub app.
const APP = `
const app = new Koa();
app.use((ctx, next) => { ctx.url = '/rewritten'; return next(); });
app.use(koaMiddleware());
app.use(koaErrors());
app.use((ctx) => { ctx.body = ctx.url + ' ' + tagSql('q'); });
const server = app.listen(0, '127.0.0.1', async () => {
  const res = await fetch('http://127.0.0.1:' + server.address().port + '/api/orders?id=7');
  process.stdout.write(await res.text());
  server.close();
  server.closeAllConnections();
});
`;
const NAMES = '{ koaMiddleware, koaErrors, tagSql }';
const FILES = {
  'koa3.mjs': `import Koa from 'koa';\nimport ${NAMES} from '@reproit/node';${APP}`,
  'koa3.cjs': `const Koa = require('koa');\nconst ${NAMES} = require('@reproit/node');${APP}`,
  'koa2.mjs': `import Koa from 'koa2';\nimport ${NAMES} from '@reproit/node';${APP}`,
  'koa2.cjs': `const Koa = require('koa2');\nconst ${NAMES} = require('@reproit/node');${APP}`,
};

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'reproit-koa-'));
before(() => {
  buildPackage();
  makeProject(dir);
  for (const [file, source] of Object.entries(FILES)) fs.writeFileSync(path.join(dir, file), source);
});
after(() => fs.rmSync(dir, { recursive: true, force: true }));

const run = (file: string, env: NodeJS.ProcessEnv): Promise<string> => new Promise((resolve, reject) => {
  const app = spawn(process.execPath, [file], { cwd: dir, env, timeout: 30_000 });
  let out = '';
  let log = '';
  app.stdout.on('data', (d) => (out += d));
  app.stderr.on('data', (d) => (log += d));
  app.on('close', (code) => (code === 0 ? resolve(out) : reject(new Error(`${file}: ${log}`))));
});

test('ESM and CommonJS apps on Koa 2 and Koa 3 load the built package', async () => {
  const fake = new FakeControl({ mode: 'record' });
  const control = await fake.listen();
  const { REPROIT_CONTROL, REPROIT_MODE, ...plain } = process.env;
  try {
    for (const file of Object.keys(FILES)) {
      assert.equal(await run(file, plain), '/rewritten q', `${file} without reproit`);
      const starts = fake.of('start').length;
      const out = await run(file, { ...plain, REPROIT_CONTROL: control });
      const start = await fake.frame('start', starts + 1);
      assert.equal(out, `/rewritten /*reproit:${start['op']}*/ q`, file);
      assert.equal(start['req'].target, '/api/orders?id=7', 'the target that the client sent');
    }
    assert.equal(fake.of('start').length, Object.keys(FILES).length);
  } finally {
    fake.close();
  }
});
