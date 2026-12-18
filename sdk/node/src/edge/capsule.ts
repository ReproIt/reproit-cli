// The RPIT1 capsule for the edge: the capture JSON of crates/record, its call keys, its limits,
// the XChaCha20-Poly1305 seal of crates/capsule/src/cipher.rs, and the Cloud metadata. Web
// standard APIs only: no Node import, so it bundles for Workers and Vercel Edge.
import { xchacha20poly1305 } from '@noble/ciphers/chacha.js';
import { sha256 } from '@noble/hashes/sha2.js';
import { validValueName } from '../hooks.ts';

export const MAX_BODY_BYTES = 4 * 1024 * 1024;
export const MAX_EFFECTS = 2_000;
export const MAX_TICKS = 100_000;
const MAX_REASON_BYTES = 4_000;
const MAX_SERVICE_BYTES = 64;
const MAX_TEXT = 500;
const MAX_FINGERPRINT = 128;
const MAGIC = new TextEncoder().encode('RPIT1');

export type Body = { text: string } | { b64: string };
export type Headers = [string, string][];
export interface Identity { kind: string; message: string; frame: string | null }
export interface Effect {
  key: string;
  call: { http: { method: string; url: string; headers: Headers; body: Body } };
  reply: { http: { status: number; headers: Headers; body: Body } };
}
export interface Ticks {
  clock: number[];
  rand: number[];
  uuid: string[];
  env: Record<string, string | null>;
  auth: unknown[];
  values: Record<string, unknown[]>;
}
export interface Capture {
  format: 1;
  id: string;
  recorded_at_ms: number;
  op_id: string;
  status: 'failed';
  request: { method: string; target: string; headers: Headers; body: Body };
  outcome: { status: number; error: Identity | null; capture_reason?: string };
  effects: Effect[];
  boot: Effect[];
  support: Effect[];
  ticks: Ticks;
  trace_id?: string;
  parent_op_id?: string;
  service?: string;
}

const enc = new TextEncoder();
const byteLength = (text: string): number => enc.encode(text).length;

export const hex = (bytes: Uint8Array): string =>
  Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');

export function randomHex(bytes: number): string {
  return hex(crypto.getRandomValues(new Uint8Array(bytes)));
}

export function fromHex(text: string): Uint8Array | undefined {
  if (!/^[0-9a-fA-F]*$/.test(text) || text.length % 2) return undefined;
  return Uint8Array.from(text.match(/../g) ?? [], (h) => parseInt(h, 16));
}

/** `{text}` for UTF-8, else `{b64}`, as `Body::from_bytes` does. */
export function bodyOf(bytes: Uint8Array): Body {
  try {
    return { text: new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(bytes) };
  } catch {
    let bin = '';
    for (const b of bytes) bin += String.fromCharCode(b);
    return { b64: btoa(bin) };
  }
}

export function bodyBytes(body: Body): Uint8Array {
  if ('text' in body) return enc.encode(body.text);
  return Uint8Array.from(atob(body.b64), (c) => c.charCodeAt(0));
}

const sortQuery = (url: string): string => {
  const at = url.indexOf('?');
  if (at < 0) return url;
  const pairs = url.slice(at + 1).split('&').filter((p) => p !== '').sort(byBytes);
  return `${url.slice(0, at)}?${pairs.join('&')}`;
};
const byBytes = (a: string, b: string): number => (a < b ? -1 : a > b ? 1 : 0);

/** `http:<verb>:<12 hex>`, the same as `Call::key` for an HTTP call. */
export function httpKey(method: string, url: string, body: Body): string {
  const identity = JSON.stringify(['http', method.toUpperCase(), sortQuery(url), hex(sha256(bodyBytes(body)))]);
  const slug = method.toLowerCase().replace(/[^a-z0-9_]/g, '').slice(0, 24) || 'call';
  return `http:${slug}:${hex(sha256(enc.encode(identity))).slice(0, 12)}`;
}

/** `scheme://host[:port]path` without a default port, as the proxy shows a target. */
export function callUrl(raw: string): string | undefined {
  try {
    const u = new URL(raw);
    if (u.protocol !== 'http:' && u.protocol !== 'https:') return undefined;
    return `${u.protocol}//${u.host}${u.pathname}${u.search}`;
  } catch {
    return undefined;
  }
}

export const newCaptureId = (nowMs: number): string =>
  `f-${String(Math.floor(nowMs)).padStart(13, '0')}-${randomHex(4)}`;

function validBody(body: Body): boolean {
  return ('text' in body ? byteLength(body.text) : (body.b64.length / 4) * 3) <= MAX_BODY_BYTES;
}

/** The limits and shapes `Capture::validate` checks. A capture that fails is not sealed. */
export function validCapture(c: Capture): boolean {
  const { request: r, outcome: o, ticks: t } = c;
  if (!/^[A-Z]+$/.test(r.method) || !r.target.startsWith('/')) return false;
  if (!(o.status >= 100 && o.status <= 599)) return false;
  if (byteLength(o.capture_reason ?? '') > MAX_REASON_BYTES) return false;
  if (c.service !== undefined && (c.service === '' || byteLength(c.service) > MAX_SERVICE_BYTES)) return false;
  const effects = [...c.effects, ...c.boot, ...c.support];
  if (effects.length > MAX_EFFECTS || !validBody(r.body)) return false;
  for (const e of effects) {
    if (!validBody(e.call.http.body) || !validBody(e.reply.http.body)) return false;
    if (e.key !== httpKey(e.call.http.method, e.call.http.url, e.call.http.body)) return false;
  }
  const count = t.clock.length + t.rand.length + t.uuid.length + Object.keys(t.env).length
    + t.auth.length + Object.values(t.values).reduce((n, l) => n + l.length, 0);
  if (count > MAX_TICKS) return false;
  for (const [name, list] of Object.entries(t.values)) {
    if (!validValueName(name)) return false;
    if (!list.length || list.some((v) => byteLength(JSON.stringify(v)) > MAX_BODY_BYTES)) return false;
  }
  return true;
}

/** `RPIT1` + a random 24-byte nonce + XChaCha20-Poly1305 ciphertext, as `Cipher::seal`. */
export function sealCapsule(key: Uint8Array, plain: Uint8Array): Uint8Array {
  const nonce = crypto.getRandomValues(new Uint8Array(24));
  const sealed = xchacha20poly1305(key, nonce).encrypt(plain);
  const out = new Uint8Array(MAGIC.length + nonce.length + sealed.length);
  out.set(MAGIC);
  out.set(nonce, MAGIC.length);
  out.set(sealed, MAGIC.length + nonce.length);
  return out;
}

/** The redacted metadata of `POST /v1/captures`, as crates/capsule/src/metadata.rs builds it. */
export function metadata(c: Capture, maskText: (text: string) => string): Record<string, unknown> {
  const clean = (text: string, max: number): string => Array.from(maskText(text)).slice(0, max).join('');
  const { request: r, outcome: o } = c;
  const path = r.target.split('?')[0] ?? '';
  const route = clean(`${r.method} ${path}`, MAX_TEXT);
  const reason = o.error ? undefined : o.capture_reason === undefined ? undefined : clean(o.capture_reason, Infinity);
  let fingerprint = `${o.status}@${route}`;
  if (o.error) fingerprint = `${o.error.kind}@${o.error.frame ?? route}`;
  else if (reason !== undefined) fingerprint = `assertion:${stableHash(reason)}@${route}`;
  return {
    id: c.id,
    error_fingerprint: clean(fingerprint, MAX_FINGERPRINT),
    status: c.status,
    service: c.service ?? null,
    trace_id: c.trace_id ?? null,
    http_status: o.status,
    route,
    error_kind: clean(o.error?.kind ?? (reason === undefined ? '' : 'assertion'), MAX_TEXT) || null,
    error_message: o.error ? clean(o.error.message, MAX_TEXT) : reason === undefined ? null : clean(reason, MAX_TEXT),
    origin: 'recorded',
    kind: 'failure',
    name: null,
  };
}

/** SHA-256 of the text with each `tok_<16 hex>` collapsed, first 6 bytes in hex. */
function stableHash(text: string): string {
  return hex(sha256(enc.encode(text.replace(/tok_[0-9a-f]{16}/g, 'tok_'))).slice(0, 6));
}

/** The first path of a request target with each ID segment replaced by `:id`. */
export function routeShape(target: string): string {
  const isId = (seg: string): boolean =>
    /^[0-9]+$/.test(seg)
    || /^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/.test(seg)
    || (seg.length >= 16 && (/^[0-9a-fA-F]+$/.test(seg) || (/^[A-Za-z0-9]+$/.test(seg) && /[0-9]/.test(seg))));
  return (target.split('?')[0] ?? '').split('/').map((s) => (isId(s) ? ':id' : s)).join('/');
}
