import assert from 'node:assert/strict';
import fs from 'node:fs';
import { test } from 'node:test';
import zlib from 'node:zlib';
import type { Body, Capture, Headers } from '../src/edge/capsule.ts';
import {
  type Inflate, MAX_DECODED_BYTES, UNREADABLE, readCompressed, setInflate, streamInflate,
} from '../src/edge/compressed.ts';
import { Redactor } from '../src/edge/redact.ts';
import { nodeInflate } from '../src/serverless/inflate.ts';

// The same table as crates/capsule/tests/redaction.rs.
const CASES = JSON.parse(fs.readFileSync(
  new URL('../../../crates/capsule/tests/redaction_cases.json', import.meta.url), 'utf8')) as {
  compressed_secret: string; unreadable_mask: string;
  compressed: [string, Headers, string][]; unreadable: [string, Headers, string][] };
const SECRET = CASES.compressed_secret;
const RUNTIMES: [string, Inflate][] = [['node:zlib', nodeInflate], ['DecompressionStream', streamInflate]];

function capture(headers: Headers, body: Body): Capture {
  return {
    format: 1, id: 'f-1700000000000-00000007', recorded_at_ms: 1_700_000_000_000, op_id: 'op1',
    status: 'failed', request: { method: 'POST', target: '/', headers, body },
    outcome: { status: 500, error: { kind: 'E', message: `login failed for ${SECRET}`, frame: null },
      capture_reason: `no session for ${SECRET}` },
    effects: [], boot: [], support: [],
    ticks: { clock: [], rand: [], uuid: [], env: {}, auth: [], values: {} },
  };
}

/** The message and the reason after redaction. */
async function redacted(c: Capture, until = performance.now() + 60_000): Promise<[string, string]> {
  const bodies = (): Body[] => [c.request.body, ...c.effects.flatMap((e) => ('http' in e.reply ? [e.reply.http.body] : []))];
  const stored = structuredClone(bodies());
  new Redactor().redact(c, await readCompressed(c, until));
  assert.deepEqual(bodies(), stored, 'the app gets the same bytes in replay');
  const message = c.outcome.error!.message.replace(/tok_[0-9a-f]{16}/g, 'tok_*');
  return [message, c.outcome.capture_reason!.replace(/tok_[0-9a-f]{16}/g, 'tok_*')];
}

const gz = (bytes: Uint8Array | string): Body => ({ b64: zlib.gzipSync(bytes).toString('base64') });
const reply = (body: Body): Capture['effects'][number] => ({
  key: '', call: { http: { method: 'GET', url: 'http://up/x', headers: [], body: { text: '' } } },
  reply: { http: { status: 200, headers: [['content-encoding', 'gzip']], body } },
});
const HIDDEN = ['login failed for tok_*', 'no session for tok_*'];
const MASKED = [UNREADABLE, UNREADABLE];

for (const [runtime, inflate] of RUNTIMES) {
  test(`${runtime}: a secret of a compressed request or reply leaves the error text`, async () => {
    setInflate(inflate);
    assert.equal(UNREADABLE, CASES.unreadable_mask);
    for (const [name, headers, b64] of CASES.compressed) {
      // Web Streams have no zstd, not each runtime has br, and they refuse a second gzip member.
      // The whole text is then masked.
      const optional = inflate === streamInflate && /br|zstd|members/.test(name);
      const asRequest = capture(headers, { b64 });
      const asReply = capture([], { text: '' });
      asReply.effects.push({ ...reply({ b64 }),
        reply: { http: { status: 200, headers, body: { b64 } } } });
      for (const c of [asRequest, asReply]) {
        const got = await redacted(c);
        if (optional && got[0] === UNREADABLE) assert.deepEqual(got, MASKED, name);
        else assert.deepEqual(got, HIDDEN, name);
      }
    }
  });

  test(`${runtime}: a body that cannot be read masks the whole error text`, async () => {
    setInflate(inflate);
    for (const [name, headers, b64] of CASES.unreadable) {
      assert.deepEqual(await redacted(capture(headers, { b64 })), MASKED, name);
    }
  });

  test(`${runtime}: the decoded size and the time are bounded`, async () => {
    setInflate(inflate);
    const json = `{"password":"${SECRET}"}`;
    const sized = (length: number): Body => gz(json + ' '.repeat(length - json.length));
    assert.deepEqual(await redacted(capture([], sized(MAX_DECODED_BYTES))), HIDDEN);
    assert.deepEqual(await redacted(capture([], sized(MAX_DECODED_BYTES + 1))), MASKED);
    // Each body is within its own limit, and all of them together are not.
    const many = capture([], sized(7 * 1024 * 1024));
    for (let i = 0; i < 4; i += 1) many.effects.push(reply(sized(7 * 1024 * 1024)));
    assert.deepEqual(await redacted(many), MASKED);
    assert.deepEqual(await redacted(capture([], gz(json)), performance.now() - 1), MASKED);
  });
}

test('with no decoding, a compressed body counts as unreadable', () => {
  const c = capture([], gz(`{"password":"${SECRET}"}`));
  new Redactor().redact(c);
  assert.equal(c.outcome.error!.message, UNREADABLE);
});

test('text under an encoding header, which the client decoded, is read as text', async () => {
  setInflate(nodeInflate);
  const c = capture([['content-encoding', 'gzip']], { text: `{"password":"${SECRET}"}` });
  new Redactor().redact(c, await readCompressed(c, performance.now() + 60_000));
  assert.match(c.outcome.error!.message, /^login failed for tok_[0-9a-f]{16}$/);
});
