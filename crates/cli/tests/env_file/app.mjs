// The test app of env_file.rs. It loads `.env` as the `dotenv` package does, with the file read
// through `fs`, then connects to each backend in `T_CONNECT`.
import { promises, readFile, readFileSync, writeFileSync } from 'node:fs';
import { readFile as named } from 'node:fs/promises';
import http from 'node:http';
import net from 'node:net';
import { promisify } from 'node:util';

const env = process.env;

function load(text) {
  for (const line of text.split(/\r?\n/)) {
    const found = /^\uFEFF?\s*(?:export\s+)?([\w.-]+)\s*=\s*(.*)$/.exec(line);
    if (!found) continue;
    const [, name, value] = found;
    if (env.T_OVERRIDE === '1' || env[name] === undefined) {
      env[name] = value.replace(/^(['"`])(.*)\1.*$/, '$2');
    }
  }
}

const text = readFileSync('.env', 'utf8');
const others = [
  readFileSync('.env').toString('utf8'),
  await promisify(readFile)('.env', 'utf8'),
  String(await promises.readFile(new URL('.env', import.meta.url))),
  await named('.env', { encoding: 'utf8' }),
];
load(text);

function reach(value) {
  const { hostname, port } = new URL(value.includes('://') ? value : `tcp://${value}`);
  return new Promise((done) => {
    const socket = net.connect(Number(port), hostname, () => socket.end(done));
    socket.on('error', done);
  });
}

const [host, port] = env.REPROIT_CONTROL.split(':');
const control = net.connect(Number(port), host);
const replies = [];
let buffer = '';
control.on('data', (data) => {
  buffer += data;
  for (let at = buffer.indexOf('\n'); at >= 0; at = buffer.indexOf('\n')) {
    replies.shift()(buffer.slice(0, at));
    buffer = buffer.slice(at + 1);
  }
});
const frame = (value) =>
  new Promise((done) => {
    replies.push(done);
    control.write(`${JSON.stringify(value)}\n`);
  });
await frame({ id: 1, t: 'hello', sdk: 'test', version: '0' });

http
  .createServer(async (request, response) => {
    const op = request.headers['x-reproit-op'];
    const req = { method: 'GET', target: '/x', headers: [], body: { text: '' } };
    await frame({ id: 2, t: 'start', op, req });
    const names = env.T_CONNECT.split(',');
    for (const name of names) if (env[name]) await reach(env[name]);
    const seen = Object.fromEntries(env.T_SEEN.split(',').map((name) => [name, env[name]]));
    const same = others.every((other) => other === text);
    writeFileSync('seen.json', JSON.stringify({ ...seen, text, same }));
    await frame({ id: 3, t: 'end', op, outcome: { status: 200, error: null }, ticks: {} });
    response.writeHead(200, { connection: 'close' }).end();
  })
  .listen(Number(env.PORT), '127.0.0.1');
