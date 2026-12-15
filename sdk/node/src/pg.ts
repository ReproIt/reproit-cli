import { tagSql } from './context.ts';

/** What `instrumentPg` needs from the `pg` module: the `Client` class that every path uses. */
interface PgModule {
  Client: { prototype: object };
}
type QueryFn = (this: unknown, ...args: unknown[]) => unknown;
interface Config {
  text: string;
  name?: unknown;
  submit?: unknown;
}

const PATCHED = Symbol.for('reproit.pg');

// Only plain config objects are copied. A `pg.Query`, a cursor, or a stream has a `submit`
// method and its own state, so tagging it in place is unsafe and we leave it alone.
// A named statement is left alone too: node-postgres rejects the same name with other text, and
// the tag changes with every operation. The proxy still attributes it when one operation is
// in flight.
function isTaggable(v: unknown): v is Config {
  if (typeof v !== 'object' || v === null) return false;
  const proto: unknown = Object.getPrototypeOf(v);
  const c = v as Partial<Config>;
  const plain = proto === Object.prototype || proto === null;
  return plain && typeof c.text === 'string' && !c.name && c.submit === undefined;
}

function tagFirst(first: unknown): unknown {
  if (typeof first === 'string') return tagSql(first);
  return isTaggable(first) ? { ...first, text: tagSql(first.text) } : first;
}

/**
 * Opt-in. Makes every `query` of node-postgres add the `reproit` SQL comment in an operation,
 * so the Postgres proxy can tell concurrent operations apart. Pass the `pg` module once, before
 * the first query. `Pool.query`, clients from `pool.connect()`, `new Client()`, Drizzle
 * (`drizzle-orm/node-postgres`), and Prisma's `@prisma/adapter-pg` all end in
 * `Client.prototype.query`, so one call covers them. Outside an operation, or with
 * `REPROIT_CONTROL` unset, nothing changes. Calling it again does nothing.
 */
export function instrumentPg<T extends PgModule>(pg: T): T {
  const proto = pg.Client.prototype as { query: QueryFn };
  if (!process.env['REPROIT_CONTROL'] || Object.hasOwn(proto, PATCHED)) return pg;
  const real = proto.query;
  proto.query = function (this: unknown, first?: unknown, ...rest: unknown[]) {
    return Reflect.apply(real, this, [tagFirst(first), ...rest]);
  };
  Object.defineProperty(proto, PATCHED, { value: true });
  return pg;
}
