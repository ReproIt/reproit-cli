// In-process capture for AWS Lambda and Vercel Functions on Node.js: no `reproit proxy`. It adds
// Postgres, Redis, and `node:http` to the edge core, and uploads before the process can freeze.
import * as shim from '../context.ts';
import { setHost } from '../edge/ops.ts';

// Under `reproit`, the hooks of this module must reach the shim that talks to it.
if (process.env['REPROIT_CONTROL']) {
  const { recordValue, verifyAuth, captureNow } = shim;
  setHost({ replaying: process.env['REPROIT_MODE'] === 'replay', recordValue, verifyAuth, captureNow });
}

export { assert, captureNow, recordValue, unreachable, verifyAuth } from '../edge/ops.ts';
export { withLambda, type LambdaHandler, type LambdaOptions } from './lambda.ts';
export { withVercel } from './vercel.ts';
export { instrumentPg } from './pg.ts';
export { instrumentRedis } from './redis.ts';
export type { ServerlessOptions } from './flush.ts';
