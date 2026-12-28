import util from 'node:util';
import { shared } from './hooks.ts';

// Loggers and database drivers keep the real clock and real random bytes. Their reads differ
// between a warm process and a replay, so a tape of them would shift the reads of the app.
const KEEP_REAL = new Set(['pg', 'pg-pool', 'pg-protocol', 'pg-cursor', 'pg-query-stream',
  'postgres', 'mysql', 'mysql2', 'mongodb', 'redis', 'ioredis', 'tedious', 'mssql', 'pino',
  'winston', 'logform', 'bunyan', 'log4js', 'debug', 'morgan', 'tarn', 'sequelize-pool']);
const KEEP_REAL_SCOPE = '@redis';
// KafkaJS keeps the real clock too, so that its request timeout compares two real times. It is apart
// from the list, because older captures hold a tick for each of its reads.
const KAFKAJS = 'kafkajs';
const MAX_CACHED_SCRIPTS = 1_000;
const SITES = { sourceMap: false };
/** Who reads the clock or the random source: the app, a driver, or KafkaJS. */
export type Caller = 'app' | 'real' | 'kafkajs';
const known = new Map<string, Caller>();
/** True when KafkaJS made a read in an operation of this process. */
export const kafkajs = shared('reproit.kafkajs', () => ({ seen: false }));

// A bundled app has no package paths, so its drivers count as app code.
function classify(script: string): Caller {
  if (script.startsWith('node:')) return 'real';
  const file = script.replaceAll('\\', '/');
  const at = file.lastIndexOf('/node_modules/');
  if (at < 0) return 'app';
  const [first = ''] = file.slice(at + '/node_modules/'.length).split('/');
  if (first === KAFKAJS) return 'kafkajs';
  return first === KEEP_REAL_SCOPE || KEEP_REAL.has(first) ? 'real' : 'app';
}

// Node wraps the function of the app here: `promisify` and `deprecate` in `node:internal/util`, and
// `getRandomValues` of `node:crypto`, which calls the hooked Web Crypto method.
const isWrapper = ({ scriptName, functionName }: util.CallSiteObject): boolean =>
  scriptName === 'node:internal/util'
  || (scriptName === 'node:crypto' && functionName === 'getRandomValues');

/**
 * The direct caller of a hooked function: a logger, a driver, or Node itself is `real`. Only a hook
 * may call this, directly, because the caller is found by its place in the stack.
 */
export function callerKind(): Caller {
  // This function, the hook, and the caller. Each more frame costs time, so only a wrapper of Node
  // makes this look further. `getCallSites` runs no code of the app.
  let [, , caller] = util.getCallSites(3, SITES);
  if (caller && isWrapper(caller)) {
    caller = util.getCallSites(5, SITES).slice(2).find((site) => !isWrapper(site));
  }
  if (!caller) return 'app';
  let kind = known.get(caller.scriptName);
  if (kind === undefined) {
    kind = classify(caller.scriptName);
    if (known.size < MAX_CACHED_SCRIPTS) known.set(caller.scriptName, kind);
  }
  if (kind === 'kafkajs') kafkajs.seen = true;
  return kind;
}
