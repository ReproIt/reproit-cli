// The Repro It SDK for Node.js.
//
// Flow: `import "@reproit/sdk/register"` chooses the mode and installs the
// hooks (clock, timers, randomness, environment, outbound HTTP, pg, Redis,
// and secret crypto). The framework middleware turns each request into an
// operation. `listen` ends startup: in record mode it listens as usual, in
// replay mode it runs the recorded operations the CLI sends.

export { express } from "./middleware/express.ts";
export { fastify } from "./middleware/fastify.ts";
export { capturing, currentMode as mode, fail } from "./mode.ts";

import { dispatch, envelope, register, spawnWorker } from "./hooks/task.ts";

/** Jobs: one queue message per operation. */
export const job = { register, envelope, dispatch, spawnWorker };
