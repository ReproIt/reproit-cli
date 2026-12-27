// Records node-postgres in process, from the bytes on its socket. It follows the Postgres proxy
// (crates/proxy/src/pg_trip.rs and pg.rs): one call is the client messages up to Sync, one simple
// Query, or a Flush, and the reply is the exact backend bytes, so replay needs no new format.
import { type Effect, MAX_BODY_BYTES, bodyOf } from '../edge/capsule.ts';
import { type PgStep, callKey } from '../edge/calls.ts';
import { type Op, attribute, slot, warn } from '../edge/ops.ts';
import { isSession, isSetup } from './pg-session.ts';

const TAG = /\/\*reproit:([A-Za-z0-9_-]{1,64})\*\/ ?/;
/** `pg.ts` puts the tag in front. The same text later in the SQL can be in a literal. */
const FRONT_TAG = new RegExp(`^${TAG.source}`);
const PARSE_COMPLETE = Buffer.from([0x31, 0, 0, 0, 4]);
const MAX_NAMES = 10_000;
const NOTHING = Buffer.alloc(0);
/** `isSetup` SQL that a connection sent this early is its setup. A warm function sent it in an
 *  earlier invocation, and a fresh replay process sends it again. */
const SETUP_TRIPS = 20;
const NOTIFICATION = 0x41;

/** A finished round trip that waits for its reply. `flushed` counts the completion messages that
 *  end it. Without it, the reply ends at ReadyForQuery. */
interface Trip {
  steps: PgStep[];
  support: boolean;
  setup: boolean;
  /** The reply of a warm named statement lacks the ParseComplete that replay will ask for. */
  cold: boolean;
  op: Op | undefined;
  fill: ReturnType<typeof slot> | undefined;
  flushed: number | undefined;
}

class Fields {
  private at = 0;
  private readonly buf: Buffer;
  constructor(buf: Buffer) { this.buf = buf; }
  byte(): number { return this.buf.readUInt8(this.at++); }
  count(): number { this.at += 2; return this.buf.readUInt16BE(this.at - 2); }
  text(): string {
    const end = this.buf.indexOf(0, this.at);
    if (end < 0) throw new Error('unterminated string');
    const text = this.buf.toString('utf8', this.at, end);
    this.at = end + 1;
    return text;
  }
  value(): Buffer | null {
    const len = this.buf.readInt32BE(this.at);
    this.at += 4;
    if (len < 0) return null;
    if (this.at + len > this.buf.length) throw new Error('short value');
    this.at += len;
    return this.buf.subarray(this.at - len, this.at);
  }
  skip(bytes: number): void { this.at += bytes; }
  rest(): Buffer { return this.buf.subarray(this.at); }
}

function encode(tag: number, body: Buffer): Buffer {
  const head = Buffer.alloc(5);
  head.writeUInt8(tag);
  head.writeInt32BE(body.length + 4, 1);
  return Buffer.concat([head, body]);
}

/** The errors here are our own or a Buffer range check, so they hold no data of the app. */
const why = (err: unknown): string => (err instanceof Error ? err.message : 'unknown error');

/** The recorder of one connection. An error stops it, and the bytes still go through. */
export class PgTap {
  private readonly statements = new Map<string, string>();
  private readonly portals = new Map<string, Omit<PgStep, 'execute'>>();
  private readonly parsedIn = new WeakMap<Op, Set<string>>();
  private readonly setup = new Map<string, Effect>();
  private trips = 0;
  private steps: PgStep[] = [];
  private openBind: { step: PgStep; portal: string } | undefined;
  private tag: string | undefined;
  /** The op whose query is being written, for a named statement, which has no comment. */
  sender: string | undefined;
  private cold = false;
  private parsed = new Set<string>();
  private answered = 0;
  private readonly waiting: Trip[] = [];
  /** The type and length of the message that is coming in, and the bytes of it still to come. */
  private head: Buffer = NOTHING;
  private left = 0;
  /** That message answers no call, so it must not go into the reply of the next one. */
  private unasked = false;
  /** The pieces of that message, or nothing when no capture can use it. */
  private part: Buffer[] | undefined;
  /** The reply of the first trip that waits, and its size. Past the limit none of it is kept. */
  private reply: Buffer[] = [];
  private size = 0;
  private done = 0;
  private held: { trip: Trip; reply: Buffer[] | undefined } | undefined;
  /** Why the recording stopped. */
  private broken: string | undefined;

  /** Reads client messages and returns the bytes to send, without the op comment. */
  sent(data: Buffer): Buffer {
    if (this.broken !== undefined) {
      const op = attribute(TAG.exec(data.toString('latin1'))?.[1] ?? this.sender);
      if (op) {
        op.lost = true;
        warn('pg', 'capture dropped: a Postgres connection can no longer be recorded ' +
          `(${this.broken}). Run this service under "reproit proxy".`);
      }
      return data;
    }
    try {
      const out: Buffer[] = [];
      for (let at = 0; at < data.length;) {
        const end = at + 1 + data.readInt32BE(at + 1);
        // node-postgres writes whole messages.
        if (end > data.length) throw new Error('partial message');
        out.push(this.message(data.subarray(at, end)));
        at = end;
      }
      return Buffer.concat(out);
    } catch (err) {
      this.stop(why(err), this.owner());
      return data;
    }
  }

  private message(raw: Buffer): Buffer {
    const kind = String.fromCharCode(raw.readUInt8());
    const f = new Fields(raw.subarray(5));
    let out = raw;
    if ('PBDEC'.includes(kind)) this.answered++;
    switch (kind) {
      case 'Q': {
        const sql = this.untag(f.text());
        this.steps.push({ sql, params: [], execute: true });
        out = encode(raw[0]!, Buffer.from(`${sql}\0`));
        this.finish(undefined);
        break;
      }
      case 'P': {
        const name = f.text();
        const sql = this.untag(f.text());
        this.name(this.statements, name, sql);
        this.parsed.add(name);
        this.steps.push({ sql, params: [], execute: false });
        out = encode(raw[0]!, Buffer.concat([Buffer.from(`${name}\0${sql}\0`), f.rest()]));
        break;
      }
      case 'B': this.bind(f); break;
      case 'E': this.execute(f.text()); break;
      case 'C': (f.byte() === 0x53 ? this.statements : this.portals).delete(f.text()); break;
      case 'S': this.finish(undefined); break;
      case 'H': if (this.answered) this.finish(this.answered); break;
      case 'D': case 'X': break;
      default: throw new Error('a message that is not recorded, such as COPY');
    }
    return out;
  }

  private untag(sql: string): string {
    this.tag ??= FRONT_TAG.exec(sql)?.[1];
    return sql.replace(FRONT_TAG, '');
  }

  private name<T>(map: Map<string, T>, name: string, value: T): void {
    if (map.size >= MAX_NAMES) throw new Error('too many names');
    map.set(name, value);
  }

  private bind(f: Fields): void {
    const [portal, statement] = [f.text(), f.text()];
    f.skip(f.count() * 2);
    const params = Array.from({ length: f.count() }, () => {
      const value = f.value();
      return value && bodyOf(value);
    });
    const sql = this.statements.get(statement);
    if (sql === undefined) throw new Error('unknown statement');
    if (statement && !this.parsed.has(statement) && !this.steps.length) {
      const op = this.owner();
      const seen = op && (this.parsedIn.get(op) ?? new Set());
      if (op && seen && !seen.has(statement)) {
        this.parsedIn.set(op, seen.add(statement));
        this.steps.push({ sql, params: [], execute: false });
        this.cold = true;
      }
    }
    const step = { sql, params, execute: false };
    this.name(this.portals, portal, { sql, params });
    this.steps.push(step);
    this.openBind = { step, portal };
  }

  private execute(portal: string): void {
    const open = this.openBind;
    this.openBind = undefined;
    if (open?.portal === portal) { open.step.execute = true; return; }
    const known = this.portals.get(portal);
    if (!known) throw new Error('unknown portal');
    this.steps.push({ ...known, execute: true });
  }

  private owner(): Op | undefined { return attribute(this.tag ?? this.sender); }

  private finish(flushed: number | undefined): void {
    const { steps, cold } = this;
    const op = steps.length ? this.owner() : undefined;
    if (op) {
      const seen = this.parsedIn.get(op) ?? new Set<string>();
      for (const name of this.parsed) if (name) seen.add(name);
      this.parsedIn.set(op, seen);
    }
    const session = steps.length > 0 && steps.every((s) => isSession(s.sql));
    const support = session || !steps.some((s) => s.execute);
    const setup = isSetup(steps) && ++this.trips <= SETUP_TRIPS;
    for (const effect of op ? this.setup.values() : []) addSupport(op!, effect);
    // A support reply takes no place in the call order.
    const fill = op && steps.length && !support ? slot(op) : undefined;
    this.waiting.push({ steps, support, setup, cold, op, fill, flushed });
    this.steps = [];
    this.openBind = undefined;
    this.tag = undefined;
    this.cold = false;
    this.parsed = new Set();
    this.answered = 0;
  }

  /** Reads backend bytes. A message that no capture can use is counted and never kept. */
  received(data: Buffer): void {
    if (this.broken !== undefined) return;
    try {
      for (let at = 0; at < data.length;) {
        if (this.head.length < 5) {
          if (!this.head.length) this.unasked = !this.waiting.length || data[at] === NOTIFICATION;
          const take = data.subarray(at, at + 5 - this.head.length);
          this.head = Buffer.concat([this.head, take]);
          at += take.length;
          if (this.head.length < 5) return;
          this.begin();
        }
        const body = data.subarray(at, at + this.left);
        this.part?.push(body);
        this.left -= body.length;
        at += body.length;
        if (!this.left) this.frame();
      }
    } catch (err) {
      this.stop(why(err));
    }
  }

  private begin(): void {
    const length = this.head.readInt32BE(1);
    if (length < 4) throw new Error('bad message length');
    this.left = length - 4;
    const trip = this.unasked ? undefined : this.waiting[0];
    // Kept for the capture of an op, the setup of the connection, and the ReadyForQuery of an
    // empty round trip.
    if (!trip || (!trip.op && !trip.setup && trip.steps.length)) return;
    this.size += 1 + length;
    if (this.size <= MAX_BODY_BYTES) this.part = [this.head];
    else this.reply = [];
  }

  private frame(): void {
    const kind = String.fromCharCode(this.head[0]!);
    const raw = this.part && Buffer.concat(this.part);
    this.head = NOTHING;
    this.part = undefined;
    // A notification has the payload of another session, also in the middle of a reply.
    const trip = this.unasked ? undefined : this.waiting[0];
    if (!trip) return;
    if ('GHWdc'.includes(kind)) throw new Error('COPY is not recorded');
    if (raw) this.reply.push(raw);
    if (trip.flushed !== undefined && '12TnCsI3'.includes(kind)) this.done++;
    const complete = trip.flushed === undefined ? kind === 'Z' : kind === 'E' || this.done >= trip.flushed;
    if (!complete) return;
    const whole = trip.cold ? [PARSE_COMPLETE, ...this.reply] : this.reply;
    const reply = this.size > MAX_BODY_BYTES ? undefined : whole;
    this.waiting.shift();
    this.reply = [];
    this.size = 0;
    this.done = 0;
    // The Sync of an empty round trip ends the flushed one before it. Its ReadyForQuery goes on
    // that reply, so replay sends the real transaction status.
    if (this.held) {
      if (!trip.steps.length && raw) this.held.reply?.push(raw);
      this.record(this.held.trip, this.held.reply);
      this.held = undefined;
    }
    if (trip.flushed === undefined) this.record(trip, reply);
    else this.held = { trip, reply };
  }

  private record({ steps, support, setup, op, fill }: Trip, reply: Buffer[] | undefined): void {
    if (!steps.length || (!op && !setup)) return;
    // The messages that were added can take a reply just under the limit past it.
    if (!reply || reply.reduce((n, b) => n + b.length, 0) > MAX_BODY_BYTES) return void fill?.();
    const call = { postgres: { steps } };
    const effect = { call, reply: { postgres: { wire: bodyOf(Buffer.concat(reply)) } } };
    fill?.(effect);
    if (!support) return;
    const keyed = { key: callKey(call), ...effect };
    if (setup) this.setup.set(keyed.key, keyed);
    if (op) addSupport(op, keyed);
  }

  /** Ends the recording. The ops that wait for a reply, and `sender`, would replay without it. An
   *  idle connection that closes during another op does not concern that op. */
  stop(reason = 'the connection closed', sender?: Op): void {
    this.broken ??= reason;
    if (sender) sender.lost = true;
    for (const trip of this.waiting) if (trip.op) { trip.op.lost = true; trip.fill?.(); }
    if (this.held) { this.held.trip.fill?.(); this.held = undefined; }
    this.waiting.length = 0;
    this.reply = [];
    this.head = NOTHING;
    this.part = undefined;
  }
}

export function addSupport(op: Op, effect: Effect): void {
  // Redaction changes an effect in place, and a connection keeps its own for later ops.
  if (!op.support.some((e) => e.key === effect.key)) op.support.push(structuredClone(effect));
}
