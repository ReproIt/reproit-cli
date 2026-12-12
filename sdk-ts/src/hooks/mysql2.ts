// MySQL through `mysql2`, with its callback API and `mysql2/promise`. Replaces
// query and execute of the connection class, which pools, pool connections,
// and the promise wrappers all call. Each call is a database call with
// system `mysql` (design "Driver adapters"). In seeded replay of MySQL
// (decision 227) each call runs live against the seeded server.
//
// mysql2 opens its socket in the connection constructor. In replay each
// connection gets a socket that goes nowhere, and each protocol command
// (handshake, ping, reset, quit) ends at once, so no connection reaches a
// server. In seeded replay every connection goes to the seeded socket. A
// pool that opens a connection does driver work, as in pg.ts.

import { EventEmitter } from "node:events";
import { Duplex } from "node:stream";

import { Lazy } from "../buffer.ts";
import { fits } from "../drift.ts";
import type { Call } from "../engine.ts";
import {
  bindCaller, current, currentMode, driverWork, effect, type Expired, HookError, markIncomplete, passThrough, poolCallback, quietly,
  seededAddress, type SeededAddress, type SeededSql, seededSql, seededValues, serverDeadline, sessionAfter, waitForPool,
} from "../mode.ts";
import { decodeValue, encodeValue, inColumnOrder } from "./pg.ts";
import { owner } from "./redis.ts";

type Method = (...args: unknown[]) => unknown;
type Callback = (error: Error | null, rows?: unknown, fields?: unknown) => void;

/** A protocol command of mysql2: a Query a pool passes to `query`, or what
 * `query` and `execute` return. */
interface Command extends EventEmitter {
  sql?: unknown;
  values?: unknown;
  timeout?: unknown;
  onResult?: Callback;
  handshake?: unknown;
}

interface Connection {
  config?: { namedPlaceholders?: unknown };
  format?: (sql: string, values: unknown) => string;
}

/** One call of `query` or `execute`, with the app's arguments normalized. */
interface Statement {
  sql: string;
  values: unknown;
  callback: Callback | undefined;
  /** The Query that a pool passed in, not text or options. */
  command: Command | null;
  named: boolean;
  /** mysql2's own timeout of the call, in ms. */
  timeout: unknown;
}

function statementOf(args: unknown[], execute: boolean): Statement | null {
  const [first, second, third] = args;
  if (first instanceof EventEmitter) {
    const command = first as Command & { namedPlaceholders?: unknown };
    if (typeof command.sql !== "string") return null;
    const named = Boolean(command.namedPlaceholders);
    return { sql: command.sql, values: command.values, callback: command.onResult, command, named, timeout: command.timeout };
  }
  const callback = [second, third].find((arg) => typeof arg === "function") as Callback | undefined;
  const given = typeof second === "function" ? undefined : second;
  if (typeof first === "string") return { sql: first, values: given, callback, command: null, named: false, timeout: undefined };
  const options = first as { sql?: unknown; values?: unknown; namedPlaceholders?: unknown; timeout?: unknown } | null;
  if (typeof options?.sql !== "string") return null;
  // The two functions of mysql2 merge the values of options and arguments in
  // opposite order.
  const values = execute ? (options.values ?? given) : (given ?? options.values);
  return { sql: options.sql, values, callback, command: null, named: Boolean(options.namedPlaceholders), timeout: options.timeout };
}

/** The positional values: mysql2 binds a single value as a list of one, and
 * named placeholders as one object. */
function paramsOf(values: unknown): unknown[] {
  if (values === undefined) return [];
  return Array.isArray(values) ? values : [values];
}

/** mysql2 throws at once for values that `execute` cannot bind. The hook
 * leaves those calls to it, so the app sees the same throw. */
function bindable(statement: Statement, connection: Connection): boolean {
  const { values } = statement;
  if (values === undefined) return true;
  if (!Array.isArray(values)) return statement.named || Boolean(connection.config?.namedPlaceholders);
  return values.every((value) => value !== undefined && typeof value !== "function");
}

const COLUMN_KEYS = ["catalog", "schema", "name", "orgName", "table", "orgTable", "characterSet", "encoding",
  "columnLength", "columnType", "type", "flags", "decimals"];
const HEADER_KEYS = ["fieldCount", "affectedRows", "insertId", "info", "serverStatus", "warningStatus", "changedRows"];
const HEADER_RANK = new Map(HEADER_KEYS.map((key, index) => [key, index]));

/** The column metadata of one result, or null for a write. A ColumnDefinition
 * holds the raw packet, so only its public fields are kept. */
function columnsJson(fields: unknown): unknown {
  if (!Array.isArray(fields)) return null;
  const column = (field: Record<string, unknown>) => Object.fromEntries(COLUMN_KEYS.map((key) => [key, field[key] ?? null]));
  return fields.map(column);
}

/** True for the result of several statements (or a procedure call): one
 * field list or undefined per statement, not one ColumnDefinition per column. */
function isMultiple(fields: unknown): fields is unknown[] {
  return Array.isArray(fields) && fields.some((field) => field === undefined || Array.isArray(field));
}

function resultJson(rows: unknown, fields: unknown): unknown {
  if (isMultiple(fields) && Array.isArray(rows)) {
    return { multiple: true, rows: rows.map((each) => encodeValue(each, true)), fields: fields.map(columnsJson) };
  }
  return { rows: encodeValue(rows, true), fields: columnsJson(fields) };
}

// Replay gives these class names, so the app sees and prints the same shapes.
class ResultSetHeader {}
class ColumnDefinition {
  get db(): unknown {
    return (this as { schema?: unknown }).schema;
  }
}

function columnsOf(recorded: unknown): unknown {
  if (!Array.isArray(recorded)) return undefined;
  return recorded.map((column: object) => Object.assign(new ColumnDefinition(), column));
}

/** Rows in column order, or the write result of a statement. */
function rowsOf(recorded: unknown, columns: unknown): unknown {
  const value = decodeValue(recorded);
  if (!Array.isArray(value)) return Object.assign(new ResultSetHeader(), inColumnOrder(value, HEADER_RANK));
  const rank = new Map<string, number>();
  for (const column of Array.isArray(columns) ? (columns as { name?: unknown }[]) : []) {
    // A repeated name keeps its first position, as in mysql2's row object.
    if (typeof column?.name === "string" && !rank.has(column.name)) rank.set(column.name, rank.size);
  }
  return value.map((row) => inColumnOrder(row, rank));
}

interface Result {
  rows: unknown;
  fields: unknown;
}

function resultOf(recorded: unknown): Result {
  const value = recorded as { multiple?: boolean; rows?: unknown; fields?: unknown };
  const { rows, fields } = value;
  if (value.multiple && Array.isArray(rows) && Array.isArray(fields)) {
    return { rows: rows.map((each, index) => rowsOf(each, fields[index])), fields: fields.map(columnsOf) };
  }
  return { rows: rowsOf(value.rows, value.fields), fields: columnsOf(value.fields) };
}

interface MysqlError extends Error {
  code?: unknown;
  errno?: unknown;
  sqlState?: unknown;
  sqlMessage?: unknown;
  sql?: unknown;
  fatal?: unknown;
}

/** The recorded form of an error. Its `sql` holds the values written into
 * the text, so only whether it was there is kept. */
function errorOf(thrown: unknown): unknown {
  if (!(thrown instanceof Error)) return String(thrown);
  const { name, message, code, errno, sqlState, sqlMessage, sql, fatal } = thrown as MysqlError;
  return {
    name, message, code: code ?? null, errno: errno ?? null, sqlState: sqlState ?? null,
    sqlMessage: sqlMessage ?? null, sql: typeof sql === "string", fatal: fatal ?? null,
  };
}

/** A recorded error with mysql2's class and properties, in its order. */
function rebuiltError(recorded: unknown, sql: () => string): Error {
  if (typeof recorded !== "object" || recorded === null) return new Error(String(recorded));
  const fields = recorded as Record<string, unknown>;
  const error = new Error(typeof fields.message === "string" ? fields.message : "error") as Error & Record<string, unknown>;
  if (typeof fields.name === "string" && fields.name !== "Error") error.name = fields.name;
  for (const key of ["code", "errno", "sqlState", "sqlMessage"]) {
    if (fields[key] !== null && fields[key] !== undefined) error[key] = fields[key];
  }
  if (fields.sql === true) error.sql = sql();
  if (fields.fatal !== null && fields.fatal !== undefined) error.fatal = fields.fatal;
  return error;
}

/** The arguments for the real call, with `done` in place of the callback. */
function withCallback(args: unknown[], statement: Statement, done: Callback): unknown[] {
  if (statement.command) {
    statement.command.onResult = done;
    return [statement.command];
  }
  return args.map((arg) => (arg === statement.callback ? done : arg));
}

/** The arguments with the values that the seeded server takes (decision
 * 325). The statement keeps the app's values, so the call keeps the masks. */
function seededArgs(args: unknown[], statement: Statement): unknown[] {
  const values = seededValues(statement.values);
  if (values === statement.values) return args;
  if (statement.command) {
    statement.command.values = values;
    return args;
  }
  return args.map((arg, at) => {
    if (at === 1 && arg !== undefined && typeof arg !== "function") return values;
    if (at === 0 && arg && typeof arg === "object" && "values" in arg) return { ...arg, values };
    return arg;
  });
}

function statementCall(statement: Statement): Call {
  return { kind: "database", call: { system: "mysql", sql: statement.sql, params: encodeValue(paramsOf(statement.values)) } };
}

/** mysql2's own timeout. In replay mysql2 does not run, so a call pending at
 * the crash gets the same timer and error here. The timer hook asks the CLI
 * whether it ends before the crash (decision 240). */
function timedOut(ms: unknown): (() => Promise<never>) | undefined {
  if (typeof ms !== "number" || !(ms > 0)) return undefined;
  const error = (): Error => {
    const fields = { errorno: "PROTOCOL_SEQUENCE_TIMEOUT", code: "PROTOCOL_SEQUENCE_TIMEOUT", syscall: "query" };
    return Object.assign(new Error("Query inactivity timeout"), fields);
  };
  return () => new Promise((_, reject) => setTimeout(() => reject(error()), ms));
}

/** The deadlines of each connection's session in replay (decision 303). */
const SESSIONS = new WeakMap<object, string | undefined>();

/** The error of `mysql2` for a statement that a server deadline ended. */
function mysqlError(expired: Expired): Error {
  const fields = { code: expired.code, errno: expired.number, sqlState: expired.sqlstate, sqlMessage: expired.message };
  return Object.assign(new Error(expired.message), fields);
}

function hookedCall(real: Method, execute: boolean): Method {
  const name = execute ? "execute" : "query";
  return function call(this: Connection, ...args: unknown[]): unknown {
    if (passThrough()) return real.apply(this, args);
    const statement = statementOf(args, execute);
    if (!statement || (execute && !bindable(statement, this))) return real.apply(this, args);
    const { callback } = statement;
    if (!callback) {
      // Rows as events or a stream: the hook cannot see the end of the result.
      const context = current();
      if (context) markIncomplete(context, `a mysql2 ${name} with no callback is not recorded`);
      return real.apply(this, args);
    }
    let returned: unknown;
    const live = (): Promise<{ recorded: unknown; value: Result }> =>
      new Promise((resolve, reject) => {
        const done: Callback = (error, rows, fields) => {
          if (error) reject(error);
          else resolve({ recorded: new Lazy(() => resultJson(rows, fields)), value: { rows, fields } });
        };
        returned = real.apply(this, withCallback(seededArgs(args, statement), statement, done));
      });
    const params = paramsOf(statement.values);
    const replayed = currentMode() === "replay";
    const deadline = serverDeadline("mysql", statement.sql, replayed ? SESSIONS.get(this) : undefined, mysqlError);
    const run = effect(() => statementCall(statement), live, resultOf, errorOf, timedOut(statement.timeout), deadline);
    if (replayed) void run.then(() => SESSIONS.set(this, sessionAfter("mysql", statement.sql, SESSIONS.get(this))), () => undefined);
    // A pool releases its connection at the `end` of the command, after the
    // callback. The SDK's own `end` comes after the app's callback, quietly:
    // the release reads the clock.
    const ended = statement.command || returned === undefined ? new EventEmitter() : null;
    const finish = (error: Error | null, result?: Result): void => {
      callback(error, result?.rows, result?.fields);
      if (ended) quietly(() => ended.emit("end"));
    };
    const sql = (): string => (execute || !this.format ? statement.sql : this.format(statement.sql, params));
    run.then(
      (result) => finish(null, result),
      (error: Error) => finish(error instanceof HookError ? rebuiltError(error.recorded, sql) : error),
    );
    return ended ?? returned;
  };
}

/** Replay: every protocol command ends at once, with no server. The
 * handshake gets an empty hello, so the connection emits `connect`. */
function endAtOnce(this: unknown, command: Command): Command {
  if (command.constructor.name === "ClientHandshake") command.handshake = { connectionId: 0 };
  process.nextTick(() => {
    command.onResult?.(null);
    command.emit("end");
  });
  return command;
}

/** Replay: mysql2 connects in the constructor, to `config.stream` when the
 * config has one. Every config gets a socket that goes nowhere. */
function socketToNowhere(config: { prototype: object }): void {
  const nowhere = (): Duplex => new Duplex({ read() {}, write: (_chunk, _encoding, written: () => void) => written() });
  Object.defineProperty(config.prototype, "stream", { configurable: true, get: () => nowhere, set: () => {} });
}

/** Seeded replay: every config goes to the bridge of the seeded MySQL
 * (decision 338) as `root` with no password and no TLS, whatever the app
 * set, because in replay the app's settings are a mask. mysql2 writes these
 * fields in the config constructor, so the prototype holds them and ignores
 * the writes. The bridge starts when the first config reads its address. */
function useSeeded(config: { prototype: object }, target: SeededSql): void {
  let address: SeededAddress | undefined;
  const at = (): SeededAddress => (address ??= seededAddress("mysql"));
  const part = (key: string) => (): unknown => (at() as Record<string, unknown>)[key];
  const fixed: Record<string, () => unknown> = {
    socketPath: part("path"), host: part("host"), port: part("port"),
    user: () => "root", password: () => "", database: () => target.database, ssl: () => undefined,
  };
  for (const [name, get] of Object.entries(fixed)) {
    Object.defineProperty(config.prototype, name, { configurable: true, get, set: () => {} });
  }
}

/** A pool opens a connection in whichever operation asks first, so that is
 * driver work. With a free connection there is none. */
function hookedGetConnection(real: Method): Method {
  return function getConnection(this: { _freeConnections?: { length: number } }, ...args: unknown[]): unknown {
    const own = poolCallback(args);
    if ((this._freeConnections?.length ?? 0) > 0) return real.apply(this, own);
    const bound = bindCaller(own);
    return driverWork(() => real.apply(this, bound));
  };
}

/** `pool.query` and `pool.execute` wait for a connection before they call
 * the connection's method, so the statement is pending from the start of that
 * wait (decision 240). The checks are those of `hookedCall`. */
function hookedPoolCall(real: Method, execute: boolean): Method {
  return function call(this: { config?: { connectionConfig?: Connection["config"] } }, ...args: unknown[]): unknown {
    const statement = (): (() => Call) | null => {
      const found = statementOf(args, execute);
      if (!found?.callback || (execute && !bindable(found, { config: this.config?.connectionConfig }))) return null;
      return () => statementCall(found);
    };
    return waitForPool(statement, () => real.apply(this, args));
  };
}

/** A prepared statement runs through calls the hook does not see. */
function hookedPrepare(real: Method): Method {
  return function prepare(this: unknown, ...args: unknown[]): unknown {
    const context = passThrough() ? undefined : current();
    if (context) markIncomplete(context, "a mysql2 prepare is not recorded");
    return real.apply(this, args);
  };
}

interface Mysql2 {
  Connection?: { prototype: object };
  Pool?: { prototype: Record<string, unknown> };
  ConnectionConfig?: { prototype: object };
}

export function install(require: NodeJS.Require): void {
  let mysql: Mysql2;
  try {
    mysql = require("mysql2") as Mysql2;
  } catch {
    return;
  }
  // The methods live on a base class in mysql2 3.x, on Connection before.
  const probe = mysql.Connection ? Object.create(mysql.Connection.prototype) as object : undefined;
  const names = ["query", "execute", "prepare", "addCommand"];
  const methods = Object.fromEntries(names.map((name) => [name, probe && owner(probe, name)]));
  const shape = Object.fromEntries(names.map((name) => [`Connection.prototype.${name}`, methods[name]?.[name]]));
  const pool = mysql.Pool?.prototype;
  const config = mysql.ConnectionConfig;
  const poolShape = { "Pool.prototype.getConnection": pool?.getConnection, "Pool.prototype.query": pool?.query, "Pool.prototype.execute": pool?.execute };
  if (!fits(require, "mysql2", { ...shape, ...poolShape, ConnectionConfig: config })) return;
  const { query, execute, prepare, addCommand } = methods as Record<string, Record<string, unknown>>;
  if (!query || !execute || !prepare || !addCommand || !pool || !config) return;
  query.query = hookedCall(query.query as Method, false);
  execute.execute = hookedCall(execute.execute as Method, true);
  prepare.prepare = hookedPrepare(prepare.prepare as Method);
  pool.getConnection = hookedGetConnection(pool.getConnection as Method);
  pool.query = hookedPoolCall(pool.query as Method, false);
  pool.execute = hookedPoolCall(pool.execute as Method, true);
  const target = seededSql("mysql");
  if (target) useSeeded(config, target);
  else if (currentMode() === "replay") {
    addCommand.addCommand = endAtOnce;
    socketToNowhere(config);
  }
}
