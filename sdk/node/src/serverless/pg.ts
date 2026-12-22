import { current } from '../edge/ops.ts';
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
type Connect = (this: Client, ...args: unknown[]) => unknown;

const TAPPED = Symbol.for('reproit.pg.tap');

function tap(client: Client): void {
  const socket = client.connection?.stream;
  if (!socket || Object.hasOwn(socket, TAPPED)) return;
  Object.defineProperty(socket, TAPPED, { value: true });
  const wire = new PgTap();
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
  });
  return pg;
}
