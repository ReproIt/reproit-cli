// The N-API binding to the Rust engine (sdk-ts/native). Every rule lives in
// the engine: this file only loads the addon and gives it types. Values cross
// as JSON strings in the record format.

import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

interface Native {
  init(revision: string, version: string): string;
  begin(operation: string, name: string, parent: string | null, inputJson: string): void;
  effect(operation: string, callJson: string, resultJson: string): void;
  end(operation: string, outcomeJson: string): void;
  setInput(operation: string, name: string, inputJson: string): void;
  markIncomplete(operation: string, reason: string): void;
  replayEffect(operation: string, seq: number, callJson: string): string;
  connectControl(version: string): void;
  nextOperation(): Promise<string | null>;
  sendOutcome(operation: string, outcomeJson: string, handled: boolean): void;
  captureBody(bytes: Buffer, contentType: string | null): string;
  bodyBytes(bodyJson: string): Buffer | null;
  makeOutcome(status: number, headersJson: string, bodyJson: string, errorJson: string | null): string;
  cryptoDigest(bytes: Buffer): string;
  stats(): string;
}

export const SDK_VERSION = "0.1.0";

function load(): Native {
  const here = dirname(fileURLToPath(import.meta.url));
  const file = `reproit.${process.platform}-${process.arch}.node`;
  const require = createRequire(import.meta.url);
  return require(join(here, "..", "native", file)) as Native;
}

export const native: Native = load();

export type Mode = "record" | "replay" | "off";

/** A body in the record format. */
export type Body =
  | { encoding: "empty" }
  | { encoding: "json"; value: unknown }
  | { encoding: "text"; text: string }
  | { encoding: "base64"; data: string }
  | { encoding: "digest"; digest: string; size: number };

export interface ErrorIdentity {
  error_type: string;
  frame: string;
  route: string;
  message: string;
}

export interface Outcome {
  status: number;
  headers: [string, string][];
  body: Body;
  body_digest: string;
  error: ErrorIdentity | null;
}

/** A hooked call: `{ kind, call }`, the engine's `Call`. */
export interface Call {
  kind: "http" | "database" | "cache" | "clock" | "random" | "timer" | "env" | "crypto" | "spawn";
  call: Record<string, unknown>;
}

export function captureBody(bytes: Uint8Array, contentType: string | undefined): Body {
  return JSON.parse(native.captureBody(Buffer.from(bytes), contentType ?? null)) as Body;
}

export function bodyBytes(body: Body): Buffer | null {
  return native.bodyBytes(JSON.stringify(body));
}

export function makeOutcome(
  status: number,
  headers: [string, string][],
  body: Body,
  error: ErrorIdentity | null,
): Outcome {
  const json = native.makeOutcome(
    status,
    JSON.stringify(headers),
    JSON.stringify(body),
    error ? JSON.stringify(error) : null,
  );
  return JSON.parse(json) as Outcome;
}

export function cryptoDigest(input: string | Uint8Array): string {
  return native.cryptoDigest(Buffer.from(input));
}
