// The N-API binding to the Rust engine (sdk-ts/native). Every rule lives in
// the engine: this file only loads the addon and gives it types. Values cross
// as JSON strings in the record format.

import { createHash } from "node:crypto";
import { createRequire } from "node:module";

import { binary } from "./platform.ts";
import { captureRequired, configText, EXIT_CAPTURE_OFF, requiredFailure } from "./required.ts";

interface Native {
  init(revision: string, version: string): string;
  /** The engine span clock in microseconds. */
  elapsedUs(): number;
  /** `shapes`: the call shapes of a success, one per line. */
  shouldCapture(name: string, status: number, errorJson: string | null, shapes: string): boolean;
  /** Whether a request records in full (`[record] sample`). `name` is the
   * method and the path without the query. */
  sample(name: string): boolean;
  /** Whether the failure of a request that was not sampled is captured. When
   * it is, its route records every request in full from now on. */
  allowUnsampled(name: string, status: number, errorJson: string | null): boolean;
  errorLogs(): boolean;
  /** `[redact] app_logs`: whether the log hooks mask the app's log lines. */
  masksAppLogs(): boolean;
  /** The line with personal data and secrets masked, or null for no change. */
  maskLog(line: string): string | null;
  recordCapture(captureJson: string): void;
  limits(): string;
  replayEffect(operation: string, seq: number, callJson: string): string;
  callSummary(callJson: string): string;
  runsSeeded(callJson: string): boolean;
  /** The stand-in of a masked SQL parameter in seeded replay, or null. */
  seededStandIn(text: string): string | null;
  servesAnswer(operation: string, callJson: string): boolean;
  sessionAfter(system: string, sql: string, sessionJson: string): string;
  sessionDeadline(system: string, sql: string, sessionJson: string): string | null;
  holdsStatement(operation: string, callJson: string): boolean;
  seeded(operation: string, seq: number, callJson: string, resultJson: string): void;
  /** The address of the seeded bridge of `store`: a socket path, or
   * `127.0.0.1:<port>` on Windows (decision 338). */
  seededAddress(store: string, version: string): string;
  connectControl(version: string): void;
  nextOperation(): Promise<string | null>;
  sendOutcome(operation: string, outcomeJson: string, handled: boolean): void;
  captureBody(bytes: Buffer, contentType: string | null): string;
  bodyBytes(bodyJson: string): Buffer | null;
  cryptoDigest(bytes: Buffer): string;
  cryptoJsonDigest(json: string): string;
  journalReady(): boolean;
  /** Whether this process makes captures now (decision 242). */
  capturing(): boolean;
  seededTurn(operation: string): Promise<void>;
  closeControl(): void;
  journalEndStartup(): void;
  drain(): Promise<number>;
  spoolQueued(): void;
  /** The staging buffer of the journal, once, or null (decision 232). */
  journalBuffer(): ArrayBuffer | null;
  /** Empties the staging buffer. The journal thread then redacts, seals, and
   * appends each record, in order. With `now` they are in the journal when it
   * returns (decision 258). */
  journalDrain(now: boolean): void;
  /** Redacts, seals, and appends one record that does not fit in the buffer.
   * `how`: 0 as it is, 1 redacted on a scan hit, 2 always redacted. */
  journalRecord(json: string, how: number): void;
  finishClean(keep: boolean): void;
}

export const SDK_VERSION = "0.1.0";

/** The addon, or why it did not load. A missing optional platform package
 * must not stop the app, as with any other hook failure: `init` then turns
 * recording off. Only `[capture] required` in reproit.toml stops the start.
 * The one error line is printed here, so that an import of `@reproit/sdk`
 * without `register` also shows it. Replay prints it as it fails closed.
 * Any call to the stand-in throws, so a path that `init` missed fails loudly. */
function load(): { native: Native; addonError?: string } {
  try {
    return { native: createRequire(import.meta.url)(binary("addon")) as Native };
  } catch (error) {
    const addonError = (error as Error).message;
    const mode = process.env.REPROIT_MODE;
    // Record mode cannot run. With `[capture] required` the start fails, as
    // the engine makes it fail for any other reason (decision 267).
    if (mode !== "replay" && mode !== "off" && captureRequired(configText())) {
      console.error(requiredFailure(addonError.replace(/\.$/, "")));
      process.exit(EXIT_CAPTURE_OFF);
    }
    if (mode !== "replay") {
      console.error(`reproit: error: ${addonError} The app runs, and nothing is recorded.`);
    }
    const fail = (): never => {
      throw new Error(addonError);
    };
    return { native: new Proxy({} as Native, { get: () => fail }), addonError };
  }
}

export const { native, addonError } = load();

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
  /** The function of the frame, when V8 names it. The group key uses it
   * with the file, not the line (decision 178). */
  function?: string;
  route: string;
  message: string;
}

/** A hooked call: `{ kind, call }`, the engine's `Call`. */
export interface Call {
  kind: "http" | "database" | "cache" | "clock" | "random" | "timer" | "env" | "crypto" | "spawn";
  call: Record<string, unknown>;
}

export function captureBody(bytes: Uint8Array, contentType: string | undefined): Body {
  // As `Body::capture` gives it, without a call into the addon.
  if (bytes.length === 0) return { encoding: "empty" };
  return JSON.parse(native.captureBody(Buffer.from(bytes), contentType ?? null)) as Body;
}

export function bodyBytes(body: Body): Buffer | null {
  return native.bodyBytes(JSON.stringify(body));
}

/** A body as the SDK saw it. The engine encodes it only when it captures
 * the operation, so record mode does no JSON work on bodies. */
export interface RawBody {
  /** Base64 bytes, or null when the bytes go to the engine as a buffer. */
  raw: string | null;
  content_type: string | null;
}

export const EMPTY_BODY: RawBody = { raw: "", content_type: null };

/** A body whose bytes go to `recordOperation` as a buffer. */
export function deferredBody(contentType: string | undefined): RawBody {
  return { raw: null, content_type: contentType ?? null };
}

export function rawBody(bytes: Uint8Array, contentType: string | undefined): RawBody {
  return bytes.length === 0 ? { raw: "", content_type: contentType ?? null } : { raw: Buffer.from(bytes).toString("base64"), content_type: contentType ?? null };
}

/** An outcome with a raw body, for recordOperation and sendOutcome. */
export interface RawOutcome {
  status: number;
  headers: [string, string][];
  body: RawBody;
  error: ErrorIdentity | null;
}

// The engine's masks (`redact::is_masked`): plain, email, URL, bcrypt, and argon2.
const MASK = new RegExp(
  "^(?:[a-z][a-z0-9+]*://(?:redacted(?::redacted)?@)?redacted-[0-9a-f]{32}\\.invalid(?::1)?(?:/redacted|/0)?" +
    "|redacted-[0-9a-f]{32}(?:@redacted\\.invalid)?" +
    "|\\$2[abxy]?\\$[0-9]{2}\\$redacted[0-9a-fA-F]{13}\\.[0-9a-fA-F]{30}\\." +
    "|\\$argon2(?:id|i|d)\\$[a-z0-9=,$]{0,120}\\$redacted[A-Za-z0-9+/]{14}\\$[A-Za-z0-9+/]{43})$",
);

export function isMasked(text: string): boolean {
  return MASK.test(text);
}

/** The engine's crypto digest (`redact::crypto_digest`): a mask is its own
 * digest, anything else is `sha256:<hex>`. Computed here, because it runs for
 * every crypto call and a crossing into the addon costs more than the hash. */
// The same key and token come back on every request of a session.
const DIGESTS = new Map<string, string>();
const DIGEST_CACHE = 256;
const DIGEST_CACHE_CHARS = 4_096;

export function cryptoDigest(input: string | Uint8Array): string {
  if (typeof input !== "string") return `sha256:${createHash("sha256").update(input).digest("hex")}`;
  if (MASK.test(input)) return input;
  const cached = DIGESTS.get(input);
  if (cached !== undefined) return cached;
  const digest = `sha256:${createHash("sha256").update(input).digest("hex")}`;
  if (input.length <= DIGEST_CACHE_CHARS) {
    if (DIGESTS.size >= DIGEST_CACHE) DIGESTS.clear();
    DIGESTS.set(input, digest);
  }
  return digest;
}
