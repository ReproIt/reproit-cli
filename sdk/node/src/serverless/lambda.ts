import { attempt } from '../hooks.ts';
import type { Inbound, Seen } from '../edge/capture.ts';
import { beginOp } from '../edge/capture.ts';
import { type Op, captureNow, enter, getHost, leave } from '../edge/ops.ts';
import { type LambdaEvent, isHttpEvent, requestOf, savedEvent } from './event.ts';
import { type ServerlessOptions, config, flush, identityOf, isIgnored } from './flush.ts';
import { recordNodeHttp } from './http.ts';

/** Time kept for the response after an upload that used all of its own time. */
const RESERVE_MS = 500;
const CONTEXT_FIELDS = ['awsRequestId', 'functionName', 'functionVersion', 'invokedFunctionArn',
  'memoryLimitInMB', 'logGroupName', 'logStreamName'];
export const EVENT_VALUE = 'lambda:event';
export const CONTEXT_VALUE = 'lambda:context';

export interface LambdaOptions extends ServerlessOptions {
  /** The job name of an event that is no HTTP request. Default: the function name. */
  jobName?: string;
}
type LambdaContext = object & { getRemainingTimeInMillis?: () => number };
export type LambdaHandler<E, C, R> = (event: E, context: C) => R | Promise<R>;

const isObject = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null;

/** The HTTP status of a result. API Gateway answers 200 for a result with no `statusCode`. */
export function statusOf(result: unknown): number {
  const status = isObject(result) ? Number(result['statusCode'] ?? 200) : 200;
  return Number.isInteger(status) && status >= 100 && status <= 599 ? status : 500;
}

/** A batch response that reports failed messages is a failure, although nothing was thrown. */
function checkBatch(result: unknown): void {
  const failed = isObject(result) ? result['batchItemFailures'] : undefined;
  if (Array.isArray(failed) && failed.length) captureNow('the batch response reports failed items');
}

function inboundOf(event: unknown, name: string): Inbound {
  if (isHttpEvent(event)) return { request: requestOf(event) };
  return {
    request: { method: 'JOB', target: `/${name}`, headers: [], body: { text: '' } },
    job: { name, payload: { text: JSON.stringify(event ?? null) } },
  };
}

async function begin(event: unknown, context: LambdaContext, inbound: Inbound, o: LambdaOptions): Promise<Op> {
  recordNodeHttp();
  const op = await beginOp((name) => inbound.request.headers.find(([k]) => k === name)?.[1], o);
  const info = Object.fromEntries(CONTEXT_FIELDS.map((k) => [k, (context as Record<string, unknown>)?.[k]]));
  op.ticks.values[CONTEXT_VALUE] = [structuredClone(info)];
  if (isHttpEvent(event)) op.ticks.values[EVENT_VALUE] = [structuredClone(savedEvent(event as LambdaEvent))];
  return op;
}

/**
 * Wraps an AWS Lambda handler. An HTTP event (API Gateway, Function URL, load balancer) is captured
 * as a request, and every other event (SQS, EventBridge, a direct call) as a job. An invocation
 * fails when it throws, answers 500 or more, reports failed batch items, or calls `captureNow`.
 * The capture is uploaded before the wrapper returns, because Lambda freezes the process then.
 * The result or the error of the handler never changes.
 */
export function withLambda<E, C extends LambdaContext, R>(handler: LambdaHandler<E, C, R>,
  opts: LambdaOptions = {}): (event: E, context: C) => Promise<R> {
  const seen: Seen = new Map();
  const cfg = getHost() ? undefined : config(opts);
  const name = opts.jobName ?? process.env['AWS_LAMBDA_FUNCTION_NAME'] ?? 'lambda';
  const run = async (event: E, context: C) => {
    const result = await handler(event, context);
    attempt(() => { if (!isHttpEvent(event)) checkBatch(result); }, undefined);
    return result;
  };
  if (!cfg) return run;
  return async (event, context) => {
    let op: Op | undefined;
    let inbound: Inbound | undefined;
    try {
      // Read before the handler, which can change the event.
      inbound = inboundOf(event, name);
      if (!isIgnored(opts, inbound.request.target)) op = await begin(event, context, inbound, opts);
    } catch {
      // Fail open: run the handler as if Repro It were absent.
    }
    if (!op || !inbound) return run(event, context);
    const [current, from] = [op, inbound];
    const end = (status: number, error?: { cause: unknown }): Promise<void> | undefined => {
      if (status < 500 && current.reason === undefined) return undefined;
      const left = attempt(() => context?.getRemainingTimeInMillis?.() ?? Infinity, Infinity);
      return flush(current, cfg, opts, seen,
        { status, error: identityOf(error) }, () => from, left - RESERVE_MS);
    };
    let result: R;
    try {
      result = await enter(op, () => run(event, context)).finally(() => leave(current));
    } catch (err) {
      await end(500, { cause: err });
      throw err;
    }
    await end(attempt(() => (isHttpEvent(event) ? statusOf(result) : 200), 500));
    return result;
  };
}
