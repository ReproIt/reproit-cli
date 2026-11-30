// Redis through `redis` (node-redis) and `ioredis`. Replaces the one method
// every command goes through: RedisClient.prototype.sendCommand and
// Redis.prototype.sendCommand.
//
// Each command records its name, its arguments, and its reply. In replay no
// socket is opened: connect does nothing and each command returns the
// recording.

import { currentMode, driverWork, effect, errorFromJson, HookError, quietly } from "../mode.ts";
import { decodeValue, encodeValue } from "./pg.ts";

type Method = (...args: unknown[]) => unknown;

function commandCall(name: unknown, args: unknown[]): { kind: "cache"; call: { command: string; args: unknown[] } } {
  return {
    kind: "cache",
    call: { command: String(name).toUpperCase(), args: args.map((arg) => (Buffer.isBuffer(arg) ? encodeValue(arg) : String(arg))) },
  };
}

function rethrow(error: unknown): never {
  throw error instanceof HookError ? errorFromJson(error.recorded) : error;
}

/** The prototype that owns `name` in the chain of `instance`. */
function owner(instance: object, name: string): Record<string, unknown> | undefined {
  for (let proto: object | null = Object.getPrototypeOf(instance) as object | null; proto; proto = Object.getPrototypeOf(proto) as object | null) {
    if (Object.hasOwn(proto, name)) return proto as Record<string, unknown>;
  }
  return undefined;
}

function installNodeRedis(require: NodeJS.Require): void {
  let createClient: (options?: unknown) => object;
  try {
    ({ createClient } = require("redis") as { createClient: (options?: unknown) => object });
  } catch {
    return;
  }
  // A probe client finds the shared prototype. Making it opens no connection,
  // and it is quiet: its client ID draws random bytes that are not the app's.
  const probe = quietly(() => createClient());
  const proto = owner(probe, "sendCommand");
  if (!proto) return;
  const realSend = proto.sendCommand as Method;
  proto.sendCommand = function sendCommand(this: unknown, args: unknown[], options?: unknown): Promise<unknown> {
    if (currentMode() === "off" || !Array.isArray(args)) return realSend.call(this, args, options) as Promise<unknown>;
    const [name, ...rest] = args;
    return effect(
      () => commandCall(name, rest),
      async () => {
        const reply = await (realSend.call(this, args, options) as Promise<unknown>);
        return { recorded: encodeValue(reply), value: reply };
      },
      decodeValue,
    ).catch(rethrow);
  };
  const connectOwner = owner(probe, "connect");
  if (connectOwner && currentMode() === "record") {
    // The handshake (HELLO, CLIENT SETINFO, timers) is driver work.
    const realConnect = connectOwner.connect as Method;
    connectOwner.connect = function connect(this: unknown, ...args: unknown[]): unknown {
      return driverWork(() => realConnect.apply(this, args));
    };
  }
  if (currentMode() === "replay") {
    if (connectOwner) {
      connectOwner.connect = function connect(this: unknown): Promise<unknown> {
        return Promise.resolve(this);
      };
    }
    for (const name of ["quit", "close", "disconnect", "destroy"]) {
      const closer = owner(probe, name);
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
  let Redis: { prototype: Record<string, unknown> };
  try {
    const loaded = require("ioredis") as { default?: typeof Redis } & typeof Redis;
    Redis = loaded.default ?? loaded;
  } catch {
    return;
  }
  const proto = Redis.prototype;
  const realSend = proto.sendCommand as Method;
  proto.sendCommand = function sendCommand(this: unknown, command: IoredisCommand, stream?: unknown): unknown {
    if (currentMode() === "off") return realSend.call(this, command, stream);
    effect(
      () => commandCall(command.name, command.args),
      async () => {
        realSend.call(this, command, stream);
        const reply = await command.promise;
        return { recorded: encodeValue(reply), value: reply };
      },
      decodeValue,
    ).then(
      (reply) => command.resolve(reply),
      (error: unknown) => {
        try {
          rethrow(error);
        } catch (thrown) {
          command.reject(thrown);
        }
      },
    );
    return command.promise;
  };
  if (currentMode() === "replay") {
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
