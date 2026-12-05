// Randomness. Replaces Math.random, crypto.randomUUID,
// crypto.getRandomValues, and crypto.randomBytes. In replay each call returns
// the recorded bytes.

import nodeCrypto from "node:crypto";
import { syncBuiltinESMExports } from "node:module";

import { effectSync, outsideOperationInReplay } from "../mode.ts";

const realRandomFill = nodeCrypto.randomFillSync.bind(nodeCrypto);

/** `count` random bytes, recorded or replayed. `api` names the caller, so
 * `keep` can say which random value a check needs. `live` makes them in
 * record mode: a library such as bson draws part of its value itself. */
export function bytes(count: number, api: string, live = (): Buffer => realRandomFill(Buffer.alloc(count))): Buffer {
  if (outsideOperationInReplay()) return live();
  return effectSync(
    () => ({ kind: "random", call: { bytes: count, api } }),
    () => {
      const value = live();
      return { recorded: value.toString("hex"), value };
    },
    (recorded) => {
      const value = Buffer.from(String(recorded), "hex");
      if (value.length !== count) throw new Error("reproit replay diverged: random length differs");
      return value;
    },
  );
}

function random(): number {
  // 53 random bits make a uniform double in [0, 1), like V8.
  const value = bytes(8, "Math.random").readBigUInt64LE(0) >> 11n;
  return Number(value) / 2 ** 53;
}

export function randomUUID(): `${string}-${string}-${string}-${string}-${string}` {
  const value = bytes(16, "crypto.randomUUID");
  value[6] = ((value[6] ?? 0) & 0x0f) | 0x40;
  value[8] = ((value[8] ?? 0) & 0x3f) | 0x80;
  const hex = value.toString("hex");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

function getRandomValues<T extends ArrayBufferView | null>(array: T): T {
  if (!array) return array;
  const view = new Uint8Array(array.buffer, array.byteOffset, array.byteLength);
  view.set(bytes(view.length, "crypto.getRandomValues"));
  return array;
}

function randomBytes(size: number, callback?: (error: Error | null, value: Buffer) => void): Buffer | undefined {
  if (!callback) return bytes(size, "crypto.randomBytes");
  let value: Buffer;
  try {
    value = bytes(size, "crypto.randomBytes");
  } catch (error) {
    // The callback form must report errors through the callback.
    process.nextTick(() => callback(error as Error, Buffer.alloc(0)));
    return undefined;
  }
  process.nextTick(() => callback(null, value));
  return undefined;
}

export function install(): void {
  Math.random = random;
  const web = globalThis.crypto as Crypto & Record<string, unknown>;
  Object.defineProperty(web, "randomUUID", { value: randomUUID, writable: true, configurable: true });
  Object.defineProperty(web, "getRandomValues", { value: getRandomValues, writable: true, configurable: true });
  const replacements = { randomUUID, getRandomValues, randomBytes, pseudoRandomBytes: randomBytes };
  for (const [name, value] of Object.entries(replacements)) {
    // Some of these are getters, so they are replaced, not assigned. A fixed
    // getter (getRandomValues) reads the web crypto object patched above.
    if (Object.getOwnPropertyDescriptor(nodeCrypto, name)?.configurable === false) continue;
    Object.defineProperty(nodeCrypto, name, { value, writable: true, configurable: true, enumerable: true });
  }
  // ESM named imports of node:crypto see the new functions too.
  syncBuiltinESMExports();
}
