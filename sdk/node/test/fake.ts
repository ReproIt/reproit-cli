import net from 'node:net';
import type { AddressInfo } from 'node:net';

export type Json = Record<string, any>;

export interface FakeOpts {
  mode: 'record' | 'replay';
  ticks?: Json;
  payload?: Json;
  garbage?: boolean;
  startError?: boolean;
  capture?: boolean;
}

/** A loopback control server that speaks the NDJSON protocol. It keeps every frame it gets. */
export class FakeControl {
  frames: Json[] = [];
  opts: FakeOpts;
  #server: net.Server;
  #socks = new Set<net.Socket>();

  constructor(opts: FakeOpts) {
    this.opts = opts;
    this.#server = net.createServer((sock) => {
      let buf = '';
      this.#socks.add(sock);
      sock.on('error', () => {});
      sock.on('data', (d) => {
        buf += d.toString();
        for (let nl = buf.indexOf('\n'); nl >= 0; nl = buf.indexOf('\n')) {
          this.#handle(sock, JSON.parse(buf.slice(0, nl)));
          buf = buf.slice(nl + 1);
        }
      });
    });
  }

  #handle(sock: net.Socket, f: Json): void {
    this.frames.push(f);
    const { mode, ticks, payload, garbage, startError } = this.opts;
    if (garbage) return void sock.write('this is not json\n{"id":"x"}\n');
    const reply: Json =
      f.t === 'hello' ? { t: 'hello', mode }
      : f.t === 'start' && startError ? { t: 'error', message: 'refused' }
      : f.t === 'start' && mode === 'replay' ? { t: 'ticks', ticks: ticks ?? {}, payload }
      : f.t === 'start' && this.opts.capture ? { t: 'ok', capture_response: true }
      : { t: 'ok' };
    sock.write(`${JSON.stringify({ id: f.id, ...reply })}\n`);
  }

  async listen(): Promise<string> {
    await new Promise<void>((r) => this.#server.listen(0, '127.0.0.1', r));
    return `127.0.0.1:${(this.#server.address() as AddressInfo).port}`;
  }

  of = (t: string): Json[] => this.frames.filter((f) => f.t === t);

  /** Resolves with the nth frame of type `t`, or fails after five seconds. */
  async frame(t: string, n = 1): Promise<Json> {
    for (let i = 0; i < 1000; i++) {
      const hit = this.of(t)[n - 1];
      if (hit) return hit;
      await new Promise((r) => setTimeout(r, 5));
    }
    throw new Error(`no ${t} frame #${n}`);
  }

  close(): void {
    this.#server.close();
    for (const s of this.#socks) s.destroy();
  }
}

/** Starts a fake control server and points REPROIT_CONTROL at it, before the shim installs. */
export async function useFake(opts: FakeOpts): Promise<FakeControl> {
  const fake = new FakeControl(opts);
  process.env['REPROIT_CONTROL'] = await fake.listen();
  return fake;
}
