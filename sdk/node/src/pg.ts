import { tagSql } from './context.ts';

/** Adds the op comment to SQL. The proxy, or the serverless tap, removes it. */
type Tag = (sql: string) => string;

/** What `instrumentPg` needs from the `pg` module: the `Client` class that every path uses,
 * and the `Pool` class when there is one. */
export interface PgModule {
  Client: { prototype: object };
  Pool?: { prototype: object };
}
type QueryFn = (this: unknown, ...args: unknown[]) => unknown;
interface Config {
  text: string;
  name?: unknown;
  submit?: unknown;
}
/** A query object that `query` submits as it is: `pg.Query`, `pg-cursor`, `pg-query-stream`. */
interface Submittable {
  submit: unknown;
  text?: unknown;
  name?: unknown;
  cursor?: unknown;
}

const PATCHED = Symbol.for('reproit.pg');

function isTaggable(v: unknown): v is Config {
  if (typeof v !== 'object' || v === null) return false;
  const c = v as Partial<Config>;
  return typeof c.text === 'string' && c.submit === undefined;
}

/**
 * A copy of a config object with the tagged text and no statement name: node-postgres rejects the
 * same name with other text, and the tag changes with every operation. The copy keeps the prototype
 * and the own properties, as node-postgres's own clone does, so a class-based config (for example
 * from `sql-template-strings`, with `text` as a getter) keeps working. The caller's object is not
 * changed, because it can be reused outside the operation.
 */
function tagConfig(config: Config, tag: Tag): Config {
  const tagged = tag(config.text);
  if (tagged === config.text) return config;
  const proto = Object.getPrototypeOf(config) as object | null;
  const own = { enumerable: true, writable: true, configurable: true };
  return Object.create(proto, {
    ...Object.getOwnPropertyDescriptors(config),
    text: { value: tagged, ...own },
    name: { value: undefined, ...own },
  }) as Config;
}

function isSubmittable(v: unknown): v is Submittable {
  return typeof v === 'object' && v !== null && typeof (v as Submittable).submit === 'function';
}

/**
 * Tags a submittable in place. Its `text` is read only when the client submits it, which is
 * after this call, so the change is safe. A copy would not work: the caller holds the object
 * and reads rows or events from it. `pg-query-stream` keeps its text in an inner cursor.
 */
function tagSubmittable(query: Submittable, tag: Tag): void {
  if (typeof query.text === 'string') {
    const tagged = tag(query.text);
    if (tagged !== query.text) query.name = undefined; // As in `tagConfig`.
    query.text = tagged;
  } else if (isSubmittable(query.cursor)) {
    tagSubmittable(query.cursor, tag);
  }
}

function tagFirst(first: unknown, tag: Tag): unknown {
  if (typeof first === 'string') return tag(first);
  if (isSubmittable(first)) {
    tagSubmittable(first, tag);
    return first;
  }
  return isTaggable(first) ? tagConfig(first, tag) : first;
}

/**
 * Opt-in. Makes every `query` of node-postgres add the `reproit` SQL comment in an operation,
 * so the Postgres proxy can tell concurrent operations apart. Pass the `pg` module once, before
 * the first query. `Pool.query`, clients from `pool.connect()`, `new Client()`, Drizzle
 * (`drizzle-orm/node-postgres`), Prisma's `@prisma/adapter-pg`, and submitted query objects
 * (`pg.Query`, `pg-cursor`, `pg-query-stream`) all end in `Client.prototype.query`, so one
 * call covers them. Outside an operation, or with `REPROIT_CONTROL` unset, nothing changes.
 * Calling it again does nothing.
 */
export function instrumentPg<T extends PgModule>(pg: T): T {
  if (process.env['REPROIT_CONTROL']) patchPg(pg, tagSql);
  return pg;
}

/** Makes every `query` of `pg` tag its SQL with `tag`, once. With `keepNamed`, a named statement
 * keeps its name and gets no tag: the serverless tap knows its operation in another way. */
export function patchPg(pg: PgModule, tag: Tag, keepNamed = false): void {
  // `Pool.query` is tagged on entry too. When no client is free it waits, and the pool then runs
  // the client query in the async context of the request that released a client, which holds
  // another operation. The tag made on entry belongs to the caller and is not replaced.
  for (const cls of [pg.Client, pg.Pool]) {
    const proto = cls?.prototype as { query: QueryFn } | undefined;
    if (!proto || Object.hasOwn(proto, PATCHED)) continue;
    const real = proto.query;
    proto.query = function (this: unknown, first?: unknown, ...rest: unknown[]) {
      const skip = keepNamed && Boolean((first as Partial<Config> | null | undefined)?.name);
      return Reflect.apply(real, this, [skip ? first : tagFirst(first, tag), ...rest]);
    };
    Object.defineProperty(proto, PATCHED, { value: true });
  }
}
