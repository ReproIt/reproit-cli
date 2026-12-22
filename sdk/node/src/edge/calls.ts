// The outbound calls of a capture and their keys, as crates/record/src/effect.rs defines them.
// Replay finds a reply by its key, so a key must have the same bytes as the Rust one.
import { sha256 } from '@noble/hashes/sha2.js';
import { type Body, type Headers, bodyBytes, hex } from './capsule.ts';

/** One statement of a Postgres round trip. A null param is SQL NULL. */
export interface PgStep { sql: string; params: (Body | null)[]; execute: boolean }
export type Call =
  | { http: { method: string; url: string; headers: Headers; body: Body } }
  | { postgres: { steps: PgStep[] } }
  | { redis: { args: Body[] } };
/** A database or cache reply is the exact backend bytes. */
export type Reply =
  | { http: { status: number; headers: Headers; body: Body } }
  | { postgres: { wire: Body } }
  | { redis: { wire: Body } };

const digest = (text: string): string => hex(sha256(new TextEncoder().encode(text)));
const byBytes = (a: string, b: string): number => (a < b ? -1 : a > b ? 1 : 0);
// Rust `split_whitespace`: the Unicode White_Space set, which differs from `\s`.
const SPACE = /[\t-\r \x85\xa0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/u;
const collapse = (sql: string): string => sql.split(SPACE).filter(Boolean).join(' ');

function sortQuery(url: string): string {
  const at = url.indexOf('?');
  if (at < 0) return url;
  const pairs = url.slice(at + 1).split('&').filter((p) => p !== '').sort(byBytes);
  return `${url.slice(0, at)}?${pairs.join('&')}`;
}

function identity(call: Call): [prefix: string, verb: string, parts: unknown[]] {
  if ('http' in call) {
    const { method, url, body } = call.http;
    return ['http', method, [method.toUpperCase(), sortQuery(url), hex(sha256(bodyBytes(body)))]];
  }
  if ('redis' in call) {
    const args = call.redis.args.map(bodyBytes);
    return ['redis', new TextDecoder().decode(args[0]), [args.map(hex)]];
  }
  const { steps } = call.postgres;
  const run = steps.find((s) => s.execute);
  const word = run && /^[\s(]*([A-Za-z0-9]*)/.exec(run.sql)?.[1];
  return ['pg', word ?? 'prepare', [steps.map((s) => [collapse(s.sql), s.params, s.execute])]];
}

/** `<protocol>:<verb>:<12 hex>`, the same as `Call::key`. */
export function callKey(call: Call): string {
  const [prefix, verb, parts] = identity(call);
  const slug = verb.toLowerCase().replace(/[^a-z0-9_]/g, '').slice(0, 24) || 'call';
  return `${prefix}:${slug}:${digest(JSON.stringify([prefix, ...parts])).slice(0, 12)}`;
}

export function bodiesOf(call: Call, reply: Reply): Body[] {
  const sent = 'http' in call ? [call.http.body] : 'redis' in call ? call.redis.args
    : call.postgres.steps.flatMap((s) => s.params.filter((p) => p !== null));
  const got = 'http' in reply ? reply.http.body : 'redis' in reply ? reply.redis.wire
    : reply.postgres.wire;
  return [...sent, got];
}
