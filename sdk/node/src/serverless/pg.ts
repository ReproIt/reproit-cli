import { type Op, current } from '../edge/ops.ts';
import { type PgModule, instrumentPg as instrumentForProxy, patchPg } from '../pg.ts';
import { PgTap } from './pg-wire.ts';

interface Socket {
  write(data: Uint8Array | string, ...rest: unknown[]): boolean;
  on(event: 'data', listener: (data: Buffer) => void): unknown;
  once(event: 'close', listener: () => void): unknown;
}
interface Client {
  connection?: { stream?: Socket };
  prependOnceListener(event: 'connect', listener: () => void): unknown;
}
interface Query { values?: unknown; submit(connection: { stream?: Socket }): unknown }
interface NamedConfig { name?: unknown; values?: unknown; submit?: unknown }
type QueryFn = (this: unknown, ...args: unknown[]) => unknown;
type Connect = (this: Client, ...args: unknown[]) => unknown;

const TAPPED: unique symbol = Symbol.for('reproit.pg.tap');

/** The op of each named query. node-postgres rejects a named statement whose text changes, so it
 *  cannot carry the comment. Its values array goes from the call to `submit` unchanged. */
const owners = new WeakMap<object, Op>();

/** The arguments of `query` with a values array that belongs to the current op alone. */
function owned(args: unknown[]): unknown[] {
  const op = current();
  const [first, second, ...rest] = args;
  if (!op || typeof first !== 'object' || first === null) return args;
  const config = first as NamedConfig;
  if (!config.name || config.submit !== undefined) return args;
  const inConfig = !Array.isArray(second);
  const values = (inConfig ? config.values : second) ?? [];
  // `Pool.query` calls `Client.query`, maybe in the context of another op. The first one counts.
  if (!Array.isArray(values) || owners.has(values)) return args;
  const copy = [...(values as unknown[])];
  owners.set(copy, op);
  if (!inConfig) return [first, copy, ...rest];
  const own = Object.create(Object.getPrototypeOf(config) as object | null, Object.getOwnPropertyDescriptors(config)) as object;
  Object.defineProperty(own, 'values', { value: copy, enumerable: true, writable: true, configurable: true });
  return [own, ...args.slice(1)];
}

function ownNamed(pg: PgModule): void {
  const Query = (pg.Client as { Query?: { prototype: Query } }).Query;
  if (!Query) return;
  for (const cls of [pg.Client, pg.Pool]) {
    const proto = cls?.prototype as { query: QueryFn } | undefined;
    if (!proto) continue;
    const real = proto.query;
    proto.query = function (this: unknown, ...args: unknown[]) { return Reflect.apply(real, this, owned(args)); };
  }
  const submit = Query.prototype.submit;
  Query.prototype.submit = function (this: Query, connection) {
    const op = Array.isArray(this.values) ? owners.get(this.values) : undefined;
    const wire = (connection.stream as { [TAPPED]?: PgTap } | undefined)?.[TAPPED];
    if (!op || !wire) return submit.call(this, connection);
    wire.sender = op.id;
    try {
      return submit.call(this, connection);
    } finally {
      wire.sender = undefined;
    }
  };
}

function tap(client: Client): void {
  const socket = client.connection?.stream;
  if (!socket || Object.hasOwn(socket, TAPPED)) return;
  const wire = new PgTap();
  Object.defineProperty(socket, TAPPED, { value: wire });
  const write = socket.write.bind(socket);
  socket.write = (data, ...rest) => write(Buffer.isBuffer(data) ? wire.sent(data) : data, ...rest);
  socket.on('data', (data) => wire.received(data));
  socket.once('close', () => wire.stop());
}

/**
 * Records every query of node-postgres in process. Call it once with the `pg` module, before the
 * first connection. `Pool`, `Client`, Drizzle, and `@prisma/adapter-pg` all go through it. The
 * op comment that tells concurrent requests apart is removed before the bytes leave the process.
 */
export function instrumentPg<T extends PgModule>(pg: T): T {
  if (process.env['REPROIT_CONTROL']) return instrumentForProxy(pg);
  const proto = pg.Client.prototype as { connect: Connect };
  if (!process.env['REPROIT_KEY'] || Object.hasOwn(proto, TAPPED)) return pg;
  const connect = proto.connect;
  proto.connect = function (this: Client, ...args: unknown[]) {
    // After TLS and login, and before the first query.
    this.prependOnceListener('connect', () => tap(this));
    return Reflect.apply(connect, this, args);
  };
  Object.defineProperty(proto, TAPPED, { value: true });
  patchPg(pg, (sql) => {
    const op = current();
    return op && !sql.startsWith('/*reproit:') ? `/*reproit:${op.id}*/ ${sql}` : sql;
  }, true);
  ownNamed(pg);
  return pg;
}
