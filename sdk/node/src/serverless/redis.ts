// Records ioredis and node-redis in process. Both hand a command and its decoded reply to one
// method, so the reply is encoded as RESP again and replay gives the client the same value.
import { type Body, type Effect, bodyOf } from '../edge/capsule.ts';
import { callKey } from '../edge/calls.ts';
import { type Op, current, slot } from '../edge/ops.ts';
import { instrumentRedis as instrumentForProxy } from '../redis.ts';
import { addSupport } from './pg-wire.ts';

type Arg = string | Uint8Array | number;
type Fn = (this: unknown, ...args: unknown[]) => unknown;
interface IoCommand {
  name: string;
  args: Arg[];
  resolve(reply: unknown): unknown;
  reject(err: unknown): unknown;
}

const PATCHED = Symbol.for('reproit.redis.serverless');
// Replay answers these itself, so a fresh process can connect.
const SETUP = new Set(['HELLO', 'AUTH', 'SELECT', 'CLIENT', 'PING', 'READONLY', 'INFO', 'QUIT']);
const NOT_PAIRED = /^(?:[PS]?(?:UN)?SUBSCRIBE|MONITOR)$/;
const CRLF = Buffer.from('\r\n');
const line = (text: string): Buffer => Buffer.from(`${text}\r\n`);
const bulk = (bytes: Uint8Array): Buffer => Buffer.concat([line(`$${bytes.length}`), bytes, CRLF]);
const list = (mark: string, count: number, items: unknown[]): Buffer =>
  Buffer.concat([line(`${mark}${count}`), ...items.map(encodeReply)]);

/** RESP of a decoded reply. RESP3 types appear only when the client asked for RESP3. */
export function encodeReply(v: unknown): Buffer {
  if (v === null || v === undefined) return line('$-1');
  if (typeof v === 'string') {
    // A decoder already lost the bytes of a binary value.
    if (v.includes('\ufffd')) throw new Error('not UTF-8');
    return bulk(Buffer.from(v));
  }
  if (typeof v === 'number') return line(Number.isInteger(v) ? `:${v}` : `,${String(v).replace('Infinity', 'inf')}`);
  if (typeof v === 'bigint') return line(`(${v}`);
  if (typeof v === 'boolean') return line(v ? '#t' : '#f');
  if (v instanceof Uint8Array) return bulk(v);
  if (v instanceof Error) return line(`-${v.message.replace(/[\r\n]/g, ' ')}`);
  if (Array.isArray(v)) return list('*', v.length, v);
  if (v instanceof Set) return list('~', v.size, [...v]);
  const pairs = v instanceof Map ? [...v] : Object.entries(v);
  return list('%', pairs.length, pairs.flat());
}

const arg = (a: Arg): Body => bodyOf(typeof a === 'object' ? a : Buffer.from(String(a)));
const isReplyError = (e: unknown): e is Error =>
  e instanceof Error && /ReplyError|ErrorReply|SimpleError|BlobError/.test(`${e.name} ${e.constructor.name}`);

const HELLO: Effect = (() => {
  const server = { server: 'redis', version: '7.4.0', proto: 3, id: 1, mode: 'standalone', role: 'master', modules: [] };
  const call = { redis: { args: ['HELLO', '3'].map(arg) } };
  return { key: callKey(call), call, reply: { redis: { wire: bodyOf(encodeReply(server)) } } };
})();

/** Takes the place of a command in the op. The result records its reply. */
function record(op: Op | undefined, args: Arg[]): ((reply: unknown) => void) | undefined {
  const name = String(args[0]).toUpperCase();
  if (!op || SETUP.has(name)) return undefined;
  if (NOT_PAIRED.test(name)) { op.lost = true; return undefined; }
  // A client that uses RESP3 greets the replay server with this before its first command.
  addSupport(op, HELLO);
  const fill = slot(op);
  const call = { redis: { args: args.map(arg) } };
  return (reply) => {
    try {
      // An error that is not the server's reply, such as a lost connection, has no wire form.
      if (reply instanceof Error && !isReplyError(reply)) return fill();
      fill({ call, reply: { redis: { wire: bodyOf(encodeReply(reply)) } } });
    } catch {
      fill();
    }
  };
}

function patch(proto: object, method: string, wrap: (real: Fn) => Fn): void {
  const target = proto as Record<string, Fn | undefined>;
  const real = target[method];
  if (real) target[method] = wrap(real);
}

function patchIoredis(proto: object): void {
  const seen = new WeakSet<object>();
  patch(proto, 'sendCommand', (real) => function (this: unknown, ...args: unknown[]) {
    const command = args[0] as IoCommand;
    // A queued command comes here again when the connection is ready, in another request.
    if (!seen.has(command)) {
      seen.add(command);
      const done = record(current(), [command.name, ...command.args]);
      if (done) {
        const { resolve, reject } = command;
        command.resolve = (reply) => { done(reply); return Reflect.apply(resolve, command, [reply]); };
        command.reject = (err) => { done(err); return Reflect.apply(reject, command, [err]); };
      }
    }
    return Reflect.apply(real, this, args);
  });
}

function patchNodeRedis(proto: object): void {
  patch(proto, 'sendCommand', (real) => function (this: unknown, ...args: unknown[]) {
    const done = record(current(), args[0] as Arg[]);
    const sent = Reflect.apply(real, this, args) as Promise<unknown>;
    if (done) sent.then(done, done);
    return sent;
  });
  const batch = (method: string, atomic: boolean): void =>
    patch(proto, method, (real) => function (this: unknown, ...args: unknown[]) {
      const op = current();
      const commands = (args[0] as { args: Arg[] }[]).map((c) => record(op, c.args));
      return batched(op, commands, atomic, () => Reflect.apply(real, this, args) as Promise<unknown[] | null>);
    });
  batch('_executePipeline', false);
  batch('_executeMulti', true);
}

type Done = ReturnType<typeof record>;
/** Runs a pipeline, or a MULTI, whose commands answer QUEUED and whose EXEC has the replies. */
async function batched(op: Op | undefined, commands: Done[], atomic: boolean,
  run: () => Promise<unknown[] | null>): Promise<unknown[] | null> {
  const [multi, exec] = atomic ? [record(op, ['MULTI']), record(op, ['EXEC'])] : [];
  try {
    const replies = await run();
    multi?.('OK');
    commands.forEach((done, i) => done?.(atomic ? 'QUEUED' : replies?.[i]));
    exec?.(replies);
    return replies;
  } catch (err) {
    if (op) op.lost = true;
    for (const done of [multi, ...commands, exec]) done?.(new Error('batch failed'));
    throw err;
  }
}

/**
 * Records every command of `ioredis` or `redis` (node-redis 6.4 or later) in process, also in
 * pipelines and MULTI. Pass the ioredis `Redis` class or the `redis` module once, before the first
 * command. A capture whose op subscribes or monitors is dropped.
 */
export function instrumentRedis<T extends object>(mod: T): T {
  if (process.env['REPROIT_CONTROL']) return instrumentForProxy(mod);
  const m = mod as { RedisClient?: { prototype: object }; Redis?: { prototype: object }; prototype?: object };
  const proto = m.RedisClient?.prototype ?? m.Redis?.prototype ?? m.prototype;
  if (!process.env['REPROIT_KEY'] || !proto || Object.hasOwn(proto, PATCHED)) return mod;
  Object.defineProperty(proto, PATCHED, { value: true });
  if (m.RedisClient) patchNodeRedis(proto);
  else patchIoredis(proto);
  return mod;
}
