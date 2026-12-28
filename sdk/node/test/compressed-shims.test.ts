// What leaves the process for a failure that quotes a secret of a compressed body.
import assert from 'node:assert/strict';
import http from 'node:http';
import { after, test } from 'node:test';
import zlib from 'node:zlib';
import { type Json, fakeCloud, listen } from './fake.ts';

const SECRET = 'Planted-shim-71ab';
const JSON_BODY = JSON.stringify({ password: SECRET });
const PACKED = zlib.gzipSync(JSON_BODY);
const cloud = await fakeCloud('reproit_live_test');
const upstream = http.createServer((q, r) => {
  const encode = { '/br': zlib.brotliCompressSync, '/zstd': zlib.zstdCompressSync }[q.url!] ?? zlib.gzipSync;
  r.writeHead(200, { 'content-encoding': q.url === '/br' ? 'br' : q.url === '/zstd' ? 'zstd' : 'gzip' });
  r.end(q.url === '/ok' ? zlib.gzipSync('{}') : encode(JSON_BODY));
});
const upstreamUrl = `http://127.0.0.1:${await listen(upstream)}`;
Object.assign(process.env, { REPROIT_KEY: 'ab'.repeat(32), REPROIT_API_KEY: 'reproit_live_test',
  REPROIT_CLOUD_URL: cloud.url });
const { withLambda } = await import('../src/serverless/index.ts');
const { withEdgeReproit } = await import('../src/edge/index.ts');
after(() => { upstream.close(); upstream.closeAllConnections(); cloud.close(); });

const fail = (password: string): never => { throw new Error(`login failed for ${password}`); };
const unpacked = (bytes: Uint8Array, decode: (b: Uint8Array) => Buffer = (b) => zlib.gunzipSync(b)): string =>
  (JSON.parse(decode(bytes).toString()) as { password: string }).password;
const context = { getRemainingTimeInMillis: () => 30_000 };
const event = (extra: Json): Json => ({ version: '2.0', rawPath: '/x', headers: {},
  requestContext: { http: { method: 'POST' } }, ...extra });

/** A reply as `node:http` gives it: still compressed. */
const get = (path: string): Promise<Buffer> => new Promise((resolve, reject) => {
  http.get(`${upstreamUrl}${path}`, (res) => {
    const chunks: Buffer[] = [];
    res.on('data', (c: Buffer) => chunks.push(c)).on('end', () => resolve(Buffer.concat(chunks)));
  }).on('error', reject);
});

async function masked(run: () => Promise<unknown>): Promise<void> {
  cloud.metas.length = 0;
  await assert.rejects(run());
  assert.equal(cloud.metas.length, 1);
  assert.match(cloud.metas[0]!['error_message'] as string, /^login failed for tok_[0-9a-f]{16}$/);
  assert.ok(!JSON.stringify(cloud.metas).includes(SECRET));
}

test('Lambda: a compressed node:http reply', async () => {
  const paths: [string, (bytes: Uint8Array) => Buffer][] = [['/gzip', (b) => zlib.gunzipSync(b)],
    ['/br', (b) => zlib.brotliDecompressSync(b)], ['/zstd', (b) => zlib.zstdDecompressSync(b)]];
  for (const [path, decode] of paths) {
    const handler = withLambda(async () => fail(unpacked(await get(path), decode)), { cooldownSecs: 0 });
    await masked(() => handler(event({}), context));
  }
});

test('Lambda: a base64 event with a gzip body', async () => {
  const handler = withLambda(async (e: Json) => fail(unpacked(Buffer.from(e['body'] as string, 'base64'))),
    { cooldownSecs: 0 });
  await masked(() => handler(event({ headers: { 'content-encoding': 'gzip' }, isBase64Encoded: true,
    body: PACKED.toString('base64') }), context));
});

async function edge(handler: (r: Request) => Promise<Response>, request: Request): Promise<void> {
  const waits: Promise<unknown>[] = [];
  const wrapped = withEdgeReproit(handler, { cooldownSecs: 0 });
  try {
    await wrapped(request, { ...process.env }, { waitUntil: (p: Promise<unknown>) => waits.push(p) });
  } finally {
    await Promise.all(waits);
  }
}

test('edge: a gzip request body, and a gzip body that the app sends', async () => {
  const headers = { 'content-encoding': 'gzip' };
  await masked(() => edge(async (r) => fail(unpacked(Buffer.from(await r.arrayBuffer()))),
    new Request('http://a.local/x', { method: 'POST', headers, body: PACKED })));
  await masked(() => edge(async () => {
    await (await fetch(`${upstreamUrl}/ok`, { method: 'POST', headers, body: PACKED })).arrayBuffer();
    return fail(SECRET);
  }, new Request('http://a.local/x')));
});
