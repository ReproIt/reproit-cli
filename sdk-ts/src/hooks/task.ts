// Jobs and tasks. A job is one queue message handled as a `job` operation.
// The enqueuing operation wraps the payload with `envelope`, so the job
// knows its parent and gets an ID replay can derive. In replay the queue is
// not read: the CLI runs each recorded job through the registered handler.
//
// A task needs no hook in Node.js: AsyncLocalStorage carries the operation
// into every promise and callback the operation starts.

import { EMPTY_BODY, type RawOutcome } from "../engine.ts";
import { beginOperation, current, currentMode, finishOperation, newContext, nextHttpId, noteError, type OpContext, operations } from "../mode.ts";

type Handler = (payload: unknown) => Promise<void>;

const handlers = new Map<string, Handler>();

/** Registers the handler for a job name. The worker loop and replay both run
 * jobs through it. */
export function register(name: string, handler: Handler): void {
  handlers.set(name, handler);
}

/** Wraps a job payload for the queue. Call it in the operation that
 * enqueues the job, so the job records that operation as its parent. */
export function envelope(name: string, payload: unknown): { job: string; id: string | null; parent: string | null; payload: unknown } {
  const context = current();
  if (!context) return { job: name, id: null, parent: null, payload };
  const id = `${context.id}/j${context.jobs}`;
  context.jobs += 1;
  return { job: name, id, parent: context.id, payload };
}

/** Runs a queue consumer loop. In replay the loop does not run, because the
 * CLI runs each recorded job. */
export function spawnWorker(worker: () => Promise<void>): void {
  if (currentMode() !== "replay") void worker();
}

/** Handles one message from the queue as a `job` operation. */
export async function dispatch(message: string): Promise<void> {
  const parsed = JSON.parse(message) as { job?: string; id?: string | null; parent?: string | null; payload?: unknown };
  const name = parsed.job ?? "job";
  const context = newContext(parsed.id ?? nextHttpId(), name, parsed.parent ?? null);
  beginOperation(context, { kind: "job", input: { message: parsed.payload ?? null } });
  const { outcome } = await runJob(context, name, parsed.payload ?? null);
  if (currentMode() === "record") finishOperation(context, { kind: "job", input: { message: parsed.payload ?? null } }, outcome);
  if (outcome.status >= 500) throw new Error(`job ${name} failed`);
}

/** Runs the registered handler inside the job's operation. Replay calls it
 * for each recorded job. */
export async function runJob(context: OpContext, name: string, payload: unknown): Promise<{ outcome: RawOutcome; handled: boolean }> {
  const handler = handlers.get(name);
  if (!handler) {
    const error = { error_type: "job_error", frame: "", route: name, message: `no handler is registered for job ${name}` };
    // Like a removed route: replay reports the job as stale.
    return { outcome: { status: 404, headers: [], body: EMPTY_BODY, error }, handled: false };
  }
  try {
    await operations.run(context, () => handler(payload));
  } catch (error) {
    noteError(context, error);
  }
  const status = context.failure ? 500 : 200;
  // A job that logs an error and returns still fails (decision 86).
  return { outcome: { status, headers: [], body: EMPTY_BODY, error: context.failure ?? context.logged }, handled: true };
}
