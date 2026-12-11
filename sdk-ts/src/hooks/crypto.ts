// Secret-based crypto. Replaces jsonwebtoken sign and verify, and argon2 and
// bcrypt hash and verify.
//
// In replay each call returns the recorded result, so the real key and the
// real password are never needed. The call key holds digests of the input
// and the key. A masked value from a redacted capture is its own digest, so
// the replayed app makes the same call key with only masks. JWT claims are
// digested after redaction in the engine, so a claim read from a redacted
// row gives the same digest in both modes.

import { fits } from "../drift.ts";
import { cryptoDigest, native } from "../engine.ts";
import { appError, effect, effectSync, rethrow } from "../mode.ts";

type Method = (...args: unknown[]) => unknown;

function bytesOf(value: unknown): string | Uint8Array {
  if (typeof value === "string" || value instanceof Uint8Array) return value;
  if (value && typeof value === "object" && "export" in value) return "key-object";
  return JSON.stringify(value ?? null);
}

function cryptoCall(op: string, input: unknown, key: unknown, inputDigest?: string): { kind: "crypto"; call: Record<string, unknown> } {
  return { kind: "crypto", call: { op, input_digest: inputDigest ?? cryptoDigest(bytesOf(input)), key_digest: cryptoDigest(bytesOf(key)) } };
}

/** JSON with sorted keys, so the same claims give the same digest. */
function canonical(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
  if (value && typeof value === "object") {
    const entries = Object.entries(value).filter(([, item]) => item !== undefined).sort(([a], [b]) => (a < b ? -1 : 1));
    return `{${entries.map(([key, item]) => `${JSON.stringify(key)}:${canonical(item)}`).join(",")}}`;
  }
  return JSON.stringify(value) ?? "null";
}

/** Calls `run` and reports to a Node.js callback when one is given. A
 * recorded failure is rebuilt as the app's error. */
function withCallback<T>(callback: unknown, run: () => T): T | undefined {
  let value: T;
  try {
    value = run();
  } catch (error) {
    if (typeof callback !== "function") return rethrow(error);
    process.nextTick(() => (callback as Method)(appError(error)));
    return undefined;
  }
  if (typeof callback !== "function") return value;
  process.nextTick(() => (callback as Method)(null, value));
  return undefined;
}

function installJsonwebtoken(require: NodeJS.Require): void {
  let jwt: Record<string, unknown>;
  try {
    jwt = require("jsonwebtoken") as Record<string, unknown>;
  } catch {
    return;
  }
  if (!fits(require, "jsonwebtoken", { sign: jwt.sign, verify: jwt.verify })) return;
  const realSign = jwt.sign as Method;
  const realVerify = jwt.verify as Method;
  jwt.sign = function sign(payload: unknown, key: unknown, options?: unknown, callback?: unknown): unknown {
    const [settings, done] = typeof options === "function" ? [undefined, options] : [options, callback];
    const run = (): string =>
      effectSync(
        () => cryptoCall("jwt_sign", null, key, native.cryptoJsonDigest(canonical({ payload, options: settings ?? null }))),
        () => {
          const token = realSign(payload, key, settings ?? {}) as string;
          return { recorded: { output: token }, value: token };
        },
        (recorded) => String((recorded as { output: unknown }).output),
      );
    return withCallback(done, run);
  };
  jwt.verify = function verify(token: unknown, key: unknown, options?: unknown, callback?: unknown): unknown {
    const [settings, done] = typeof options === "function" ? [undefined, options] : [options, callback];
    const run = (): unknown =>
      effectSync(
        () => cryptoCall("jwt_verify", token, key),
        () => {
          const claims = realVerify(token, key, settings ?? {});
          return { recorded: { claims }, value: claims };
        },
        (recorded) => (recorded as { claims: unknown }).claims,
      );
    return withCallback(done, run);
  };
}

function installAsyncHash(require: NodeJS.Require, name: string, hashName: string, verifyName: string): void {
  let library: Record<string, unknown>;
  try {
    library = require(name) as Record<string, unknown>;
  } catch {
    return;
  }
  if (!fits(require, name, { [hashName]: library[hashName], [verifyName]: library[verifyName] })) return;
  const realHash = library[hashName] as Method;
  const realVerify = library[verifyName] as Method;
  // argon2: hash(password, options), verify(hash, password).
  // bcrypt: hash(password, rounds), compare(password, hash).
  const verifyArgs = (a: unknown, b: unknown): [unknown, unknown] => (name === "argon2" ? [b, a] : [a, b]);
  library[hashName] = async function hash(password: unknown, settings?: unknown): Promise<unknown> {
    return effect(
      () => cryptoCall(`${name}_hash`, password, ""),
      async () => {
        const output = await (realHash(password, settings) as Promise<unknown>);
        const text = String(output);
        return { recorded: { output: text }, value: output };
      },
      (recorded) => (recorded as { output: unknown }).output,
    ).catch(rethrow);
  };
  library[verifyName] = async function verify(first: unknown, second: unknown, settings?: unknown): Promise<unknown> {
    const [password, hash] = verifyArgs(first, second);
    return effect(
      () => cryptoCall(`${name}_verify`, password, hash),
      async () => {
        const valid = Boolean(await (realVerify(first, second, settings) as Promise<unknown>));
        return { recorded: { valid }, value: valid };
      },
      (recorded) => (recorded as { valid: unknown }).valid === true,
    ).catch(rethrow);
  };
}

/** Each library hook, and the specifier whose entry file starts it, when the
 * app loads it: a library that loads at start costs each start about 100 ms
 * on Windows, also when the app never uses it (decision 357). */
export const LIBRARIES: [specifiers: string[], install: (require: NodeJS.Require) => void][] = [
  [["jsonwebtoken"], installJsonwebtoken],
  [["argon2"], (require) => installAsyncHash(require, "argon2", "hash", "verify")],
  [["bcrypt"], (require) => installAsyncHash(require, "bcrypt", "hash", "compare")],
];
