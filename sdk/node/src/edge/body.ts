// A bounded copy of a body that the app reads. The app keeps its own `Request`, with the bytes, the
// errors, the cancel, and the backpressure of the original.
import { attempt } from '../hooks.ts';
import { MAX_BODY_BYTES } from './capsule.ts';

type Bytes = ReadableStream<Uint8Array>;
type Args = unknown[];
type Method = (...args: Args) => unknown;
type Read = { done: boolean; value?: unknown };

/** How long a capture waits for a body that the app still reads after its handler returned. */
const READ_WAIT_MS = 2_000;

/** The first bytes of one body, up to the limit. Several readers can see the same bytes. */
class Copy {
  state: 'open' | 'whole' | 'lost' = 'open';
  size = 0;
  #bytes = new Uint8Array(0);
  #done = (): void => {};
  readonly settled = new Promise<void>((r) => { this.#done = r; });

  /** Adds a chunk that a reader got at offset `at`, and returns the next offset. */
  add(at: number, chunk: unknown): number {
    if (!ArrayBuffer.isView(chunk)) { this.end('lost'); return at; }
    const next = at + chunk.byteLength;
    if (this.state !== 'open' || next <= this.size) return next;
    if (at > this.size || next > MAX_BODY_BYTES) { this.end('lost'); return next; }
    if (next > this.#bytes.length) {
      // One growing buffer, because a body can come as millions of very small chunks.
      const grown = new Uint8Array(Math.min(MAX_BODY_BYTES, Math.max(next, 2 * this.#bytes.length)));
      grown.set(this.#bytes);
      this.#bytes = grown;
    }
    this.#bytes.set(new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength).subarray(this.size - at), this.size);
    this.size = next;
    return next;
  }

  end(state: 'whole' | 'lost'): void {
    if (this.state !== 'open') return;
    this.state = state;
    if (state === 'lost') this.#bytes = new Uint8Array(0);
    this.#done();
  }

  bytes(): Uint8Array | undefined {
    return this.state === 'whole' ? this.#bytes.subarray(0, this.size) : undefined;
  }
}

async function readInto(copy: Copy, body: Bytes | null): Promise<Uint8Array | undefined> {
  const reader = body?.getReader();
  let at = 0;
  for (let r = await reader?.read(); r && !r.done; r = await reader?.read()) {
    at = copy.add(at, r.value);
    if (copy.state !== 'lost') continue;
    // In Node this settles only after the other branch of the tee, which the app reads.
    reader?.cancel().catch(() => {});
    return undefined;
  }
  copy.end('whole');
  return copy.bytes();
}

/** Reads a body to its end. Undefined when it is over the limit. */
export const readBody = (from: { body: Bytes | null }): Promise<Uint8Array | undefined> =>
  readInto(new Copy(), from.body);

const define = (target: object, name: PropertyKey, value: unknown): void =>
  void Object.defineProperty(target, name, { value, configurable: true, writable: true });

/** Copies what each reader of `stream` gets from offset `at` on. The methods of the object change
 *  and not the stream, so the native code that takes a stream still knows it. The other `branch` of
 *  a tee can go on after this one fails or is cancelled. */
function watch(stream: Bytes, copy: Copy, at = 0, branch = false): void {
  const methods = stream as unknown as Record<PropertyKey, Method>;
  const { getReader, tee, values } = methods;
  const stop = (): void => { if (!branch) copy.end('lost'); };
  /** Lets `copy` see the results of `target[name]`, which is `read` or `next`. */
  const see = (target: object, name: 'read' | 'next'): object => {
    const real = (target as Record<string, Method>)[name]!;
    define(target, name, async (...args: Args) => {
      const r = await (Reflect.apply(real, target, args) as Promise<Read>).catch((err: unknown) => { stop(); throw err; });
      if (r.done) copy.end('whole');
      else at = copy.add(at, r.value);
      return r;
    });
    return target;
  };
  define(stream, 'getReader', (...args: Args) => {
    const reader = see(Reflect.apply(getReader!, stream, args) as object, 'read');
    const { cancel } = reader as { cancel: Method };
    define(reader, 'cancel', (...why: Args) => { stop(); return Reflect.apply(cancel, reader, why); });
    return reader;
  });
  const iterate = (...args: Args): object => see(Reflect.apply(values!, stream, args) as object, 'next');
  define(stream, 'values', iterate);
  define(stream, Symbol.asyncIterator, iterate);
  define(stream, 'tee', () => {
    const both = Reflect.apply(tee!, stream, []) as [Bytes, Bytes];
    for (const branch of both) watch(branch, copy, at, true);
    return both;
  });
  // A native pipe reads inside the runtime. This source has no buffer, so it reads only on demand.
  const source = (): { stream: Bytes; release: () => void } => {
    const reader = stream.getReader();
    const pull = async (to: ReadableStreamDefaultController<Uint8Array>): Promise<void> => {
      const r = await reader.read();
      if (r.done) to.close();
      else to.enqueue(r.value);
    };
    return { stream: new ReadableStream({ pull, cancel: (why) => reader.cancel(why) }, { highWaterMark: 0 }),
      release: () => reader.releaseLock() };
  };
  define(stream, 'pipeTo', async (...args: Parameters<Bytes['pipeTo']>) => {
    const from = source();
    return from.stream.pipeTo(...args).finally(from.release);
  });
  define(stream, 'pipeThrough', (...args: Parameters<Bytes['pipeThrough']>) => {
    const from = source();
    try {
      return from.stream.pipeThrough(...args);
    } catch (err) {
      from.release();
      throw err;
    }
  });
}

/** What a capture needs of the inbound body. */
export interface BodyCopy {
  /** The whole body, or undefined when it is over the limit or nobody saw all of it. */
  bytes(): Promise<Uint8Array | undefined>;
  /** Stops the copy when the request needs no capture. */
  drop(): void;
}

/**
 * Copies at most `MAX_BODY_BYTES` of the body of `req`. Undefined when the announced length is over
 * the limit already. A length that is absent or wrong changes nothing, because the copy counts.
 */
export function copyBody(req: Request): BodyCopy | undefined {
  const length = req.headers.get('content-length');
  if (Number(length ?? '0') > MAX_BODY_BYTES) return undefined;
  const stream = req.body as Bytes | null;
  const copy = new Copy();
  const drop = (): void => copy.end('lost');
  if (!stream) return { bytes: async () => new Uint8Array(), drop };
  if (globalThis.navigator?.userAgent === 'Cloudflare-Workers') {
    // Here `fetch`, R2, and `text()` read inside the runtime, where no watch sees the bytes. But a
    // clone is native too: its branches cancel apart and keep the known length that R2 needs. It is
    // read at once and dropped at the limit, so that neither branch can hold more than that.
    const all = readInto(copy, req.clone().body as Bytes | null).catch(() => undefined);
    return { bytes: () => all, drop };
  }
  watch(stream, copy);
  let touched = false;
  const body = (): Bytes => Reflect.get(Object.getPrototypeOf(req) as object, 'body', req) as Bytes;
  Object.defineProperty(req, 'body', { configurable: true, get: () => { touched = true; return body(); } });
  const { clone } = req;
  define(req, 'clone', () => {
    const other = Reflect.apply(clone, req, []) as Request;
    // The clone put a new stream in `req` too.
    attempt(() => { watch(body(), copy, 0, true); watch(other.body as Bytes, copy, 0, true); }, undefined);
    return other;
  });
  const bytes = async (): Promise<Uint8Array | undefined> => {
    // Nobody read the body or holds its stream, so a clone takes nothing from the app.
    if (copy.state === 'open' && !touched && !req.bodyUsed) await readBody(req.clone() as { body: Bytes }).catch(drop);
    if (copy.state === 'open' && length !== null && copy.size === Number(length)) copy.end('whole');
    if (copy.state === 'open' && body().locked) {
      let timer: ReturnType<typeof setTimeout> | undefined;
      await Promise.race([copy.settled, new Promise((r) => { timer = setTimeout(r, READ_WAIT_MS); })]);
      clearTimeout(timer);
    }
    return copy.bytes();
  };
  return { bytes, drop };
}
