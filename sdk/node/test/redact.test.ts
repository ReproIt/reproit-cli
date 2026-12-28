import assert from 'node:assert/strict';
import fs from 'node:fs';
import { test } from 'node:test';
import type { Body, Capture, Headers } from '../src/edge/capsule.ts';
import { Redactor, maskText } from '../src/edge/redact.ts';

// The same table as crates/capsule/tests/redaction.rs.
const CASES = JSON.parse(fs.readFileSync(
  new URL('../../../crates/capsule/tests/redaction_cases.json', import.meta.url), 'utf8')) as
  { text: [string, string][]; vendor: [string, string][]; form: [string, string][]; short: [string, string, string][]; echo: [string, string][]; inner: [string, string, string][]; claims: [string, string, string, string][]; opaque_types: string[]; rewritten_types: string[] };

const norm = (text: string): string => text.replace(/tok_[0-9a-f]{16}/g, 'tok_*');
const typed = (type: string): Headers => [['Content-Type', type]];
const text = (body: Body): string => ('text' in body ? body.text : '');

function capture(target: string, headers: Headers, body: string): Capture {
  return {
    format: 1, id: 'f-1700000000000-00000007', recorded_at_ms: 1_700_000_000_000, op_id: 'op1',
    status: 'failed', request: { method: 'POST', target, headers, body: { text: body } },
    outcome: { status: 500, error: null }, effects: [], boot: [], support: [],
    ticks: { clock: [], rand: [], uuid: [], env: {}, auth: [], values: {} },
  };
}

test('quoted, JSON, and escaped secrets leave free text', () => {
  for (const [input, want] of CASES.text) assert.equal(maskText(input), want, input);
});

test('vendor tokens leave free text', () => {
  // A `~` cuts each fake token, so that no whole key shape is in the file.
  for (const [cut, masked] of CASES.vendor) {
    const [input, want] = [cut.replace('~', ''), masked.replace('~', '')];
    assert.equal(maskText(input), want, cut);
    const c = capture('/', [], input);
    new Redactor().redact(c);
    assert.equal(norm(text(c.request.body)), want.replace('[REDACTED]', 'tok_*'), cut);
  }
});

test('a quoted secret leaves the error message', () => {
  const c = capture('/', [], '');
  const message = `login failed: password='s3cret pw' {"token": "s3cret-token"}`;
  c.outcome.error = { kind: 'E', message, frame: null };
  new Redactor().redact(c);
  assert.ok(!c.outcome.error.message.includes('s3cret'), c.outcome.error.message);
});

test('form bodies and queries are masked by field name', () => {
  for (const [input, want] of CASES.form) {
    const form = typed('application/x-www-form-urlencoded; charset=utf-8');
    const target = input.startsWith('{') ? '/' : `/cb?${input}`;
    const c = capture(target, form, input);
    c.effects.push({ key: '', call: { http: { method: 'GET', url: 'http://auth/token', headers: [], body: { text: '' } } },
      reply: { http: { status: 200, headers: form, body: { text: input } } } });
    new Redactor().redact(c);
    assert.equal(norm(text(c.request.body)), want, input);
    const { reply } = c.effects[0]!;
    assert.ok('http' in reply);
    assert.equal(norm(text(reply.http.body)), want, input);
    if (target !== '/') assert.equal(norm(c.request.target), `/cb?${want}`, input);
  }
});

test('a form secret has one placeholder, encoded and decoded', () => {
  const c = capture('/', typed('application/x-www-form-urlencoded'), 'password=p%40ss+word-1');
  const args = [{ text: 'SET' }, { text: 'p@ss word-1' }, { text: 'p%40ss+word-1' }];
  c.effects.push({ key: '', call: { redis: { args } }, reply: { redis: { wire: { text: '' } } } });
  new Redactor().redact(c);
  const token = text(c.request.body).replace('password=', '');
  assert.match(token, /^tok_[0-9a-f]{16}$/);
  assert.deepEqual(args.slice(1).map(text), [token, token]);
});

test('an echo of a secret has a placeholder in each encoding', () => {
  for (const [body, echo] of CASES.echo) {
    const c = capture('/', [], body);
    const args = [{ text: 'GET' }, { text: echo }];
    c.effects.push({ key: '', call: { redis: { args } }, reply: { redis: { wire: { text: '' } } } });
    new Redactor().redact(c);
    assert.equal(norm(args[1]!.text), 'tok_*', `${body}: ${echo}`);
  }
});

test('JSON in a string is the same in the body and in a call', () => {
  // The app can store a queue message as it is, so the recorded call must hold the same bytes.
  for (const row of CASES.inner) {
    const [inner, want, secret] = row.map((t) => t.replaceAll('~', '')) as [string, string, string];
    const body = JSON.stringify({ Records: [{ body: inner }] });
    for (const isJob of [false, true]) {
      const c = capture('/', [], isJob ? '' : body);
      if (isJob) c.job = { name: 'j', payload: { text: body } };
      c.outcome.error = { kind: 'E', message: `bad: ${secret}`, frame: null };
      const param = { text: inner };
      const step = { sql: 'INSERT INTO q VALUES ($1)', params: [param], execute: true };
      c.effects.push({ key: '', call: { postgres: { steps: [step] } }, reply: { postgres: { wire: { text: '' } } } });
      new Redactor().redact(c);
      const sent = JSON.parse(text(c.job?.payload ?? c.request.body)) as { Records: { body: string }[] };
      const given = sent.Records[0]!.body;
      assert.equal(param.text, given, inner);
      // In a job, the numbers and lists of a message are replaced too.
      if (isJob) assert.ok(!given.includes(secret), given);
      else assert.equal(norm(given), want, inner);
      assert.ok(!c.outcome.error.message.includes(secret), inner);
    }
  }
});

test('gRPC and protobuf bodies stay exact, and their headers do not', () => {
  const body = "\0\0\0\0\x22sk-abcdefgh1234 password='p4ss-w0rd'";
  const secret = 'header-secret-123456';
  for (const type of CASES.opaque_types) {
    const headers = (): Headers => [...typed(type), ['authorization', `Bearer ${secret}`]];
    const c = capture('/S/M', headers(), body);
    c.effects.push({ key: '', call: { http: { method: 'POST', url: 'http://rpc/S/M', headers: headers(), body: { text: body + secret } } },
      reply: { http: { status: 200, headers: headers(), body: { text: body } } } });
    new Redactor().redact(c);
    const { call, reply } = c.effects[0]!;
    assert.ok('http' in call && 'http' in reply);
    assert.deepEqual([c.request.body, call.http.body, reply.http.body].map(text), [body, body + secret, body], type);
    for (const sent of [c.request.headers, call.http.headers, reply.http.headers]) {
      assert.match(sent[1]![1], /^Bearer tok_/, type);
    }
  }
  for (const type of CASES.rewritten_types) {
    const c = capture('/', typed(type), body);
    new Redactor().redact(c);
    assert.notEqual(text(c.request.body), body, type);
  }
});

test('a secret counts its UTF-8 bytes, not its characters', () => {
  // 6 characters and 12 bytes, alone and among more secrets than one search each handles.
  for (const others of [0, 40]) {
    const items = Array.from({ length: others }, (_, n) => ({ token: `token-value-${n}` }));
    const c = capture('/', [], JSON.stringify([...items, { password: 'пароль' }]));
    c.outcome.error = { kind: 'E', message: 'wrong: пароль!', frame: null };
    new Redactor().redact(c);
    assert.match(c.outcome.error.message, /^wrong: tok_[0-9a-f]{16}!$/);
  }
});

test('a short secret leaves the error message and the reason', () => {
  for (const [body, message, want] of CASES.short) {
    const c = capture('/', [], body);
    Object.assign(c.outcome, { error: { kind: 'E', message, frame: null }, capture_reason: message });
    new Redactor().redact(c);
    assert.deepEqual([c.outcome.error?.message, c.outcome.capture_reason], [want, want], body);
  }
});

test('adversarial input is redacted in linear time', () => {
  const pem = ['-----BEGIN ', 'PRIVATE KEY-----'].join('');
  const units = ['-eyJ', pem, '-----BEGIN ', '"', "'", '\\', 'password=', 'password="', 'a:\\\\\\', "token: '\\", '-sk-', ' cookie:',
    'ghp_', 'xoxb-', 'AIza', 'glpat-', 'glpat-.', 'npm_', 'whsec_',
    'sk-a-', '%0A', 'bearer ', '://', '\u001b[', 'cookie:', '?x-amz-'];
  for (const [unit, size] of [['-eyJ', 1 << 18], ...units.map((u) => [u, 1 << 20])] as [string, number][]) {
    const input = unit.repeat(Math.floor(size / unit.length));
    const start = performance.now();
    maskText(input);
    new Redactor().redact(capture('/', [], input));
    const took = performance.now() - start;
    assert.ok(took < 500, `${unit} x ${size}: ${took} ms`);
  }
});

test('a token count stays a number, unless an extra field names it', () => {
  const body = '{"token_count":3,"token_version":1,"max_tokens":100,"token":482913,"otp_token":482913,'
    + '"token_ok":true,"tokens":"abc","cvv":123}';
  const redact = (fields: string[]): Record<string, unknown> => {
    const c = capture('/', [], body);
    new Redactor({ fields }).redact(c);
    return JSON.parse(norm(text(c.request.body))) as Record<string, unknown>;
  };
  const secret = 'tok_*';
  const want = { token_count: 3, token_version: 1, max_tokens: 100, token: secret,
    otp_token: secret, token_ok: secret, tokens: secret, cvv: secret };
  assert.deepEqual(redact([]), want);
  assert.deepEqual(redact(['token_count']), { ...want, token_count: secret });
  const all = { token_count: secret, token_version: secret, max_tokens: secret };
  assert.deepEqual(redact(['token']), { ...want, ...all });
});

test('a claim keeps a value that only its name marks', () => {
  for (const [body, claim, secret, want] of CASES.claims) {
    const c = capture('/', typed('application/json'), body);
    c.ticks.auth = [JSON.parse(claim)];
    const args = [{ text: 'GET' }, { text: secret }];
    c.effects.push({ key: '', call: { redis: { args } }, reply: { redis: { wire: { text: '' } } } });
    new Redactor().redact(c);
    assert.equal(norm(JSON.stringify(c.ticks.auth[0])), JSON.stringify(JSON.parse(want)), claim);
    assert.equal(norm(args[1]!.text), 'tok_*', claim);
  }
});

test('a field that the user configured is replaced in the claims', () => {
  const c = capture('/', [], '');
  c.ticks.auth = [{ tenantCode: 'acme-tenant-77' }];
  new Redactor({ fields: ['tenantCode'] }).redact(c);
  assert.equal(norm(JSON.stringify(c.ticks.auth)), '[{"tenantCode":"tok_*"}]');
});
