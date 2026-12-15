import { randomBytes } from 'node:crypto';
import type { IncomingMessage } from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { Control, type Frame, type Mode } from './control.ts';
import { hookOutbound, newCtx, patchGlobals, type OpCtx, type Ticks } from './context.ts';

const RECORD_WAIT_MS = 2_000;
const REPLAY_WAIT_MS = 60_000;
const MAX_BODY_BYTES = 4 * 1024 * 1024;
const OP_PATTERN = /^[A-Za-z0-9_-]{1,64}$/;
const SHIM_DIR = path.dirname(fileURLToPath(import.meta.url));

export type Begin = { kind: 'pass' } | { kind: 'fail' } | { kind: 'run'; ctx: OpCtx };
const PASS: Begin = { kind: 'pass' };
const FAIL: Begin = { kind: 'fail' };

/** Errors that reached the framework's error handler, keyed by the request object. */
export const caught = new WeakMap<object, unknown>();
let control: Control | undefined;
let installed = false;

/** Hooks the process once. With `REPROIT_CONTROL` unset nothing is patched. */
export function install(): boolean {
  if (installed) return control !== undefined;
  installed = true;
  const raw = process.env['REPROIT_CONTROL'] ?? '';
  const cut = raw.lastIndexOf(':');
  const port = Number(raw.slice(cut + 1));
  if (cut <= 0 || !Number.isInteger(port) || port < 1 || port > 65535) return false;
  control = new Control(raw.slice(0, cut), port);
  patchGlobals();
  hookOutbound();
  void control.ready(RECORD_WAIT_MS);
  return true;
}

/**
 * Reads the request body without consuming it: the bytes are pushed back so the app sees the
 * same stream. Returns null when the body is over the limit or the client went away.
 */
export function collectBody(req: IncomingMessage): Promise<Buffer | null> {
  const h = req.headers;
  if (h['content-length'] === undefined && h['transfer-encoding'] === undefined) {
    return Promise.resolve(Buffer.alloc(0));
  }
  return new Promise((resolve) => {
    const chunks: Buffer[] = [];
    let size = 0;
    const finish = (body: Buffer | null): void => {
      req.off('readable', onReadable);
      req.off('close', onClose);
      if (chunks.length) req.unshift(Buffer.concat(chunks));
      resolve(body);
    };
    const onClose = (): void => finish(null);
    const onReadable = (): void => {
      for (let c = req.read() as Buffer | null; c !== null; c = req.read() as Buffer | null) {
        chunks.push(c);
        size += c.length;
        if (size > MAX_BODY_BYTES) return finish(null);
      }
      if (req.complete) finish(Buffer.concat(chunks));
    };
    req.on('readable', onReadable);
    req.on('close', onClose);
  });
}

function bodyJson(body: Buffer): { text: string } | { b64: string } {
  try {
    return { text: new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(body) };
  } catch {
    return { b64: body.toString('base64') };
  }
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
  };
}

/** Starts an operation: asks the engine and decides to run, pass through, or fail the request. */
export async function begin(req: IncomingMessage, body: Buffer | null): Promise<Begin> {
  const ctl = control;
  if (!ctl || body === null) return PASS;
  const replayEnv = process.env['REPROIT_MODE'] === 'replay';
  const deadline = performance.now() + (replayEnv ? REPLAY_WAIT_MS : RECORD_WAIT_MS);
  const up = await ctl.ready(deadline - performance.now());
  const mode: Mode | undefined = up ? ctl.mode : undefined;
  if (!mode) return replayEnv ? FAIL : PASS;
  const header = req.headers['x-reproit-op'];
  const op = mode === 'replay' ? [header].flat()[0] : randomBytes(8).toString('hex');
  if (op === undefined || !OP_PATTERN.test(op)) return mode === 'replay' ? FAIL : PASS;
  const headers: [string, string][] = [];
  for (let i = 0; i + 1 < req.rawHeaders.length; i += 2) {
    headers.push([(req.rawHeaders[i] ?? '').toLowerCase(), req.rawHeaders[i + 1] ?? '']);
  }
  const start: Frame = {
    t: 'start',
    op,
    req: { method: req.method ?? 'GET', target: req.url ?? '/', headers, body: bodyJson(body) },
  };
  const reply = await ctl.call(start, Math.max(1, deadline - performance.now()));
  if (mode === 'record') return reply?.t === 'ok' ? { kind: 'run', ctx: newCtx(op) } : PASS;
  const ticks = reply?.t === 'ticks' ? cleanTicks(reply.ticks) : undefined;
  return ticks ? { kind: 'run', ctx: newCtx(op, ticks) } : FAIL;
}

/** Sends `end` for an operation. Never throws and never waits. */
export function finish(ctx: OpCtx, status: number, err: unknown): void {
  try {
    const failed = status >= 500 && err !== undefined;
    const code = status >= 100 && status <= 599 ? status : 500;
    const outcome = { status: code, error: failed ? errorIdentity(err) : null };
    const ticks = ctx.src ? {} : ctx.rec;
    void control?.call({ t: 'end', op: ctx.op, outcome, ticks }, RECORD_WAIT_MS);
  } catch {
    // Fail open: a shim error must never reach the app.
  }
}

interface Identity { kind: string; message: string; frame: string | null }

export function errorIdentity(err: unknown): Identity {
  if (!(err instanceof Error)) return { kind: typeof err, message: String(err), frame: null };
  return {
    kind: err.constructor.name || err.name,
    message: err.message,
    frame: firstAppFrame(err.stack ?? ''),
  };
}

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
