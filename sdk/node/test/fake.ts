import assert from 'node:assert/strict';
import http from 'node:http';
import net from 'node:net';
import type { AddressInfo } from 'node:net';

export type Json = Record<string, any>;

/** Listens on a free loopback port and returns the port. */
export const listen = (s: net.Server): Promise<number> =>
  new Promise((r) => s.listen(0, '127.0.0.1', () => r((s.address() as AddressInfo).port)));

/**
 * A fake Repro It Cloud: the three upload calls, with the stored blobs and metadata. The upload
 * URL call must carry `Bearer <apiKey>`. While `refuse` is set every call gets a 503.
 * `answers` gives a step ("upload-url", "PUT", "metadata") its own status and headers.
 */
export async function fakeCloud(apiKey: string) {
  const server = http.createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on('data', (c: Buffer) => chunks.push(c)).on('end', () => {
      const body = Buffer.concat(chunks);
      if (cloud.refuse) return void res.writeHead(503).end();
      const post = req.url!.endsWith('/upload-url') ? 'upload-url' : 'metadata';
      const step = req.method === 'PUT' ? 'PUT' : post;
      cloud.steps.push(step);
      const answer = cloud.answers[step];
      if (answer) return void res.writeHead(answer[0], answer[1]).end('secret-reply-body');
      if (req.url === '/v1/captures/upload-url') {
        assert.equal(req.headers.authorization, `Bearer ${apiKey}`);
        const { id, size } = JSON.parse(body.toString()) as Json;
        return void res.end(JSON.stringify({ url: `${cloud.url}/blob/${id}?size=${size}` }));
      }
      if (req.method === 'PUT') cloud.blobs.set(req.url!.split('/')[2]!.split('?')[0]!, body);
      if (req.url === '/v1/captures') cloud.metas.push(JSON.parse(body.toString()) as Json);
      res.end('{}');
    });
  });
  const cloud = { blobs: new Map<string, Buffer>(), metas: [] as Json[], refuse: false,
    answers: {} as Record<string, [number, Record<string, string>?]>, steps: [] as string[],
    url: `http://127.0.0.1:${await listen(server)}`, close: () => server.close() };
  return cloud;
}

export interface FakeOpts {
  mode: 'record' | 'replay';
  ticks?: Json;
  payload?: Json;
  metadata?: [string, string][];
  garbage?: boolean;
  startError?: boolean;
  capture?: boolean;
  /** Record replies to `start` allow the shim to not wait for the next ones. */
  noWait?: boolean;
  /** Sends no reply to `end`. A reply to a dead app destroys the socket and its unread frames. */
  muteEnd?: boolean;
  /** Frame types that get no reply, as from an engine that hangs. */
  silent?: string[];
  /** Holds back the reply to `start` for this time. */
  startDelayMs?: number;
}

/** A loopback control server that speaks the NDJSON protocol. It keeps every frame it gets. */
export class FakeControl {
  frames: Json[] = [];
  connections = 0;
  opts: FakeOpts;
  #server: net.Server;
  #socks = new Set<net.Socket>();

  constructor(opts: FakeOpts) {
    this.opts = opts;
    this.#server = net.createServer((sock) => {
      let buf = '';
      this.#socks.add(sock);
      this.connections++;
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
    const { mode, ticks, payload, metadata, garbage, startError } = this.opts;
    if ((f.t === 'end' && this.opts.muteEnd) || this.opts.silent?.includes(f.t)) return;
    if (garbage) return void sock.write('this is not json\n{"id":"x"}\n');
    const reply: Json =
      f.t === 'hello' ? { t: 'hello', mode }
      : f.t === 'start' && startError ? { t: 'error', message: 'refused' }
      : f.t === 'start' && mode === 'replay' ? { t: 'ticks', ticks: ticks ?? {}, payload, metadata }
      : f.t === 'start' && this.opts.capture ? { t: 'ok', capture_response: true }
      : f.t === 'start' && this.opts.noWait ? { t: 'ok', no_wait: true }
      : { t: 'ok' };
    const send = () => void sock.write(`${JSON.stringify({ id: f.id, ...reply })}\n`);
    if (f.t === 'start' && this.opts.startDelayMs) setTimeout(send, this.opts.startDelayMs);
    else send();
  }

  async listen(): Promise<string> {
    return `127.0.0.1:${await listen(this.#server)}`;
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
