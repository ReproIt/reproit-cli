// Compressed HTTP bodies, the rules of crates/capsule/src/redact/compressed.rs. Redaction reads
// them decoded, within strict limits, so that a secret inside one is known. The stored bytes stay
// exact: the app gets them in replay. A body that cannot be decoded can hold any secret, so then
// the error message and the assert reason are masked whole.
import { type Body, type Capture, type Headers, bodyBytes } from './capsule.ts';

/** The most bytes that one body may decode to, also in one layer of stacked encodings. */
export const MAX_DECODED_BYTES = 8 * 1024 * 1024;
/** The most bytes that all compressed bodies of one capture may decode to. */
export const MAX_CAPTURE_DECODED_BYTES = 32 * 1024 * 1024;
const MAX_LAYERS = 4;
/** The longest time to decode the bodies of one capture, also when the caller has no limit. */
const MAX_DECODE_MS = 2_000;
/** What stands for the free text of a capture whose secrets cannot all be known. */
export const UNREADABLE = '[REDACTED] (a compressed body cannot be read, so its secrets are not known)';

export type Encoding = 'gzip' | 'deflate' | 'br' | 'zstd';
/** Decodes one layer to at most `limit` bytes before `until`, a `performance.now()`. Undefined or
 *  a throw for broken bytes, too many bytes, or an encoding that this runtime cannot decode. */
export type Inflate = (encoding: Encoding, bytes: Uint8Array, limit: number, until: number) => Promise<Uint8Array | undefined>;
/** The decoded compressed bodies of a capture, each with the headers of its message. */
export interface Reading { texts: [Headers, string][]; unreadable: boolean }

const NAMES: Record<string, Encoding> = { gzip: 'gzip', 'x-gzip': 'gzip', deflate: 'deflate', br: 'br', zstd: 'zstd' };

/** The encodings in the order that the sender applied them. Undefined for one that is not known. */
function declared(headers: Headers): (Encoding | undefined)[] {
  const of = (wanted: string): string[] => headers
    .filter(([name]) => name.toLowerCase() === wanted).flatMap(([, value]) => value.split(','));
  return [...of('content-encoding'), ...of('transfer-encoding')]
    .map((name) => name.trim().toLowerCase())
    .filter((name) => !['', 'identity', 'chunked'].includes(name))
    .map((name) => (Object.hasOwn(NAMES, name) ? NAMES[name] : undefined));
}

const startsWith = (bytes: Uint8Array, magic: number[]): boolean => magic.every((b, i) => bytes[i] === b);

/** The encodings of `body`, also of a gzip or zstd body that no header declares. */
function layers(headers: Headers, body: Body): (Encoding | undefined)[] {
  const named = declared(headers);
  if (!('b64' in body) || named.length) return named;
  const bytes = bodyBytes(body);
  if (startsWith(bytes, [0x1f, 0x8b, 0x08])) return ['gzip'];
  return startsWith(bytes, [0x28, 0xb5, 0x2f, 0xfd]) ? ['zstd'] : [];
}

/** Each HTTP message of `c`: its headers and its body. */
function messages(c: Capture): [Headers, Body][] {
  const all: [Headers, Body][] = [[c.request.headers, c.request.body]];
  if (c.job) all.push([[], c.job.payload]);
  for (const { call, reply } of [...c.effects, ...c.boot, ...c.support]) {
    if ('http' in call) all.push([call.http.headers, call.http.body]);
    if ('http' in reply) all.push([reply.http.headers, reply.http.body]);
  }
  return all;
}

const compressed = (headers: Headers, body: Body): boolean => 'b64' in body && layers(headers, body).length > 0;

/** What redaction knows of a capture that nothing decoded: a compressed body makes it unreadable. */
export const unread = (c: Capture): Reading =>
  ({ texts: [], unreadable: messages(c).some(([headers, body]) => compressed(headers, body)) });

/** The `Inflate` of the Web Streams API. Workers and Vercel Edge decode gzip and deflate. A runtime
 *  that has no `br` or `zstd` here throws, and the body is then unreadable. */
export const streamInflate: Inflate = async (encoding, bytes, limit, until) => {
  const formats: string[] = { gzip: ['gzip'], deflate: ['deflate', 'deflate-raw'], br: ['brotli'], zstd: ['zstd'] }[encoding];
  for (const format of formats) {
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      const stream = new DecompressionStream(format as 'gzip');
      const writer = stream.writable.getWriter();
      // The reader reports the error of broken bytes.
      writer.write(bytes as Uint8Array<ArrayBuffer>).catch(() => {});
      writer.close().catch(() => {});
      const reader = stream.readable.getReader();
      const late = new Promise<never>((_, reject) => {
        timer = setTimeout(() => reject(new Error('decoding took too long')), Math.max(0, until - performance.now()));
      });
      const chunks: Uint8Array[] = [];
      let size = 0;
      for (;;) {
        const { done, value } = await Promise.race([reader.read(), late]);
        if (done) break;
        size += value.length;
        if (size > limit) {
          void reader.cancel().catch(() => {});
          return undefined;
        }
        chunks.push(value);
      }
      const out = new Uint8Array(size);
      chunks.reduce((at, chunk) => (out.set(chunk, at), at + chunk.length), 0);
      return out;
    } catch {
      // The next format, when there is one: most senders write the zlib form of `deflate`.
    } finally {
      clearTimeout(timer);
    }
  }
  return undefined;
};

let inflate: Inflate = streamInflate;
/** The Node.js adapters decode with `node:zlib`, which has all four encodings. */
export const setInflate = (with_: Inflate): void => { inflate = with_; };

async function decode(found: (Encoding | undefined)[], body: Body, limit: number, until: number): Promise<Uint8Array | undefined> {
  if (found.length > MAX_LAYERS) return undefined;
  let bytes: Uint8Array | undefined = bodyBytes(body);
  for (const encoding of [...found].reverse()) {
    if (!encoding || !bytes || performance.now() >= until) return undefined;
    bytes = await inflate(encoding, bytes, limit, until).catch(() => undefined);
  }
  return bytes && bytes.length <= limit ? bytes : undefined;
}

/** Decodes the compressed bodies of `c`. It stops at the first one that cannot be read, because
 *  the whole text is masked then. */
export async function readCompressed(c: Capture, until: number): Promise<Reading> {
  const reading: Reading = { texts: [], unreadable: false };
  const end = Math.min(until, performance.now() + MAX_DECODE_MS);
  let budget = MAX_CAPTURE_DECODED_BYTES;
  for (const [headers, body] of messages(c)) {
    const found = layers(headers, body);
    if (!found.length || ('text' in body ? !body.text : !body.b64)) continue;
    const bytes = await decode(found, body, Math.min(budget, MAX_DECODED_BYTES), end);
    if (bytes) {
      budget -= bytes.length;
      reading.texts.push([headers, new TextDecoder().decode(bytes)]);
    } else if ('b64' in body) {
      // A compressed stream is not valid text, so text under an encoding header was decoded.
      return { texts: reading.texts, unreadable: true };
    }
  }
  return reading;
}
