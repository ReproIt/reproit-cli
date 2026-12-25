import net from 'node:net';

const MAX_LINE_BYTES = 8 * 1024 * 1024;
const RETRY_AFTER_MS = 5_000;
// The package version. scripts/bump-version.sh and scripts/check-versions.sh edit and read it.
const SDK_VERSION = '0.4.7';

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
}

/** One line. The engine refuses one over the limit, so a `start` that is too long, such as a body
 *  full of NUL bytes, goes as a `skip` of the same op. */
function encode(id: number, msg: Frame): string {
  const line = `${JSON.stringify({ id, ...msg })}\n`;
  if (msg.t !== 'start' || Buffer.byteLength(line) <= MAX_LINE_BYTES) return line;
  const { target } = msg['req'] as { target: string };
  return encode(id, { t: 'skip', op: msg['op'], target, reason: 'too_large' });
}

/** One NDJSON connection to the engine. Frames are multiplexed by `id`. */
export class Control {
  mode: Mode | undefined;
  #host: string;
  #port: number;
  #sock: net.Socket | undefined;
  #link: Promise<boolean> | undefined;
  #nextId = 1;
  #retryAt = 0;
  #pending = new Map<number, (reply: Reply | null) => void>();

  constructor(host: string, port: number) {
    this.#host = host;
    this.#port = port;
  }

  /** Connects and says hello once. Resolves false when the engine is unreachable. */
  ready(timeoutMs: number): Promise<boolean> {
    if (this.#link) return this.#link;
    if (performance.now() < this.#retryAt) return Promise.resolve(false);
    const link = this.#open(timeoutMs);
    this.#link = link;
    void link.then((ok) => {
      if (ok) return;
      if (this.#link === link) this.#link = undefined;
      this.#retryAt = performance.now() + RETRY_AFTER_MS;
    });
    return link;
  }

  /** Sends a frame and waits for the reply with the same id. Null on timeout or a lost link.
   *  Callers that do not need the reply just ignore the promise. */
  call(msg: Frame, timeoutMs: number): Promise<Reply | null> {
    const sock = this.#sock;
    if (!sock || sock.destroyed) return Promise.resolve(null);
    const id = this.#nextId++;
    // Node must not exit while a reply is due: a script may have nothing else to wait for.
    sock.ref();
    return new Promise((resolve) => {
      const timer = setTimeout(() => this.#settle(id, null), timeoutMs);
      timer.unref();
      this.#pending.set(id, (reply) => {
        clearTimeout(timer);
        resolve(reply);
      });
      sock.write(encode(id, msg), (err) => {
        if (err) this.#settle(id, null);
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

  #settle(id: number, reply: Reply | null): void {
    this.#pending.get(id)?.(reply);
    this.#pending.delete(id);
    if (!this.#pending.size) this.#sock?.unref();
  }

  #open(timeoutMs: number): Promise<boolean> {
    return new Promise((resolve) => {
      const sock = net.connect(this.#port, this.#host);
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
        if (this.#sock === sock) {
          this.#sock = undefined;
          this.#link = undefined;
        }
        for (const id of [...this.#pending.keys()]) this.#settle(id, null);
        resolve(false);
      };
      sock.on('error', drop);
      sock.on('close', drop);
      sock.once('connect', () => {
        this.#sock = sock;
        void this.call({ t: 'hello', sdk: 'node', version: SDK_VERSION }, timeoutMs).then((r) => {
          const mode = r?.t === 'hello' ? r.mode : undefined;
          if (mode !== 'record' && mode !== 'replay') return sock.destroy();
          this.mode = mode;
          resolve(true);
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
