// From a finished op to a stored capture: build, redact, seal, and upload to Repro It Cloud with
// the same three calls as the CLI. The edge and the serverless adapters share it.
import { type Capture, TIMEZONE, fromHex, metadata, newCaptureId, randomHex, routeShape, sealCapsule, validCapture } from './capsule.ts';
import { settledValues, strictJson } from '../hooks.ts';
import { readCompressed } from './compressed.ts';
import { type Op, initStorage, newOp, rawFetch, warn } from './ops.ts';
import { NO_LIMIT, type RedactOptions, Redactor, maskText } from './redact.ts';

const DEFAULT_CLOUD = 'https://cloud.reproit.com';
const TOKEN = /^[A-Za-z0-9_-]{1,64}$/;
const PENDING_WAIT_MS = 2_000;
const MAX_SHAPES = 1_000;

export interface CaptureOptions extends RedactOptions {
  /** Names a service in a trace. 1 to 64 UTF-8 bytes, else no capture is made. */
  service?: string;
  /** Base URL of Repro It Cloud. Default: `REPROIT_CLOUD_URL`, else cloud.reproit.com. */
  cloudUrl?: string;
  /** One capture per failure shape per window. Default 60, 0 captures every failure. */
  cooldownSecs?: number;
  /** Hosts (`host` or `host:port`) of other Repro It services: they get the trace headers. */
  internalHosts?: string[];
}
export interface Config { key: Uint8Array; apiKey: string; cloudUrl: string }
/** When each failure shape was last captured. */
export type Seen = Map<string, number>;
/** `signal` gives the time limit of each upload call. `until` is the `performance.now()` at which
 *  the work before the upload stops. */
export interface Sink { config: Config; opts: CaptureOptions; seen: Seen; signal: () => AbortSignal; until?: number }
export type Inbound = Pick<Capture, 'request' | 'job'>;

/** The keys from `env`, or nothing when one is missing or malformed. */
export function readConfig(env: Record<string, unknown>, o: CaptureOptions): Config | undefined {
  // A secret store or a shell often adds a final newline.
  const text = (name: string): string | undefined => (typeof env[name] === 'string' ? env[name].trim() : undefined);
  const key = fromHex(text('REPROIT_KEY') ?? '');
  // Replay and `reproit proxy` need no key here.
  if (key?.length !== 32 && !env['REPROIT_CONTROL'] && env['REPROIT_MODE'] !== 'replay') {
    warn('key', 'capture is OFF: REPROIT_KEY is missing or is not 64 hex characters. ' +
      'Copy it from .reproit/local.key.', Infinity);
  }
  const apiKey = text('REPROIT_API_KEY');
  if (key?.length !== 32 || !apiKey) return undefined;
  return { key, apiKey, cloudUrl: (o.cloudUrl ?? text('REPROIT_CLOUD_URL') ?? DEFAULT_CLOUD).replace(/\/+$/, '') };
}

/** A new op. `header` reads an inbound header, for the trace that the request is part of. */
export async function beginOp(header: (name: string) => string | null | undefined, o: CaptureOptions): Promise<Op> {
  await initStorage();
  const pick = (name: string): string | undefined => { const v = header(name); return v && TOKEN.test(v) ? v : undefined; };
  return newOp(randomHex(8), pick('x-reproit-trace') ?? randomHex(16), pick('x-reproit-parent'),
    (o.internalHosts ?? []).map((h) => h.toLowerCase()));
}

async function settle(op: Op): Promise<boolean> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const wait = new Promise<void>((r) => { timer = setTimeout(r, PENDING_WAIT_MS); });
  await Promise.race([Promise.allSettled(op.pending), wait]);
  clearTimeout(timer);
  return op.effects.every(Boolean);
}

function build(op: Op, inbound: Inbound, outcome: Capture['outcome'], o: CaptureOptions): Capture {
  const now = Date.now();
  const c: Capture = {
    format: 1, id: newCaptureId(now), recorded_at_ms: now, op_id: op.id, status: 'failed', ...inbound, outcome,
    effects: op.effects as Capture['effects'], boot: [], support: op.support,
    ticks: { ...op.ticks, values: settledValues(op.ticks.values) }, trace_id: op.trace,
  };
  if (op.reason !== undefined) c.outcome.capture_reason = op.reason;
  if (op.parent !== undefined) c.parent_op_id = op.parent;
  if (o.service) c.service = o.service;
  // Replay runs the app in this timezone, so that it writes local times as here.
  const { timeZone } = Intl.DateTimeFormat().resolvedOptions();
  if (TIMEZONE.test(timeZone)) c.timezone = timeZone;
  return c;
}

/** Why the Cloud API refused an upload, and the fix. */
function refusal(status: number | undefined, cloudUrl: string): string | undefined {
  const settings = `${cloudUrl}/app/settings`;
  if (status === 401) return `REPROIT_API_KEY is invalid or revoked (401). Create a new key at ${settings}.`;
  if (status === 402) {
    return `this org has no Team subscription (402), so captures are not uploaded. Subscribe at ${settings}.`;
  }
  if (status === 403) return 'a ci key cannot upload captures (403). Use an ingest key in production.';
  return undefined;
}

async function upload({ config, signal }: Sink, c: Capture, sealed: Uint8Array): Promise<void> {
  const failed = (step: string, status?: number): void => {
    const got = status ? `HTTP ${status}` : 'no HTTP status';
    // The storage PUT has a presigned URL, so its 401 or 403 says nothing about the API key.
    const refused = step === 'PUT' ? undefined : refusal(status, config.cloudUrl);
    warn('upload', refused ?? `capture upload failed at ${step} (${got})`);
  };
  type Sent = Promise<Response | undefined>;
  const send = async (step: string, url: string, init: RequestInit): Sent => {
    // A redirect would send the API key to another place, so a 3xx is a failed upload.
    const sent = rawFetch(url, { ...init, redirect: 'manual', signal: signal() });
    const res = await sent.catch(() => undefined);
    // 409: Cloud has this capture already.
    if (!res?.ok && !(res?.status === 409 && step !== 'PUT')) failed(step, res?.status);
    return res;
  };
  const api = (step: string, path: string, body: unknown): Sent =>
    send(step, `${config.cloudUrl}${path}`, {
      method: 'POST', body: JSON.stringify(body),
      headers: { authorization: `Bearer ${config.apiKey}`, 'content-type': 'application/json' },
    });
  const size = { id: c.id, size: sealed.length };
  const first = await api('upload-url', '/v1/captures/upload-url', size);
  if (!first?.ok) return;
  const url = ((await first.json().catch(() => ({}))) as { url?: unknown }).url;
  const presigned = typeof url === 'string' && /^https?:\/\//.test(url);
  if (!presigned) return failed('upload-url', first.status);
  const put = await send('PUT', url as string, { method: 'PUT', body: sealed });
  if (put?.ok) await api('metadata', '/v1/captures', metadata(c, maskText));
}

/** The shape is made before redaction, whose placeholders differ in every capture. */
function shapeOf({ request: r, outcome: o }: Capture): string {
  return JSON.stringify([r.method, routeShape(r.target), o.status, o.error?.kind ?? null, o.capture_reason ?? null]);
}

function cooling(seen: Seen, shape: string, secs: number): boolean {
  const at = seen.get(shape);
  return secs > 0 && at !== undefined && Date.now() - at < secs * 1000;
}

function remember(seen: Seen, shape: string, secs: number): void {
  if (secs <= 0) return;
  const now = Date.now();
  if (seen.size >= MAX_SHAPES) for (const [k, t] of seen) if (now - t >= secs * 1000) seen.delete(k);
  if (seen.size < MAX_SHAPES) seen.set(shape, now);
}

/** Seals and uploads a failed op. It never rejects: every error here fails open. */
export async function capture(op: Op, sink: Sink, outcome: Capture['outcome'],
  inbound: () => Inbound | undefined | Promise<Inbound | undefined>): Promise<void> {
  try {
    if (op.lost || op.ambiguous || !(await settle(op)) || op.lost) return;
    const from = await inbound();
    if (!from) return;
    const c = build(op, from, outcome, sink.opts);
    const [shape, secs, until] = [shapeOf(c), sink.opts.cooldownSecs ?? 60, sink.until ?? NO_LIMIT];
    if (cooling(sink.seen, shape, secs)) return;
    const reading = await readCompressed(c, until);
    new Redactor(sink.opts, until).redact(c, reading);
    if (!validCapture(c) || performance.now() >= until) return;
    remember(sink.seen, shape, secs);
    await upload(sink, c, sealCapsule(sink.config.key, new TextEncoder().encode(strictJson(c))));
  } catch {
    // Fail open: the app must never see an error of the recorder.
  }
}
