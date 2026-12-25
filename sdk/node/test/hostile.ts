// The app values of sdk/hostile_values.json, which all SDKs share, and a few of JavaScript only.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import type { Json } from './fake.ts';

export interface Case { name: string; recorded: 'null' | 'json' }
const shared = path.join(import.meta.dirname, '../../hostile_values.json');
export const { cases } = JSON.parse(fs.readFileSync(shared, 'utf8')) as { cases: Case[] };

const nested = (levels: number): unknown => {
  let v: unknown = 1;
  for (let i = 0; i < levels; i++) v = [v];
  return v;
};
class Money { #cents = 5; currency = 'EUR'; get cents(): number { return this.#cents; } }
export const builders: Record<string, () => unknown> = {
  big_integer: () => ({ sub: 10n }),
  cycle: () => { const v: Json = {}; v['self'] = v; return v; },
  custom_object: () => new Money(),
  throwing_serializer: () => ({ toJSON() { throw new Error('toJSON'); } }),
  throwing_getter: () => ({ get sub() { throw new Error('getter'); } }),
  date: () => new Date(0),
  not_a_number: () => NaN,
  bytes: () => new Uint8Array([0, 255]),
  function: () => () => 1,
  deep_nesting: () => nested(1_000),
  lone_surrogate: () => ({ '\ud800': 'a\udc00 \\ud800' }),
  pending_async: () => new Promise((r) => setTimeout(r, 5, { sub: 'late' })),
};
export const throwing = (): never => { throw new Error('trap'); };
export const closed = (): object => new Proxy({}, { get: throwing, has: throwing, ownKeys: throwing,
  getPrototypeOf: throwing, getOwnPropertyDescriptor: throwing });

/** What serde_json accepts: at most 127 levels, and no lone surrogate. */
export function assertEngineAccepts(frame: Json): void {
  const depth = (v: unknown): number => (typeof v === 'object' && v !== null
    ? 1 + Object.values(v).reduce<number>((n, x) => Math.max(n, depth(x)), 0) : 0);
  assert.ok(depth(frame) < 128, `${depth(frame)} levels`);
  const all = (v: unknown): string[] => (typeof v === 'string' ? [v]
    : typeof v === 'object' && v !== null ? Object.entries(v).flatMap(([k, x]) => [k, ...all(x)]) : []);
  assert.ok(all(frame).every((s) => Buffer.from(s).toString() === s), 'a lone surrogate');
}

export function assertRecorded(recorded: Case['recorded'], auth: unknown, value: unknown): void {
  if (recorded === 'null') assert.deepEqual([auth, value], [null, null]);
  else assert.ok(auth !== undefined && value !== undefined);
}

/** What an app can throw, with fields that throw or have the wrong type. */
export function hostileErrors(): unknown[] {
  const fields = Object.create(Error.prototype, { message: { get: throwing }, stack: { get: throwing },
    constructor: { get: throwing }, name: { get: throwing } }) as Error;
  const odd = Object.assign(new Error('x'), { message: 5n, stack: {} });
  return [fields, odd, closed(), Object.create(null), { toString: throwing }, Symbol('s')];
}
