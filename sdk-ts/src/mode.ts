// The mode is chosen once, at startup, from REPROIT_MODE:
//
// - record (the default): hooks call the real system and the engine records
//   each call. An SDK fault never reaches the app: the capture is dropped.
//   `[record] sample` can leave a request out: its hooks then run as in off
//   mode, and only a failure in it is reported.
// - replay: hooks never call a real system. Each call gets its recorded
//   result from the CLI. A call with no recording stops the replay.
// - off: hooks call the real system and nothing else happens.
//
// This module also holds the operation context (AsyncLocalStorage), the
// helpers every hook uses (effect and effectSync), and the assertion hook.

import { AsyncLocalStorage, AsyncResource } from "node:async_hooks";
import { dirname } from "node:path";
import { fileURLToPath } from "node:url";

import { captureUnsampled, finish, type Finished, finishedStartup, Lazy, opened } from "./buffer.ts";
import { type JournalWriter, openJournal } from "./journal.ts";
import { addonError, type Call, EMPTY_BODY, type ErrorIdentity, isMasked, type Mode, native, type RawOutcome, SDK_VERSION } from "./engine.ts";

export interface OpContext {
  id: string;
  name: string;
  seq: number;
  tasks: number;
  jobs: number;
  failure: ErrorIdentity | null;
  /** The first error-level log from app code in this operation. */
  logged: ErrorIdentity | null;
  handled: boolean;
  /** Set inside a live hooked call, so its internal calls are not recorded. */
  suppressed: boolean;
  parent: string | null;
  /** Record mode: the effects so far, in completion order. The finished
   * operation goes to the engine in one call. */
  effects: unknown[];
  incomplete: string | null;
  /** When the operation started, on the span clock (`nowUs`). */
  startedUs: number;
  /** False for a request that `[record] sample` left out: its hooks run as in
   * off mode, and only a failure is reported. */
  sampled: boolean;
}

export const operations = new AsyncLocalStorage<OpContext>();

/** The SDK's own directory: its frames are never the app's. */
const SDK_ROOT = `${dirname(dirname(fileURLToPath(import.meta.url))).replaceAll("\\", "/")}/`;
/** The directory of the SDK's code (`src` or `dist`), hooks included. */
const SDK_CODE = `${dirname(fileURLToPath(import.meta.url)).replaceAll("\\", "/")}/`;

let mode: Mode = "off";
let journalWriter: JournalWriter | null = null;
/** Journaled operations with no end record, and whether a fatal error was
 * journaled: either keeps the journal after a clean exit. */
const unfinished = new Set<unknown>();
let fatalJournaled = false;
let startup: OpContext | null = null;
let startupDone = false;
let nextHttp = 0;
/** Why every capture is incomplete: a hooked library that drifted. */
let drifted: string | null = null;

/** Seeded replay (decision 94): the seeded SQL server, Postgres or MySQL
 * (decision 227), and its database. */
export interface SeededSql {
  sqlSystem: "postgres" | "mysql";
  database: string;
}

/** The seeded stores, read once at startup, because in replay the env hook
 * answers every later read from the recording. The CLI starts only the
 * stores that the capture used, so each part can be null or false. The app
 * gets no address: each driver connects to its bridge (decision 338). */
export interface Seeded {
  sql: SeededSql | null;
  redis: boolean;
  mongodb: boolean;
}

type Store = "postgres" | "mysql" | "redis" | "mongodb";
const STORES: readonly string[] = ["postgres", "mysql", "redis", "mongodb"] satisfies Store[];

/** Where a driver of a seeded store connects: the bridge of the engine in
 * this process, started on first use. A Unix socket on Linux and macOS (for
 * Postgres `.s.PGSQL.5432` in its own folder), a loopback port on Windows. */
export type SeededAddress = { path: string } | { host: string; port: number };

let seededTargets: Seeded | null = null;

/** The span clock (decision 93): microseconds on a monotonic clock. `init`
 * moves its origin to that of the engine, so the journal reader can compare
 * a span with the last alive time (decision 328). */
let SPAN_BASE = process.hrtime.bigint();

export function nowUs(): number {
  return Number((process.hrtime.bigint() - SPAN_BASE) / 1000n);
}

/** Real sources, saved before the hooks replace them. */
export const real = {
  dateNow: Date.now,
  Date,
  setTimeout: globalThis.setTimeout,
  clearTimeout: globalThis.clearTimeout,
  setImmediate: globalThis.setImmediate,
  setInterval: globalThis.setInterval,
};

export function newContext(id: string, name: string, parent: string | null = null, sampled = true): OpContext {
  if (mode === "record" && parent === null && id !== "startup" && sampled) opened();
  return {
    id,
    name,
    seq: 0,
    tasks: 0,
    jobs: 0,
    failure: null,
    logged: null,
    handled: false,
    suppressed: false,
    parent,
    effects: [],
    incomplete: drifted,
    startedUs: nowUs(),
    sampled,
  };
}

export function init(revision: string): Mode {
  if (startup) return mode;
  process.env.REPROIT_NODE_VERSION = process.versions.node;
  if (addonError !== undefined) {
    // Replay fails closed. Elsewhere the app runs, with no hooks, and
    // engine.ts has printed the error.
    if (process.env.REPROIT_MODE === "replay") throw new Error(addonError);
    return mode;
  }
  mode = native.init(revision, SDK_VERSION) as Mode;
  SPAN_BASE = process.hrtime.bigint() - BigInt(Math.round(native.elapsedUs())) * 1000n;
  seededTargets = mode === "replay" ? seededFromEnv() : null;
  startup = newContext("startup", "startup");
  if (mode === "record") {
    guarded(() => (journalWriter = openJournal()));
    if (!journalWriter) pollJournal();
    // A process that exits with code 0 ended cleanly: its journal holds no
    // crash, and it is deleted when nothing in it is unfinished.
    process.once("exit", (code) => {
      guarded(() => journalWriter?.flush(true));
      if (code === 0 && journalWriter) guarded(() => native.finishClean(unfinished.size > 0 || fatalJournaled));
    });
  }
  beginOperation(startup, { kind: "startup", input: {} });
  return mode;
}

/** The seeded stores from the CLI, or null when it seeded none. A SQL server
 * needs its database. A partial or double SQL part is a CLI fault, so then
 * nothing is seeded and every call comes from the recording. */
export function seededFromEnv(env: NodeJS.ProcessEnv = process.env): Seeded | null {
  const stores = (env.REPROIT_SEEDED_STORES ?? "").split(",").filter(Boolean);
  const database = env.REPROIT_SEEDED_DATABASE || null;
  if (stores.some((store) => !STORES.includes(store))) return null;
  const sqlSystems = stores.filter((store): store is SeededSql["sqlSystem"] => store === "postgres" || store === "mysql");
  if (sqlSystems.length > 1 || (sqlSystems.length === 1) !== Boolean(database)) return null;
  const sql: SeededSql | null = sqlSystems[0] && database ? { sqlSystem: sqlSystems[0], database } : null;
  const [redis, mongodb] = [stores.includes("redis"), stores.includes("mongodb")];
  return sql || redis || mongodb ? { sql, redis, mongodb } : null;
}

/** The seeded SQL server when the CLI seeded the SQL system `system`, else null. */
export function seededSql(system: SeededSql["sqlSystem"]): SeededSql | null {
  return seededTargets?.sql?.sqlSystem === system ? seededTargets.sql : null;
}

/** The app's SQL values as the seeded SQL server takes them: a mask in a
 * typed column becomes its stand-in (decision 325), so a cast such as
 * `$1::uuid` takes it. The recorded call keeps the masks. A list and an
 * object of named values are read one level deep. Outside seeded replay
 * the values are the same object. */
export function seededValues<T>(values: T): T {
  if (!seededTargets?.sql) return values;
  const one = (value: unknown): unknown => (typeof value === "string" && isMasked(value) ? (native.seededStandIn(value) ?? value) : value);
  if (Array.isArray(values)) return values.map((value) => (Array.isArray(value) ? value.map(one) : one(value))) as T;
  if (values && typeof values === "object" && Object.getPrototypeOf(values) === Object.prototype) {
    return Object.fromEntries(Object.entries(values).map(([name, value]) => [name, one(value)])) as T;
  }
  return one(values) as T;
}

/** True when the seeded stores serve this call. A capture seeds one SQL
 * system, so a call of the other comes from the recording. A call of a store
 * that the capture did not use comes from the recording too, because the CLI
 * started no server for it. */
function served(call: Call): boolean {
  const system = call.kind === "database" ? call.call.system : null;
  if (system === "mongodb") return seededTargets?.mongodb === true;
  if (system === "postgres" || system === "mysql") return system === seededTargets?.sql?.sqlSystem;
  if (call.kind === "cache") return seededTargets?.redis === true;
  return true;
}

/** True in seeded replay when the CLI runs the seeded Redis or MongoDB. */
export function seededStore(store: "redis" | "mongodb"): boolean {
  return seededTargets?.[store] === true;
}

/** The address of the bridge of `store`. It throws when the bridge cannot
 * start, so the driver fails to connect, as with a server that is down. */
export function seededAddress(store: Store): SeededAddress {
  const text = native.seededAddress(store, SDK_VERSION);
  const port = process.platform === "win32" ? /^127\.0\.0\.1:(\d+)$/.exec(text) : null;
  return port ? { host: "127.0.0.1", port: Number(port[1]) } : { path: text };
}

/** Record mode: appends one record to the crash journal, at the end of this
 * event loop turn at the latest. The engine redacts and seals it. */
function journal(record: { t: string; [field: string]: unknown }): void {
  if (!journalWriter) return;
  if (record.t === "begin") unfinished.add(record.id);
  if (record.t === "end") unfinished.delete(record.id);
  if (record.t === "fatal") fatalJournaled = true;
  try {
    journalWriter.append(record, JSON.stringify(record));
  } catch {
    // The record is lost; the app is not affected.
  }
}

/** How often the SDK looks for a journal that the engine could not create at
 * start (a full disk) and made later on its own thread. Only while there is
 * none, so a request never pays for it. */
const JOURNAL_POLL_MS = 1_000;

function pollJournal(): void {
  const timer = real.setTimeout(() => {
    const done = finishedStartup();
    // Picked up after startup, so the startup operation is written first.
    guarded(() => {
      if (done) journalWriter = openJournal();
    });
    if (!done || !journalWriter) {
      pollJournal();
      return;
    }
    guarded(() => journalFinished(done));
    guarded(() => journalWriter?.endStartup());
  }, JOURNAL_POLL_MS);
  timer.unref();
}

/** Journals an operation that finished before the journal existed. */
function journalFinished(op: Finished): void {
  journal({ t: "begin", id: op.id, name: op.name, parent: op.parent, input: op.input, at_us: op.span.start_us });
  for (const effect of op.effects as (Call & { result: unknown; at_us: number })[]) {
    journal({ t: "effect", id: op.id, call: { kind: effect.kind, call: effect.call }, result: journaled(effect.result), at_us: effect.at_us });
  }
  journal({ t: "end", id: op.id, status: op.outcome.status, error: op.outcome.error, at_us: op.span.end_us });
}

/** Record mode: journals the start of an operation, so a crash during it
 * becomes a capture. An HTTP body is journaled as raw base64. */
export function beginOperation(context: OpContext, input: { kind: string; input: unknown }): void {
  if (mode !== "record") return;
  journal({ t: "begin", id: context.id, name: context.name, parent: context.parent, input, at_us: context.startedUs });
  if (context.incomplete !== null) journal({ t: "incomplete", id: context.id, reason: context.incomplete });
}

/** A hooked library was not patched (drift.ts). The SDK cannot see which
 * operation calls it, so every operation of the process is incomplete,
 * startup included. */
export function noteDrift(reason: string): void {
  drifted = drifted === null ? reason : `${drifted}. ${reason}`;
  if (startup && !startupDone) markIncomplete(startup, reason);
}

/** Record mode: journals an input that is known only later, such as a
 * request body. */
export function journalInput(context: OpContext, input: { kind: string; input: unknown }): void {
  if (mode === "record") journal({ t: "input", id: context.id, name: context.name, input });
}

/** Record mode: journals a fatal error that will end the process. */
export function journalFatal(context: OpContext | undefined, thrown: unknown): void {
  if (mode !== "record") return;
  const error = thrown instanceof Error ? thrown : new Error(String(thrown));
  const identity = {
    error_type: error.name || "Error",
    ...appPlace(error.stack),
    route: context?.name ?? "",
    message: error.message.slice(0, 1000),
  };
  journal({ t: "fatal", id: context?.id ?? null, error: identity });
}

export function currentMode(): Mode {
  return mode;
}

/** Whether this process makes captures now, for a health endpoint: record
 * mode is on with a public key, the journal is open, and the disk can be
 * written. It never throws (decision 242). */
export function capturing(): boolean {
  try {
    return mode === "record" && journalWriter !== null && native.capturing();
  } catch {
    return false;
  }
}

/** The operation of the current async context. Before serving starts, the
 * startup operation; after that, none outside a request or job. */
export function current(): OpContext | undefined {
  return operations.getStore() ?? (startupDone ? undefined : (startup ?? undefined));
}

export function finishStartup(): void {
  if (startupDone || !startup) return;
  startupDone = true;
  if (mode === "record") {
    const outcome: RawOutcome = { status: 200, headers: [], body: EMPTY_BODY, error: startup.failure ?? startup.logged };
    finishOperation(startup, { kind: "startup", input: {} }, outcome);
  }
}

/** Effects one operation may record. */
const EFFECTS_PER_OPERATION = 1024;

/** Calls that can wait: a crash before the result leaves one pending (decision 240). */
const WAITS = new Set(["database", "http", "cache", "timer"]);

/** A call that started and has no result yet (decision 246). A pool hook
 * gives a builder: most calls end before a tick, and need no call built. */
export type Started = { context: OpContext; call: Call | (() => Call); atMs: number; written: boolean };

/** Calls in flight at most. A call beyond it gets no pending record. */
const IN_FLIGHT_CALLS = 4096;
/** As the alive tick of the engine's disk thread. */
const PENDING_TICK_MS = 100;
const inFlight = new Set<Started>();
let pendingTick: ReturnType<typeof setInterval> | null = null;

/** A call started. A tick journals its pending record only when it still
 * waits then, so a call that ends sooner costs no journal record. Pass the
 * result to `recordEffect` or `settled`. */
export function recordPending(context: OpContext, call: Call): Started | undefined {
  if (handed?.context === context && call.kind === "database") {
    const started = handed.started;
    handed = null;
    return started;
  }
  return start(context, call.kind, call);
}

function start(context: OpContext, kind: string, call: Started["call"]): Started | undefined {
  if (!journalWriter || !WAITS.has(kind) || inFlight.size >= IN_FLIGHT_CALLS) return undefined;
  if (!pendingTick) {
    pendingTick = real.setInterval(writePending, PENDING_TICK_MS);
    pendingTick.unref();
  }
  const started = { context, call, atMs: real.dateNow(), written: false };
  inFlight.add(started);
  return started;
}

function callOf(started: Started): Call {
  return typeof started.call === "function" ? started.call() : started.call;
}

/** The call has its result, or ended without one. True when a tick wrote
 * its pending record, which the journal then needs to see ended. */
export function settled(started: Started | undefined): boolean {
  if (!started) return false;
  inFlight.delete(started);
  return started.written;
}

/** The pending record, with the start time, of each call that still waits. */
function writePending(): void {
  for (const started of inFlight) {
    if (started.written) continue;
    started.written = true;
    guarded(() => journal({ t: "pending", id: started.context.id, call: callOf(started), at_ms: started.atMs }));
  }
}

// A statement that first waits for a pool client is pending from the start
// of the wait (decision 240). The pool hook journals its pending record, and
// when the client arrives the statement hook does not journal a second one.
// Both steps are synchronous, so one slot of each is enough.
type PoolStatement = { context: OpContext; started: Started | undefined };
let poolStatement: PoolStatement | null = null;
let handed: PoolStatement | null = null;

/** Record mode: runs `run`, a pool call that waits for a client and then
 * runs a statement on it, which is in flight from the start. `builder` gives
 * the builder of the statement's call, or null for a statement the hook
 * leaves live. */
export function waitForPool<T>(builder: () => (() => Call) | null, run: () => T): T {
  const path = pathOf();
  const call = path.kind === "record" ? builder() : null;
  if (!call || path.kind !== "record") return run();
  poolStatement = { context: path.context, started: start(path.context, "database", call) };
  try {
    return run();
  } finally {
    poolStatement = null;
  }
}

/** The arguments of a pool's client wait. Inside `waitForPool`, its callback
 * settles the pending record on the pool's error, or hands the record to the
 * statement that the callback runs. */
export function poolCallback(args: unknown[]): unknown[] {
  const statement = poolStatement;
  poolStatement = null;
  if (!statement) return args;
  return args.map((arg) => {
    if (typeof arg !== "function") return arg;
    return (error: unknown, ...rest: unknown[]): unknown => {
      // The statement never ran, so neither the journal nor a capture holds an effect (decision 283).
      if (!error) handed = statement;
      else if (statement.started && settled(statement.started)) {
        journal({ t: "settled", id: statement.context.id, call: callOf(statement.started) });
      }
      try {
        return (arg as (...a: unknown[]) => unknown)(error, ...rest);
      } finally {
        handed = null;
      }
    };
  });
}

/** Settles the pending record of a timer cleared before it fired. A cleared
 * timer was not waiting at a crash (decision 240), and neither the journal
 * nor a capture holds an effect for it (decision 283). */
export function journalCleared(started: Started | undefined): void {
  if (!started || !settled(started)) return;
  journal({ t: "settled", id: started.context.id, call: callOf(started) });
}

/** Record mode: adds one finished call to its operation. */
export function recordEffect(context: OpContext, call: Call, result: unknown, started?: Started): void {
  const written = settled(started);
  if (context.effects.length >= EFFECTS_PER_OPERATION) {
    markIncomplete(context, `more than ${EFFECTS_PER_OPERATION} effects`);
    // The call ended. A pending record left open is a call that waits at a crash (trial 33).
    if (written && started) journal({ t: "settled", id: context.id, call: callOf(started) });
    return;
  }
  const at_us = nowUs();
  context.effects.push({ kind: call.kind, call: call.call, result, at_us });
  journal({ t: "effect", id: context.id, call, result: journaled(result), at_us });
}

/** A result as the journal stores it: a lazy one is encoded now. */
function journaled(result: unknown): unknown {
  const wire = result as { ok?: unknown };
  return wire.ok instanceof Lazy ? { ok: wire.ok.value() } : result;
}

export function markIncomplete(context: OpContext, reason: string): void {
  if (!context.sampled) return;
  if (context.incomplete === null) journal({ t: "incomplete", id: context.id, reason });
  context.incomplete ??= reason;
}

const NO_BYTES = Buffer.alloc(0);

/** Record mode: keeps the finished operation in the buffer, which hands it
 * to the engine when the engine captures it. Bodies made with `deferredBody`
 * take their bytes from `request` and `response`. */
export function finishOperation(
  context: OpContext,
  input: { kind: string; input: unknown },
  outcome: RawOutcome,
  request: Buffer = NO_BYTES,
  response: Buffer = NO_BYTES,
): void {
  const endUs = nowUs();
  journal({ t: "end", id: context.id, status: outcome.status, error: outcome.error, at_us: endUs });
  if (context.id === "startup") guarded(() => journalWriter?.endStartup());
  const finished = {
    id: context.id,
    name: context.name,
    parent: context.parent,
    input,
    effects: context.effects,
    outcome,
    incomplete: context.incomplete,
    span: { start_us: context.startedUs, end_us: endUs },
    request,
    response,
  };
  guarded(() => finish(finished));
}

/** Whether a request records in full (`[record] sample`), decided once at
 * its start, before any hook runs. `name` is the route template when the
 * framework knows it at the start, else the method and the path without the
 * query. Outside record mode, and on an engine fault, every request records. */
export function sampleRequest(name: string): boolean {
  if (mode !== "record") return true;
  try {
    return native.sample(name);
  } catch {
    return true;
  }
}

/** Record mode: journals the start of a request that `[record] sample` left
 * out, so a crash during it still gives a capture. The record holds only the
 * ID and the method, which hold no personal data, so it skips redaction. The
 * engine writes the same record for Rust (`Recorder::begin_unsampled`). */
export function beginUnsampled(context: OpContext, method: string): void {
  if (mode !== "record" || !journalWriter) return;
  const token = /^[A-Z]{1,16}$/.test(method) ? method : "OTHER";
  const input = `{"kind":"http","input":{"method":"${token}","path":"","headers":[],"body":{"encoding":"empty"}}}`;
  const at = context.startedUs;
  unfinished.add(context.id);
  const id = JSON.stringify(context.id);
  const json = `{"t":"begin","id":${id},"name":"${token}","parent":null,"input":${input},"at_us":${at},"unsampled":true}`;
  guarded(() => journalWriter?.appendPlain(json));
}

/** The request line of a failed request that was not sampled. */
export interface UnsampledRequest {
  method: string;
  path: string;
  request_id: string | null;
}

/** Record mode: ends a request that `[record] sample` left out. A failure
 * goes to the engine, which captures it as incomplete and makes its route
 * record every request in full. `request` is read only for a failure. */
export function endUnsampled(context: OpContext, status: number, error: ErrorIdentity | null, request: () => UnsampledRequest): void {
  if (mode !== "record") return;
  const endUs = nowUs();
  journal({ t: "end", id: context.id, status, error, at_us: endUs });
  if (status < 500 && error === null) return;
  guarded(() => {
    if (!native.allowUnsampled(context.name, status, error ? JSON.stringify(error) : null)) return;
    const { method, path, request_id: requestId } = request();
    const headers: [string, string][] = requestId === null ? [] : [["x-request-id", requestId]];
    captureUnsampled({
      id: context.id,
      name: context.name,
      parent: null,
      input: { kind: "http", input: { method, path, headers, body: EMPTY_BODY } },
      effects: [],
      outcome: { status, headers: [], body: EMPTY_BODY, error },
      span: { start_us: context.startedUs, end_us: endUs },
      request: NO_BYTES,
      response: NO_BYTES,
    });
  });
}

export function nextHttpId(): string {
  const id = `h${nextHttp}`;
  nextHttp += 1;
  return id;
}

/** Runs SDK work: engine code in record mode, or a log hook's check. An
 * error is swallowed: the app must not see an SDK fault. */
export function guarded(work: () => void): void {
  try {
    work();
  } catch {
    // The capture or the log note is lost; the app is not affected.
  }
}

/** Replay has no recording for a call. The CLI has recorded the divergence. */
export class DivergedError extends Error {
  constructor(reason: string) {
    super(`reproit replay diverged: ${reason}`);
    this.name = "DivergedError";
  }
}

/** A call failed. In replay, `recorded` is the recorded error. */
export class HookError extends Error {
  recorded: unknown;
  constructor(recorded: unknown) {
    super(typeof recorded === "string" ? recorded : JSON.stringify(recorded));
    this.recorded = recorded;
  }
}

/** Where a hooked call goes. */
type Path =
  | { kind: "live" }
  | { kind: "record"; context: OpContext }
  | { kind: "replay"; context: OpContext | undefined };

// Library code inside a live hooked call, or inside a driver's own setup
// (a pool opening a connection), is suppressed: its calls are neither recorded
// nor replayed, because when and how often it runs is not the app's doing.
let quietDepth = 0;

/** Runs synchronous driver setup (a pool building a client) with every hook
 * live and unrecorded. Unlike `suppressed`, nothing carries over to later
 * callbacks, so the app's own continuations stay recorded. */
export function quietly<T>(work: () => T): T {
  quietDepth += 1;
  try {
    return work();
  } finally {
    quietDepth -= 1;
  }
}

/** Runs a driver's connection work (a handshake, a pool opening a client)
 * with every hook live and unrecorded, including its later async steps. Pass
 * callbacks through `bindCaller` first, so the app's own continuation runs in
 * the app's operation again. */
export function driverWork<T>(work: () => T): T {
  const context = current();
  return quietly(() => (context ? operations.run({ ...context, suppressed: true }, work) : work()));
}

/** Binds every function argument to the current async context. */
export function bindCaller(args: unknown[]): unknown[] {
  return args.map((arg) => (typeof arg === "function" ? AsyncResource.bind(arg as (...a: unknown[]) => unknown) : arg));
}

export function isQuiet(): boolean {
  return quietDepth > 0;
}

function pathOf(): Path {
  const context = current();
  if (context?.suppressed || quietDepth > 0) return { kind: "live" };
  if (mode === "replay") return { kind: "replay", context };
  if (mode === "record" && context?.sampled) return { kind: "record", context };
  return { kind: "live" };
}

/** True when hooks call the real system and do nothing else: off mode, or
 * a request that `[record] sample` left out. A hook checks it first, so such
 * a request pays almost nothing for the hook. */
export function passThrough(): boolean {
  return mode === "off" || (mode === "record" && current()?.sampled === false);
}

/** True for clock, randomness, and timers outside any operation in replay:
 * those need no recording, so they use the real source. */
export function outsideOperationInReplay(): boolean {
  return mode === "replay" && current() === undefined;
}

/** The recorded position and result of a call in replay. Throws
 * DivergedError when there is no recording, or HookError for a recorded
 * failure. `pending`: the call was pending at the crash, so it never ends. */
export function replayLookup(
  context: OpContext | undefined,
  call: Call,
): { position: number; value: unknown; pending?: boolean } {
  if (!context) throw new DivergedError(`${summary(call)} outside any operation`);
  const seq = context.seq;
  context.seq += 1;
  let answer: { position: number; result: { ok?: unknown; error?: unknown; pending?: boolean } };
  try {
    answer = JSON.parse(native.replayEffect(context.id, seq, JSON.stringify(call))) as typeof answer;
  } catch (error) {
    throw new DivergedError(String((error as Error).message).replace(/^diverged: /, ""));
  }
  if ("ok" in answer.result) return { position: answer.position, value: answer.result.ok };
  if (answer.result.pending === true) return { position: answer.position, value: null, pending: true };
  throw new HookError(answer.result.error);
}

/** How a divergence names a call, for example `env PAYMENTS_URL`. */
export function summary(call: Call): string {
  return native.callSummary(JSON.stringify(call));
}

/** Runs `live` with recording suppressed, so a driver's own calls to the
 * clock, randomness, or timers are not recorded as the app's. */
export function suppressed<T>(context: OpContext | undefined, live: () => T): T {
  if (!context) return live();
  return operations.run({ ...context, suppressed: true }, live);
}

/**
 * The one shape of every hook: the record path and the replay path side by
 * side. `live` returns the value to record and the value for the app. In
 * replay `fromRecorded` rebuilds the app value from the recording, and
 * `whilePending` runs for a call that was pending at the crash. `deadline`
 * is the deadline of a database session, which ends such a call too.
 * The record path is one `then`, not an async function: with the
 * async_hooks of Node.js 22 each async function and `await` adds promises
 * that run the hooks (decision 326). A throw becomes a rejection, as before.
 */
export function effect<T>(
  call: () => Call,
  live: () => Promise<{ recorded: unknown; value: T }>,
  fromRecorded: (recorded: unknown) => T,
  errorOf: (thrown: unknown) => unknown = errorJson,
  whilePending?: () => Promise<T>,
  deadline?: () => Promise<never>,
): Promise<T> {
  const path = pathOf();
  if (path.kind === "replay") return replayEffect(path.context, call, live, fromRecorded, errorOf, whilePending, deadline);
  try {
    if (path.kind === "live") return live().then((result) => result.value);
    const { context } = path;
    const built = call();
    const started = recordPending(context, built);
    let running: Promise<{ recorded: unknown; value: T }>;
    try {
      running = suppressed(context, live);
    } catch (thrown) {
      running = rejected(thrown);
    }
    return running.then(
      (result) => {
        recordEffect(context, built, { ok: result.recorded }, started);
        return result.value;
      },
      (thrown: unknown) => {
        recordEffect(context, built, { error: errorOf(thrown) }, started);
        throw thrown;
      },
    );
  } catch (thrown) {
    return rejected(thrown);
  }
}

/** A promise rejected with what was thrown, whatever its type, as an async
 * function gives it. */
function rejected<T>(thrown: unknown): Promise<T> {
  return Promise.resolve().then(() => {
    throw thrown;
  });
}

async function replayEffect<T>(
  context: OpContext | undefined,
  call: () => Call,
  live: () => Promise<{ recorded: unknown; value: T }>,
  fromRecorded: (recorded: unknown) => T,
  errorOf: (thrown: unknown) => unknown,
  whilePending?: () => Promise<T>,
  deadline?: () => Promise<never>,
): Promise<T> {
  const waits = (): Promise<T> => Promise.race([whilePending?.() ?? new Promise<T>(() => undefined), deadline?.() ?? new Promise<never>(() => undefined)]);
  const built = call();
  // An answered read with a computed column comes from the capture (decision 314).
  const answered = seededTargets && context && native.servesAnswer(context.id, JSON.stringify(built));
  if (seededTargets && !answered && served(built) && native.runsSeeded(JSON.stringify(built))) {
    const held = context && built.kind === "database" && native.holdsStatement(context.id, JSON.stringify(built));
    return seededCall(context, built, held ? () => waits().then((value) => ({ recorded: null, value })) : live, errorOf);
  }
  const found = replayLookup(context, built);
  // A call pending at the crash never answers (decision 240). A hook can
  // still end it as the driver would, for example with its own timeout,
  // and a deadline of its session ends it as the server would (decision 303).
  if (found.pending === true) return waits();
  return fromRecorded(found.value);
}

/** A deadline of a database session (decision 303), as the engine gives it. */
export interface Expired {
  ms: number;
  sqlstate: string;
  number: number | null;
  code: string;
  message: string;
}

/** Replay: a statement with no end ends at the first deadline of its
 * session, with the server's error (decision 303). The timer is real: the
 * CLI ends the replay at the recorded wait, so a later deadline never ends
 * it, and in seeded replay a virtual timer would also end the statements
 * that the seeded server answers. */
export function serverDeadline(system: string, sql: string, session: string | undefined, error: (expired: Expired) => Error): (() => Promise<never>) | undefined {
  if (!session || mode !== "replay") return undefined;
  const json = native.sessionDeadline(system, sql, session);
  if (!json) return undefined;
  const expired = JSON.parse(json) as Expired;
  return () => new Promise((_, reject) => real.setTimeout(() => reject(error(expired)), expired.ms));
}

const NO_DEADLINES = '{"session":{},"transaction":{}}';

/** Replay: the session deadlines after `sql` ran on it. `undefined` is a
 * session with none. Only a SET, a RESET, or the end of a transaction with
 * a local value changes them. */
export function sessionAfter(system: string, sql: string, session: string | undefined): string | undefined {
  if (mode !== "replay" || !/^\s*(set|reset|commit|rollback|end|abort)\b/i.test(sql)) return session;
  if (!session && !/^\s*(set|reset)\b/i.test(sql)) return session;
  const after = native.sessionAfter(system, sql, session ?? NO_DEADLINES);
  return after === NO_DEADLINES ? undefined : after;
}

/** Seeded replay: a database or cache call runs live against the seeded
 * servers, and the CLI gets the call and its result in the record format.
 * A held statement does not run: `live` waits for its deadline (decision 303).
 * The app gets the live result. A report that fails ends the call, because
 * replay fails closed. */
async function seededCall<T>(
  context: OpContext | undefined,
  call: Call,
  live: () => Promise<{ recorded: unknown; value: T }>,
  errorOf: (thrown: unknown) => unknown,
): Promise<T> {
  if (!context) return (await live()).value;
  const seq = context.seq;
  context.seq += 1;
  if (isOrdered(call)) {
    try {
      await native.seededTurn(context.id);
    } catch (error) {
      throw new DivergedError(`${summary(call)}: no seeded turn: ${(error as Error).message}`);
    }
  }
  let result: { recorded: unknown; value: T };
  try {
    result = await suppressed(context, live);
  } catch (thrown) {
    reportSeeded(context, seq, call, { error: errorOf(thrown) });
    throw thrown;
  }
  const recorded = result.recorded instanceof Lazy ? result.recorded.value() : result.recorded;
  reportSeeded(context, seq, call, { ok: recorded });
  return result.value;
}

/** A connect is driver work, so it keeps no recorded order. */
function isOrdered(call: Call): boolean {
  const body = call.call as { sql?: unknown; command?: unknown };
  return body.sql !== "CONNECT" && body.command !== "CONNECT";
}

function reportSeeded(context: OpContext, seq: number, call: Call, result: object): void {
  try {
    native.seeded(context.id, seq, JSON.stringify(call), JSON.stringify(result));
  } catch (error) {
    throw new DivergedError(`${summary(call)}: seeded call not reported: ${(error as Error).message}`);
  }
}

/** `effect` for calls that do not wait. */
export function effectSync<T>(
  call: () => Call,
  live: () => { recorded: unknown; value: T },
  fromRecorded: (recorded: unknown) => T,
  errorOf: (thrown: unknown) => unknown = errorJson,
): T {
  const path = pathOf();
  if (path.kind === "replay") return fromRecorded(replayLookup(path.context, call()).value);
  if (path.kind === "live") return live().value;
  const built = call();
  try {
    // Synchronous: nothing continues later, so a depth counter suppresses
    // nested hooks without a new async context.
    const result = quietly(live);
    recordEffect(path.context, built, { ok: result.recorded });
    return result.value;
  } catch (thrown) {
    recordEffect(path.context, built, { error: errorOf(thrown) });
    throw thrown;
  }
}

/** The JSON form of a thrown error, enough to rebuild it in replay. */
export function errorJson(thrown: unknown): unknown {
  if (!(thrown instanceof Error)) return String(thrown);
  const extra = thrown as Error & { code?: unknown };
  return { name: thrown.name, message: thrown.message, code: extra.code ?? null };
}

/** Rebuilds a recorded error with the same name, message, and code. */
export function errorFromJson(recorded: unknown): Error {
  if (typeof recorded !== "object" || recorded === null) return new Error(String(recorded));
  const fields = recorded as { name?: string; message?: string; code?: unknown };
  const error = new Error(fields.message ?? "error") as Error & { code?: unknown };
  error.name = fields.name ?? "Error";
  if (fields.code !== null && fields.code !== undefined) error.code = fields.code;
  return error;
}

/** The error a hook gives the app: a recorded failure is rebuilt. */
export function appError(error: unknown): unknown {
  return error instanceof HookError ? errorFromJson(error.recorded) : error;
}

/** Throws the error a hook must throw in replay. */
export function rethrow(error: unknown): never {
  throw appError(error);
}

/** The first stack frame in application code: `frame` is `file:line`,
 * relative to the project root (the working directory, where replay runs the
 * app), with `/` separators, and `function` is the name V8 gives its
 * function. So a capture from any system names the same frame (decision
 * 339). The group key uses the file and the function, not the line, so an
 * edit above the error keeps the group (decision 178). An anonymous function
 * has no name. */
export function appPlace(stack: string | undefined, root = process.cwd()): { frame: string; function?: string } {
  const prefix = `${root.replaceAll("\\", "/")}/`;
  // A Windows path ignores case: a drive letter can differ between the stack and the root.
  const fold = (path: string): string => (/^[a-z]:\//i.test(prefix) ? path.toLowerCase() : path);
  for (const { file, line, name } of frames(stack)) {
    if (file.includes("/node_modules/") || file.startsWith("node:") || file.startsWith(SDK_ROOT)) continue;
    const relative = fold(file).startsWith(fold(prefix)) ? file.slice(prefix.length) : file;
    const frame = `${relative}:${line}`;
    return name === "" ? { frame } : { frame, function: name };
  }
  return { frame: "" };
}

/** True when the first stack frame outside the SDK's code is in Node.js
 * itself. Node.js reads the environment depending on the terminal
 * (`FORCE_COLOR` when it prints to one), which is not the app's doing. */
export function calledByRuntime(stack: string | undefined): boolean {
  for (const { file } of frames(stack)) {
    if (!file.startsWith(SDK_CODE)) return file.startsWith("node:");
  }
  return false;
}

/** A longer function name is cut, so a generated name cannot make a group
 * key unbounded. */
const FUNCTION_CHARS = 200;

/** The file, with `/` separators, the line, and the function name of each
 * frame of `stack`. */
function* frames(stack: string | undefined): Generator<{ file: string; line: string; name: string }> {
  for (const text of (stack ?? "").split("\n").slice(1)) {
    const trimmed = text.trim();
    const match = /\(?((?:file:\/\/)?[^()\s]+):(\d+):\d+\)?$/.exec(trimmed);
    if (!match?.[1] || !match[2]) continue;
    // A file URL on Windows is file:///C:/..., which fileURLToPath turns into C:\....
    const location = match[1].startsWith("file:") ? fileURLToPath(match[1]) : match[1];
    yield { file: location.replaceAll("\\", "/"), line: match[2], name: functionName(trimmed) };
  }
}

/** The function of a V8 frame `at name (place)`. A frame with no name
 * (`at place`) gives "". `async ` and an `[as alias]` are removed, because
 * they change with how the function is called, not where it is. */
function functionName(frame: string): string {
  const open = frame.lastIndexOf(" (");
  if (!frame.startsWith("at ") || !frame.endsWith(")") || open < 3) return "";
  const name = frame
    .slice(3, open)
    .replace(/^async /, "")
    .replace(/ \[as [^\]]*\]$/, "");
  return name.slice(0, FUNCTION_CHARS);
}

/** Marks the current operation as failed, for a bug that does not raise an
 * error. The response does not change. The capture is a failure. */
export function fail(message: string): void {
  const context = current();
  if (!context || context.failure) return;
  context.failure = {
    error_type: "assertion",
    ...appPlace(new Error().stack),
    route: context.name,
    message: message.slice(0, 1000),
  };
}

/** The failure of a finished request: an assertion always, a thrown error only
 * when the response is a 5xx. An error the app turns into a 4xx was handled,
 * unless the app also logged an error (decision 86). */
export function failureFor(context: OpContext, status: number): ErrorIdentity | null {
  const { failure, logged } = context;
  // The route is known only at the end of a request, after the error.
  const route = context.name;
  if (failure?.error_type === "assertion") return { ...failure, route };
  if (status >= 500) {
    const found = failure ?? logged;
    return found ? { ...found, route } : { error_type: `http_${status}`, frame: "", route, message: "" };
  }
  return logged ? { ...logged, route } : null;
}

/** Records an error that will fail the operation, if none is recorded yet. */
export function noteError(context: OpContext, thrown: unknown): void {
  if (context.failure) return;
  const error = thrown instanceof Error ? thrown : new Error(String(thrown));
  context.failure = {
    error_type: error.name || "Error",
    ...appPlace(error.stack),
    route: context.name,
    message: error.message.slice(0, 1000),
  };
}
