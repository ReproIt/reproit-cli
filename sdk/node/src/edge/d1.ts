// Cloudflare D1 in ticks.values: every query and its result is one recorded value, so replay
// answers the query offline and the capture format gets no new wire protocol.
import { attempt, identify } from '../hooks.ts';
import { getHost, recordValue } from './ops.ts';

/** The shape of a D1 binding that the wrapper needs. */
export interface D1Like { prepare(sql: string): StmtLike; batch(stmts: unknown[]): Promise<unknown>; exec(sql: string): Promise<unknown> }
interface StmtLike { bind(...params: unknown[]): StmtLike; first(...a: unknown[]): Promise<unknown>; run(): Promise<unknown>; all(): Promise<unknown>; raw(...a: unknown[]): Promise<unknown> }
type Entry = { sql: string; result?: unknown; error?: string };
const MISS = { miss: true };

// A service binding has a function for every name, because each name is a remote call. D1 has not.
const NO_METHOD = 'reproit:none';
export const isD1 = (v: unknown): v is D1Like => attempt(() => {
  const d = v as Partial<D1Like> & { [NO_METHOD]?: unknown } | null | undefined;
  return typeof d?.prepare === 'function' && typeof d.batch === 'function' && typeof d.exec === 'function'
    && d[NO_METHOD] === undefined;
}, false);

// A 53-bit string hash. It keys the value name, so that a replayed query finds its own result.
function hash(text: string): string {
  let h1 = 0xdeadbeef, h2 = 0x41c6ce57;
  for (let i = 0; i < text.length; i++) {
    const c = text.charCodeAt(i);
    h1 = Math.imul(h1 ^ c, 2654435761);
    h2 = Math.imul(h2 ^ c, 1597334677);
  }
  h1 = Math.imul(h1 ^ (h1 >>> 16), 2246822507) ^ Math.imul(h2 ^ (h2 >>> 13), 3266489909);
  h2 = Math.imul(h2 ^ (h2 >>> 16), 2246822507) ^ Math.imul(h1 ^ (h1 >>> 13), 3266489909);
  return (4294967296 * (2097151 & h2) + (h1 >>> 0)).toString(16);
}

async function through(binding: string, kind: string, sql: string, params: unknown[], run: () => Promise<unknown>): Promise<unknown> {
  const host = getHost();
  const verb = /^\s*\(?\s*([A-Za-z]+)/.exec(sql)?.[1]?.toLowerCase() ?? 'sql';
  // D1 itself must refuse a parameter such as a BigInt, with its own error.
  const values = attempt(() => JSON.stringify(params) ?? '', '?');
  const name = `d1:${binding}:${kind}:${verb}:${hash(`${sql}\0${values}`)}`;
  // The runner wraps D1 only for replay, so a host here is always replaying.
  if (host) {
    const hit = host.recordValue<Entry | typeof MISS>(name, () => MISS);
    if (hit === MISS) return run();
    if ((hit as Entry).error !== undefined) throw new Error((hit as Entry).error);
    return (hit as Entry).result;
  }
  let failed: { cause: unknown } | undefined;
  const entry = await recordValue(name, async (): Promise<Entry> => {
    try { return { sql, result: await run() }; } catch (e) { failed = { cause: e }; return { sql, error: identify(e, () => null).message }; }
  });
  if (failed) throw failed.cause;
  return (entry as Entry).result;
}

function stmt(binding: string, sql: string, params: unknown[], real: StmtLike): StmtLike & { real: StmtLike; sql: string } {
  const call = (kind: 'first' | 'run' | 'all' | 'raw') => (...a: unknown[]): Promise<unknown> =>
    through(binding, kind, sql, [...params, ...a], () => (real[kind] as (...x: unknown[]) => Promise<unknown>)(...a));
  return {
    real,
    sql,
    bind: (...p: unknown[]) => stmt(binding, sql, p, real.bind(...p)),
    first: call('first'), run: call('run'), all: call('all'), raw: call('raw'),
  };
}

/** A recording view of a D1 binding. `withSession` and the rest pass through unchanged. */
export function wrapD1(binding: string, db: D1Like): D1Like {
  return new Proxy(db, {
    get(target, prop) {
      if (prop === 'prepare') return (sql: string) => stmt(binding, sql, [], target.prepare(sql));
      if (prop === 'exec') return (sql: string) => through(binding, 'exec', sql, [], () => target.exec(sql));
      if (prop === 'batch') {
        return (list: Array<{ real?: unknown; sql?: string }>) => {
          const text = list.map((s) => s.sql ?? '').join(';');
          return through(binding, 'batch', text, [], () => target.batch(list.map((s) => s.real ?? s)));
        };
      }
      const v: unknown = Reflect.get(target, prop, target);
      return typeof v === 'function' ? (v as (...a: unknown[]) => unknown).bind(target) : v;
    },
  }) as D1Like;
}
