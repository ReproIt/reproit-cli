// Redis through `redis` (node-redis) and `ioredis`. Replaces the one method
// every command goes through: RedisClient.prototype.sendCommand and
// Redis.prototype.sendCommand.
//
// Each command records its name, its arguments, and its reply. In replay no
// socket is opened: connect does nothing and each command returns the
// recording. In seeded replay the client connects to the bridge of the
// seeded Redis (decision 338) and each command runs live.

import { fits, probe } from "../drift.ts";
import { appError, currentMode, driverWork, effect, passThrough, quietly, rethrow, seededAddress, seededStore } from "../mode.ts";
import { decodeValue, encodeValue } from "./pg.ts";

type Method = (...args: unknown[]) => unknown;

function commandCall(name: unknown, args: unknown[]): { kind: "cache"; call: { command: string; args: unknown[] } } {
  return {
    kind: "cache",
    call: { command: String(name).toUpperCase(), args: args.map((arg) => (Buffer.isBuffer(arg) ? encodeValue(arg) : String(arg))) },
  };
}

/** The client's own command timeout. In replay the client does not run, so
 * a command pending at the crash gets the same timer and error here. The
 * timer hook asks the CLI whether it ends before the crash (decision 253). */
function timedOut(ms: unknown, error: () => Error): (() => Promise<never>) | undefined {
  if (typeof ms !== "number" || !(ms > 0)) return undefined;
  return () => new Promise((_, reject) => setTimeout(() => reject(error()), ms));
}

/** The prototype that owns `name` in the chain of `instance`. */
export function owner(instance: object, name: string): Record<string, unknown> | undefined {
  for (let proto: object | null = Object.getPrototypeOf(instance) as object | null; proto; proto = Object.getPrototypeOf(proto) as object | null) {
    if (Object.hasOwn(proto, name)) return proto as Record<string, unknown>;
  }
  return undefined;
}

/** The app's node-redis options with the seeded bridge in place of its
 * server, credentials, database, and TLS. The rest (RESP version, modules,
 * scripts) stays, because it changes what commands return. */
function seededOptions(options: unknown): Record<string, unknown> {
  const app = { ...((options ?? {}) as Record<string, unknown>) };
  for (const key of ["url", "username", "password", "credentialsProvider", "database"]) delete app[key];
  return { ...app, socket: seededAddress("redis") };
}

/** `createClient`, `RedisClient.create`, and the client pool all make a
 * client through the static `RedisClient.factory` at call time. A new
 * client draws random bytes for its ID, and a pool makes one when its
 * clients are busy, which depends on other requests. So making a client is
 * quiet (decision 251). Seeded replay also rewrites the options there,
 * because node-redis keeps them in private fields. */
function hookFactory(proto: Record<string, unknown>, seeded: boolean): void {
  type Factory = (config: unknown) => (options: unknown) => unknown;
  const RedisClient = proto.constructor as { factory?: Factory };
  const realFactory = RedisClient.factory as Factory;
  RedisClient.factory = function factory(this: unknown, config: unknown) {
    const make = realFactory.call(this, config);
    return (options: unknown) => quietly(() => make(seeded ? seededOptions(options) : options));
  };
}

function installNodeRedis(require: NodeJS.Require): void {
  let createClient: unknown;
  let TimeoutError: (new () => Error) | undefined;
  try {
    ({ createClient, TimeoutError } = require("redis") as { createClient?: unknown; TimeoutError?: new () => Error });
  } catch {
    return;
  }
  // A probe client finds the shared prototype. Making it opens no connection,
  // and it is quiet: its client ID draws random bytes that are not the app's.
  const make = typeof createClient === "function" ? (createClient as () => object) : undefined;
  const client = make && probe(() => quietly(make));
  const proto = client ? owner(client, "sendCommand") : undefined;
  const connectOwner = client ? owner(client, "connect") : undefined;
  const seeded = seededStore("redis");
  const shape = {
    createClient, "RedisClient.factory": (proto?.constructor as { factory?: unknown } | undefined)?.factory,
    "RedisClient.prototype.sendCommand": proto?.sendCommand, "RedisClient.prototype.connect": connectOwner?.connect,
  };
  // The checks after `fits` only narrow the types: it fails when any is missing.
  if (!fits(require, "redis", shape) || !client || !proto || !connectOwner) return;
  const realSend = proto.sendCommand as Method;
  proto.sendCommand = function sendCommand(this: unknown, args: unknown[], options?: unknown): Promise<unknown> {
    if (passThrough() || !Array.isArray(args)) return realSend.call(this, args, options) as Promise<unknown>;
    const [name, ...rest] = args;
    // Chained, not async, and only a replay error needs `rethrow`: every
    // promise runs the async hooks (decision 326).
    const run = effect(
      () => commandCall(name, rest),
      () => (realSend.call(this, args, options) as Promise<unknown>).then((reply) => ({ recorded: encodeValue(reply), value: reply })),
      decodeValue,
      undefined,
      timedOut((options as { timeout?: unknown } | undefined)?.timeout, () => (TimeoutError ? new TimeoutError() : new Error("Timeout"))),
    );
    return currentMode() === "replay" ? run.catch(rethrow) : run;
  };
  hookFactory(proto, seeded);
  if (currentMode() === "record" || seeded) {
    // The handshake (HELLO, CLIENT SETINFO, timers) is driver work.
    const realConnect = connectOwner.connect as Method;
    connectOwner.connect = function connect(this: unknown, ...args: unknown[]): unknown {
      return driverWork(() => realConnect.apply(this, args));
    };
  }
  if (currentMode() === "replay" && !seeded) {
    connectOwner.connect = function connect(this: unknown): Promise<unknown> {
      return Promise.resolve(this);
    };
    for (const name of ["quit", "close", "disconnect", "destroy"]) {
      const closer = owner(client, name);
      if (closer) closer[name] = () => Promise.resolve("OK");
    }
  }
}

interface IoredisCommand {
  name: string;
  args: unknown[];
  promise: Promise<unknown>;
  resolve(value: unknown): void;
  reject(error: unknown): void;
}

function installIoredis(require: NodeJS.Require): void {
  let Redis: { prototype?: Record<string, unknown> };
  try {
    const loaded = require("ioredis") as { default?: typeof Redis } & typeof Redis;
    Redis = loaded.default ?? loaded;
  } catch {
    return;
  }
  const proto = Redis.prototype ?? {};
  const methods = ["sendCommand", "connect", "disconnect", "quit"].map((name) => [`Redis.prototype.${name}`, proto[name]]);
  if (!fits(require, "ioredis", Object.fromEntries(methods) as Record<string, unknown>)) return;
  const realSend = proto.sendCommand as Method;
  proto.sendCommand = function sendCommand(this: unknown, command: IoredisCommand, stream?: unknown): unknown {
    if (passThrough()) return realSend.call(this, command, stream);
    effect(
      () => commandCall(command.name, command.args),
      () => {
        realSend.call(this, command, stream);
        return command.promise.then((reply) => ({ recorded: encodeValue(reply), value: reply }));
      },
      decodeValue,
      undefined,
      timedOut((this as { options?: { commandTimeout?: unknown } }).options?.commandTimeout, () => new Error("Command timed out")),
    ).then(
      (reply) => command.resolve(reply),
      (error: unknown) => command.reject(appError(error)),
    );
    return command.promise;
  };
  if (seededStore("redis")) {
    // ioredis keeps its options public, and its connector reads the same
    // object when it connects. A Sentinel or Cluster setup is not seeded.
    const realConnect = proto.connect as Method;
    proto.connect = function connect(this: { options: Record<string, unknown> }, ...args: unknown[]): unknown {
      const options = this.options;
      for (const key of ["host", "port", "tls", "username", "password", "path"]) delete options[key];
      Object.assign(options, seededAddress("redis"), { db: 0 });
      return driverWork(() => realConnect.apply(this, args));
    };
  } else if (currentMode() === "replay") {
    proto.connect = function connect(this: { status?: string }): Promise<void> {
      this.status = "ready";
      return Promise.resolve();
    };
    proto.disconnect = function disconnect(): void {};
    proto.quit = () => Promise.resolve("OK");
  }
}

export function install(require: NodeJS.Require): void {
  installNodeRedis(require);
  installIoredis(require);
}
