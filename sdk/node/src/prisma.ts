import { als, type OpCtx } from './context.ts';

/** The loader of a Prisma client. It collects the `findUnique` calls of one tick, and sends calls
 * of the same shape as one `IN (...)` query. */
interface Loader {
  options: unknown;
  request(call: unknown): Promise<unknown>;
}

const PATCHED = Symbol.for('reproit.prisma');

function isLoader(v: unknown): v is Loader {
  const loader = v as Partial<Loader> | null | undefined;
  return typeof loader?.request === 'function' && typeof loader.options === 'object';
}

/**
 * Opt-in. Keeps the `findUnique` calls of one operation together. Prisma merges the calls that
 * all requests make in one tick into one query, and runs it in the async context of the first
 * request. The capture of that request then holds rows of other requests, theirs lack the query,
 * and a replay with one request sends other SQL. With this, each operation has a loader of its own,
 * so Prisma still merges the calls inside an operation. Outside an operation, or with
 * `REPROIT_CONTROL` unset, nothing changes. Pass the client before the first query. It covers the
 * clients from `$extends` too, because they share the loader.
 */
export function instrumentPrisma<T extends object>(client: T): T {
  if (!process.env['REPROIT_CONTROL']) return client;
  const handler = (client as { _requestHandler?: { dataloader?: unknown } })._requestHandler;
  const shared = handler?.dataloader;
  if (!isLoader(shared)) {
    process.stderr.write('reproit: WARNING: instrumentPrisma does not know this Prisma client. '
      + 'A capture can hold findUnique calls of another request.\n');
    return client;
  }
  if (Object.hasOwn(shared, PATCHED)) return client;
  const Own = shared.constructor as new (options: unknown) => Loader;
  const loaders = new WeakMap<OpCtx, Loader>();
  const real = shared.request;
  shared.request = (call) => {
    const ctx = als.getStore();
    if (!ctx) return Reflect.apply(real, shared, [call]);
    let own = loaders.get(ctx);
    if (!own) loaders.set(ctx, own = new Own(shared.options));
    return own.request(call);
  };
  Object.defineProperty(shared, PATCHED, { value: true });
  return client;
}
