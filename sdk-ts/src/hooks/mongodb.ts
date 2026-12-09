// MongoDB through the official `mongodb` driver (6.19 and later). Replaces
// `executeOperation`, the one function that runs every operation of the
// driver: each Collection method, each cursor batch (find, aggregate,
// getMore, killCursors), bulk writes, and index and admin commands. From
// 6.19 an operation builds its command (`buildCommand`) and turns the
// server's reply into its result (`handleOk`, `handleError`), so the hook
// records the reply, and replay gives the recorded reply to the same
// `handleOk`. The driver then makes its own result types: cursors,
// InsertOneResult, BulkWriteResult, and MongoServerError.
//
// A call is `system: "mongodb"`. Its statement names the database, the
// collection, and the command. The one parameter is the command document,
// so redaction reads the values in filters, updates, and documents. Server
// selection, sessions, and connections are driver work: live in record
// mode and not run in replay, where the client gets a stand-in topology.
//
// Values are Extended JSON in canonical mode, except three forms that
// cannot be confused: an Int32 is a JSON integer, a double with a fraction
// is a JSON number, and a date from 1970 to 9999 is an ISO string. An object
// whose keys are not in sorted order keeps its order in `$keys`, because a
// capture is canonical JSON. Replay writes the same BSON bytes again.
//
// In seeded replay (decision 228) each operation runs live against the
// seeded MongoDB: the client connects to its bridge (decision 338), whatever the
// app's URL says.

import { createRequire } from "node:module";
import { dirname, join } from "node:path";

import { Lazy } from "../buffer.ts";
import { fits } from "../drift.ts";
import type { Call } from "../engine.ts";
import {
  current, currentMode, DivergedError, driverWork, effect, errorFromJson, errorJson, HookError,
  markIncomplete, passThrough, quietly, seededAddress, seededStore,
} from "../mode.ts";
import { bytes } from "./rand.ts";

type Method = (...args: unknown[]) => unknown;
type Doc = Record<string, unknown>;

interface Bson {
  EJSON: { serialize(value: unknown, options: object): unknown; deserialize(value: unknown, options: object): unknown };
  serialize: (doc: unknown) => Uint8Array;
  deserialize: (bytes: Uint8Array, options?: object) => Doc;
  Int32: new (value: number) => unknown;
  Double: new (value: number) => unknown;
  Binary: new (bytes: Uint8Array) => unknown;
  Long: { fromBigInt: (value: bigint) => unknown };
  ObjectId: ObjectIdClass;
}

interface ObjectIdClass {
  generate?: (time?: number) => Uint8Array;
  getInc: () => number;
  PROCESS_UNIQUE?: Uint8Array | null;
}

interface Operation {
  ns: { db: string };
  session?: {
    timeoutContext?: unknown;
    inTransaction?: () => boolean;
  };
  options?: { timeoutMS?: unknown };
  canRetryRead?: boolean;
  canRetryWrite?: boolean;
  server?: unknown;
  commandName?: string;
  bsonOptions?: object;
  SERVER_COMMAND_RESPONSE_TYPE?: { make(bytes: Uint8Array): unknown };
  buildCommand(connection: unknown, session: unknown): Doc;
  handleOk(response: unknown): unknown;
  handleError(error: unknown): unknown;
}

/** What one operation did in its last attempt: the reply that `handleOk`
 * got, or the error that `handleError` got. */
interface Seen {
  reply?: unknown;
  error?: unknown;
  fromOk?: unknown;
}

type Execute = (client: unknown, operation: Operation, timeout?: unknown) => Promise<unknown>;

// Read without promotion, so each BSON type keeps its class.
const LOSSLESS = { promoteValues: false, promoteLongs: false, promoteBuffers: false, bsonRegExp: true };
// Gossip about the cluster, not part of the result.
const CLUSTER_FIELDS = ["$clusterTime", "operationTime"];
const WRAPPERS = new Set([
  "$oid", "$date", "$numberLong", "$numberDouble", "$numberDecimal", "$numberInt", "$binary",
  "$regularExpression", "$timestamp", "$minKey", "$maxKey", "$code", "$symbol", "$dbPointer", "$uuid",
]);
// A key at or above U+D800 sorts in another order in UTF-16 than in UTF-8.
const EXOTIC = /[\ud800-￿]/;
const MAX_ISO_MS = 253_402_300_799_999;
const INT32 = 2 ** 31;
/** Deeper values are not read: the server stops nesting at 100 levels. */
const DEPTH = 256;
// `buildCommand` reads the connection only for options that need a wire
// version, which the statement leaves out.
const STATEMENT_CONNECTION = { description: {} };
// A cursor keeps the server of its first batch for getMore. In replay there
// is none, so it gets this stand-in.
const REPLAY_SERVER = { description: {} };
// Bulk writes split their batches by these limits of the server. Every
// server that the driver supports (MongoDB 4.2 and later) has these values.
const HELLO = { maxBsonObjectSize: 16_777_216, maxMessageSizeBytes: 48_000_000, maxWriteBatchSize: 100_000 };
const REPLAY_TOPOLOGY = {
  lastHello: () => HELLO,
  s: { options: {} },
  description: { type: "Unknown" },
  loadBalanced: false,
  isConnected: () => true,
};

let bson: Bson;
let mongo: Doc = {};
// The driver sends the documents of an insert as a section of the message,
// in this class that holds them already serialized.
let Sequence: new (...args: never[]) => { documents: unknown[] };
// A host of the driver. A host that ends in `.sock` is a Unix socket path,
// percent-encoded.
let HostAddress: new (host: string) => unknown;
// The driver's reply class, and the two steps of a connection on a session:
// at the send (mongodb 6 moves a transaction from STARTING to IN_PROGRESS
// there) and at the reply (mongodb 7 moves it there).
let Response: { make: (bytes: Uint8Array) => unknown; empty: unknown };
let applySession: (session: unknown, command: Doc, options: Doc) => unknown;
let updateSession: (session: unknown, reply: unknown) => void;

function number(value: number): unknown {
  const int = Number.isInteger(value) && value >= -INT32 && value < INT32 && !Object.is(value, -0);
  return int ? value : double(value);
}

function double(value: number): unknown {
  if (Number.isFinite(value) && !Number.isInteger(value)) return value;
  return bson.EJSON.serialize(new bson.Double(value), { relaxed: false });
}

/** The JSON form of a value, as the file comment describes it. */
export function toJson(value: unknown, depth = 0): unknown {
  if (depth > DEPTH) throw new Error(`a value nests more than ${DEPTH} levels`);
  switch (typeof value) {
    case "number":
      return number(value);
    case "bigint":
      return { $numberLong: value.toString() };
    case "string":
    case "boolean":
      return value;
    case "object":
      break;
    default:
      return null;
  }
  if (value === null) return null;
  if (Array.isArray(value)) return value.map((item) => toJson(item, depth + 1));
  if (value instanceof Sequence) return toJson(value.documents, depth);
  if (value instanceof Date) {
    const ms = value.getTime();
    return ms >= 0 && ms <= MAX_ISO_MS ? { $date: value.toISOString() } : { $date: { $numberLong: String(ms) } };
  }
  if (value instanceof RegExp) return { $regularExpression: { pattern: value.source, options: value.flags } };
  // The driver passes a sort as a Map, which BSON writes as a document.
  if (value instanceof Map) value = Object.fromEntries(value);
  if (ArrayBuffer.isView(value)) value = new bson.Binary(new Uint8Array(value.buffer, value.byteOffset, value.byteLength));
  const typed = value as { _bsontype?: unknown; value?: unknown };
  if (typed._bsontype === "Int32") return typed.value;
  if (typed._bsontype === "Double") return double(Number(typed.value));
  if (typeof typed._bsontype === "string") return bson.EJSON.serialize(value, { relaxed: false });
  const out: Doc = {};
  const keys = Object.keys(value as Doc);
  for (const key of keys) out[key] = toJson((value as Doc)[key], depth + 1);
  const sorted = keys.every((key, at) => !EXOTIC.test(key) && (at === 0 || (keys[at - 1] as string) < key));
  if (!sorted) out.$keys = keys;
  return out;
}

/** The value with BSON types that `toJson` wrote. A wrapper that redaction
 * masked inside, such as a 16-digit Long that passes the card check, gives
 * the mask, as a masked Postgres value does. */
export function fromJson(value: unknown, depth = 0): unknown {
  if (depth > DEPTH) throw new DivergedError(`a recorded mongodb value nests more than ${DEPTH} levels`);
  if (typeof value === "number") {
    return Number.isInteger(value) && value >= -INT32 && value < INT32 ? new bson.Int32(value) : new bson.Double(value);
  }
  if (value === null || typeof value !== "object") return value;
  if (Array.isArray(value)) return value.map((item) => fromJson(item, depth + 1));
  const record = value as Doc;
  const first = Object.keys(record).find((key) => key !== "$keys") ?? "";
  if (WRAPPERS.has(first) || ("$ref" in record && "$id" in record)) {
    // Redaction can mask a value inside a wrapper, and bson reads some masks
    // without an error (an Invalid Date), so a mask is found first.
    const mask = /redacted-([0-9a-f]{15})?[^"]*/.exec(JSON.stringify(record));
    // A cursor id can pass the card rule. The driver needs a Long that is
    // not 0 (0 ends the cursor), and the matcher takes any value there.
    if (mask?.[1] && first === "$numberLong") return bson.Long.fromBigInt(BigInt(`0x${mask[1]}`) | 1n);
    if (mask) return mask[0];
    try {
      return bson.EJSON.deserialize(record, { relaxed: false });
    } catch {
      throw new DivergedError(`a recorded mongodb value is not Extended JSON: ${JSON.stringify(record).slice(0, 200)}`);
    }
  }
  const order = Array.isArray(record.$keys) ? record.$keys.filter((key) => typeof key === "string") : [];
  const out: Doc = {};
  for (const key of [...order, ...Object.keys(record)]) {
    if (key !== "$keys" && Object.hasOwn(record, key) && !Object.hasOwn(out, key)) out[key] = fromJson(record[key], depth + 1);
  }
  return out;
}

/** The BSON bytes of a recorded document. bson reads the clock to make
 * some values (`new Date()` before `setTime`), which is not the app's
 * doing, so it runs quietly. */
function bsonBytes(json: unknown): Uint8Array {
  return quietly(() => bson.serialize(fromJson(json)));
}

/** The call of an operation: the database, the collection, and the command
 * name as the statement, and the command document as the one parameter. */
function statement(operation: Operation): Call {
  const command = operation.buildCommand(STATEMENT_CONNECTION, operation.session);
  const name = Object.keys(command)[0] ?? "";
  const target = typeof command[name] === "string" ? command[name] : command.collection;
  const collection = typeof target === "string" ? target : null;
  const sql = JSON.stringify({ collection, db: operation.ns.db, op: name });
  return { kind: "database", call: { system: "mongodb", sql, params: [toJson(command)] } };
}

/** The recorded form of a reply: the BSON document as JSON. */
function replyJson(response: unknown): unknown {
  const raw = response as { toBytes?: () => Uint8Array };
  const bytes = typeof raw.toBytes === "function" ? raw.toBytes() : bson.serialize(response);
  const doc = bson.deserialize(bytes, LOSSLESS);
  for (const field of CLUSTER_FIELDS) delete doc[field];
  return toJson(doc);
}

function mongoErrorJson(thrown: unknown): unknown {
  const base = errorJson(thrown);
  if (!(thrown instanceof Error)) return base;
  const error = thrown as Error & { codeName?: unknown; errorLabels?: unknown; errorResponse?: unknown };
  const labels = Array.isArray(error.errorLabels) ? error.errorLabels : [];
  const response = error.errorResponse ? toJson(error.errorResponse) : null;
  return { ...(base as Doc), codeName: error.codeName ?? null, labels, response };
}

/** The driver's own error class for a recorded error, with its reply and
 * labels: MongoServerError keeps `code`, `codeName`, and every field. */
function rebuilt(recorded: unknown): unknown {
  const json = (recorded ?? {}) as { name?: unknown; message?: unknown; response?: unknown; labels?: unknown };
  const name = typeof json.name === "string" && json.name.startsWith("Mongo") ? json.name : "";
  const Class = Object.hasOwn(mongo, name) ? mongo[name] : undefined;
  if (typeof Class !== "function" || !(Class.prototype instanceof Error)) return errorFromJson(recorded);
  const make = Class as new (input: unknown) => Error & { addErrorLabel?: (label: string) => void };
  const response = json.response ? bson.deserialize(bsonBytes(json.response)) : null;
  const error = new make(response ?? (typeof json.message === "string" ? json.message : ""));
  for (const label of Array.isArray(json.labels) ? json.labels : []) error.addErrorLabel?.(String(label));
  return error;
}

/** The client options that bound a call. */
interface Bounds {
  socketTimeoutMS?: unknown;
  retryReads?: unknown;
  retryWrites?: unknown;
  hosts?: unknown[];
}

/** The timeout of the driver (CSOT): of the session in `withTransaction`, or
 * `timeoutMS` of the client, database, collection, or operation. */
interface Csot {
  csotEnabled?: () => boolean;
  remainingTimeMS?: number;
}

/** Replay: a call pending at the crash ends as the driver ends it under the
 * app's timeout options (decision 332), with the driver's error through the
 * operation's own `handleError`. The timer hook asks the CLI whether the
 * timeout fires before the crash (decision 240). `maxTimeMS` and
 * `wtimeoutMS` are in the command, so a fix that sets one changes the call.
 * The command was sent, so its transaction is in progress, as the connection
 * makes it: `withTransaction` then sends the abort. The server never answered
 * the session, so each later command of it waits too (`STALLED`), and only
 * its own timeout ends it. A server deadline is no client timeout here. */
function driverTimeout(client: unknown, operation: Operation, timeout: unknown): () => Promise<() => unknown> {
  const context = (timeout ?? operation.session?.timeoutContext) as Csot | undefined;
  const given = operation.options?.timeoutMS;
  // From mongodb 7, `timeoutMS` has no effect, and the driver makes no CSOT context.
  const csot = context?.csotEnabled?.() ? quietly(() => context.remainingTimeMS ?? 0) : typeof given === "number" && given > 0 ? given : Infinity;
  const bounds: Bounds = (client as { options?: Bounds } | null)?.options ?? {};
  let ms = csot;
  let error = (): Error => new (mongo.MongoOperationTimeoutError as new (message: string) => Error)(`Timed out during socket read (${ms}ms)`);
  if (!Number.isFinite(csot) && typeof bounds.socketTimeoutMS === "number" && bounds.socketTimeoutMS > 0) {
    ms = bounds.socketTimeoutMS * (retriesNetwork(operation, bounds) ? 2 : 1);
    error = () => socketTimedOut(operation, bounds);
  }
  return () => {
    toSession(operation, undefined);
    if (!Number.isFinite(ms)) return new Promise(() => undefined);
    return new Promise((resolve) => setTimeout(() => {
      if (operation.session) STALLED.add(operation.session);
      resolve(() => operation.handleError(error()));
    }, Math.max(0, ms)));
  };
}

/** Replay: sessions whose pending command a client timeout ended. */
const STALLED = new WeakSet<object>();

/** A network error is retried once outside a transaction (decision 332). */
function retriesNetwork(operation: Operation, bounds: Bounds): boolean {
  if (operation.session?.inTransaction?.() === true) return false;
  return (operation.canRetryRead === true && bounds.retryReads !== false) || (operation.canRetryWrite === true && bounds.retryWrites !== false);
}

/** The driver's error for `socketTimeoutMS`. Replay has no connection, so
 * its number is 0. In a transaction the error is transient, so
 * `withTransaction` runs the callback again. */
function socketTimedOut(operation: Operation, bounds: Bounds): Error {
  const Class = mongo.MongoNetworkTimeoutError as new (message: string) => Error & { addErrorLabel(label: string): void };
  const error = new Class(`connection 0 to ${String(bounds.hosts?.[0])} timed out`);
  if (operation.session?.inTransaction?.() === true) error.addErrorLabel("TransientTransactionError");
  return error;
}

/** The timeouts of the driver read the clock. When they read it is the
 * driver's doing, so the reads are quiet: a fix that sets `timeoutMS` must
 * not diverge on the clock (trial 55 with mongodb 6.19). */
function quietClock(target: { prototype?: object } | undefined, statics: string[]): void {
  const quiet = (fn: Method): Method => function (this: unknown, ...args: unknown[]) {
    return quietly(() => fn.apply(this, args));
  };
  const wrap = (holder: object, key: string): void => {
    const found: { get?: Method; value?: unknown; configurable?: boolean } | undefined = Object.getOwnPropertyDescriptor(holder, key);
    if (!found?.configurable) return;
    if (found.get) Object.defineProperty(holder, key, { ...found, get: quiet(found.get) });
    else if (typeof found.value === "function") Object.defineProperty(holder, key, { ...found, value: quiet(found.value as Method) });
  };
  if (!target?.prototype) return;
  for (const key of Object.getOwnPropertyNames(target.prototype)) if (key !== "constructor") wrap(target.prototype, key);
  for (const key of statics) wrap(target, key);
}

/** Watches the handlers of one live operation, so record mode knows what
 * the last attempt got. An error that `handleOk` threw also reaches
 * `handleError`, and replay repeats both steps. */
function watch(operation: Operation): Seen {
  const seen: Seen = {};
  const handleOk = operation.handleOk.bind(operation);
  const handleError = operation.handleError.bind(operation);
  operation.handleOk = (response) => {
    Object.assign(seen, { reply: response, error: undefined, fromOk: undefined });
    try {
      return handleOk(response);
    } catch (error) {
      seen.fromOk = error;
      throw error;
    }
  };
  operation.handleError = (error) => {
    if (error !== seen.fromOk) Object.assign(seen, { reply: undefined, error });
    return handleError(error);
  };
  return seen;
}

/** Replay: the send and the recorded reply move the session as the
 * connection did in production. Else a transaction stays at its start, so the
 * driver skips the `abortTransaction` or `commitTransaction` that production
 * sent: its retry draws a random number that was never recorded (trial 47),
 * or the next call is past the recording (trial 55, mongodb 6). */
function toSession(operation: Operation, reply: unknown): void {
  if (!operation.session) return;
  // Driver work, as at the send: mongodb 7 reads the clock there.
  quietly(() => applySession(operation.session, { [operation.commandName ?? "command"]: 1 }, {}));
  updateSession(operation.session, reply ? Response.make(bsonBytes(reply)) : Response.empty);
}

/** Replay: the recorded reply through the operation's own handlers. */
function answered(operation: Operation, recorded: unknown): () => unknown {
  const ok = (recorded ?? {}) as { reply?: unknown; error?: unknown };
  toSession(operation, ok.reply);
  if (!ok.reply) return () => operation.handleError(rebuilt(ok.error));
  const bytes = bsonBytes(ok.reply);
  const type = operation.SERVER_COMMAND_RESPONSE_TYPE;
  const response = type ? type.make(bytes) : bson.deserialize(bytes, operation.bsonOptions);
  operation.server ??= REPLAY_SERVER;
  return () => {
    try {
      return operation.handleOk(response);
    } catch (error) {
      return operation.handleError(error);
    }
  };
}

async function recorded(real: Execute, args: [unknown, Operation, unknown?]): Promise<{ recorded: Lazy; value: () => unknown }> {
  const seen = watch(args[1]);
  const lazy = new Lazy(() => (seen.reply ? { reply: replyJson(seen.reply) } : { error: mongoErrorJson(seen.error) }));
  try {
    const value = await real(...args);
    return { recorded: lazy, value: () => value };
  } catch (error) {
    // A reply that the driver turned into an error replays the same way.
    if (seen.reply) return { recorded: lazy, value: () => {
      throw error;
    } };
    throw error;
  }
}

/** A command that the hook cannot describe (a client-level bulkWrite, which
 * batches by connection limits): live and incomplete, or diverged in replay. */
function unrecorded(real: Execute, args: [unknown, Operation, unknown?], why: string): Promise<unknown> {
  const reason = `mongodb ${args[1].commandName ?? "command"} is not recorded: ${why}`;
  if (currentMode() === "replay") return Promise.reject(new DivergedError(reason));
  const context = current();
  if (context && !context.suppressed) markIncomplete(context, reason);
  return real(...args);
}

function hookedExecute(real: Execute): Execute {
  return function executeOperation(client, operation, timeout) {
    const args: [unknown, Operation, unknown?] = [client, operation, timeout];
    if (passThrough()) return real(...args);
    // Past the recording: production sent it to a server that never answered.
    if (operation.session && STALLED.has(operation.session) && currentMode() === "replay") {
      return driverTimeout(client, operation, timeout)().then((run) => run());
    }
    if (operation.commandName === "bulkWrite") return unrecorded(real, args, "client bulkWrite");
    let call: Call;
    try {
      call = statement(operation);
    } catch (error) {
      return unrecorded(real, args, (error as Error).message);
    }
    return effect(
      () => call,
      () => recorded(real, args),
      (ok) => answered(operation, ok),
      mongoErrorJson,
      currentMode() === "replay" ? driverTimeout(client, operation, timeout) : undefined,
    ).then(
      (run) => run(),
      (error: unknown) => {
        if (!(error instanceof HookError)) throw error;
        toSession(operation, (error.recorded as { response?: unknown } | null)?.response);
        return operation.handleError(rebuilt(error.recorded));
      },
    );
  };
}

/** A new ObjectId is random to the app: its counter and process bytes
 * depend on the history of the process. bson 6 makes it in the static
 * `generate`. bson 7 makes it in the constructor from the clock, `getInc`,
 * and `PROCESS_UNIQUE`, and the clock hook records the time. */
function hookObjectId(ObjectId: ObjectIdClass): void {
  const realGenerate = ObjectId.generate;
  if (!("PROCESS_UNIQUE" in ObjectId) && realGenerate) {
    ObjectId.generate = function generate(time) {
      if (typeof time === "number") return realGenerate.call(this, time);
      return bytes(12, "ObjectId", () => Buffer.from(realGenerate.call(this)));
    };
    return;
  }
  const realInc = ObjectId.getInc;
  ObjectId.getInc = function getInc() {
    const drawn = bytes(8, "ObjectId", () => {
      const inc = realInc.call(this);
      const unique = (ObjectId.PROCESS_UNIQUE ??= bytes(5, "ObjectId"));
      const counter = Buffer.alloc(3);
      counter.writeUIntBE(inc, 0, 3);
      return Buffer.concat([unique, counter]);
    });
    ObjectId.PROCESS_UNIQUE = drawn.subarray(0, 5);
    return drawn.readUIntBE(5, 3);
  };
}

/** Seeded replay: points a client at the seeded MongoDB with no TLS, no
 * credentials, and a direct connection. The driver reads these options only
 * when it connects, so the client was built with the app's URL. */
function useSeeded(client: { options?: Doc }): void {
  if (!client.options) return;
  const address = seededAddress("mongodb");
  const hosts = [new HostAddress("path" in address ? encodeURIComponent(address.path) : `${address.host}:${address.port}`)];
  const direct = { directConnection: true, loadBalanced: false, replicaSet: undefined, srvHost: undefined };
  Object.assign(client.options, { hosts, tls: false, credentials: undefined, ...direct });
}

/** Connecting is driver work: live and unrecorded in record mode. In replay
 * the client connects nowhere and gets the stand-in topology, which bulk
 * writes read for their batch limits. In seeded replay it connects to the
 * seeded server. */
function hookConnections(client: Doc, execute: Doc, session: Doc, pool: Doc): void {
  const seeded = seededStore("mongodb");
  const replay = currentMode() === "replay" && !seeded;
  const { connect, close } = client as Record<string, Method>;
  const realAuto = execute.autoConnect as Method;
  const realEnd = session.endSession as Method;
  const stand = (target: { topology?: unknown }): unknown => (target.topology ??= REPLAY_TOPOLOGY);
  client.connect = function (this: object, ...args: unknown[]) {
    if (replay) {
      stand(this);
      return Promise.resolve(this);
    }
    if (seeded) useSeeded(this);
    return driverWork(() => connect?.apply(this, args));
  };
  client.close = function (this: object, ...args: unknown[]) {
    return replay ? Promise.resolve() : driverWork(() => close?.apply(this, args));
  };
  execute.autoConnect = (target: { topology?: unknown }) => (replay ? Promise.resolve(stand(target)) : driverWork(() => realAuto(target)));
  // Ending a session reads the clock and can draw a new session ID. When it
  // happens is the driver's doing.
  session.endSession = function (this: object, ...args: unknown[]) {
    return driverWork(() => realEnd.apply(this, args));
  };
  // A session takes a server session from the pool, or makes one with a
  // random ID and a clock read when the pool is empty. The pool holds what
  // earlier requests left, which a replay of the prefix does not make again
  // (decision 251), so this is driver work too.
  const realAcquire = pool.acquire as Method;
  pool.acquire = function (this: object, ...args: unknown[]) {
    return quietly(() => realAcquire.apply(this, args));
  };
}

export function install(require: NodeJS.Require): void {
  let lib: string;
  try {
    mongo = require("mongodb") as Doc;
    lib = dirname(require.resolve("mongodb"));
  } catch {
    return;
  }
  const inLib = createRequire(join(lib, "index.js"));
  const part = (path: string): Doc => {
    try {
      return inLib(path) as Doc;
    } catch {
      return {};
    }
  };
  const execute = part("./operations/execute_operation.js");
  const operation = (part("./operations/operation.js").AbstractOperation as { prototype?: Doc } | undefined)?.prototype ?? {};
  const command = (part("./operations/command.js").CommandOperation as { prototype?: Doc } | undefined)?.prototype ?? {};
  const client = (mongo.MongoClient as { prototype?: Doc } | undefined)?.prototype ?? {};
  const session = (mongo.ClientSession as { prototype?: Doc } | undefined)?.prototype ?? {};
  const pool = (part("./sessions.js").ServerSessionPool as { prototype?: Doc } | undefined)?.prototype ?? {};
  bson = mongo.BSON as Bson;
  const objectId = bson?.ObjectId ?? ({} as ObjectIdClass);
  const sequence = part("./cmap/commands.js").DocumentSequence;
  const hostAddress = part("./utils.js").HostAddress;
  const response = part("./cmap/wire_protocol/responses.js").MongoDBResponse as typeof Response | undefined;
  const update = part("./sessions.js").updateSessionFromResponse;
  const apply = part("./sessions.js").applySession;
  const shape = {
    DocumentSequence: sequence,
    HostAddress: hostAddress,
    "MongoDBResponse.make": response?.make,
    updateSessionFromResponse: update,
    applySession: apply,
    executeOperation: execute.executeOperation,
    autoConnect: execute.autoConnect,
    "AbstractOperation.prototype.handleOk": operation.handleOk,
    "AbstractOperation.prototype.handleError": operation.handleError,
    "CommandOperation.prototype.buildCommand": command.buildCommand,
    "MongoClient.prototype.connect": client.connect,
    "MongoClient.prototype.close": client.close,
    "ClientSession.prototype.endSession": session.endSession,
    "ServerSessionPool.prototype.acquire": pool.acquire,
    "BSON.serialize": bson?.serialize,
    "BSON.ObjectId.getInc": objectId.getInc,
  };
  if (!fits(require, "mongodb", shape)) return;
  Sequence = sequence as typeof Sequence;
  HostAddress = hostAddress as typeof HostAddress;
  Response = response as typeof Response;
  applySession = apply as typeof applySession;
  updateSession = update as typeof updateSession;
  execute.executeOperation = hookedExecute(execute.executeOperation as Execute);
  hookConnections(client, execute, session, pool);
  hookObjectId(objectId);
  const timeouts = part("./timeout.js") as Record<string, { prototype?: object } | undefined>;
  quietClock(timeouts.Timeout, ["expires", "reject"]);
  quietClock(timeouts.TimeoutContext, ["create"]);
  quietClock(timeouts.CSOTTimeoutContext, []);
}
