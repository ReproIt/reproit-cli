import util from 'node:util';

// Loggers and database drivers keep the real clock and real random bytes. Their reads differ
// between a warm process and a replay, so a tape of them would shift the reads of the app.
const KEEP_REAL = new Set(['pg', 'pg-pool', 'pg-protocol', 'pg-cursor', 'pg-query-stream',
  'postgres', 'mysql', 'mysql2', 'mongodb', 'redis', 'ioredis', 'tedious', 'mssql', 'pino',
  'winston', 'logform', 'bunyan', 'log4js', 'debug', 'morgan', 'tarn']);
const KEEP_REAL_SCOPE = '@redis';
const MAX_CACHED_SCRIPTS = 1_000;
const SITES = { sourceMap: false };
const known = new Map<string, boolean>();

// A bundled app has no package paths, so its drivers count as app code.
function classify(script: string): boolean {
  if (script.startsWith('node:')) return true;
  const file = script.replaceAll('\\', '/');
  const at = file.lastIndexOf('/node_modules/');
  if (at < 0) return false;
  const [first = ''] = file.slice(at + '/node_modules/'.length).split('/');
  return first === KEEP_REAL_SCOPE || KEEP_REAL.has(first);
}

// Node wraps the function of the app here: `promisify` and `deprecate` in `node:internal/util`, and
// `getRandomValues` of `node:crypto`, which calls the hooked Web Crypto method.
const isWrapper = ({ scriptName, functionName }: util.CallSiteObject): boolean =>
  scriptName === 'node:internal/util'
  || (scriptName === 'node:crypto' && functionName === 'getRandomValues');

/**
 * True when the direct caller of a hooked function is a logger, a driver, or Node itself. Only a
 * hook may call this, directly, because the caller is found by its place in the stack.
 */
export function callerKeepsReal(): boolean {
  // This function, the hook, and the caller. Each more frame costs time, so only a wrapper of Node
  // makes this look further. `getCallSites` runs no code of the app.
  let [, , caller] = util.getCallSites(3, SITES);
  if (caller && isWrapper(caller)) {
    caller = util.getCallSites(5, SITES).slice(2).find((site) => !isWrapper(site));
  }
  if (!caller) return false;
  let keep = known.get(caller.scriptName);
  if (keep === undefined) {
    keep = classify(caller.scriptName);
    if (known.size < MAX_CACHED_SCRIPTS) known.set(caller.scriptName, keep);
  }
  return keep;
}
