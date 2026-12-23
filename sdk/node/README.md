# @reproit/node

Repro It SDK for Node.js 24+: record a failed request and replay it offline.

## Install

```bash
npm install @reproit/node
curl -fsSL https://reproit.com/install.sh | sh   # the reproit CLI
```

## Quickstart

```js
import express from 'express';
import pg from 'pg';
import { expressMiddleware, expressErrors, instrumentPg } from '@reproit/node';

instrumentPg(pg); // before the first query
const app = express();
app.use(expressMiddleware()); // first
// ... your routes ...
app.use(expressErrors()); // last
app.listen(3000);
```

```bash
export DATABASE_URL=postgres://...    # your real server
reproit init -- node server.mjs       # once per project
reproit proxy -- node server.mjs      # record
reproit list                          # find the capture id
reproit <id>                          # replay offline
```

Without `REPROIT_CONTROL`, which the proxy sets, these adapters do nothing. See [setup](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#setup) for Fastify, Hono, Next.js, and Prisma 7.

## Background jobs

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
