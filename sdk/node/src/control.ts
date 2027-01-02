import net from 'node:net';
import { CLIENT_GONE, attempt, strictJson } from './hooks.ts';

const MAX_LINE_BYTES = 8 * 1024 * 1024;
const RETRY_AFTER_MS = 5_000;
/** How long the shim leaves an engine alone that did not answer in time. */
const BREAKER_COOLDOWN_MS = 30_000;
/** How long one reply lets the next handlers run without theirs. A hung engine is found by then. */
const NO_WAIT_LEASE_MS = 1_000;
// The package version. scripts/bump-version.sh and scripts/check-versions.sh edit and read it.
const SDK_VERSION = '0.5.1';

export type Mode = 'record' | 'replay';
export type Frame = { t: string } & Record<string, unknown>;
export interface Reply {
  id: number;
  t: string;
  mode?: unknown;
  ticks?: unknown;
  payload?: unknown;
  metadata?: unknown;
  message?: unknown;
  capture_response?: unknown;
  no_wait?: unknown;
}

/** What `start` gives for a frame whose reply nothing waits for. The engine allowed that, and it
 *  then never asks for the response. */
const UNWAITED: Reply = { id: 0, t: 'ok' };

/** Ends an op that must leave no capture. */
const abandon = (op: unknown): Frame =>
  ({ t: 'end', op, outcome: { status: CLIENT_GONE, error: null }, ticks: {} });

/** One line, and the type of the frame that it holds. The engine refuses one that is too long or no
 *  JSON, and the op would stay open there and take the calls of later requests. So such a `start`,
 *  for example a body full of NUL bytes, goes as a `skip` of the same op, and such an `end` costs
 *  the capture only. */
function encode(id: number, msg: Frame): { t: string; line: string } {
  const text = attempt(() => strictJson({ id, ...msg }), undefined);
  const { t, op } = msg;
  const fits = text !== undefined && Buffer.byteLength(text) < MAX_LINE_BYTES;
  if (fits) return { t, line: `${text}\n` };
  if (t !== 'start') return { t: 'end', line: `${JSON.stringify({ id, ...abandon(op) })}\n` };
  const { target } = msg['req'] as { target: string };
  const reason = text === undefined ? 'unreadable' : 'too_large';
  return encode(id, { t: 'skip', op, target, reason });
}

/** Why no reply came: the engine did not answer in time, or the link is gone. */
type Miss = 'late' | 'lost';
type Link = 'up' | Miss;

/** One NDJSON connection to the engine. Frames are multiplexed by `id`.
 *
 *  An engine that hangs must not slow down each request. So a missed deadline in record mode opens
 *  a breaker: ops then run unrecorded without a wait. After the cooldown one op tries again. The
 *  connection stays open, because the engine takes an op that is open at a close as a crash. */
export class Control {
  /** Only tests change it. */
  static cooldownMs = BREAKER_COOLDOWN_MS;
  mode: Mode | undefined;
  #host: string;
  #port: number;
  #sock: net.Socket | undefined;
  #link: Promise<Link> | undefined;
  #nextId = 1;
  #retryAt = 0;
  #pending = new Map<number, (reply: Reply | Miss) => void>();
  /** Replay must fail closed, so its breaker never opens. */
  #replay: boolean;
  /** When the open breaker lets one op try again. Undefined while it is closed. */
  #openUntil: number | undefined;
  #probing = false;
  /** The `no_wait` value of the next `start`. Undefined until the engine allows it once on this
   *  connection, and false after it took that back. */
  #noWait: boolean | undefined;
  /** When the last reply that allowed it came. */
  #allowedAtMs = 0;
  /** The deadline of each `start` that nothing waits for, oldest first. */
  #unwaited = new Map<number, number>();

  constructor(host: string, port: number, replay = false) {
    this.#host = host;
    this.#port = port;
    this.#replay = replay;
  }

  /** Connects and says hello once, for all callers. */
  connect(timeoutMs: number): Promise<Link> {
    if (this.#link) return this.#link;
    if (performance.now() < this.#retryAt) return Promise.resolve('lost');
    const link = this.#open(timeoutMs);
    this.#link = link;
    void link.then((state) => {
      if (state === 'up') return;
      if (this.#link === link) this.#link = undefined;
      if (state === 'late' && this.#trip()) return;
      this.#retryAt = performance.now() + RETRY_AFTER_MS;
    });
    return link;
  }

  /** Opens an op with the frame that `make` gives for the mode. It waits for the reply, unless the
   *  engine allowed not to. Null means that the op runs without the engine. All of it takes at most
   *  `timeoutMs`. */
  async start(make: (mode: Mode) => Frame | undefined, timeoutMs: number): Promise<Reply | null> {
    if (this.#overdue().length) await this.#expire();
    const probe = this.#openUntil !== undefined;
    if (probe && (this.#probing || performance.now() < this.#openUntil!)) return null;
    this.#probing ||= probe;
    let got: Reply | Miss = 'lost';
    try {
      const deadline = performance.now() + timeoutMs;
      const link = await this.connect(timeoutMs);
      const frame = link === 'up' ? make(this.mode!) : undefined;
      if (!frame) {
        if (link === 'late') got = link;
        return null;
      }
      // An engine that left a whole frame unread is still stuck, so give it no more to hold.
      const stuck = probe && (this.#sock?.writableLength ?? 0) > MAX_LINE_BYTES;
      if (frame.t === 'start' && this.#noWait !== undefined) frame['no_wait'] = this.#noWait;
      const fresh = this.#noWait && performance.now() - this.#allowedAtMs <= NO_WAIT_LEASE_MS;
      const left = Math.max(1, deadline - performance.now());
      const asked = stuck ? 'late' : this.#ask(frame, left, !probe && fresh);
      if (asked === UNWAITED) return asked;
      got = await asked;
      // The engine can still read the frame later, and then the op must not stay open there.
      if (got === 'late' && !stuck && this.mode === 'record') {
        this.#sock?.write(encode(this.#nextId++, abandon(frame['op'])).line);
      }
      return typeof got === 'string' ? null : got;
    } finally {
      if (probe) this.#probing = false;
      if (got === 'late') this.#trip();
      else if (probe || typeof got !== 'string') this.#openUntil = undefined;
    }
  }

  /** Sends a frame and waits for the reply with the same id. Null on timeout or a lost link.
   *  Callers that do not need the reply just ignore the promise. */
  async call(msg: Frame, timeoutMs: number): Promise<Reply | null> {
    const got = await this.#ask(msg, timeoutMs);
    return typeof got === 'string' ? null : got;
  }

  /** Opens the breaker for one cooldown. False in replay, where it does not exist. */
  #trip(): boolean {
    if (this.#replay || this.mode === 'replay') return false;
    const now = performance.now();
    if (now >= (this.#openUntil ?? 0)) this.#openUntil = now + Control.cooldownMs;
    return true;
  }

  /** Queues the frame now. With `mayRun`, a `start` that fits in it gets no promise. */
  #ask(msg: Frame, timeoutMs: number, mayRun = false): Promise<Reply | Miss> | typeof UNWAITED {
    const sock = this.#sock;
    if (!sock || sock.destroyed) return Promise.resolve('lost');
    const id = this.#nextId++;
    const { t, line } = encode(id, msg);
    if (mayRun && t === 'start') {
      this.#unwaited.set(id, performance.now() + timeoutMs);
      sock.write(line);
      return UNWAITED;
    }
    // Node must not exit while a reply is due: a script may have nothing else to wait for.
    sock.ref();
    return new Promise((resolve) => {
      const timer = setTimeout(() => this.#settle(id, 'late'), timeoutMs);
      timer.unref();
      this.#pending.set(id, (reply) => {
        clearTimeout(timer);
        // Here and not after the promise, so that the replies count in the order they came.
        if (t === 'start') this.#learn(reply);
        resolve(reply);
      });
      sock.write(line, (err) => {
        if (err) this.#settle(id, 'lost');
      });
    });
  }

  /** Resolves when the kernel has all the frames, or after `timeoutMs`. Only a frame that is
   *  larger than the socket buffer, or an engine that does not read, costs a wait. */
  async flushed(timeoutMs: number): Promise<void> {
    const sock = this.#sock;
    if (!sock?.writableLength) return;
    await new Promise<void>((resolve) => {
      const timer = setTimeout(resolve, timeoutMs);
      sock.write('', () => { clearTimeout(timer); resolve(); });
    });
  }

  /** Takes the permission to not wait from a reply to `start`, or drops it. */
  #learn(reply: Reply | Miss): void {
    if (typeof reply === 'string' || reply.t !== 'ok' || this.mode !== 'record') return;
    if (reply.no_wait === true) {
      this.#noWait = true;
      this.#allowedAtMs = performance.now();
    } else if (this.#noWait) this.#noWait = false;
  }

  #overdue(): number[] {
    const now = performance.now();
    const ids: number[] = [];
    for (const [id, dueMs] of this.#unwaited) {
      if (now < dueMs) break;
      ids.push(id);
    }
    return ids;
  }

  /** Opens the breaker for an unwaited `start` with no reply in time. It needs no timer, because
   *  only a later `start` cares. A handler that blocked the loop can leave a reply unread, so the
   *  socket gets one turn first. */
  async #expire(): Promise<void> {
    await new Promise((resolve) => setImmediate(resolve));
    for (const id of this.#overdue()) {
      this.#unwaited.delete(id);
      this.#trip();
    }
  }

  #settle(id: number, reply: Reply | Miss): void {
    if (this.#unwaited.delete(id)) return this.#learn(reply);
    this.#pending.get(id)?.(reply);
    this.#pending.delete(id);
    if (!this.#pending.size) this.#sock?.unref();
  }

  #open(timeoutMs: number): Promise<Link> {
    return new Promise((resolve) => {
      const sock = net.connect(this.#port, this.#host);
      // A full accept queue, or an engine that says no hello. No op is open yet, so close it.
      const timer = setTimeout(() => { resolve('late'); sock.destroy(); }, timeoutMs);
      timer.unref();
      let buf = '';
      sock.setEncoding('utf8');
      sock.setNoDelay(true);
      sock.on('data', (chunk: string) => {
        buf += chunk;
        let nl = buf.indexOf('\n');
        while (nl >= 0) {
          this.#onLine(buf.slice(0, nl));
          buf = buf.slice(nl + 1);
          nl = buf.indexOf('\n');
        }
        if (buf.length > MAX_LINE_BYTES) sock.destroy();
      });
      const drop = (): void => {
        clearTimeout(timer);
        if (this.#sock === sock) {
          this.#sock = undefined;
          this.#link = undefined;
          this.#noWait = undefined;
          this.#unwaited.clear();
        }
        for (const id of [...this.#pending.keys()]) this.#settle(id, 'lost');
        resolve('lost');
      };
      sock.on('error', drop);
      sock.on('close', drop);
      sock.once('connect', () => {
        this.#sock = sock;
        void this.call({ t: 'hello', sdk: 'node', version: SDK_VERSION }, timeoutMs).then((r) => {
          if (!r) return; // The timer or the close above has the answer.
          const mode = r.t === 'hello' ? r.mode : undefined;
          if (mode !== 'record' && mode !== 'replay') return void sock.destroy();
          clearTimeout(timer);
          this.mode = mode;
          resolve('up');
        });
      });
    });
  }

  #onLine(line: string): void {
    let reply: unknown;
    try {
      reply = JSON.parse(line);
    } catch {
      return;
    }
    if (typeof reply !== 'object' || reply === null) return;
    const r = reply as Reply;
    if (typeof r.id === 'number' && typeof r.t === 'string') this.#settle(r.id, r);
  }
}
