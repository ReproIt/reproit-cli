import { randomBytes } from 'node:crypto';
import type { IncomingMessage, ServerResponse } from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { Control, type Frame, type Mode } from './control.ts';
import { CLIENT_GONE, type Identity, attempt, identify, settledValues, shared } from './hooks.ts';
import { lateSeen } from './caller.ts';
import { CLOCK_MARKER, hookOutbound, lateMarker, newCtx, patchGlobals, type OpCtx, type Ticks } from './context.ts';

const RECORD_WAIT_MS = 2_000;
const REPLAY_WAIT_MS = 60_000;
export const MAX_BODY_BYTES = 4 * 1024 * 1024;
/** Why a request or job cannot be recorded: the `reason` of its `skip` frame. */
export type Skip = 'too_large' | 'unreadable';
export const NO_REPLAY = 'reproit: replay has no recorded data for this request. Run it with "reproit <id>".';
const OP_PATTERN = /^[A-Za-z0-9_-]{1,64}$/;
// A CommonJS bundle has no `import.meta.url`. The app must still load, so no path matches then.
const SHIM_DIR = import.meta.url ? path.dirname(fileURLToPath(import.meta.url)) : '\0';

export type Begin =
  | { kind: 'pass' }
  | { kind: 'fail' }
  | { kind: 'run'; ctx: OpCtx; payload?: string; metadata?: [string, string][] };
export const PASS: Begin = { kind: 'pass' };
const FAIL: Begin = { kind: 'fail' };

/** What the hooks of this process share. Only one copy of the SDK patches it and has the link. */
const shim = shared('reproit.shim', () => ({
  installed: false,
  control: undefined as Control | undefined,
  caught: new WeakMap<object, unknown>(),
}));
/** Errors that reached the framework's error handler, keyed by the request object. */
export const { caught } = shim;

/** Hooks the process once. With `REPROIT_CONTROL` unset nothing is patched. */
export function install(): boolean {
  if (shim.installed) return shim.control !== undefined;
  shim.installed = true;
  const raw = process.env['REPROIT_CONTROL'] ?? '';
  const cut = raw.lastIndexOf(':');
  const port = Number(raw.slice(cut + 1));
  if (cut <= 0 || !Number.isInteger(port) || port < 1 || port > 65535) return false;
  const replay = process.env['REPROIT_MODE'] === 'replay';
  const control = shim.control = new Control(raw.slice(0, cut), port, replay);
  patchGlobals();
  hookOutbound();
  void control.connect(RECORD_WAIT_MS);
  return true;
}

/**
 * True when the whole body has arrived, also while bytes of it are still buffered. Fastify's
 * `inject` passes a plain stream that has no `complete`, and only the stream state shows its end.
 */
function arrived(req: IncomingMessage): boolean {
  const { complete, _readableState: state } =
    req as { complete?: boolean; _readableState?: { ended?: boolean } };
  return complete ?? state?.ended === true;
}

/**
 * Reads the request body without consuming it: the bytes are pushed back so the app sees the
 * same stream. An empty body is not read, because a read ends the stream and Express 4 body
 * parsers refuse an ended stream. Returns the reason when the body is over the limit or the client
 * went away.
 */
export function collectBody(req: IncomingMessage): Promise<Buffer | Skip> {
  const h = req.headers;
  if (h['transfer-encoding'] === undefined && !Number(h['content-length'] ?? 0)) {
    return Promise.resolve(Buffer.alloc(0));
  }
  return new Promise((resolve) => {
    const chunks: Buffer[] = [];
    let size = 0;
    const finish = (body: Buffer | Skip): void => {
      req.off('readable', onReadable);
      req.off('close', onClose);
      if (chunks.length) req.unshift(Buffer.concat(chunks));
      resolve(body);
    };
    const onClose = (): void => finish('unreadable');
    const onReadable = (): void => {
      // `arrived` with no buffered bytes means that the next `read` ends the stream.
      for (let c: Buffer | null; (!arrived(req) || req.readableLength > 0)
        && (c = req.read() as Buffer | null) !== null;) {
        chunks.push(c);
        size += c.length;
        if (size > MAX_BODY_BYTES) return finish('too_large');
      }
      if (arrived(req)) finish(Buffer.concat(chunks));
    };
    // `on('readable')` schedules a read of its own, which also ends an empty stream. The parser
    // can still hold the last chunk of this packet, so let it finish before the decision.
    process.nextTick(() => {
      if (arrived(req) && req.readableLength === 0) return resolve(Buffer.alloc(0));
      req.on('readable', onReadable);
      req.on('close', onClose);
    });
  });
}

function bodyJson(body: Buffer): { text: string } | { b64: string } {
  try {
    return { text: new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(body) };
  } catch {
    return { b64: body.toString('base64') };
  }
}

function cleanValues(raw: unknown): Record<string, unknown[]> {
  const out = Object.create(null) as Record<string, unknown[]>;
  if (typeof raw !== 'object' || raw === null) return out;
  for (const [k, v] of Object.entries(raw)) if (Array.isArray(v)) out[k] = v;
  return out;
}

function cleanTicks(raw: unknown): Ticks | undefined {
  if (typeof raw !== 'object' || raw === null) return undefined;
  const t = raw as Record<string, unknown>;
  const list = <T>(v: unknown, ok: (x: unknown) => x is T): T[] =>
    Array.isArray(v) ? v.filter(ok) : [];
  const env = Object.create(null) as Record<string, string | null>;
  for (const [k, v] of Object.entries(typeof t['env'] === 'object' && t['env'] ? t['env'] : {})) {
    if (typeof v === 'string' || v === null) env[k] = v;
  }
  return {
    clock: list(t['clock'], (x): x is number => typeof x === 'number' && Number.isFinite(x)),
    rand: list(t['rand'], (x): x is number => typeof x === 'number' && x >= 0 && x < 1),
    uuid: list(t['uuid'], (x): x is string => typeof x === 'string'),
    env,
    auth: Array.isArray(t['auth']) ? t['auth'] : [],
    values: cleanValues(t['values']),
  };
}

/** The parts of a request that `start` sends. One without its body sends `skip`. */
export interface StartReq {
  method: string;
  target: string;
  headers: [string, string][];
  body: Buffer | Skip;
}
/** The IDs of one operation. A null result means that replay has no usable op ID. */
export type Ids = (mode: Mode) => { op: string; trace: string; parent: string | undefined } | null;

export const newId = (bytes: number): string => randomBytes(bytes).toString('hex');
export const validId = (v: unknown): string | undefined =>
  typeof v === 'string' && OP_PATTERN.test(v) ? v : undefined;

export function nodeStart(req: IncomingMessage, body: Buffer | Skip): StartReq {
  const headers: [string, string][] = [];
  for (let i = 0; i + 1 < req.rawHeaders.length; i += 2) {
    headers.push([(req.rawHeaders[i] ?? '').toLowerCase(), req.rawHeaders[i + 1] ?? '']);
  }
  return { method: req.method ?? 'GET', target: req.url ?? '/', headers, body };
}

/** Op, trace, and parent of an inbound request, from its `x-reproit-*` headers. */
function inboundIds(headers: [string, string][]): Ids {
  const get = (name: string): string | undefined =>
    validId(headers.find((h) => h[0] === name)?.[1]);
  return (mode) => {
    const op = mode === 'replay' ? get('x-reproit-op') : newId(8);
    const trace = get('x-reproit-trace') ?? newId(16);
    return op === undefined ? null : { op, trace, parent: get('x-reproit-parent') };
  };
}

/**
 * Starts an operation: asks the engine and decides to run, pass through, or fail the request.
 * A job replay also gets the recorded payload JSON text and metadata. A request that cannot be
 * recorded still gets an op, or the engine would give its calls to another request in flight.
 * While the engine hangs, a record op passes through at once (see `Control`).
 */
export async function begin(req: StartReq, ids = inboundIds(req.headers)): Promise<Begin> {
  const ctl = shim.control;
  const { body } = req;
  const replayEnv = process.env['REPROIT_MODE'] === 'replay';
  // In replay this is not the recorded request, which was read whole.
  if (!ctl || (typeof body === 'string' && replayEnv)) return PASS;
  let mode: Mode | undefined;
  let id: ReturnType<Ids> = null;
  const reply = await ctl.start((m): Frame | undefined => {
    mode = m;
    id = ids(m);
    if (!id) return undefined;
    const { op, trace, parent } = id;
    const { method, target, headers } = req;
    return typeof body === 'string' ? { t: 'skip', op, target, reason: body }
      : { t: 'start', op, trace, parent, req: { method, target, headers, body: bodyJson(body) } };
  }, replayEnv ? REPLAY_WAIT_MS : RECORD_WAIT_MS);
  if (!mode || !id) return replayEnv || mode === 'replay' ? FAIL : PASS;
  const { op, trace } = id as NonNullable<ReturnType<Ids>>;
  if ((mode as Mode) === 'record') {
    if (reply?.t !== 'ok') return PASS;
    const ctx = newCtx(op, trace);
    if (reply.capture_response === true) ctx.resp = { chunks: [], size: 0, over: false };
    return { kind: 'run', ctx };
  }
  const ticks = reply?.t === 'ticks' ? cleanTicks(reply.ticks) : undefined;
  if (!ticks) return FAIL;
  const text = (reply?.payload as { text?: unknown } | null | undefined)?.text;
  const ctx = newCtx(op, trace, ticks);
  ctx.resp = { chunks: [], size: 0, over: false };
  if (typeof text !== 'string') return { kind: 'run', ctx };
  const metadata = (reply?.metadata ?? []) as [string, string][];
  return { kind: 'run', ctx, payload: text, metadata };
}

/** Adds response bytes. Past the cap the buffer is dropped, so no `response` is ever truncated. */
export function addChunk(ctx: OpCtx, chunk: Uint8Array): void {
  const r = ctx.resp;
  if (!r || r.over) return;
  r.size += chunk.length;
  if (r.size > MAX_BODY_BYTES) {
    r.over = true;
    r.chunks = [];
  } else r.chunks.push(Buffer.from(chunk));
}

/** Copies what a Node response writes, without changing it. Call it only when capturing. */
function tapResponse(ctx: OpCtx, res: ServerResponse): void {
  const take = (c: unknown, enc: unknown): void => {
    // Node sends no body for HEAD, 204, and 304, and none after `end`, so the client got none.
    const { statusCode: status, writableEnded } = res;
    if (writableEnded || res.req?.method === 'HEAD' || status === 204 || status === 304) return;
    if (typeof c === 'string') addChunk(ctx, Buffer.from(c, typeof enc === 'string' ? (enc as BufferEncoding) : 'utf8'));
    else if (c instanceof Uint8Array) addChunk(ctx, c);
  };
  let inside = false; // some stacks make `end` call `write`: count the bytes once
  for (const name of ['write', 'end'] as const) {
    const orig = res[name] as (...a: unknown[]) => unknown;
    (res as unknown as Record<string, unknown>)[name] = function (this: unknown, ...a: unknown[]) {
      if (inside) return orig.apply(this, a);
      inside = true;
      try {
        take(a[0], a[1]);
        return orig.apply(this, a);
      } finally {
        inside = false;
      }
    };
  }
}

/** Calls `fn` when the connection of `res` closes, or now if it closed already. `cut` says that the
 *  app did not end the response before. */
export function onClose(res: ServerResponse, fn: (cut: boolean) => void): void {
  const closed = (): void => fn(!res.writableEnded);
  if (res.closed) closed();
  else res.once('close', closed);
}

/**
 * Calls `done` once, before the last byte of the response goes out. A client can stop the app as
 * soon as it has the answer, and a signal ends Node at once, so an `end` that is sent after the
 * response can be lost. A response that never ends calls `gone` instead.
 */
function beforeResponseEnds(res: ServerResponse, done: () => void, gone: () => void): void {
  let called = false;
  const only = (fn: () => void): void => { if (!called) { called = true; attempt(fn, undefined); } };
  const once = (): void => only(done);
  const { write, end, writeHead } = res as unknown as Record<string, (...a: unknown[]) => unknown>;
  let ending = false;
  let left: number | undefined; // the body bytes that a set `content-length` still announces
  Object.assign(res, {
    // `end` sends pending headers through this call, and middleware can add headers in it.
    writeHead(...a: unknown[]) {
      if (ending) once();
      return writeHead!.apply(res, a);
    },
    write(...a: unknown[]) {
      left ??= Number(res.getHeader('content-length') ?? NaN);
      const [chunk] = a; // a chunk that is neither is an error, which Node throws below
      if (typeof chunk === 'string') left -= Buffer.byteLength(chunk);
      else if (chunk instanceof Uint8Array) left -= chunk.length;
      if (left <= 0) once();
      return write!.apply(res, a);
    },
    end(...a: unknown[]) {
      ending = true;
      if (res.headersSent) once();
      const out = end!.apply(res, a);
      once();
      return out;
    },
  });
  onClose(res, (cut) => only(cut ? gone : done));
}

/** Ends the op of a Node request with its response. */
export function endWithResponse(ctx: OpCtx, req: IncomingMessage, res: ServerResponse): void {
  beforeResponseEnds(res, () => finish(ctx, res.statusCode, caught.get(req), nodeHeaders(res)),
    () => finishCut(ctx, caught.get(req), res.headersSent ? res.statusCode : undefined));
  if (ctx.resp) tapResponse(ctx, res); // Outside the call above, so it has the last chunk first.
}

/** The response headers of a Node response, one pair per value. */
function nodeHeaders(res: ServerResponse): [string, string][] {
  const out: [string, string][] = [];
  for (const [k, v] of Object.entries(res.getHeaders())) {
    for (const x of Array.isArray(v) ? v : [v]) out.push([k, String(x)]);
  }
  return out;
}

/** Sends `end` for an operation. Never throws and never waits. `headers` go with a captured
 *  response. The result settles when the engine answered. */
export function finish(ctx: OpCtx, status: number, err: unknown,
  headers: [string, string][] = []): Promise<unknown> | undefined {
  try {
    const failed = status >= 500 && err !== undefined;
    // Node also sends a status that is a string or a fraction, but the engine takes integers only.
    const whole = Math.trunc(status);
    const code = whole >= 100 && whole <= 599 ? whole : 500;
    const error = failed ? errorIdentity(err) : null;
    const outcome: Record<string, unknown> = { status: code, error };
    if (ctx.resp && !ctx.resp.over) {
      const body = bodyJson(Buffer.concat(ctx.resp.chunks));
      outcome['response'] = { status: code, headers, body };
    }
    if (ctx.reason !== undefined) outcome['capture_reason'] = ctx.reason;
    const { values: recorded, ...rest } = ctx.rec;
    const values = settledValues(recorded);
    if (rest.clock.length) values[CLOCK_MARKER] = ['app'];
    for (const name of lateSeen) values[lateMarker(name)] = ['real'];
    const ticks = ctx.src ? {} : Object.keys(values).length ? { ...rest, values } : rest;
    return shim.control?.call({ t: 'end', op: ctx.op, outcome, ticks }, RECORD_WAIT_MS);
  } catch {
    // Fail open: a shim error must never reach the app.
    return undefined;
  }
}

/**
 * Ends an op whose response never got complete. Most often the client went away, which is no failure
 * and no success, so the status is 499. An error of the app or a 5xx that it sent stays a failure.
 * Replay sends no `end` for a 499, because the engine must report that no answer came.
 */
export function finishCut(ctx: OpCtx, err?: unknown, sent = 0): void {
  ctx.resp = undefined;
  const status = err !== undefined ? 500 : sent >= 500 ? sent : CLIENT_GONE;
  if (ctx.src && status === CLIENT_GONE && ctx.reason === undefined) return;
  void finish(ctx, status, err);
}

/** Waits until the process can end without the loss of a frame. An op awaits it before it settles. */
export const flushed = (): Promise<void> =>
  shim.control?.flushed(RECORD_WAIT_MS) ?? Promise.resolve();

/** Never throws, so the app's own error always stays. */
export const errorIdentity = (err: unknown): Identity => identify(err, firstAppFrame);

function firstAppFrame(stack: string): string | null {
  for (const line of stack.split('\n').slice(1)) {
    const m = /\(?([^()\s]+):(\d+):\d+\)?\s*$/.exec(line);
    if (!m?.[1]) continue;
    const file = m[1].startsWith('file://') ? fileURLToPath(m[1]) : m[1];
    if (file.startsWith('node:') || file.includes('/node_modules/') || file.startsWith(SHIM_DIR)) {
      continue;
    }
    return `${path.relative(process.cwd(), file)}:${m[2]}`;
  }
  return null;
}
