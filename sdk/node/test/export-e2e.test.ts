import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { test } from 'node:test';
import pg from 'pg';
import { listen } from './fake.ts';
import { bin, bugs, buildPackage, initProject, makeProject, newProject, root, runProxy, startServices,
  stopServices } from './project.ts';

const HUGE = '18446744073709551617';
const CASES = {
  total: { id: 'a3f1c2d4-5b6e-4f70-8a91-b2c3d4e5f607', email: 'quilla.vexworth@zyxcorp.example', name: 'Quilla Vexworth',
    kind: 'FLAT', total: HUGE },
  kind: { id: 'c9d8e7f6-1a2b-4c3d-9e4f-5a6b7c8d9e0f', email: 'wojciech@zyxcorp.example', name: 'Wojciech Jqzkov',
    kind: 'PERCENT', total: '4900' },
};
const PHONE = '+14155550142';
const PRIVATE = [...Object.values(CASES).flatMap((c) => [c.id, c.email, c.name]), 'Quilla', 'Vexworth', 'Jqzkov',
  'zyxcorp', PHONE, PHONE.slice(2), 'crm-Q7xZ81kLmN20pq', 'eyJhbGciOi.quilla', '10.20.30.40', 'sid=9f8e7d'];

test('export: a scrubbed file replays in a new folder with no key and no services', async (t) => {
  const missing = ['postgres', 'redis-server'].filter((c) => spawnSync('which', [c]).status);
  if (missing.length) return t.skip(`${missing.join(', ')} not installed`);
  assert.ok(fs.existsSync(bin), `reproit binary missing at ${bin}: cargo build -p reproit-cli`);
  buildPackage();
  const buggy = fs.readFileSync(path.join(root, 'test/fixtures/billing.mjs'), 'utf8');
  const { tmp, project, run } = newProject('reproit-export-', 'app.mjs', buggy);
  const crm = http.createServer(async (req, res) => {
    let body = '';
    for await (const chunk of req) body += chunk;
    res.setHeader('content-type', 'application/json');
    res.end(JSON.stringify({ email: JSON.parse(body).email, phone: PHONE, ip: '10.20.30.40' }));
  });
  const svc = path.join(tmp, 'svc');
  try {
    const url = startServices(svc);
    const db = new pg.Client({ connectionString: url['DATABASE_URL'] });
    await db.connect();
    await db.query(`CREATE TABLE customers (id int, public_id uuid, email text, full_name text, note text, kind text,
      total numeric, balance bigint, profile jsonb, deleted_at timestamptz)`);
    for (const c of Object.values(CASES)) {
      await db.query(`INSERT INTO customers VALUES (7, $1, $2, $3, 'call Quilla Vexworth', $4, $5, -5, $6, NULL)`,
        [c.id, c.email, c.name, c.kind, c.total, { phone: PHONE, boss: c.name }]);
    }
    await db.end();
    initProject(run, project, false);
    const env = { ...process.env, ...url, CRM_URL: `http://127.0.0.1:${await listen(crm)}` };
    await runProxy(project, env, async (port) => {
      for (const c of Object.values(CASES)) {
        const sent = await fetch(`http://127.0.0.1:${port}/customers/${c.id}/invoice`, {
          method: 'POST',
          headers: { 'content-type': 'application/json', authorization: 'Bearer eyJhbGciOi.quilla.vexworth',
            cookie: 'sid=9f8e7d6c5b4a', 'x-forwarded-for': '10.20.30.40' },
          body: JSON.stringify({ email: c.email, name: c.name, phone: PHONE }),
        });
        assert.equal(sent.status, 500);
      }
    });
    stopServices(svc);
    crm.close();
    crm.closeAllConnections();

    const { DATABASE_URL, REDIS_URL, ...rest } = process.env;
    const offline = { ...rest, CRM_URL: 'http://crm.invalid' };
    const list = bugs(run);
    assert.equal(list.length, 2, JSON.stringify(list));
    const text = (out: { stdout: string; stderr: string }) => out.stdout + out.stderr;
    const exportAs = (id: string, file: string, ...more: string[]) =>
      run(['export', id, '--out', file, ...more], offline);
    const idOf = (message: RegExp): string => {
      const found = list.find((bug) => message.test(text(run(['show', bug.id]))));
      assert.ok(found, `no capture with ${message}`);
      return found.id;
    };

    // The enum is a text, so the scrub replaces it, and the replay no longer fails.
    const kind = idOf(/no rule for this discount/);
    const lost = exportAs(kind, 'kind.cap');
    assert.equal(lost.status, 1, text(lost));
    assert.match(text(lost), /exported capture no longer reproduces the failure; use --keep-column or --keep-value/);
    for (const keep of [['--keep-column', 'kind'], ['--keep-value', 'PERCENT']]) {
      const kept = exportAs(kind, 'kind.cap', ...keep);
      assert.equal(kept.status, 0, text(kept));
    }

    const made = exportAs(idOf(/total does not fit/), 'bug.cap');
    assert.equal(made.status, 0, text(made));
    assert.match(text(made), /verified: still_fails, upstream_sockets: 0/);

    // A clone of the app: its code, and a config with no key.
    const clone = path.join(tmp, 'clone');
    makeProject(clone);
    const app = path.join(clone, 'app.mjs');
    fs.writeFileSync(app, buggy);
    fs.copyFileSync(path.join(project, 'bug.cap'), path.join(clone, 'bug.cap'));
    assert.ok(!fs.existsSync(path.join(clone, '.reproit')));
    const reproit = (...args: string[]) => spawnSync(bin, args, { cwd: clone, env: offline, encoding: 'utf8' });
    const file = fs.readFileSync(path.join(clone, 'bug.cap'), 'utf8');
    const wires = [...file.matchAll(/"b64": "([^"]*)"/g)].map((m) => Buffer.from(m[1]!, 'base64').toString('latin1'));
    const shown = reproit('show', 'bug.cap', '--full');
    assert.equal(shown.status, 0, text(shown));
    for (const [what, out] of [['file', file + wires.join('\n')], ['show', shown.stdout]] as const) {
      for (const value of PRIVATE) assert.ok(!out.toLowerCase().includes(value.toLowerCase()), `${what}: ${value}`);
      assert.ok(out.includes(HUGE), `${what} lost the total`);
    }

    const replay = () => JSON.parse(reproit('bug.cap', '--json', '--', 'node', 'app.mjs').stdout);
    const failing = replay();
    assert.deepEqual([failing.result, failing.upstream_sockets, failing.status, failing.error?.kind],
      ['still_fails', 0, 500, 'RangeError'], JSON.stringify(failing));
    assert.equal(failing.different_failure, undefined);
    fs.writeFileSync(app, buggy.replace('BigInt(row.total) > 9223372036854775807n', 'false'));
    const after = replay();
    assert.deepEqual([after.result, after.upstream_sockets, after.status], ['fixed', 0, 200], JSON.stringify(after));
  } finally {
    crm.close();
    stopServices(svc);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
