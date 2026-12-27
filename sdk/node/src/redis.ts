import { AsyncResource } from 'node:async_hooks';
import { als } from './context.ts';

/** What `instrumentRedis` needs from `ioredis`: the `Redis` class and its `Command` class. */
interface IoredisModule {
  Command: new (name: string, args: string[]) => { promise: Promise<unknown> };
  prototype: object;
}
/** What `instrumentRedis` needs from `redis` (node-redis): the client and pool classes. */
interface NodeRedisModule {
  RedisClient: { prototype: object };
  RedisClientPool?: { prototype: object };
}
type Fn = (this: unknown, ...args: unknown[]) => unknown;
interface IoredisClient {
  status?: string;
  condition?: { subscriber?: unknown } | null;
  stream?: { remotePort?: number };
}
interface NodeRedisClient {
  _self: object;
  options?: { socket?: { port?: number } };
  socketEpoch?: number;
}

const PATCHED = Symbol.for('reproit.redis');
const TAG = 'REPROIT.OP';
// The proxy never makes these ambiguous (connection setup) or never records them (pub/sub),
// so a tag would only cost a round trip.
const UNTAGGED = new Set(['HELLO', 'AUTH', 'SELECT', 'CLIENT', 'PING', 'READONLY', 'QUIT']);
for (const name of ['SUBSCRIBE', 'PSUBSCRIBE', 'SSUBSCRIBE', 'MONITOR']) UNTAGGED.add(name);

function opFor(name: unknown): string | undefined {
  const op = als.getStore()?.op;
  return op && !UNTAGGED.has(String(name).toUpperCase()) ? op : undefined;
}

/**
 * True when a connection to `port` can be one to a Redis proxy. `proxies` holds the addresses of
 * the proxies as `host:port`, with a comma between them. Only the ports count, because one host has
 * many names. When something is not known the answer is true: a lost tag loses captures, and a server
 * that is no proxy refuses the first tag (see `sendTag`).
 */
export function behindProxy(port: number | undefined, proxies: string | undefined): boolean {
  if (proxies === undefined || port === undefined) return true;
  return proxies.split(',').some((a) => Number(a.slice(a.lastIndexOf(':') + 1)) === Number(port));
}

/** The connection of each client whose server does not know the tag. A reconnect asks again. */
const refused = new WeakMap<object, unknown>();

/** Sends a tag unless the server of `client` is no proxy. `connection` gives the current one. */
function sendTag(client: object, port: number | undefined, connection: () => unknown,
  send: () => Promise<unknown>): void {
  if (!behindProxy(port, process.env['REPROIT_REDIS_PROXY'])) return;
  if (refused.has(client) && refused.get(client) === connection()) return;
  // The reply belongs to the shim, never to the app.
  send().catch((err: unknown) => {
    if (/unknown command/i.test(String(err))) refused.set(client, connection());
  });
}

function patch(proto: object, method: string, wrap: (real: Fn) => Fn): void {
  if (Object.hasOwn(proto, PATCHED)) return;
  const target = proto as Record<string, Fn>;
  const real = target[method];
  if (typeof real !== 'function') return;
  target[method] = wrap(real);
  Object.defineProperty(proto, PATCHED, { value: true });
}

// ioredis writes each command as `sendCommand` gets it, so the tag goes just before it on the
// wire. Pipelines (also MULTI and auto-pipelining) pass a `stream` and count their writes, so
// they are left untagged. Before `ready`, handshake commands skip the offline queue and could
// pass the tag.
function patchIoredis(mod: IoredisModule): void {
  patch(mod.prototype, 'sendCommand', (real) => function (this: unknown, ...args: unknown[]) {
    const [command, stream] = args as [{ name: string }, unknown];
    const client = this as IoredisClient;
    const op = opFor(command.name);
    if (op && !stream && client.status === 'ready' && !client.condition?.subscriber) {
      sendTag(client, client.stream?.remotePort, () => client.stream, () => {
        const tag = new mod.Command(TAG, [op]);
        Reflect.apply(real, this, [tag]);
        return tag.promise;
      });
    }
    return Reflect.apply(real, this, args);
  });
}

// node-redis queues commands in call order and writes them together, so the tag and its
// command are adjacent. `asap` commands go to the front of the queue and would pass the tag.
// MULTI and pipelines use a separate batch path and are left untagged.
function patchNodeRedis(mod: NodeRedisModule): void {
  patch(mod.RedisClient.prototype, 'sendCommand', (real) =>
    function (this: unknown, ...args: unknown[]) {
      const [argv, options] = args as [unknown[], { asap?: boolean } | undefined];
      const op = Array.isArray(argv) && !options?.asap ? opFor(argv[0]) : undefined;
      if (op) {
        const client = this as NodeRedisClient;
        sendTag(client._self, client.options?.socket?.port, () => client.socketEpoch,
          () => Reflect.apply(real, this, [[TAG, op], options]) as Promise<unknown>);
      }
      return Reflect.apply(real, this, args);
    });
  // A pool runs a waiting command when another request releases a client, in that request's
  // async context. The command keeps the context of its caller.
  const pool = mod.RedisClientPool?.prototype;
  if (pool) {
    patch(pool, 'execute', (real) => function (this: unknown, fn: unknown) {
      const bound = typeof fn === 'function' ? AsyncResource.bind(fn as Fn) : fn;
      return Reflect.apply(real, this, [bound]);
    });
  }
}

/**
 * Opt-in. Makes every Redis command in an operation go with a `REPROIT.OP <op>` tag, so the
 * Redis proxy can tell concurrent operations apart. The proxy answers the tag itself and never
 * sends it to the server. A client of another Redis, such as a queue with its own variable, gets no
 * tags when `REPROIT_REDIS_PROXY` names the proxies, and else none after the first refusal. Pass the
 * `ioredis` `Redis` class (the default export) or the `redis` (node-redis) module once, before the
 * first command. It covers clients and node-redis pools.
 * Pipelines and MULTI are not tagged. Outside an operation, or with `REPROIT_CONTROL` unset,
 * nothing changes. Calling it again does nothing. Another module (node-redis before 6.4 exports
 * no `RedisClient`) is left untagged with one warning, so the app still starts.
 */
export function instrumentRedis<T extends object>(mod: T): T {
  const m = mod as Partial<NodeRedisModule> & { Redis?: unknown };
  // `import * as ioredis` gives the module, which holds the class as `Redis`.
  const io = (m.Redis ?? mod) as Partial<IoredisModule>;
  const isIoredis = typeof io.Command === 'function' && typeof io.prototype === 'object';
  if (!m.RedisClient && !isIoredis) {
    process.emitWarning(
      'reproit: instrumentRedis takes the ioredis Redis class or the redis module (6.4 or later). ' +
        'Redis commands are not tagged, so concurrent requests can be dropped as ambiguous.',
    );
    return mod;
  }
  if (!process.env['REPROIT_CONTROL']) return mod;
  if (m.RedisClient) patchNodeRedis(m as NodeRedisModule);
  else patchIoredis(io as IoredisModule);
  return mod;
}
