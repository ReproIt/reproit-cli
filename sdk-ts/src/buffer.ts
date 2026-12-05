// The record-mode buffer for Node.js. Finished operations stay here as
// JavaScript objects, in a ring bounded by the engine's limits. The engine
// decides which operation is captured (its sampler and rate limits); only
// then are the startup operation, the ring, and the target encoded and
// handed to the engine, which assembles, redacts, and uploads the capture.
// A request that is not captured is never encoded: each encoding costs the
// event loop more than the request's own hooks.

import { native, type RawBody, type RawOutcome } from "./engine.ts";
// A cycle: mode.ts imports this module. Both names are read only at run time.
import { guarded, real } from "./mode.ts";

/** A recorded result that is encoded only if its operation is captured. */
export class Lazy {
  private readonly make: () => unknown;
  constructor(make: () => unknown) {
    this.make = make;
  }
  value(): unknown {
    return this.make();
  }
}

export interface Finished {
  id: string;
  name: string;
  parent: string | null;
  input: { kind: string; input: unknown };
  effects: unknown[];
  outcome: RawOutcome;
  incomplete: string | null;
  /** When the operation ran, on the span clock of `mode.ts`. */
  span: { start_us: number; end_us: number };
  /** The bytes of a body made with `deferredBody`. */
  request: Buffer;
  response: Buffer;
}

interface Kept {
  finished: Finished;
  size: number;
}

interface Limits {
  prefix_operations: number;
  prefix_bytes: number;
  capture_wait_ms: number;
  not_sampled: string;
}

// Read at first use: importing the SDK must work without the addon.
let limitsRead: Limits | undefined;
const limits = (): Limits => (limitsRead ??= JSON.parse(native.limits()) as Limits);

let startup: Finished | null = null;
const ring: Kept[] = [];
let ringBytes = 0;
/** Open operations without a parent. A count keeps the hot path cheap. */
let open = 0;

/** A capture whose target ended while other operations were open. Those that
 * started before the target ended join its prefix when they end, until the
 * time limit. Children keep their handling: only the ring has them. */
interface Pending {
  startup: Finished;
  earlier: Kept[];
  bytes: number;
  target: Finished;
  waiting: number;
  timer?: ReturnType<typeof setTimeout>;
}

const pending: Pending[] = [];

/** Record mode: an operation without a parent started. */
export function opened(): void {
  open += 1;
}

/** The encoded size of an operation, estimated without encoding it. */
function estimate(finished: Finished): number {
  return 512 + finished.request.length + finished.response.length + finished.effects.length * 256;
}

/** Appends to a ring within the prefix limits. Returns its new byte count. */
function keep(list: Kept[], bytes: number, finished: Finished): number {
  const size = estimate(finished);
  list.push({ finished, size });
  bytes += size;
  while (list.length > limits().prefix_operations || bytes > limits().prefix_bytes) {
    const removed = list.shift();
    if (!removed) break;
    bytes -= removed.size;
  }
  return bytes;
}

export function finishedStartup(): Finished | null {
  return startup;
}

export function finish(finished: Finished): void {
  if (finished.id === "startup") {
    startup = finished;
    return;
  }
  if (finished.parent === null) {
    open = Math.max(0, open - 1);
    if (pending.length > 0) join(finished);
  }
  const { status, error } = finished.outcome;
  // A failure is captured whatever its path, so only a success needs shapes.
  const shapes = status < 500 && !error ? pathShapes(finished.effects) : "";
  if (startup && native.shouldCapture(finished.name, status, error ? JSON.stringify(error) : null, shapes)) {
    if (open === 0) sendCapture(startup, ring.map((kept) => kept.finished), finished);
    else wait({ startup, earlier: ring.slice(), bytes: ringBytes, target: finished, waiting: open });
  }
  ringBytes = keep(ring, ringBytes, finished);
}

/** Sends the capture of a failed request that `[record] sample` left out:
 * the startup operation and the request alone, with no prefix, marked
 * incomplete. The engine allowed it first (`allowUnsampled`). */
export function captureUnsampled(target: Omit<Finished, "incomplete">): void {
  if (startup) sendCapture(startup, [], { ...target, incomplete: limits().not_sampled });
}

function wait(capture: Pending): void {
  capture.timer = real.setTimeout(() => guarded(() => settle(capture)), limits().capture_wait_ms);
  // The wait must not keep a process alive that would exit.
  capture.timer.unref();
  pending.push(capture);
}

function join(finished: Finished): void {
  for (const capture of pending.slice()) {
    if (finished.span.start_us > capture.target.span.end_us) continue;
    capture.bytes = keep(capture.earlier, capture.bytes, finished);
    capture.waiting -= 1;
    if (capture.waiting <= 0) settle(capture);
  }
}

function settle(capture: Pending, now = false): void {
  const index = pending.indexOf(capture);
  if (index < 0) return;
  pending.splice(index, 1);
  real.clearTimeout(capture.timer);
  sendCapture(capture.startup, capture.earlier.map((kept) => kept.finished), capture.target, now);
}

/** Captures being encoded over several turns: each entry ends its encoding
 * now. Shutdown must reach them, or a capture of the last request is lost. */
const encoding = new Set<() => void>();

/** Shutdown: encodes every waiting capture, and the rest of each capture
 * being encoded, now, and sends them (decision 217). */
export function settleAll(): void {
  for (const capture of pending.slice()) settle(capture, true);
  for (const finishNow of [...encoding]) finishNow();
}

// The same SQL text comes back on most requests, so its shape is kept.
const SQL_SHAPES = new Map<string, string>();
const SQL_SHAPE_CACHE = 512;
const SQL_SHAPE_CHARS = 4_096;
// Rust's `char::is_whitespace`: JavaScript's `\s` also matches U+FEFF and
// misses U+0085, and the shape must match the engine's byte for byte.
const WHITESPACE = /[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/g;
const LOWER = /[a-z]+/g;

function asciiUpper(text: string): string {
  return text.replace(LOWER, (letters) => letters.toUpperCase());
}

function collapseWhitespace(text: string): string {
  const spaced = text.replace(WHITESPACE, " ");
  const start = spaced.startsWith(" ") ? 1 : 0;
  const end = spaced.length > start && spaced.endsWith(" ") ? spaced.length - 1 : spaced.length;
  return spaced.slice(start, end);
}

function databaseShape(sql: string): string {
  const cached = SQL_SHAPES.get(sql);
  if (cached !== undefined) return cached;
  const shape = `database ${collapseWhitespace(sql)}`;
  if (sql.length <= SQL_SHAPE_CHARS) {
    if (SQL_SHAPES.size >= SQL_SHAPE_CACHE) SQL_SHAPES.clear();
    SQL_SHAPES.set(sql, shape);
  }
  return shape;
}

function httpShape(method: string, url: string): string {
  const query = url.search(/[?#]/);
  const base = query < 0 ? url : url.slice(0, query);
  const scheme = base.indexOf("://");
  let hostEnd = 0;
  if (scheme >= 0) {
    const slash = base.indexOf("/", scheme + 3);
    hostEnd = slash < 0 ? base.length : slash;
  }
  const path = base.slice(hostEnd).split("/").map((part) => (/[0-9]/.test(part) ? "*" : part));
  return `http ${asciiUpper(method)} ${base.slice(0, hostEnd)}${path.join("/")}`;
}

/** The call without its values, as `Call::shape` in the engine builds it. */
export function callShape(kind: string, call: Record<string, unknown>): string {
  switch (kind) {
    case "database":
      return databaseShape(String(call.sql));
    case "http":
      return httpShape(String(call.method), String(call.url));
    case "cache":
      return `cache ${asciiUpper(String(call.command))}`;
    case "env":
      return `env ${String(call.name)}`;
    case "crypto":
      return `crypto ${String(call.op)}`;
    default:
      return kind;
  }
}

/** The path of an operation for the engine: one call shape per line. */
export function pathShapes(effects: unknown[]): string {
  let shapes = "";
  for (let index = 0; index < effects.length; index += 1) {
    const effect = effects[index] as { kind: string; call: Record<string, unknown> };
    shapes += index === 0 ? callShape(effect.kind, effect.call) : `\n${callShape(effect.kind, effect.call)}`;
  }
  return shapes;
}

/** Encodes a capture one operation per event-loop turn, then sends it. A
 * capture can hold 64 earlier operations; encoding them in one turn would
 * stall every request queued behind it. At shutdown (`now`) it is one turn. */
function sendCapture(first: Finished, earlier: Finished[], target: Finished, now = false): void {
  const parts: string[] = [];
  const queue = [first, ...earlier, target];
  const step = (all: boolean): void => {
    if (!encoding.has(finishNow)) return;
    let more = false;
    try {
      do {
        const next = queue.shift();
        if (!next) break;
        parts.push(JSON.stringify(encode(next)));
      } while (all);
      more = queue.length > 0;
      if (more) {
        setImmediate(() => step(false));
        return;
      }
      const [startupJson, ...rest] = parts;
      const targetJson = rest.pop();
      native.recordCapture(`{"startup":${startupJson},"earlier":[${rest.join(",")}],"target":${targetJson}}`);
    } catch {
      // The capture is lost; the app is not affected.
    } finally {
      if (!more) encoding.delete(finishNow);
    }
  };
  const finishNow = (): void => step(true);
  encoding.add(finishNow);
  if (now) finishNow();
  else setImmediate(() => step(false));
}

function inline(body: RawBody, bytes: Buffer): RawBody {
  return body.raw === null ? { raw: bytes.toString("base64"), content_type: body.content_type } : body;
}

function encode(finished: Finished): unknown {
  const input = finished.input.input as { body?: RawBody } | null;
  const encodedInput =
    input?.body !== undefined ? { ...finished.input, input: { ...input, body: inline(input.body, finished.request) } } : finished.input;
  const effects = finished.effects.map((effect) => {
    const result = (effect as { result: { ok?: unknown } }).result;
    return result.ok instanceof Lazy ? { ...(effect as object), result: { ok: result.ok.value() } } : effect;
  });
  return {
    id: finished.id,
    name: finished.name,
    parent: finished.parent,
    input: encodedInput,
    effects,
    outcome: { ...finished.outcome, body: inline(finished.outcome.body, finished.response) },
    incomplete: finished.incomplete,
    span: finished.span,
  };
}
