// Lambda handlers for the serverless golden tests. Order 7 has no price, so it fails. The module
// keeps its connections between invocations, as a warm Lambda does.
import http from 'node:http';
import pg from 'pg';
import * as nodeRedis from 'redis';
import Redis from 'ioredis';
import { assert, instrumentPg, instrumentRedis, withLambda } from '@reproit/node/serverless';

instrumentPg(pg);
instrumentRedis(nodeRedis);
instrumentRedis(Redis);
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL, max: 2 });
pool.on('connect', (c) => void c.query("SET statement_timeout = '5s'"));
const io = new Redis(process.env.REDIS_URL, { lazyConnect: true });
const nr = nodeRedis.createClient({ url: process.env.REDIS_URL });
// An agent of the app, as the AWS SDK makes one.
const agent = new http.Agent({ keepAlive: true });

const post = (url, body) => new Promise((resolve, reject) => {
  const req = http.request(url, { method: 'POST', agent }, (res) => {
    let text = '';
    res.on('data', (c) => { text += c; }).on('end', () => resolve(JSON.parse(text)));
  });
  req.on('error', reject).end(JSON.stringify(body));
});

async function total(id) {
  if (!nr.isOpen) await nr.connect();
  const { rate } = await (await fetch(`${process.env.RATES_URL}/rates?token=lambda-query-secret-01`)).json();
  const { ok } = await post(`${process.env.RATES_URL}/audit`, { id });
  const discount = Number(await io.get(`discount:${id}`));
  const [[, hits]] = await io.pipeline().incr(`hits:${id}`).get(`discount:${id}`).exec();
  const [, tags] = await nr.multi().set(`seen:${id}`, '1').hGetAll('tags').exec();
  const client = await pool.connect();
  try {
    await client.query('BEGIN');
    const { rows } = await client.query({ name: 'order', text: 'SELECT price_cents FROM orders WHERE id = $1', values: [id] });
    const again = await client.query({ name: 'order', text: 'SELECT price_cents FROM orders WHERE id = $1', values: [id] });
    await client.query('COMMIT');
    const { rows: [{ n }] } = await pool.query('SELECT count(*)::int AS n FROM orders');
    const cents = rows[0].price_cents.toFixed(0);
    return { cents, rate, ok, discount, hits, tags, n, again: again.rows.length, at: Date.now() };
  } finally {
    client.release();
  }
}

export const api = withLambda(async (event, context) => {
  const body = JSON.parse(event.body);
  if (event.headers.authorization === undefined || event.cookies?.length !== 1) return { statusCode: 401 };
  if (event.queryStringParameters.mode !== 'full' || !context.awsRequestId) return { statusCode: 400 };
  return { statusCode: 200, body: JSON.stringify(await total(body.id)) };
}, { service: 'shop', cooldownSecs: 0 });

export const queue = withLambda(async (event) => {
  const batchItemFailures = [];
  for (const record of event.Records) {
    try {
      await total(JSON.parse(record.body).id);
    } catch {
      batchItemFailures.push({ itemIdentifier: record.messageId });
    }
  }
  return { batchItemFailures };
}, { cooldownSecs: 0, jobName: 'orders' });

export const silent = withLambda(async () => {
  assert(false, 'the total is negative');
  return 'done';
}, { cooldownSecs: 0 });

export const close = () => Promise.all([pool.end(), io.quit(), nr.close()]);
