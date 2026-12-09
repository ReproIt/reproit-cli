// Postgres through `pg`. Replaces Client.prototype.query, which Pool,
// Prisma's pg adapter, Drizzle, and Knex all call. The Rust SDK's file for
// the same job is sqlx.rs, named after its driver too.
//
// Each query records its SQL, its parameters, and its result with the table
// and column of each field. In replay no socket is opened: connect does
// nothing and query returns the recording. In seeded replay the client
// connects to the bridge of the seeded server and each query runs live. Opening
// connections is driver work that depends on pool state, not on the app, so
// it is suppressed and never recorded.

import { dirname } from "node:path";

import { Lazy } from "../buffer.ts";
import { fits } from "../drift.ts";
import type { Call } from "../engine.ts";
import {
  appError,
  bindCaller,
  currentMode,
  driverWork,
  effect,
  errorFromJson,
  type Expired,
  passThrough,
  poolCallback,
  rethrow,
  seededAddress,
  type SeededSql,
  seededSql,
  seededValues,
  serverDeadline,
  sessionAfter,
  waitForPool,
} from "../mode.ts";

type Query = (...args: unknown[]) => unknown;

interface PgModule {
  Client: { prototype: Record<string, unknown> };
  Pool?: { prototype: Record<string, unknown> };
}

/** A JSON form of a value that keeps dates and bytes. */
// Record mode runs this on every row, so it uses plain loops and no
// intermediate arrays.
// `msDates` stores dates as milliseconds. Only results use it: a parameter is
// part of the call key, so its form must not change (decision 82).
export function encodeValue(value: unknown, msDates = false): unknown {
  if (value === null) return null;
  switch (typeof value) {
    case "undefined":
      return null;
    case "bigint":
      return { $bigint: value.toString() };
    case "object":
      break;
    default:
      return value;
  }
  // The journal encodes every query result (decision 52), and `toISOString`
  // cost most of that (decision 82).
  if (value instanceof Date) return msDates ? { $date_ms: value.getTime() } : { $date: value.toISOString() };
  if (Buffer.isBuffer(value)) return { $bytes: value.toString("base64") };
  if (Array.isArray(value)) {
    const items = new Array<unknown>(value.length);
    for (let index = 0; index < value.length; index += 1) items[index] = encodeValue(value[index], msDates);
    return items;
  }
  const out: Record<string, unknown> = {};
  for (const key in value) {
    if (Object.hasOwn(value, key)) out[key] = encodeValue((value as Record<string, unknown>)[key], msDates);
  }
  return out;
}

export function decodeValue(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(decodeValue);
  if (value && typeof value === "object") {
    const tagged = value as Record<string, unknown>;
    if (typeof tagged.$date_ms === "number") return new Date(tagged.$date_ms);
    // Captures made before dates were stored as milliseconds.
    if (typeof tagged.$date === "string") return new Date(tagged.$date);
    if (typeof tagged.$bytes === "string") return Buffer.from(tagged.$bytes, "base64");
    // The card rule masks a big integer of 13 to 19 digits that passes the
    // Luhn check. It comes back as its mask, as a masked column does.
    if (typeof tagged.$bigint === "string") return /^-?\d+$/.test(tagged.$bigint) ? BigInt(tagged.$bigint) : tagged.$bigint;
    return Object.fromEntries(Object.entries(tagged).map(([key, item]) => [key, decodeValue(item)]));
  }
  return value;
}

interface QueryConfig {
  text: string;
  values?: unknown[];
  rowMode?: string;
  name?: string;
  query_timeout?: number;
}

/** Normalizes query(text, values?, callback?) and query(config, callback?). */
function queryArguments(args: unknown[]): { config: QueryConfig; callback?: (error: unknown, result?: unknown) => void } | null {
  const [first, second, third] = args;
  const callback = [second, third].find((arg) => typeof arg === "function") as
    | ((error: unknown, result?: unknown) => void)
    | undefined;
  let config: QueryConfig;
  if (typeof first === "string") {
    config = { text: first, ...(Array.isArray(second) ? { values: second } : {}) };
  } else if (first && typeof first === "object" && typeof (first as QueryConfig).text === "string") {
    if (typeof (first as { submit?: unknown }).submit === "function") return null;
    config = { ...(first as QueryConfig) };
    if (Array.isArray(second)) config.values = second;
  } else {
    return null;
  }
  return callback ? { config, callback } : { config };
}

interface Field {
  name: string;
  dataTypeID: number;
  /** The OID of the table the column comes from, 0 for a computed one. */
  tableID?: number;
  /** The attribute number of the column in that table. */
  columnID?: number;
}

interface PgResult {
  command?: string;
  rowCount?: number | null;
  rows?: unknown[];
  fields?: Field[];
}

/** A table's name (`schema.table` outside `public`) and its column names by
 * attribute number. */
interface Table {
  name: string;
  columns: Map<number, string>;
}

/** What the catalog said about the tables of one result. `local` holds the
 * tables that did not fit in the cache. `failed` means the origins are not
 * known. */
interface Catalog {
  local: Map<number, Table> | null;
  failed: boolean;
}

// A table OID is fixed for the life of the table, so each is looked up once
// per process. Entries are never removed, so a lazily encoded result always
// finds its tables. Above the bound a table is kept only with its result.
const TABLES = new Map<number, Table>();
const TABLES_CACHED = 1_024;
let serverVersionNum: number | null = null;
const KNOWN: Catalog = { local: null, failed: false };
const UNKNOWN: Catalog = { local: null, failed: true };
// A server whose catalog query keeps failing is not asked again, so the
// failure does not cost every query a round trip.
const CATALOG_FAILURES = 8;
let catalogFailures = 0;

const CATALOG_SQL = `SELECT current_setting('server_version_num') AS version,
  (SELECT coalesce(json_agg(json_build_object('oid', c.oid::int8, 'schema', n.nspname,
    'table', c.relname, 'attnum', a.attnum, 'column', a.attname)), '[]'::json)
   FROM pg_catalog.pg_class c
   JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
   JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid
   WHERE c.oid = ANY($1::oid[]) AND a.attnum > 0 AND NOT a.attisdropped) AS columns`;

/** True when a field comes from a table the cache does not hold yet. The
 * record path runs this on every result, so it is one plain loop. */
function needsCatalog(fields: Field[]): boolean {
  if (serverVersionNum === null) return true;
  for (let index = 0; index < fields.length; index += 1) {
    const id = fields[index]?.tableID;
    if (id && !TABLES.has(id)) return true;
  }
  return false;
}

/** Maps the new table OIDs of a result to names with one catalog query on
 * the same connection. It is driver work: live and not recorded. A failure
 * leaves the origins unknown and never reaches the app. */
async function lookUp(client: unknown, realQuery: Query, fields: Field[]): Promise<Catalog> {
  const oids = [...new Set(fields.map((field) => field.tableID ?? 0).filter((id) => id && !TABLES.has(id)))];
  let row: { version: string; columns: { oid: number; schema: string; table: string; attnum: number; column: string }[] } | undefined;
  try {
    const result = (await driverWork(() => realQuery.call(client, CATALOG_SQL, [oids]))) as { rows: (typeof row)[] };
    row = result.rows[0];
  } catch {
    row = undefined;
  }
  if (!row) {
    catalogFailures += 1;
    return UNKNOWN;
  }
  serverVersionNum = Number(row.version);
  let local: Map<number, Table> | null = null;
  const found = new Map<number, Table>();
  for (const { oid, schema, table, attnum, column } of row.columns) {
    let entry = found.get(oid);
    if (!entry) {
      entry = { name: schema === "public" ? table : `${schema}.${table}`, columns: new Map() };
      found.set(oid, entry);
    }
    entry.columns.set(attnum, column);
  }
  for (const [oid, entry] of found) {
    if (TABLES.size < TABLES_CACHED) TABLES.set(oid, entry);
    else (local ??= new Map()).set(oid, entry);
  }
  return { local, failed: false };
}

/** One origin per field, in field order: the table and column it came from,
 * or nulls for a computed field (decision 93). */
function originsOf(fields: Field[], catalog: Catalog): unknown[] | null {
  if (catalog.failed) return null;
  const origins = new Array<unknown>(fields.length);
  for (let index = 0; index < fields.length; index += 1) {
    const field = fields[index] as Field;
    const id = field.tableID ?? 0;
    const table = id ? (TABLES.get(id) ?? catalog.local?.get(id)) : undefined;
    const column = table?.columns.get(field.columnID ?? 0);
    origins[index] =
      table && column !== undefined ? { name: field.name, table: table.name, column } : { name: field.name, table: null, column: null };
  }
  return origins;
}

function resultJson(result: unknown, catalog: Catalog): unknown {
  const value = result as PgResult;
  const fields = value.fields ?? [];
  return {
    command: value.command ?? null,
    rowCount: value.rowCount ?? null,
    rows: encodeValue(value.rows ?? [], true),
    fields: fields.map((field) => ({ name: field.name, dataTypeID: field.dataTypeID })),
    origins: originsOf(fields, catalog),
    server_version_num: catalog.failed ? null : serverVersionNum,
  };
}

/** Runs the app's query, then makes sure the origins of its result are known
 * before the result can be encoded: the catalog is asked only for a table
 * OID that is new to this process. pg gets a callback, so it makes no
 * promise of its own (decision 326). */
function liveQuery(client: unknown, realQuery: Query, shape: unknown[]): Promise<{ recorded: Lazy; value: unknown }> {
  return new Promise((resolve, reject) => {
    let settled = false;
    const settle = (error: Error | null, result: unknown): void => {
      if (settled) return;
      settled = true;
      if (error) return reject(error);
      // Encoded only if the operation is captured.
      const done = (catalog: Catalog): void => resolve({ recorded: new Lazy(() => resultJson(result, catalog)), value: result });
      // A multi-statement query gives an array of results, with no fields.
      const fields = Array.isArray(result) ? [] : ((result as PgResult).fields ?? []);
      if (!needsCatalog(fields)) done(KNOWN);
      else if (catalogFailures >= CATALOG_FAILURES) done(UNKNOWN);
      else lookUp(client, realQuery, fields).then(done, reject);
    };
    // pg calls the callback and makes no promise of its own (decision 326). A
    // pg-like client can ignore the callback and give a promise instead.
    const returned: unknown = realQuery.apply(client, [...shape, settle]);
    if (returned instanceof Promise) returned.then((result: unknown) => settle(null, result), (error: unknown) => settle(error as Error, undefined));
  });
}

/** The row with its keys in column order. A capture is canonical JSON, which
 * sorts object keys, but the app can see the order, for example in
 * `JSON.stringify(row)`. `fields` keeps it. */
export function inColumnOrder(row: unknown, rank: Map<string, number>): unknown {
  if (!row || typeof row !== "object" || Array.isArray(row)) return row;
  const at = (key: string): number => rank.get(key) ?? rank.size;
  return Object.fromEntries(Object.entries(row).sort(([left], [right]) => at(left) - at(right)));
}

function resultOf(recorded: unknown): unknown {
  const value = recorded as { command: string; rowCount: number; rows: unknown; fields: unknown[] };
  const rank = new Map<string, number>();
  for (const field of Array.isArray(value.fields) ? value.fields : []) {
    const name = (field as Field | null)?.name;
    // A repeated name keeps its first position, as in pg's row object.
    if (typeof name === "string" && !rank.has(name)) rank.set(name, rank.size);
  }
  const rows = decodeValue(value.rows);
  const ordered = Array.isArray(rows) ? rows.map((row) => inColumnOrder(row, rank)) : rows;
  return { command: value.command, rowCount: value.rowCount, rows: ordered, fields: value.fields, oid: null };
}

/** pg's own read timeout, as `Client.query` sets it. In replay pg does not
 * run, so a query pending at the crash gets the same timer and error here.
 * The timer hook asks the CLI whether it ends before the crash (decision 240). */
function readTimedOut(client: unknown, config: QueryConfig): (() => Promise<never>) | undefined {
  const ms = config.query_timeout || (client as { connectionParameters?: QueryConfig }).connectionParameters?.query_timeout;
  if (!ms) return undefined;
  return () => new Promise((_, reject) => setTimeout(() => reject(new Error("Query read timeout")), ms));
}

interface Parameters {
  statement_timeout?: unknown;
  lock_timeout?: unknown;
  options?: unknown;
}

/** The deadlines of each client's session in replay (decision 303). */
const SESSIONS = new WeakMap<object, string | undefined>();

/** The session of `client`: first the deadlines of its config (`pg` sends
 * them when it connects), then those of the SET statements that it ran. */
function sessionOf(client: object): string | undefined {
  if (SESSIONS.has(client)) return SESSIONS.get(client);
  const given = (client as { connectionParameters?: Parameters }).connectionParameters ?? {};
  const sets: string[] = [];
  for (const name of ["statement_timeout", "lock_timeout"] as const) {
    if (typeof given[name] === "number") sets.push(`SET ${name} = ${given[name]}`);
  }
  // `options: "-c lock_timeout=1s"`, as libpq takes it.
  const options = typeof given.options === "string" ? given.options : "";
  for (const [, name, value] of options.matchAll(/(?:-c\s*|--)([a-z_]+)=(\S+)/g)) sets.push(`SET ${name} = '${value}'`);
  const session = sets.reduce<string | undefined>((at, sql) => sessionAfter("postgres", sql, at), undefined);
  SESSIONS.set(client, session);
  return session;
}

/** The error of `pg` for a statement that a server deadline ended. */
function pgError(expired: Expired): Error {
  return errorFromJson({ name: "error", message: expired.message, code: expired.sqlstate });
}

function queryCall(config: QueryConfig): Call {
  return { kind: "database", call: { sql: config.text, params: encodeValue(config.values ?? []) } };
}

function hookedQuery(realQuery: Query): Query {
  return function query(this: unknown, ...args: unknown[]): unknown {
    const parsed = queryArguments(args);
    if (!parsed || passThrough()) return realQuery.apply(this, args);
    const { config, callback } = parsed;
    const replayed = currentMode() === "replay" && this !== null && typeof this === "object";
    const session = replayed ? sessionOf(this) : undefined;
    const run = effect(
      () => queryCall(config),
      // The app's own argument shape: a config object makes pg copy it.
      () => {
        const values = seededValues(config.values);
        const shape = values === config.values ? config : { ...config, values };
        return liveQuery(this, realQuery, typeof args[0] === "string" ? [config.text, values] : [shape]);
      },
      resultOf,
      undefined,
      readTimedOut(this, config),
      serverDeadline("postgres", config.text, session, pgError),
    );
    const done = (result: unknown): unknown => {
      if (replayed) SESSIONS.set(this, sessionAfter("postgres", config.text, SESSIONS.get(this)));
      return result;
    };
    // One `then` for each query: every promise runs the async hooks (decision 326).
    if (!callback) return run.then(done, rethrow);
    run.then(
      (result) => {
        let value: unknown;
        try {
          value = done(result);
        } catch (error) {
          return callback(appError(error));
        }
        callback(null, value);
      },
      (error: unknown) => callback(appError(error)),
    );
    return undefined;
  };
}

interface Endpoint {
  host?: string;
  port?: number;
  user?: string;
  database?: string;
  password?: unknown;
  ssl?: unknown;
}

/** Seeded replay: points a client at the bridge of the seeded Postgres
 * (decision 338) as user `reproit` with no password and no TLS, whatever the
 * app configured. In replay the app's URL is a mask. pg reads these fields
 * only when it connects, so the client was built with the app's config. */
function useSeeded(client: Endpoint & { connectionParameters?: Endpoint; connection?: { ssl?: unknown } }, target: SeededSql): void {
  const address = seededAddress("postgres");
  // pg takes the folder of a socket named `.s.PGSQL.<port>`.
  const [host, port] = "path" in address ? [dirname(address.path), 5432] : [address.host, address.port];
  for (const endpoint of [client, client.connectionParameters ?? {}]) {
    endpoint.host = host;
    endpoint.port = port;
    endpoint.user = "reproit";
    endpoint.database = target.database;
    endpoint.password = null;
    endpoint.ssl = false;
  }
  if (client.connection) client.connection.ssl = false;
}

/** Connecting is quiet driver work: building a client reads PG* variables,
 * and a pool connects in whichever operation runs first. In replay,
 * connecting does nothing, and in seeded replay it connects to the seeded
 * server. */
function hookedConnect(realConnect: Query): Query {
  return function connect(this: Endpoint, ...args: unknown[]): unknown {
    const callback = args.find((arg) => typeof arg === "function") as ((error: unknown) => void) | undefined;
    const target = seededSql("postgres");
    if (target) useSeeded(this, target);
    else if (currentMode() === "replay") {
      if (callback) {
        process.nextTick(() => callback(null));
        return undefined;
      }
      return Promise.resolve();
    }
    const bound = bindCaller(args);
    return driverWork(() => realConnect.apply(this, bound));
  };
}

function hookedPoolConnect(realConnect: Query): Query {
  return function connect(this: { _idle?: unknown[] }, ...args: unknown[]): unknown {
    const own = poolCallback(args);
    // With an idle client the pool connects nothing, so there is no driver
    // work to suppress.
    if ((this._idle?.length ?? 0) > 0) return realConnect.apply(this, own);
    const bound = bindCaller(own);
    return driverWork(() => realConnect.apply(this, bound));
  };
}

/** `Pool.query` waits for a client before it calls `Client.query`, so the
 * statement is pending from the start of that wait (decision 240). */
function hookedPoolQuery(realQuery: Query): Query {
  return function query(this: unknown, ...args: unknown[]): unknown {
    const builder = (): (() => Call) | null => {
      const parsed = queryArguments(args);
      return parsed ? () => queryCall(parsed.config) : null;
    };
    return waitForPool(builder, () => realQuery.apply(this, args));
  };
}

export function install(require: NodeJS.Require): void {
  let pg: Partial<PgModule>;
  try {
    pg = require("pg") as Partial<PgModule>;
  } catch {
    return;
  }
  const client = pg.Client?.prototype ?? {};
  const shape = { "Client.prototype.query": client.query, "Client.prototype.connect": client.connect, "Client.prototype.end": client.end };
  const pool = pg.Pool ? { "Pool.prototype.connect": pg.Pool.prototype?.connect, "Pool.prototype.query": pg.Pool.prototype?.query } : {};
  if (!fits(require, "pg", { ...shape, ...pool })) return;
  client.query = hookedQuery(client.query as Query);
  client.connect = hookedConnect(client.connect as Query);
  if (currentMode() === "replay" && !seededSql("postgres")) {
    client.end = function end(...args: unknown[]): unknown {
      const callback = args.find((arg) => typeof arg === "function") as (() => void) | undefined;
      if (callback) process.nextTick(callback);
      return callback ? undefined : Promise.resolve();
    };
  }
  if (pg.Pool) {
    pg.Pool.prototype.connect = hookedPoolConnect(pg.Pool.prototype.connect as Query);
    pg.Pool.prototype.query = hookedPoolQuery(pg.Pool.prototype.query as Query);
  }
}
