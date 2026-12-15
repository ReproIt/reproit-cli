import { als } from './context.ts';
import { begin, finish, install, newId, PASS, validId, type Begin, type Ids } from './core.ts';

let replayClaimed = false;

function jobBegin(name: string, payload: unknown): Promise<Begin> {
  // A payload that is not JSON runs without Repro It. A throw here does that in `runOp`.
  const text = JSON.stringify(payload) as string | undefined;
  if (typeof text !== 'string') return Promise.resolve(PASS);
  if (process.env['REPROIT_MODE'] === 'replay') {
    // Only the first call with the replayed job name is the replayed op.
    if (replayClaimed || process.env['REPROIT_REPLAY_JOB'] !== name) return Promise.resolve(PASS);
    replayClaimed = true;
  }
  const outer = als.getStore();
  const ids: Ids = (mode) => {
    const op = mode === 'replay' ? validId(process.env['REPROIT_REPLAY_OP']) : newId(8);
    return op === undefined ? null : { op, trace: outer?.trace ?? newId(16), parent: outer?.op };
  };
  const req = { method: 'JOB', target: `/${name}`, headers: [], body: Buffer.from(text) };
  return begin(req, ids);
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
  let b: Begin = PASS;
  try {
    if (install()) b = await jobBegin(name, payload);
  } catch {
    // Fail open: run the job as if Repro It were absent.
  }
  if (b.kind === 'fail') throw new Error('reproit: replay ticks unavailable');
  if (b.kind === 'pass') return await fn(payload);
  const { ctx, payload: recorded } = b;
  try {
    // A recorded payload that is not JSON fails the replayed job, as a throw from `fn` does.
    const input = recorded === undefined ? payload : (JSON.parse(recorded) as P);
    const out = await als.run(ctx, () => fn(input));
    finish(ctx, 200, undefined);
    return out;
  } catch (err) {
    finish(ctx, 500, err);
    throw err;
  }
}
