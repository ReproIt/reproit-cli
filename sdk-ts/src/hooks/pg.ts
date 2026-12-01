// Postgres through `pg`. Replaces Client.prototype.query, which Pool,
// Prisma's pg adapter, Drizzle, and Knex all call. The Rust SDK's file for
// the same job is sqlx.rs, named after its driver too.
//
// Each query records its SQL, its parameters, and its result. In replay no
// socket is opened: connect does nothing and query returns the recording.
// Opening connections is driver work that depends on pool state, not on the
// app, so it is suppressed and never recorded.

import { Lazy } from "../buffer.ts";
import { bindCaller, currentMode, driverWork, effect, errorFromJson, HookError } from "../mode.ts";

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
    if (typeof tagged.$bigint === "string") return BigInt(tagged.$bigint);
    return Object.fromEntries(Object.entries(tagged).map(([key, item]) => [key, decodeValue(item)]));
  }
  return value;
}

interface QueryConfig {
  text: string;
  values?: unknown[];
  rowMode?: string;
  name?: string;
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

function resultJson(result: unknown): unknown {
  const value = result as { command?: string; rowCount?: number | null; rows?: unknown[]; fields?: { name: string; dataTypeID: number }[] };
  return {
    command: value.command ?? null,
    rowCount: value.rowCount ?? null,
    rows: encodeValue(value.rows ?? [], true),
    fields: (value.fields ?? []).map((field) => ({ name: field.name, dataTypeID: field.dataTypeID })),
  };
}

function resultOf(recorded: unknown): unknown {
  const value = recorded as { command: string; rowCount: number; rows: unknown; fields: unknown[] };
  return { command: value.command, rowCount: value.rowCount, rows: decodeValue(value.rows), fields: value.fields, oid: null };
}

function hookedQuery(realQuery: Query): Query {
  return function query(this: unknown, ...args: unknown[]): unknown {
    const parsed = queryArguments(args);
    if (!parsed || currentMode() === "off") return realQuery.apply(this, args);
    const { config, callback } = parsed;
    const run = effect(
      () => ({ kind: "database", call: { sql: config.text, params: encodeValue(config.values ?? []) } }),
      async () => {
        // The app's own argument shape: a config object makes pg copy it.
        const shape = typeof args[0] === "string" ? [config.text, config.values] : [config];
        const result = await (realQuery.apply(this, shape) as Promise<unknown>);
        // Encoded only if the operation is captured.
        return { recorded: new Lazy(() => resultJson(result)), value: result };
      },
      resultOf,
    ).catch((error: unknown) => {
      throw error instanceof HookError ? errorFromJson(error.recorded) : error;
    });
    if (!callback) return run;
    run.then(
      (result) => callback(null, result),
      (error: unknown) => callback(error),
    );
    return undefined;
  };
}

/** Connecting is quiet driver work: building a client reads PG* variables,
 * and a pool connects in whichever operation runs first. In replay,
 * connecting does nothing. */
function hookedConnect(realConnect: Query): Query {
  return function connect(this: unknown, ...args: unknown[]): unknown {
    const callback = args.find((arg) => typeof arg === "function") as ((error: unknown) => void) | undefined;
    if (currentMode() === "replay") {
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
    // With an idle client the pool connects nothing, so there is no driver
    // work to suppress.
    if ((this._idle?.length ?? 0) > 0) return realConnect.apply(this, args);
    const bound = bindCaller(args);
    return driverWork(() => realConnect.apply(this, bound));
  };
}

export function install(require: NodeJS.Require): void {
  let pg: PgModule;
  try {
    pg = require("pg") as PgModule;
  } catch {
    return;
  }
  const client = pg.Client.prototype;
  client.query = hookedQuery(client.query as Query);
  client.connect = hookedConnect(client.connect as Query);
  if (currentMode() === "replay") {
    client.end = function end(...args: unknown[]): unknown {
      const callback = args.find((arg) => typeof arg === "function") as (() => void) | undefined;
      if (callback) process.nextTick(callback);
      return callback ? undefined : Promise.resolve();
    };
  }
  if (pg.Pool) pg.Pool.prototype.connect = hookedPoolConnect(pg.Pool.prototype.connect as Query);
}
