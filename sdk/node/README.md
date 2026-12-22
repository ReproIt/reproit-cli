# @reproit/node

Repro It SDK for Node.js 24+. It tags each request and database call so a failed request can be replayed offline.

## Install

```sh
npm install @reproit/node
```

## Quickstart (Express and pg)

```js
import express from 'express';
import pg from 'pg';
import { expressMiddleware, expressErrors, instrumentPg } from '@reproit/node';

instrumentPg(pg); // before the first query
const app = express();
app.use(expressMiddleware()); // first
// ... your routes ...
app.use(expressErrors()); // last
```

Start the app with the proxy, with your real servers in the environment:

```sh
DATABASE_URL=postgres://... reproit proxy -- node server.js
```

Without `REPROIT_CONTROL` set, this SDK does nothing. Fastify, Next.js, Hono, Redis, and Cloudflare Workers are covered in the docs.

## Background jobs

```js
import { withReproitJob, replayJobs } from '@reproit/node';

const charge = withReproitJob('charge', async (order, metadata) => { /* ... */ });
await replayJobs(); // before the queue consumer starts
new Worker('payments', (job) => charge(job.data, { id: job.id }), { connection }); // BullMQ
```

A failed job is captured with its payload, and `reproit <id>` runs it again with no queue. Give the queue its own URL variable, not `REDIS_URL`.

## AWS Lambda and Vercel Functions

These have no proxy, so the SDK records in the function itself:

```js
import pg from 'pg';
import { instrumentPg, withLambda } from '@reproit/node/serverless'; // or withVercel

instrumentPg(pg);
export const handler = withLambda(async (event, context) => { /* ... */ });
```

Set `REPROIT_KEY` and `REPROIT_API_KEY` in the environment of the function. A failed invocation is redacted, encrypted, and uploaded before the function freezes. The docs list the options, the replay command, and the limits.

## Needs the CLI

This package needs the `reproit` CLI:

```sh
curl -fsSL https://reproit.com/install.sh | sh
```

## More

Docs, examples, and source: https://github.com/ReproIt/reproit-cli

MIT license.
