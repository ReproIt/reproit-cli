import http from 'node:http';
import { createRequire } from 'node:module';
import Koa3 from 'koa';
import { listen } from './fake.ts';

// `koa2` is an alias of Koa 2 and has no types of its own.
const Koa2 = createRequire(import.meta.url)('koa2') as typeof Koa3;
export const KOAS = [['koa 2', Koa2], ['koa 3', Koa3]] as const;

export interface Served { port: number; base: string; close: () => void }
export async function serve(handler: http.RequestListener): Promise<Served> {
  const server = http.createServer(handler);
  const port = await listen(server);
  const close = (): void => { server.close(); server.closeAllConnections(); };
  return { port, base: `http://127.0.0.1:${port}`, close };
}

/** The status, the headers that do not change from call to call, and the bytes a client got. */
export function read(port: number, path: string, method = 'GET'):
  Promise<{ status: number; headers: Record<string, unknown>; body: Buffer }> {
  return new Promise((resolve, reject) => {
    http.request({ port, path, method, host: '127.0.0.1', agent: false }, (res) => {
      const chunks: Buffer[] = [];
      const { date: _date, connection: _connection, ...headers } = res.headers;
      res.on('data', (c: Buffer) => chunks.push(c)).on('error', reject)
        .on('end', () => resolve({ status: res.statusCode!, headers, body: Buffer.concat(chunks) }));
    }).on('error', reject).end();
  });
}
