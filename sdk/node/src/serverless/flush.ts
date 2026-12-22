import { type Config, type Inbound, type Seen, capture, readConfig } from '../edge/capture.ts';
import type { CaptureOptions, Sink } from '../edge/capture.ts';
import type { Capture } from '../edge/capsule.ts';
import type { Op } from '../edge/ops.ts';
import { errorIdentity } from '../core.ts';

/** Enough for a cold start on a 128 MB function, where the upload takes more than 2 s. */
export const DEFAULT_TIMEOUT_SECS = 5;
/** The longest delay of a Node timer. */
const MAX_TIMER_MS = 2 ** 31 - 1;

export interface ServerlessOptions extends CaptureOptions {
  /** The longest time that a failed invocation waits for its capture and upload. Default 5. */
  timeoutSecs?: number;
  /** Exact request paths that are never captured. */
  ignorePaths?: string[];
}

export const config = (o: CaptureOptions): Config | undefined => readConfig(process.env, o);
export const isIgnored = (o: ServerlessOptions, target: string): boolean =>
  (o.ignorePaths ?? []).includes(target.split('?')[0] ?? '');

/** The identity of what a handler threw. It never throws, so the app's own error stays. */
export function identityOf(error: { cause: unknown } | undefined): Capture['outcome']['error'] {
  if (!error) return null;
  try {
    return errorIdentity(error.cause);
  } catch {
    return { kind: typeof error.cause, message: '', frame: null };
  }
}

/** Waits for `work`, but at most `ms`. */
export async function within(work: Promise<unknown>, ms: number): Promise<void> {
  let timer: NodeJS.Timeout | undefined;
  await Promise.race([work, new Promise((r) => { timer = setTimeout(r, ms); })]);
  clearTimeout(timer);
}

/** Uploads the capture of a failed op, and gives up when the time is over. One limit covers the
 *  redaction and all the calls, so nothing is left to run when the platform freezes the process. */
export async function flush(op: Op, cfg: Config, o: ServerlessOptions, seen: Seen,
  outcome: Capture['outcome'], inbound: () => Inbound | undefined, maxMs = Infinity): Promise<void> {
  // `AbortSignal.timeout` throws on a fraction and on a value that is too large.
  const ms = Math.floor(Math.min((o.timeoutSecs ?? DEFAULT_TIMEOUT_SECS) * 1000, maxMs, MAX_TIMER_MS));
  if (!(ms > 0)) return;
  const until = performance.now() + ms;
  const limit = AbortSignal.timeout(ms);
  const sink: Sink = { config: cfg, opts: o, seen, signal: () => limit, until };
  const work = capture(op, sink, outcome, inbound);
  await within(work, Math.max(0, until - performance.now()));
}
