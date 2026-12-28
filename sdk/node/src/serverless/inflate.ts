// The `Inflate` of the Node.js adapters: `node:zlib`, synchronous and bounded.
import zlib from 'node:zlib';
import type { Inflate } from '../edge/compressed.ts';

type Decoded = { buffer: Buffer; engine: { bytesWritten: number } };
type Sync = (bytes: Uint8Array, options: { info: true; maxOutputLength: number }) => unknown;

function run(decode: unknown, bytes: Uint8Array, limit: number): Decoded {
  // `maxOutputLength` must be at least 1. The caller checks the length again.
  return (decode as Sync)(bytes, { info: true, maxOutputLength: Math.max(1, limit) }) as Decoded;
}

/** Each frame of a zstd body. Node stops after one, and the rest would go unread. */
function zstd(bytes: Uint8Array, limit: number, until: number): Buffer | undefined {
  const frames: Buffer[] = [];
  let size = 0;
  for (let at = 0; at < bytes.length;) {
    if (performance.now() >= until) return undefined;
    const { buffer, engine } = run(zlib.zstdDecompressSync, bytes.subarray(at), limit - size);
    size += buffer.length;
    if (size > limit || !engine.bytesWritten) return undefined;
    frames.push(buffer);
    at += engine.bytesWritten;
  }
  return Buffer.concat(frames);
}

export const nodeInflate: Inflate = async (encoding, bytes, limit, until) => {
  if (encoding === 'zstd') return zstd(bytes, limit, until);
  if (encoding === 'gzip') return run(zlib.gunzipSync, bytes, limit).buffer; // All its members.
  if (encoding === 'br') {
    const { buffer, engine } = run(zlib.brotliDecompressSync, bytes, limit);
    return engine.bytesWritten === bytes.length ? buffer : undefined;
  }
  // Most senders write the zlib form, and some write the bare stream.
  try {
    return run(zlib.inflateSync, bytes, limit).buffer;
  } catch {
    return run(zlib.inflateRawSync, bytes, limit).buffer;
  }
};
