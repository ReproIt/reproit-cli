// The tag must reach the Redis proxy with each command, and never any other Redis.
import assert from 'node:assert/strict';
import net from 'node:net';
import { after, test } from 'node:test';
import { Redis } from 'ioredis';
import * as nodeRedis from 'redis';
import { listen, useFake } from './fake.ts';

/** A Redis that keeps each command. Only the proxy knows the tag. */
async function redis(isProxy: boolean) {
  const seen: string[][] = [];
  const socks = new Set<net.Socket>();
  const server = net.createServer((sock) => {
    let buf = '';
    socks.add(sock.on('error', () => {}));
    sock.on('data', (d) => {
      buf += d.toString();
      for (let m; (m = /^\*(\d+)\r\n/.exec(buf));) {
        const parts = buf.slice(m[0].length).split('\r\n');
        const args = Array.from({ length: Number(m[1]) }, (_, i) => parts[2 * i + 1]!);
        if (parts.length <= 2 * args.length) return;
        buf = parts.slice(2 * args.length).join('\r\n');
        if (args[0] === 'REPROIT.OP' || args[0]!.toUpperCase() === 'GET') seen.push(args);
        const known = isProxy || args[0] !== 'REPROIT.OP';
        sock.write(known ? '+OK\r\n' : `-ERR unknown command 'REPROIT.OP', with args beginning with: \r\n`);
      }
    });
  });
  const port = await listen(server);
  const drop = (): void => { for (const s of socks) s.destroy(); socks.clear(); };
  after(() => { server.close(); drop(); });
  const take = (): { tags: string[]; gets: number } => {
    const all = seen.splice(0);
    const tags = all.flatMap((a, i) => (a[0] === 'REPROIT.OP' ? [all[i + 1]?.[1] ?? 'no command'] : []));
    return { tags, gets: all.length - tags.length };
  };
  return { port, take, drop };
}

const fake = await useFake({ mode: 'record' });
after(() => fake.close());
const [cache, broker, queue] = [await redis(true), await redis(true), await redis(false)];
const io = { protocol: 2, enableReadyCheck: false, disableClientInfo: true, retryStrategy: () => 10 } as const;
const early = new Redis(cache.port, '127.0.0.1', { ...io, lazyConnect: true });
const { instrumentRedis, runOp } = await import('../src/index.ts');

type Client = { get(key: string): Promise<unknown>; duplicate(): Client; close(): void };
const ioClient = (r: Redis): Client => {
  r.on('error', () => {});
  after(() => r.disconnect());
  return { get: (k) => r.get(k), duplicate: () => ioClient(r.duplicate()), close: () => r.disconnect() };
};
const ioredis = async (port: number): Promise<Client> => {
  const r = new Redis(port, 'localhost', io);
  await r.ping();
  return ioClient(r);
};
const redisClient = async (port: number): Promise<Client> => {
  const c = nodeRedis.createClient({ url: `redis://localhost:${port}`, RESP: 2, disableClientInfo: true,
    socket: { reconnectStrategy: () => 10 } }).on('error', () => {});
  await c.connect();
  const wrap = (r: typeof c): Client => {
    const close = (): void => { if (r.isOpen) r.destroy(); };
    after(close);
    return { get: (k) => r.get(k), close, duplicate: () => {
      const d = r.duplicate().on('error', () => {});
      void d.connect();
      return wrap(d as typeof c);
    } };
  };
  return wrap(c);
};
const gets = (c: Client, ...keys: string[]) => runOp('job', {}, async () => { for (const k of keys) await c.get(k); });

test('with the proxy addresses, only their clients get tags, also after a reconnect', async () => {
  process.env['REPROIT_REDIS_PROXY'] = `127.0.0.1:${cache.port},127.0.0.1:${broker.port}`;
  instrumentRedis(Redis);
  instrumentRedis(nodeRedis);
  await early.connect();
  await gets(ioClient(early), 'early');
  assert.deepEqual(cache.take(), { tags: ['early'], gets: 1 });
  early.disconnect();
  for (const make of [ioredis, redisClient]) {
    for (const [server, tagged] of [[cache, true], [broker, true], [queue, false]] as const) {
      const client = await make(server.port);
      const copy = client.duplicate();
      await copy.get('ready');
      server.take();
      await gets(client, 'a', 'b');
      await gets(copy, 'c');
      server.drop();
      await client.get('again').catch(() => client.get('again'));
      await gets(client, 'd');
      const { tags } = server.take();
      assert.deepEqual(tags, tagged ? ['a', 'b', 'c', 'd'] : [], `${make.name} ${tagged}`);
      client.close();
      copy.close();
    }
  }
});

test('with no address, a client stops after the first refusal, and one behind the proxy never does', async () => {
  delete process.env['REPROIT_REDIS_PROXY'];
  for (const make of [ioredis, redisClient]) {
    for (const [server, tags] of [[cache, ['a', 'b', 'c']], [queue, ['a']]] as const) {
      const client = await make(server.port);
      await gets(client, 'a', 'b', 'c');
      assert.deepEqual(server.take(), { tags, gets: 3 }, make.name);
      client.close();
    }
  }
});
