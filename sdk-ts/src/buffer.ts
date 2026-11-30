// The record-mode buffer for Node.js. Finished operations stay here as
// JavaScript objects, in a ring bounded by the engine's limits. The engine
// decides which operation is captured (its sampler and rate limits); only
// then are the startup operation, the ring, and the target encoded and
// handed to the engine, which assembles, redacts, and uploads the capture.
// A request that is not captured is never encoded: each encoding costs the
// event loop more than the request's own hooks.

import { native, type RawBody, type RawOutcome } from "./engine.ts";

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
  /** The bytes of a body made with `deferredBody`. */
  request: Buffer;
  response: Buffer;
}

interface Kept {
  finished: Finished;
  size: number;
}

const limits = JSON.parse(native.limits()) as { prefix_operations: number; prefix_bytes: number };

let startup: Finished | null = null;
const ring: Kept[] = [];
let ringBytes = 0;

/** The encoded size of an operation, estimated without encoding it. */
function estimate(finished: Finished): number {
  return 512 + finished.request.length + finished.response.length + finished.effects.length * 256;
}

export function finish(finished: Finished): void {
  if (finished.id === "startup") {
    startup = finished;
    return;
  }
  const { status, error } = finished.outcome;
  if (startup && native.shouldCapture(finished.name, status, error ? JSON.stringify(error) : null)) {
    sendCapture(startup, ring.map((kept) => kept.finished), finished);
  }
  const size = estimate(finished);
  ring.push({ finished, size });
  ringBytes += size;
  while (ring.length > limits.prefix_operations || ringBytes > limits.prefix_bytes) {
    const removed = ring.shift();
    if (!removed) break;
    ringBytes -= removed.size;
  }
}

/** Encodes a capture one operation per event-loop turn, then sends it. A
 * capture can hold 64 earlier operations; encoding them in one turn would
 * stall every request queued behind it. */
function sendCapture(first: Finished, earlier: Finished[], target: Finished): void {
  const parts: string[] = [];
  const queue = [first, ...earlier, target];
  const step = (): void => {
    try {
      const next = queue.shift();
      if (next) {
        parts.push(JSON.stringify(encode(next)));
        setImmediate(step);
        return;
      }
      const [startupJson, ...rest] = parts;
      const targetJson = rest.pop();
      native.recordCapture(`{"startup":${startupJson},"earlier":[${rest.join(",")}],"target":${targetJson}}`);
    } catch {
      // The capture is lost; the app is not affected.
    }
  };
  setImmediate(step);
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
  };
}
