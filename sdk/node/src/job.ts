import { als } from './context.ts';
import { attempt, shared } from './hooks.ts';
import { addChunk, begin, finish, flushed, install, MAX_BODY_BYTES, newId, NO_REPLAY, PASS, validId, type Begin,
  type Ids } from './core.ts';

/** What the queue says about a message, such as its ID and attempt. */
export type JobMetadata = Record<string, string>;
export type JobHandler<P, R> = (payload: P, metadata: JobMetadata) => R | Promise<R>;
/** Runs one job. Metadata values become strings, and `null` or `undefined` ones are left out. */
export type ReproitJob<P, R> =
  (payload: P, metadata?: Record<string, unknown>) => Promise<Awaited<R>>;

const jobs = shared('reproit.jobs', () => ({
  handlers: new Map<string, JobHandler<unknown, unknown>>(),
  replayClaimed: false,
}));
const { handlers } = jobs;

const replayName = (): string | undefined =>
  process.env['REPROIT_MODE'] === 'replay' ? process.env['REPROIT_REPLAY_JOB'] : undefined;

/** The payload as JSON, or undefined when it has no JSON form. */
function jobText(payload: unknown): string | undefined {
  try {
    return JSON.stringify(payload) as string | undefined;
  } catch {
    return undefined;
  }
}

function jobBegin(name: string, payload: unknown, metadata: JobMetadata): Promise<Begin> {
  const text = jobText(payload);
  const headers = Object.entries(metadata);
  const size = Buffer.byteLength(text ?? '') + Buffer.byteLength(headers.flat().join(''));
  const skip = typeof text !== 'string' ? 'unreadable' : size > MAX_BODY_BYTES ? 'too_large' : undefined;
  const outer = als.getStore();
  // The op around a job that cannot be recorded keeps its calls.
  if (skip && outer) return Promise.resolve(PASS);
  if (process.env['REPROIT_MODE'] === 'replay') {
    // Only the first call with the replayed job name is the replayed op.
    if (jobs.replayClaimed || replayName() !== name) return Promise.resolve(PASS);
    jobs.replayClaimed = true;
  }
  const ids: Ids = (mode) => {
    const op = mode === 'replay' ? validId(process.env['REPROIT_REPLAY_OP']) : newId(8);
    return op === undefined ? null : { op, trace: outer?.trace ?? newId(16), parent: outer?.op };
  };
  return begin({ method: 'JOB', target: `/${name}`, headers, body: skip ?? Buffer.from(text!) }, ids);
}

/** A value with no string form is left out, like `null`. */
function strings(metadata: Record<string, unknown>): JobMetadata {
  const text = (v: unknown): string | undefined => attempt(() => String(v), undefined);
  return Object.fromEntries(Object.entries(metadata).flatMap(([k, v]): [string, string][] => {
    const s = v === undefined || v === null ? undefined : text(v);
    return s === undefined ? [] : [[k, s]];
  }));
}

/** `result` returns or throws what the job did. `ended` settles when the engine has the outcome. */
interface Run<R> { result: () => Awaited<R>; ended?: Promise<unknown> | undefined }

async function run<P, R>(name: string, payload: P, metadata: Record<string, unknown>,
  fn: JobHandler<P, R>): Promise<Run<R>> {
  let b: Begin = PASS;
  let meta: JobMetadata = {};
  try {
    meta = strings(metadata);
    if (install()) b = await jobBegin(name, payload, meta);
  } catch {
    // Fail open: run the job as if Repro It were absent.
  }
  if (b.kind === 'fail') throw new Error(NO_REPLAY);
  const settle = async (): Promise<Awaited<R>> => await fn(payload, meta);
  if (b.kind === 'pass') {
    const out = await settle();
    return { result: () => out };
  }
  const { ctx, payload: recorded, metadata: pairs } = b;
  try {
    // A recorded payload that is not JSON fails the replayed job, as a throw from `fn` does.
    if (recorded !== undefined) payload = JSON.parse(recorded) as P;
    if (pairs) meta = Object.fromEntries(pairs);
    const out = await als.run(ctx, settle);
    try {
      if (ctx.resp) addChunk(ctx, Buffer.from(JSON.stringify(out) as string | undefined ?? 'null'));
    } catch {
      ctx.resp = undefined; // A result that is not JSON is not recorded.
    }
    const ended = finish(ctx, 200, undefined);
    await flushed();
    return { result: () => out, ended };
  } catch (err) {
    ctx.resp = undefined;
    const ended = finish(ctx, 500, err);
    await flushed();
    return { result: () => { throw err; }, ended };
  }
}

/**
 * Runs a job (a queue message, a cron run, a webhook consumer) as one operation. It returns what
 * `fn` returns and rethrows what `fn` throws. In replay, `fn` gets the recorded payload.
 */
export async function runOp<P, R>(
  name: string,
  payload: P,
  fn: (payload: P) => R | Promise<R>,
): Promise<Awaited<R>> {
  return (await run(name, payload, {}, fn)).result();
}

/**
 * Registers `handler` under `name` and returns the function that runs it as one operation. Give
 * that function to the queue library. The last handler of a name wins.
 */
export function withReproitJob<P, R>(name: string, handler: JobHandler<P, R>): ReproitJob<P, R> {
  handlers.set(name, handler as JobHandler<unknown, unknown>);
  return async (payload: P, metadata: Record<string, unknown> = {}): Promise<Awaited<R>> =>
    (await run<P, R>(name, payload, metadata, handler)).result();
}

/** Runs the job registered under `name`. */
export async function runJob(name: string, payload: unknown,
  metadata: Record<string, unknown> = {}): Promise<unknown> {
  const handler = handlers.get(name);
  if (!handler) throw new Error(`reproit: no job is registered as ${JSON.stringify(name)}`);
  return (await run(name, payload, metadata, handler)).result();
}

/**
 * In the replay of a registered job, runs it once with the recorded payload and ends the process.
 * Otherwise it does nothing. Await it after the jobs are registered and before the consumer
 * starts, because a queue has nothing to deliver offline.
 */
export async function replayJobs(): Promise<void> {
  const name = replayName();
  const handler = name === undefined ? undefined : handlers.get(name);
  if (name === undefined || !handler || jobs.replayClaimed || !install()) return;
  try {
    // The engine judges the outcome, so a job that fails is a finished replay too.
    await (await run(name, null, {}, handler)).ended;
  } catch (err) {
    console.error(err);
    process.exit(1);
  }
  process.exit(0);
}
