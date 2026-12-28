# @reproit/node

Repro It SDK for Node.js 24+: record a failed request and replay it offline.

Start in local dev or staging. Production capture is optional. Repro It redacts known secret patterns. This is not general PII anonymization, so inspect captures before you share them.

## Install

```bash
npm install @reproit/node express pg   # express and pg: for the quickstart
curl -fsSL https://reproit.com/install.sh | sh   # the reproit CLI
```

## Quickstart

Save this as `server.mjs`:

```js
import express from 'express';
import pg from 'pg';
import { expressMiddleware, expressErrors, instrumentPg } from '@reproit/node';

instrumentPg(pg); // before the first query
const pool = new pg.Pool({ connectionString: process.env.DATABASE_URL });

const app = express();
app.use(expressMiddleware()); // first
app.get('/orders/:id', async (req, res) => {
  const { rows } = await pool.query('SELECT * FROM orders WHERE id = $1', [req.params.id]);
  res.json(rows[0] ?? null);
});
app.use(expressErrors()); // after the routes, before your own error handlers
app.listen(process.env.PORT || 3000); // replay sets PORT
```

```bash
export DATABASE_URL=postgres://...    # your real server
reproit init -- node server.mjs       # once per project
reproit proxy -- node server.mjs      # record
reproit list                          # find the capture <id>
reproit <id>                          # replay offline: still_fails
# fix the bug
reproit <id>                          # replay offline: fixed
reproit keep <id> --name "my-bug"     # keep it as a check
reproit check                         # replay every kept check
```

Mount `expressErrors()` after the routes and before your own error handlers. A handler before it that ends the response hides the name of the error from the capture.

`reproit init` saves your start command as `[app] command` in `.reproit/config.toml`. You can also edit it there. The proxy forwards calls to your real servers and records them. Replay makes no upstream calls.

Without `REPROIT_CONTROL`, which the proxy sets, these adapters do nothing. See [setup](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#setup) for Fastify, Koa, Hono, Next.js, and Prisma 7.

## Koa

```js
import Koa from 'koa';
import { koaMiddleware, koaErrors } from '@reproit/node';

const app = new Koa();
app.use(koaMiddleware()); // first, before error middleware and body parsers
app.use(yourErrorHandler);
app.use(koaErrors()); // only if yourErrorHandler does not throw the error again
```

It works with Koa 2 and Koa 3. See [Koa](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#koa) for Sequelize and the limits.

## Background jobs

```bash
npm install @reproit/node bullmq
```

```js
import { Worker } from 'bullmq';
import { withReproitJob, replayJobs } from '@reproit/node';

const charge = withReproitJob('charge', async (order, metadata) => { /* ... */ });
await replayJobs(); // before the queue consumer starts
new Worker('payments', (job) => charge(job.data, { id: job.id }),
  { connection: { url: process.env.QUEUE_URL } });
```

Give the queue its own URL variable, not `REDIS_URL`. See [background jobs](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#background-jobs).

## AWS Lambda and Vercel Functions

```bash
npm install @reproit/node pg
```

```js
import pg from 'pg';
import { instrumentPg, withLambda } from '@reproit/node/serverless'; // or withVercel

instrumentPg(pg);
export const handler = withLambda(async (event, context) => { /* ... */ });
```

These have no proxy, so the SDK records in the function. It redacts, encrypts, and uploads a failed invocation. Set `REPROIT_KEY` and an `ingest`-scoped `REPROIT_API_KEY`.

- [Setup, options, replay, and limits](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#aws-lambda-and-vercel-functions)
- [Cloudflare Workers and Vercel Edge](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#cloudflare-workers-and-vercel-edge) (`@reproit/node/edge`)

## Links

- [SDK documentation](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md)
- [Examples](https://github.com/ReproIt/reproit-cli/tree/main/examples)
- [Source](https://github.com/ReproIt/reproit-cli)

MIT license.
