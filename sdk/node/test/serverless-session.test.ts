// What one invocation sets on a warm Postgres connection must not reach the capture of the next.
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import net from 'node:net';
import { after, test } from 'node:test';
import pg from 'pg';
import { xchacha20poly1305 } from '@noble/ciphers/chacha.js';
import { type Json, fakeCloud, listen } from './fake.ts';

const KEY = 'ab'.repeat(32);
const cloud = await fakeCloud('reproit_live_test');
Object.assign(process.env, { REPROIT_KEY: KEY, REPROIT_API_KEY: 'reproit_live_test', REPROIT_CLOUD_URL: cloud.url });
const { instrumentPg, withLambda } = await import('../src/serverless/index.ts');
const { PgTap } = await import('../src/serverless/pg-wire.ts');
const { isSetup } = await import('../src/serverless/pg-session.ts');
const { enter, initStorage, leave, newOp } = await import('../src/edge/ops.ts');
const { serialize } = createRequire(createRequire(import.meta.url).resolve('pg'))('pg-protocol') as Json;

const MARK = 'marker-a7';
const msg = (tag: string, body: Buffer | string = ''): Buffer => {
  const head = Buffer.alloc(5);
  head.write(tag);
  head.writeInt32BE(Buffer.byteLength(body) + 4, 1);
  return Buffer.concat([head, Buffer.from(body)]);
};
const notification = msg('A', `\0\0\0\u0009orders\0${MARK}\0`);
const status = msg('S', `application_name\0${MARK}\0`);
const ready = msg('Z', 'I');
const column = msg('T', Buffer.concat([Buffer.from('\0\u0001v\0'), Buffer.from([0, 0, 0, 0, 0, 0, 0, 0, 0, 25, 255, 255, 255, 255, 255, 255, 0, 0])]));

/** A Postgres that answers each SELECT and SHOW with a row, which has the marker when the SQL or a
 *  parameter has it. */
let backend: net.Socket | undefined;
const server = net.createServer((socket) => {
  backend = socket;
  let started = false;
  let sql = '';
  let value = 'x';
  socket.on('error', () => {});
  socket.on('data', (data: Buffer) => {
    if (!started) { started = true; socket.write(Buffer.concat([msg('R', Buffer.alloc(4)), ready])); return; }
    const out: Buffer[] = [];
    const rows = (): boolean => /^\s*(?:\/\*.*?\*\/\s*)?(?:select|show)/i.test(sql);
    const run = (): void => {
      if (sql.includes(MARK)) value = MARK;
      const row = Buffer.alloc(6);
      row.writeInt16BE(1);
      row.writeInt32BE(value.length, 2);
      out.push(...(rows() ? [msg('D', Buffer.concat([row, Buffer.from(value)])), msg('C', 'SELECT 1\0')] : [...(value === MARK ? [status] : []), msg('C', 'SET\0')]));
      value = 'x';
    };
    for (let at = 0; at < data.length; at += 1 + data.readInt32BE(at + 1)) {
      const kind = String.fromCharCode(data[at]!);
      const body = data.subarray(at + 5, at + 1 + data.readInt32BE(at + 1));
      if (kind === 'Q') { sql = body.toString(); if (rows()) out.push(column); run(); out.push(ready); }
      if (kind === 'P') { sql = body.toString().split('\0')[1]!; out.push(msg('1')); }
      if (kind === 'B') { if (body.includes(MARK)) value = MARK; out.push(msg('2')); }
      if (kind === 'D') out.push(rows() ? column : msg('n'));
      if (kind === 'E') run();
      if (kind === 'S') out.push(ready);
    }
    socket.write(Buffer.concat(out));
  });
});
instrumentPg(pg);
const pool = new pg.Pool({ host: '127.0.0.1', port: await listen(server), user: 'u', database: 'd', max: 1 });
after(async () => { await pool.end(); server.close(); cloud.close(); });

/** Runs one failing invocation, and gives its capture as text with every base64 body decoded. */
async function invoke(work: () => Promise<unknown>): Promise<{ cap: Json; text: string }> {
  const handler = withLambda(async () => { await work(); throw new Error('boom'); }, { cooldownSecs: 0 });
  await assert.rejects(handler({}, {}), /boom/);
  const [blob] = [...cloud.blobs.values()];
  cloud.blobs.clear();
  const plain = xchacha20poly1305(Buffer.from(KEY, 'hex'), blob!.subarray(5, 29)).decrypt(blob!.subarray(29));
  const cap = JSON.parse(Buffer.from(plain).toString(), (key, v: unknown) =>
    (key === 'b64' ? Buffer.from(v as string, 'base64').toString('latin1') : v)) as Json;
  return { cap, text: JSON.stringify(cap) };
}
const sqlOf = (effects: Json[]): string[] => effects.map((e) => e['call'].postgres.steps[0].sql as string);

test('a value that one invocation sets stays out of the capture of the next, and driver setup does not', async () => {
  const setup = ["SET timezone = 'UTC'", 'SHOW transaction isolation level', "SELECT set_config('statement_timeout', '5s', false)"];
  const own: [string, string[]?][] = [
    [`SET app.user_email = '${MARK}'`], [`SET application_name = '${MARK}'`], [`SET search_path TO "${MARK}"`],
    [`SELECT set_config('app.user_id', '${MARK}', false)`], ["SELECT set_config('app.user_id', $1, false)", [MARK]],
    ["SELECT set_config($1, 'x', false)", [MARK]], [`SET jit = off; SET ROLE '${MARK}'`], [`SET jit = off /* ${MARK} */`],
    ['SHOW application_name'],
  ];
  const a = await invoke(async () => {
    for (const sql of setup) await pool.query(sql);
    for (const [sql, values] of own) await pool.query(sql, values);
  });
  assert.deepEqual(sqlOf(a.cap['support']), [...setup, ...own.map(([sql]) => sql)], 'each call is in its own capture');
  assert.ok(a.text.includes(MARK));

  // Between the invocations the connection is idle, and the server sends on its own.
  backend!.write(Buffer.concat([notification, status]));
  await new Promise((r) => setTimeout(r, 50));
  const b = await invoke(() => pool.query('SELECT 1'));
  assert.ok(!b.text.includes(MARK), b.text);
  assert.deepEqual(sqlOf(b.cap['support']), setup);
  assert.deepEqual(sqlOf(b.cap['effects']), ['SELECT 1']);
});

test('a message that answers no call stays out of a reply that starts while it arrives', async () => {
  await initStorage();
  const reply = [msg('C', 'SELECT 1\0'), ready];
  for (const [early, late] of [[status.subarray(0, 3), [status.subarray(3), ...reply]],
    [status.subarray(0, 9), [status.subarray(9), ...reply]], [Buffer.alloc(0), [notification, ...reply]]] as [Buffer, Buffer[]][]) {
    const [tap, op] = [new PgTap(), newOp('next', 't', undefined, [])];
    tap.received(early);
    enter(op, () => {
      tap.sent(serialize.query('SELECT 1'));
      tap.received(Buffer.concat(late));
    });
    leave(op);
    const { wire } = (op.effects[0]!.reply as { postgres: { wire: Json } }).postgres;
    assert.deepEqual(wire, { text: Buffer.concat(reply).toString() });
  }
});

test('only whole statements of a known form are setup', () => {
  const is = (sql: string, params: null[] = []): boolean => isSetup([{ sql, params, execute: true }]);
  for (const sql of ["set DateStyle = ISO, MDY;", 'SET SESSION statement_timeout TO 5000', "SET TIME ZONE 'America/New_York'",
    'SET extra_float_digits=3', 'SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY', 'DISCARD ALL',
    'RESET ALL', 'DEALLOCATE ALL', 'UNLISTEN *', 'show server_version', 'SELECT version()', "SELECT current_setting('server_version_num')"]) {
    assert.ok(is(sql), sql);
  }
  for (const sql of ["SET timezone = 'a@x'", "SET timezone = E'x'", 'SET timezone = $1', 'SET "timezone" = 1', 'SET LOCAL ROLE bob', 'RESET ROLE',
    'SET SESSION AUTHORIZATION bob', 'UNLISTEN bob', 'DEALLOCATE bob', 'SHOW ALL', 'SHOW app.user', 'SHOW search_path', 'SHOW role',
    'SELECT current_schema()', "SELECT current_setting('application_name')", "SELECT version() AS bob", "SELECT version(), 'bob'",
    "SET jit = on; SET jit = off", 'SET jit = on -- bob', "SELECT set_config('timezone', (SELECT 'bob'), false)", 'SELECT 1', '']) {
    assert.ok(!is(sql), sql);
  }
  assert.ok(!is('SELECT version()', [null]) && !isSetup([]));
});
